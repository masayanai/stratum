//! SQLite-backed trajectory index. Each source update and its cursor commit together.
mod index;
mod legacy;
mod lineage;
mod private;
mod profiles;
mod query;
mod search;
mod sync;
mod watch;
mod wrappers;

use anyhow::Result;
use rusqlite::{Connection, TransactionBehavior};
use std::{
    path::Path,
    sync::{Arc, Mutex},
    time::Duration,
};

pub use private::lock_index;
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
    // Even reading user_version can wait on an exclusive rollback-journal writer.
    db.busy_timeout(Duration::from_secs(5))?;
    if !reader {
        supported_version(db)?;
    }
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

/// Upstream Stratum defined v5 and v6. This fork's own v5 and v6 became v7 and v8.
///
/// v15 changes no table. Builds up to v14 do not look at the masking revision. They would
/// write rows back with their weaker masking, and only a new number keeps them out.
const SCHEMA_VERSION: i64 = 15;

/// Raise this when `redact` learns to mask more, so that every index rereads the
/// local logs once. The masking rules are not part of the schema. A build refuses an
/// index with a higher revision than its own, or it would undo that masking.
const MASKING_REVISION: i64 = 4;

fn supported_version(db: &Connection) -> Result<i64> {
    let version = db.query_row("PRAGMA user_version", [], |row| row.get(0))?;
    anyhow::ensure!(
        (0..=SCHEMA_VERSION).contains(&version),
        "unsupported index version {version}"
    );
    let masked = db
        .prepare("SELECT 1 FROM sqlite_schema WHERE type='table' AND name='masking'")?
        .exists([])?;
    if masked {
        let revision: i64 =
            db.query_row("SELECT coalesce(max(revision),0) FROM masking", [], |row| {
                row.get(0)
            })?;
        anyhow::ensure!(
            revision <= MASKING_REVISION,
            "a newer version of Stratum masked this index (revision {revision}), please update"
        );
    }
    Ok(version)
}

const WAL_PRAGMA: &str = "PRAGMA journal_mode = WAL";

fn set_locking_mode(db: &Connection, mode: &str) -> Result<()> {
    let actual: String =
        db.pragma_update_and_check(Some("main"), "locking_mode", mode, |row| row.get(0))?;
    anyhow::ensure!(actual == mode, "could not set {mode} locking mode");
    Ok(())
}

fn prepare_wal(db: &mut Connection) -> Result<Option<rusqlite::Statement<'_>>> {
    // SQLite cannot switch an in-memory or temporary database to WAL.
    if db.path() == Some("") {
        return Ok(None);
    }
    let tx = db.transaction_with_behavior(TransactionBehavior::Exclusive)?;
    supported_version(&tx)?;
    let mode: String = tx.query_row("PRAGMA main.journal_mode", [], |row| row.get(0))?;
    if mode == "wal" {
        tx.rollback()?;
        return Ok(None);
    }

    // SQLite requires autocommit for the WAL switch. Keep the file lock
    // acquired by BEGIN EXCLUSIVE across COMMIT and statement preparation.
    set_locking_mode(&tx, "exclusive")?;
    tx.commit()?;
    let switch = db.prepare(WAL_PRAGMA)?;
    // NORMAL releases the lock only after the next database access. Make
    // that access the switch itself so WAL can use shared memory and readers.
    set_locking_mode(db, "normal")?;
    Ok(Some(switch))
}

