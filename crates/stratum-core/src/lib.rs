//! SQLite-backed trajectory index. Each source update and its cursor commit together.
mod index;
mod lineage;
mod profiles;
mod query;
mod sync;
mod watch;
mod wrappers;

use anyhow::Result;
use rusqlite::Connection;
use std::{
    path::Path,
    sync::{Arc, Mutex},
    time::Duration,
};

pub use stratum_types::PREVIEW_BYTES;
pub use sync::discover_and_sync;
pub use watch::watch_sessions;

// Stable Rust does not expose Windows file indices on Metadata. Opening
// an attribute handle also works for directories and distinguishes rotations.
#[cfg(windows)]
fn windows_id(path: &Path) -> std::io::Result<(u64, u64)> {
    let handle = winapi_util::Handle::from_path_any(path)?;
    let info = winapi_util::file::information(&handle)?;
    Ok((info.volume_serial_number(), info.file_index()))
}

pub struct Store {
    db: Connection,
    // Serialize database snapshots without holding the index writer during parsing.
    database_sync: Arc<Mutex<()>>,
}

fn configure(db: &Connection, reader: bool) -> Result<()> {
    db.busy_timeout(Duration::from_secs(5))?;
    db.execute_batch("PRAGMA temp_store = MEMORY")?;
    // Readers live for one request and can overlap. A large mapping per reader
    // keeps pages resident long after a sequential scan has passed them.
    db.execute_batch(if reader {
        "PRAGMA cache_size = -4096; PRAGMA mmap_size = 4194304;"
    } else {
        "PRAGMA cache_size = -16384; PRAGMA mmap_size = 16777216;"
    })?;
    Ok(())
}

impl Store {
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        let mut db = Connection::open(path)?;
        configure(&db, false)?;
        db.execute_batch(include_str!("schema.sql"))?;
        let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let version: i64 = tx.query_row("PRAGMA user_version", [], |r| r.get(0))?;
        anyhow::ensure!(
            (0..=6).contains(&version),
            "unsupported index version {version}"
        );
        if version < 1 {
            tx.execute_batch(include_str!("v1.sql"))?;
        }
        if version < 2 {
            tx.execute_batch(include_str!("v2.sql"))?;
            profiles::backfill(&tx)?;
        }
        if version < 3 {
            tx.execute_batch(include_str!("v3.sql"))?;
        }
        if version < 4 {
            tx.execute_batch(include_str!("v4.sql"))?;
        }
        if version < 5 {
            tx.execute_batch(include_str!("v5.sql"))?;
        }
        if version < 6 {
            tx.execute_batch(include_str!("v6.sql"))?;
        }
        if version < 4 {
            // Resolution needs the current schema, so it follows every migration.
            // Revisit captures already indexed before the corrected key existed.
            let ids = tx
                .prepare(
                    "SELECT id FROM sessions WHERE lower(substr(source_slashes,1,8))='//?/unc/'",
                )?
                .query_map([], |r| r.get(0))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            lineage::resolve(&tx, &ids)?;
        }
        tx.commit()?;
        Ok(Self {
            db,
            database_sync: Default::default(),
        })
    }

    /// One read-only WAL snapshot per IPC request, released when the reader drops.
    /// This keeps page totals and multi-query detail responses consistent during sync.
    pub fn open_reader(path: impl AsRef<Path>) -> Result<Self> {
        let db = Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        configure(&db, true)?;
        db.execute_batch("BEGIN DEFERRED")?;
        Ok(Self {
            db,
            database_sync: Default::default(),
        })
    }
}

#[test]
fn reader_and_writer_allow_five_seconds_for_contention() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let path = directory.path().join("index.db");
    let writer = Store::open(&path)?;
    let reader = Store::open_reader(&path)?;
    for store in [writer, reader] {
        let timeout: u32 = store
            .db
            .query_row("PRAGMA busy_timeout", [], |row| row.get(0))?;
        assert_eq!(timeout, 5000);
    }
    Ok(())
}