impl Store {
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        Self::initialize_writer(private::connect(path.as_ref(), false)?)
    }

    fn initialize_writer(mut db: Connection) -> Result<Self> {
        configure(&db, false)?;
        let schema = Self::prepare_schema(&mut db)?;
        Self::migrate(db, schema)
    }

    fn prepare_schema(db: &mut Connection) -> Result<&'static str> {
        // Only the leading connection settings run outside the DDL transaction.
        let mut schema = include_str!("schema.sql");
        while schema.starts_with("PRAGMA ") {
            let (pragma, rest) = schema.split_once(';').expect("terminated schema PRAGMA");
            match pragma {
                WAL_PRAGMA => {
                    if let Some(mut switch) = prepare_wal(db)? {
                        let mode: String = switch.query_one([], |row| row.get(0))?;
                        anyhow::ensure!(mode == "wal", "could not enable WAL (mode {mode})");
                    }
                }
                "PRAGMA foreign_keys = ON" | "PRAGMA synchronous = NORMAL" => {
                    db.execute_batch(pragma)?;
                }
                _ => anyhow::bail!("unexpected index setup pragma: {pragma}"),
            }
            schema = rest.trim_start();
        }
        Ok(schema)
    }

    fn migrate(mut db: Connection, schema: &str) -> Result<Self> {
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        // A writer may have committed since the WAL transition.
        let version = supported_version(&tx)?;
        tx.execute_batch(schema)?;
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
        // From here on, the number alone does not tell what an index holds: this
        // fork once used 5 and 6 for the changes that are v7 and v8 now. Look for
        // the result of each step, so that none is skipped or run twice.
        let missing =
            |sql: &str| -> Result<bool> { Ok(version < 5 || !tx.prepare(sql)?.exists([])?) };
        if missing("SELECT 1 FROM sqlite_schema WHERE name='search' AND sql LIKE '%trigram%'")? {
            tx.execute_batch(include_str!("v5.sql"))?;
        }
        if missing("SELECT 1 FROM sqlite_schema WHERE name='hf_redactions'")? {
            tx.execute_batch(include_str!("v6.sql"))?;
            legacy::preflight(&tx)?;
        }
        if missing("SELECT 1 FROM pragma_table_info('invocations') WHERE name='continues'")? {
            tx.execute_batch(include_str!("v7.sql"))?;
        }
        if missing("SELECT 1 FROM sqlite_schema WHERE name='launchers'")? {
            tx.execute_batch(include_str!("v8.sql"))?;
        }
        if missing("SELECT 1 FROM pragma_table_info('launchers') WHERE name='projects'")? {
            tx.execute_batch(include_str!("v9.sql"))?;
        }
        // The next two leave no trace in the schema, and only this fork used v7 to v10.
        if version < 10 {
            tx.execute_batch(include_str!("v10.sql"))?;
        }
        if version < 11 {
            tx.execute_batch(include_str!("v11.sql"))?;
        }
        if missing("SELECT 1 FROM sqlite_schema WHERE name='printed'")? {
            tx.execute_batch(include_str!("v12.sql"))?;
        }
        // Generated columns are not part of `table_info`.
        if missing(
            "SELECT 1 FROM sqlite_schema WHERE name='sessions' AND sql LIKE '%plain_source%'",
        )? {
            tx.execute_batch(include_str!("v13.sql"))?;
        }
        if version < 14 {
            tx.execute_batch(include_str!("v14.sql"))?;
        }
        // An index can be at the current number and still have missed a step above.
        if supported_version(&tx)? != SCHEMA_VERSION {
            tx.pragma_update(None, "user_version", SCHEMA_VERSION)?;
        }
        if tx.execute(
            "INSERT OR IGNORE INTO masking(revision) VALUES(?)",
            [MASKING_REVISION],
        )? > 0
        {
            // Rows stored under older rules can hold credentials. Clearing the
            // file identity prevents the next scan from treating logs as appends.
            tx.execute_batch(
                "UPDATE sources SET modified_ns=-1, file_id=0 WHERE path IN (
                    SELECT source_path FROM sessions WHERE source_kind='local');",
            )?;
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
        legacy::resume(&mut db)?;
        Ok(Self {
            db,
            database_sync: Default::default(),
        })
    }

    /// One read-only WAL snapshot per IPC request, released when the reader drops.
    /// This keeps page totals and multi-query detail responses consistent during sync.
    pub fn open_reader(path: impl AsRef<Path>) -> Result<Self> {
        let db = private::connect(path.as_ref(), true)?;
        configure(&db, true)?;
        // Keep the request snapshot deferred until the first application query.
        legacy::require_clean(&db)?;
        db.execute_batch("BEGIN DEFERRED")?;
        Ok(Self {
            db,
            database_sync: Default::default(),
        })
    }
}

#[cfg(test)]
mod migration_locks {
    use super::*;

    fn preflight(path: &Path) -> Result<(Connection, Connection)> {
        let other = Connection::open(path)?;
        other.busy_timeout(Duration::ZERO)?;
        other.execute_batch(
            "PRAGMA journal_mode = DELETE;
             CREATE TABLE sentinel(value TEXT);
             INSERT INTO sentinel VALUES('original');",
        )?;
        let db = Connection::open(path)?;
        configure(&db, false)?;
        Ok((db, other))
    }

    #[test]
    fn rejected_preflight_sets_only_the_busy_timeout() -> Result<()> {
        let db = Connection::open_in_memory()?;
        // Do not let rusqlite's default timeout mask a missing or late setup.
        db.busy_timeout(Duration::ZERO)?;
        db.execute_batch("PRAGMA user_version = 16; PRAGMA cache_size = -123;")?;
        let error = configure(&db, false).unwrap_err();
        assert_eq!(error.to_string(), "unsupported index version 16");
        let timeout: u32 = db.query_row("PRAGMA busy_timeout", [], |row| row.get(0))?;
        let cache: i32 = db.query_row("PRAGMA cache_size", [], |row| row.get(0))?;
        assert_eq!(timeout, 5000);
        assert_eq!(cache, -123);
        Ok(())
    }

    #[test]
    fn open_waits_for_exclusive_writer_then_reads_its_committed_version() -> Result<()> {
        use std::sync::{mpsc, Barrier};

        let dir = tempfile::tempdir()?;
        for version in [0, 16, -1] {
            let path = dir.path().join(format!("contended-{version}.db"));
            let mut writer = Connection::open(&path)?;
            writer.execute_batch(
                "PRAGMA journal_mode = DELETE; CREATE TABLE sentinel(value TEXT);",
            )?;
            let lock = writer.transaction_with_behavior(TransactionBehavior::Exclusive)?;
            lock.pragma_update(None, "user_version", version)?;

            // Clear rusqlite's default and prove this same connection gets
            // SQLITE_BUSY until Stratum installs its timeout.
            let opener = Connection::open(&path)?;
            opener.busy_timeout(Duration::ZERO)?;
            let blocked = opener
                .query_row("PRAGMA user_version", [], |r| r.get::<_, i32>(0))
                .unwrap_err();
            assert_eq!(
                blocked.sqlite_error_code(),
                Some(rusqlite::ErrorCode::DatabaseBusy)
            );

            let ready = Barrier::new(2);
            let (send, receive) = mpsc::channel();
            std::thread::scope(|scope| -> Result<()> {
                scope.spawn(|| {
                    ready.wait();
                    send.send(Store::initialize_writer(opener).map(drop))
                        .unwrap();
                });
                ready.wait();
                let early = receive.recv_timeout(Duration::from_millis(100));
                lock.commit()?;
                assert!(
                    matches!(early, Err(mpsc::RecvTimeoutError::Timeout)),
                    "open returned before commit: {early:?}"
                );
                let result = receive.recv_timeout(Duration::from_secs(10))?;
                if version == 0 {
                    result?;
                } else {
                    assert_eq!(
                        result.unwrap_err().to_string(),
                        format!("unsupported index version {version}")
                    );
                }
                Ok(())
            })?;
            let actual: i32 = writer.query_row("PRAGMA user_version", [], |r| r.get(0))?;
            assert_eq!(actual, if version == 0 { 15 } else { version });
            if version != 0 {
                let sql: String =
                    writer.query_one("SELECT sql FROM sqlite_schema", [], |r| r.get(0))?;
                assert_eq!(sql, "CREATE TABLE sentinel(value TEXT)");
            }
        }
        Ok(())
    }

    #[test]
    fn version_committed_after_preflight_prevents_wal_and_ddl() -> Result<()> {
        let dir = tempfile::tempdir()?;
        for version in [16, -1] {
            let path = dir.path().join(format!("race-{version}.db"));
            let (mut db, other) = preflight(&path)?;
            other.pragma_update(None, "user_version", version)?;
            drop(other);
            let original = std::fs::read(&path)?;

            let error = Store::prepare_schema(&mut db).unwrap_err();
            drop(db);
            assert_eq!(
                error.to_string(),
                format!("unsupported index version {version}")
            );
            assert!(std::fs::read(&path)? == original, "index bytes changed");
            for extension in ["db-wal", "db-shm", "db-journal"] {
                assert!(!path.with_extension(extension).try_exists()?);
            }
            let check = Connection::open(&path)?;
            let mode: String = check.query_row("PRAGMA journal_mode", [], |r| r.get(0))?;
            assert_eq!(mode, "delete");
            let sql: String = check.query_one("SELECT sql FROM sqlite_schema", [], |r| r.get(0))?;
            assert_eq!(sql, "CREATE TABLE sentinel(value TEXT)");
            assert_eq!(
                check.query_row("PRAGMA user_version", [], |r| r.get::<_, i32>(0))?,
                version
            );
        }
        Ok(())
    }