#[test]
fn migrates_populated_v0_in_place() -> Result<()> {
    use stratum_types::*;
    let tmp = tempfile::tempdir()?;
    let path = tmp.path().join("stratum.sqlite3");
    let mut summary = SessionSummary::new(HarnessKind::Codex, "legacy", "/old.jsonl");
    summary.cwd = Some("/work/repo///".into());
    summary.model = Some(" legacy-model ".into());
    summary.error_count = 2;
    summary.step_count = 1;
    {
        let db = Connection::open(&path)?;
        db.execute_batch(include_str!("schema.sql"))?;
        db.execute(
            "INSERT INTO sessions(pk,id,summary) VALUES(55,?,?)",
            rusqlite::params![summary.id, serde_json::to_string(&summary)?],
        )?;
        db.execute_batch(r#"
            INSERT INTO sources VALUES('/old.jsonl',10,150,1,123);
            INSERT INTO events VALUES(77,'codex:legacy',0,
              '{"id":"old","index":0,"turn_index":0,"kind":"user_prompt","content":"hello"}');
            INSERT INTO payloads VALUES(77,'{"session_id":"codex:legacy","event_index":0,"raw":{"old":true}}');
            INSERT INTO search(rowid,body,session_id,event_index) VALUES
              (-55,'legacy','codex:legacy',0),(77,'hello','codex:legacy',0);
        "#)?;
        assert_eq!(
            db.query_row("PRAGMA user_version", [], |r| r.get::<_, i64>(0))?,
            0
        );
    }
    // The first open upgrades in place. The second must be idempotent.
    for _ in 0..2 {
        let store = Store::open(&path)?;
        let db = &store.db;
        assert_eq!(
            db.query_row("PRAGMA user_version", [], |r| r.get::<_, i64>(0))?,
            6
        );
        assert_eq!(
            db.query_row("PRAGMA integrity_check", [], |r| r.get::<_, String>(0))?,
            "ok"
        );
        assert!(!db.prepare("PRAGMA foreign_key_check")?.exists([])?);
        let profile: SessionProfile = db.query_row(
            "SELECT profile FROM session_analytics WHERE session_pk=55",
            [],
            |row| query::decode(row, 0),
        )?;
        assert_eq!(profile.id, summary.id);
        assert!(profile.token_count > 0);
        assert_eq!(
            db.query_row("SELECT next_offset FROM sources", [], |r| r
                .get::<_, i64>(0))?,
            123
        );
        let filter = SessionFilter {
            model: Some("legacy-model".into()),
            project: Some("/work/repo/".into()),
            has_errors: Some(true),
            ..Default::default()
        };
        assert_eq!(store.list_sessions(&filter)?.sessions, [summary.clone()]);
        assert_eq!(store.list_projects(&filter)?[0].cwd, "/work/repo");
        assert_eq!(store.search_global("hello", &filter, None)?.len(), 1);
        assert_eq!(
            store.get_event_full_payload(&summary.id, 0)?.raw.unwrap()["old"],
            true
        );
    }
    let mut store = Store::open(path)?;
    store.upsert_sessions(&[ParsedSession::new(summary)])?;
    assert!(store
        .search_global("hello", &Default::default(), None)?
        .is_empty());
    Ok(())
}

#[test]
fn upgrades_reread_grown_local_logs_from_the_start() -> Result<()> {
    use stratum_adapters::{claude_code::ClaudeCode, codex::Codex, pi::PiAdapter};
    use stratum_types::HarnessAdapter;
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    let logs: [(&dyn HarnessAdapter, _, _); 3] = [
        (
            &Codex(root.into()),
            root.join("rollout-main.jsonl"),
            include_str!("../../../fixtures/codex/rollout-main.jsonl"),
        ),
        (
            &ClaudeCode(root.into()),
            root.join("review.jsonl"),
            include_str!("../../../fixtures/claude_code/review.jsonl"),
        ),
        (
            &PiAdapter,
            root.join("pi.jsonl"),
            include_str!("../../../fixtures/pi/pi-session.jsonl"),
        ),
    ];
    let to_v5 = "DROP TRIGGER forget_child;
         DROP TRIGGER forget_direct;
         DROP TRIGGER forget_wrapped;
         DROP TABLE launchers;
         DROP INDEX by_task;
         DROP INDEX wrapped_calls;
         DROP INDEX pending_calls;
         ALTER TABLE invocations DROP COLUMN wrapped;
         ALTER TABLE invocations DROP COLUMN projects;
         ALTER TABLE invocations DROP COLUMN task;
         ALTER TABLE invocations DROP COLUMN pending;
         PRAGMA user_version = 5;";
    let to_v4 = "ALTER TABLE invocations DROP COLUMN continues;
         ALTER TABLE invocations DROP COLUMN uncounted;
         PRAGMA user_version = 4;";
    for steps in [&[to_v5][..], &[to_v5, to_v4]] {
        let path = root.join(format!("index-{}.sqlite", steps.len()));
        let mut store = Store::open(&path)?;
        for (adapter, log, text) in &logs {
            std::fs::write(log, text)?;
            store.sync_file(*adapter, log, false)?;
        }
        store.db.execute_batch(&steps.concat())?;
        store.db.execute(
            "UPDATE sessions SET summary=json_set(summary,'$.subagent_count',9)",
            [],
        )?;
        drop(store);
        let mut store = Store::open(&path)?;
        for (adapter, log, text) in &logs {
            // A live log can also have grown while the app was closed.
            std::fs::write(log, format!("{text}\n"))?;
            store.sync_file(*adapter, log, false)?;
            let count: u32 = store.db.query_row(
                "SELECT subagent_count FROM sessions WHERE source_path=?",
                [log.to_str()],
                |r| r.get(0),
            )?;
            assert!(count < 9, "{}", log.display());
        }
    }
    Ok(())
}

#[test]
fn upgrades_v3_rollout_keys_and_resolves_pending_unc_captures() -> Result<()> {
    use stratum_types::{project_key, HarnessKind, SessionSummary};
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("v3.sqlite");
    {
        let db = Connection::open(&path)?;
        for sql in [
            include_str!("schema.sql"),
            include_str!("v1.sql"),
            include_str!("v2.sql"),
            include_str!("v3.sql"),
        ] {
            db.execute_batch(sql)?;
        }
        for (native, source) in [
            ("parent", "/caller.jsonl"),
            ("child", r"\\?\uNc\Host\Share\rollout-a.jsonl"),
        ] {
            let summary = SessionSummary::new(HarnessKind::Codex, native, source);
            db.execute(
                "INSERT INTO sessions(id,summary) VALUES (?,?)",
                rusqlite::params![summary.id, serde_json::to_string(&summary)?],
            )?;
        }
        db.execute(
            "INSERT INTO invocations(parent_id,event_index,call_id,target,native,captured)
                    VALUES ('codex:parent',1,'call','codex',0,?)",
            [project_key(r"\\?\unc\Host\Share\rollout-a.jsonl")],
        )?;
    }
    for _ in 0..2 {
        let store = Store::open(&path)?;
        let child: String = store
            .db
            .query_row("SELECT child_id FROM invocations", [], |r| r.get(0))?;
        assert_eq!(child, "codex:child");
        for marker in ["unc", "unC", "uNc", "uNC", "Unc", "UnC", "UNc", "UNC"] {
            let source = format!(r"\\?\{marker}\Host\Share\rollout-a.jsonl");
            let normalized:String=store.db.query_row(
                "UPDATE sessions SET summary=json_set(summary,'$.source_path',?) WHERE id='codex:child' RETURNING rollout_path",
                [&source], |r|r.get(0))?;
            assert_eq!(normalized, project_key(&source));
        }
    }
    Ok(())
}