    #[test]
    fn version_committed_after_wal_is_rejected_before_schema_ddl() -> Result<()> {
        let dir = tempfile::tempdir()?;
        for version in [16, -1] {
            let path = dir.path().join(format!("after-wal-{version}.db"));
            let (mut db, other) = preflight(&path)?;
            let schema = Store::prepare_schema(&mut db)?;
            let mode: String = db.query_row("PRAGMA journal_mode", [], |row| row.get(0))?;
            assert_eq!(mode, "wal");
            other.pragma_update(None, "user_version", version)?;

            let error = Store::migrate(db, schema)
                .err()
                .expect("unsupported index opened");
            assert_eq!(
                error.to_string(),
                format!("unsupported index version {version}")
            );
            let sql: String = other.query_one("SELECT sql FROM sqlite_schema", [], |r| r.get(0))?;
            assert_eq!(sql, "CREATE TABLE sentinel(value TEXT)");
            assert_eq!(
                other.query_row("PRAGMA user_version", [], |r| r.get::<_, i32>(0))?,
                version
            );
        }
        Ok(())
    }

    #[test]
    fn competing_writer_is_locked_out_until_wal_switch_finishes() -> Result<()> {
        let dir = tempfile::tempdir()?;
        for version in [16, -1] {
            let path = dir.path().join(format!("locked-{version}.db"));
            let (mut db, other) = preflight(&path)?;
            let mut switch = prepare_wal(&mut db)?.expect("rollback journal needs WAL");
            // The validation transaction has already committed. Try the competing
            // write immediately before stepping the actual WAL statement.
            let assert_busy = || {
                let error = other
                    .pragma_update(None, "user_version", version)
                    .unwrap_err();
                assert_eq!(
                    error.sqlite_error_code(),
                    Some(rusqlite::ErrorCode::DatabaseBusy)
                );
            };
            assert_busy();
            let mut rows = switch.query([])?;
            assert_eq!(rows.next()?.unwrap().get::<_, String>(0)?, "wal");
            assert_busy();
            assert!(rows.next()?.is_none());
            drop(rows);
            drop(switch);
            assert_eq!(supported_version(&other)?, 0);
            // Normal locking must let the same writer proceed with this connection open.
            other.pragma_update(None, "user_version", version)?;
            assert_eq!(
                db.query_row("PRAGMA user_version", [], |r| r.get::<_, i32>(0))?,
                version
            );
        }
        Ok(())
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

#[cfg(unix)]
#[test]
fn index_and_its_directory_are_private_to_their_owner() -> Result<()> {
    use std::{fs, os::unix::fs::PermissionsExt};
    let temp = tempfile::tempdir()?;
    let directory = temp.path().join("app");
    let path = directory.join("stratum.sqlite3");
    let files = ["", "-wal", "-shm", ".lock"].map(|end| format!("{}{end}", path.display()));
    let mode =
        |path: &Path| -> Result<u32> { Ok(fs::metadata(path)?.permissions().mode() & 0o777) };
    // The first round creates everything. The second finds an index from a
    // version that left the modes to the umask.
    for _ in 0..2 {
        let _lock = lock_index(&path)?;
        let store = Store::open(&path)?;
        assert_eq!(mode(&directory)?, 0o700);
        for file in &files {
            assert_eq!(mode(Path::new(file))?, 0o600, "{file}");
        }
        fs::set_permissions(&directory, fs::Permissions::from_mode(0o755))?;
        for file in &files {
            fs::set_permissions(file, fs::Permissions::from_mode(0o644))?;
        }
        drop(store);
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
            15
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
    let to_v7 = "DROP TABLE printed;
         DROP TRIGGER forget_child;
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
         PRAGMA user_version = 7;";
    let to_v6 = "ALTER TABLE invocations DROP COLUMN continues;
         ALTER TABLE invocations DROP COLUMN uncounted;
         PRAGMA user_version = 6;";
    let to_v4 = "DROP TABLE hf_redactions;
         DROP INDEX by_rollout;
         ALTER TABLE sessions DROP COLUMN rollout_path;
         ALTER TABLE sessions DROP COLUMN plain_source;
         ALTER TABLE sessions ADD COLUMN rollout_path TEXT;
         CREATE INDEX by_rollout ON sessions(rollout_path);
         PRAGMA user_version = 4;";
    let to_v8 =
        "DROP TABLE printed; ALTER TABLE launchers DROP COLUMN projects; PRAGMA user_version = 8;";
    for steps in [
        &[to_v8][..],
        &[to_v7],
        &[to_v7, to_v6],
        &[to_v7, to_v6, to_v4],
    ] {
        let path = root.join(format!("index-{}.sqlite", steps.concat().len()));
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
fn indexes_masked_under_older_rules_are_masked_again() -> Result<()> {
    use stratum_adapters::codex::Codex;
    let dir = tempfile::tempdir()?;
    let log = dir.path().join("rollout-main.jsonl");
    let prompt = "https://me:hidden1@example.com xai-hidden2345 Cookie: sid=hidden3";
    std::fs::write(
        &log,
        format!(
            "{}\n{}\n",
            serde_json::json!({"type":"session_meta","payload":{"id":"main"}}),
            serde_json::json!({"type":"response_item","payload":{
                "type":"message","role":"user","content":[{"text":prompt}]}}),
        ),
    )?;
    let adapter = Codex(dir.path().into());
    let path = dir.path().join("index.sqlite");
    let mut store = Store::open(&path)?;
    store.sync_file(&adapter, &log, false)?;
    let leaks = |store: &Store| -> Result<[bool; 3]> {
        Ok(store.db.query_row(
            "SELECT (SELECT count(*)>0 FROM events WHERE preview LIKE '%hidden%'),
                (SELECT count(*)>0 FROM sessions WHERE summary LIKE '%hidden%'),
                (SELECT count(*)>0 FROM search WHERE body LIKE '%hidden%')",
            [],
            |r| Ok([r.get(0)?, r.get(1)?, r.get(2)?]),
        )?)
    };
    assert_eq!(leaks(&store)?, [false; 3]);
    store.db.execute_batch(&format!(
        "UPDATE events SET preview=json_set(preview,'$.content','{prompt}');
         UPDATE sessions SET summary=json_set(summary,'$.title','{prompt}');
         UPDATE search SET body='{prompt}';"
    ))?;
    // An index that already knows the current rules is left alone.
    drop(store);
    let mut store = Store::open(&path)?;
    store.sync_file(&adapter, &log, false)?;
    assert_eq!(leaks(&store)?, [true; 3]);
    store.db.execute_batch("DROP TABLE masking;")?;
    let stamp = |store: &Store| -> Result<i64> {
        Ok(store
            .db
            .query_row("SELECT modified_ns FROM sources", [], |r| r.get(0))?)
    };
    drop(store);
    let mut store = Store::open(&path)?;
    assert_eq!(stamp(&store)?, -1);
    store.sync_file(&adapter, &log, false)?;
    assert_eq!(leaks(&store)?, [false; 3]);
    // The next start does not reread the log.
    drop(store);
    assert_ne!(stamp(&Store::open(&path)?)?, -1);
    Ok(())
}

#[test]
fn an_index_masked_under_newer_rules_is_refused_and_not_changed() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("index.sqlite");
    let store = Store::open(&path)?;
    // Builds up to v14 compare only this number.
    let version: i64 = store
        .db
        .query_row("PRAGMA user_version", [], |r| r.get(0))?;
    assert!(version > 14);
    store.db.execute(
        "INSERT INTO masking(revision) VALUES(?)",
        [MASKING_REVISION + 1],
    )?;
    store.db.execute_batch(
        "INSERT INTO sources VALUES('/a.jsonl',7,1,8,1); PRAGMA wal_checkpoint(TRUNCATE);",
    )?;
    drop(store);
    let original = std::fs::read(&path)?;
    let error = Store::open(&path).err().expect("newer masking opened");
    assert!(error.to_string().contains("newer version"), "{error}");
    assert!(std::fs::read(&path)? == original, "index bytes changed");
    assert!(Store::open_reader(&path).is_err());
    Connection::open(&path)?.execute("DELETE FROM masking WHERE revision>?", [MASKING_REVISION])?;
    Store::open(&path)?;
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
