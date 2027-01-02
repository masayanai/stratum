//! Versions 5 and 6 mean two different things: upstream Stratum used them for
//! trigram search and the Hugging Face cleanup, and this fork for launch links.
use anyhow::Result;
use rusqlite::{params, Connection};
use std::path::Path;
use stratum_core::Store;
use stratum_types::{HarnessKind, SessionFilter, SessionSummary, SourceKind};

const TO_V4: [&str; 5] = [
    include_str!("../src/schema.sql"),
    include_str!("../src/v1.sql"),
    include_str!("../src/v2.sql"),
    include_str!("../src/v3.sql"),
    include_str!("../src/v4.sql"),
];
const TRIGRAM: &str = include_str!("../src/v5.sql");
const CLEANUP: &str = include_str!("../src/v6.sql");
const COUNTS: &str = include_str!("../src/v7.sql");
const LAUNCHERS: &str = include_str!("../src/v8.sql");
const GROK: &str = include_str!("../src/v9.sql");

/// An index as an older version left it, with one session whose log is gone.
fn seed(path: &Path, steps: &[&str], version: i64) -> Result<Connection> {
    let db = Connection::open(path)?;
    // Before trigram search, `schema.sql` created this table instead.
    db.execute_batch(
        "CREATE VIRTUAL TABLE search USING fts5(
            body, session_id UNINDEXED, event_index UNINDEXED, tokenize='unicode61'
        );",
    )?;
    for sql in TO_V4.iter().chain(steps) {
        db.execute_batch(sql)?;
    }
    db.execute_batch("DROP TABLE masking;")?;
    db.pragma_update(None, "user_version", version)?;
    let summary = SessionSummary::new(HarnessKind::Codex, "old", "/gone/old.jsonl");
    db.execute(
        "INSERT INTO sessions(pk,id,summary) VALUES(7,?,?)",
        params![summary.id, serde_json::to_string(&summary)?],
    )?;
    db.execute_batch(
        r#"INSERT INTO sources VALUES('/gone/old.jsonl', 1234, 500, 9, 456);
        INSERT INTO events VALUES(41,'codex:old',0,
            '{"id":"e","index":0,"turn_index":0,"kind":"user_prompt","content":"量子化の検証"}');
        INSERT INTO search(rowid,body,session_id,event_index) VALUES
            (-7,'old','codex:old',0), (41,'量子化の検証','codex:old',0);
        INSERT INTO invocations(parent_id,event_index,call_id,target,native)
            VALUES('codex:old',0,'call','codex',0);"#,
    )?;
    if steps.contains(&LAUNCHERS) {
        db.execute_batch(
            "INSERT INTO launchers(session_id,name,target) VALUES('codex:old','run.sh','codex');",
        )?;
    }
    Ok(db)
}

fn schema(db: &Connection) -> Result<Vec<String>> {
    let mut stmt = db.prepare(
        "SELECT type || ' ' || name || ' ' || coalesce(sql,'') FROM sqlite_schema ORDER BY 1",
    )?;
    let rows = stmt.query_map([], |r| r.get(0))?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

#[test]
fn every_layout_of_versions_4_to_15_reaches_the_same_schema() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let fresh = dir.path().join("fresh.db");
    drop(Store::open(&fresh)?);
    let fresh = Connection::open(&fresh)?;
    let expected = schema(&fresh)?;
    let version = |db: &Connection| -> Result<i64> {
        Ok(db.query_row("PRAGMA user_version", [], |r| r.get(0))?)
    };
    assert_eq!(version(&fresh)?, 15);

    for (name, steps, number) in [
        ("v4", &[][..], 4),
        ("upstream-v5", &[TRIGRAM][..], 5),
        ("upstream-v6", &[TRIGRAM, CLEANUP][..], 6),
        ("fork-v5", &[COUNTS][..], 5),
        ("fork-v6", &[COUNTS, LAUNCHERS][..], 6),
        ("v7", &[TRIGRAM, CLEANUP, COUNTS][..], 7),
        ("v8", &[TRIGRAM, CLEANUP, COUNTS, LAUNCHERS][..], 8),
        ("v9", &[TRIGRAM, CLEANUP, COUNTS, LAUNCHERS, GROK][..], 9),
        // Builds of an unmerged pull request put Grok at v8, without the v5 and v6 steps.
        ("grok-preview", &[COUNTS, LAUNCHERS, GROK][..], 8),
    ] {
        let path = dir.path().join(format!("{name}.db"));
        drop(seed(&path, steps, number)?);
        // The second open must change nothing.
        for _ in 0..2 {
            let store = Store::open(&path)?;
            let db = Connection::open(&path)?;
            assert_eq!(version(&db)?, 15, "{name}");
            assert_eq!(schema(&db)?, expected, "{name}");
            assert!(!db.prepare("PRAGMA foreign_key_check")?.exists([])?);
            db.execute_batch("INSERT INTO search(search) VALUES('integrity-check');")?;
            let hits = store.search_global("量子化", &SessionFilter::default(), None)?;
            assert_eq!(hits.len(), 1, "{name}");
            let one = |sql: &str| -> Result<i64> { Ok(db.query_row(sql, [], |r| r.get(0))?) };
            assert_eq!(one("SELECT count(*) FROM invocations")?, 1, "{name}");
            // Every older index is reread, but known scripts stay until then.
            assert_eq!(one("SELECT modified_ns FROM sources")?, -1, "{name}");
            let scripts = one("SELECT count(*) FROM launchers")?;
            let kept = steps.contains(&LAUNCHERS);
            assert_eq!(scripts, i64::from(kept), "{name}");
        }
    }
    Ok(())
}

#[test]
fn old_fork_indexes_get_the_hugging_face_cleanup_before_any_reader() -> Result<()> {
    let dir = tempfile::tempdir()?;
    for (steps, number) in [(&[COUNTS][..], 5), (&[COUNTS, LAUNCHERS][..], 6)] {
        let path = dir.path().join(format!("fork-{number}.db"));
        let db = seed(&path, steps, number)?;
        let mut summary = SessionSummary::new(HarnessKind::HfDataset, "set:1:sk-hidden12345", "a");
        summary.source_kind = SourceKind::Imported;
        summary.dataset_name = Some("set".into());
        drop(db);
        // Without imports, there is nothing to clean, but search still differs.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))?;
        }
        assert!(Store::open_reader(&path).is_err());
        let db = Connection::open(&path)?;
        db.execute(
            "INSERT INTO sessions(id,summary) VALUES(?,?)",
            params![summary.id, serde_json::to_string(&summary)?],
        )?;
        drop(db);
        // Reading first would show the credential in the old ID.
        let error = Store::open_reader(&path)
            .err()
            .expect("read before cleanup");
        assert!(
            error.to_string().contains("upgrade it before reading"),
            "{error}"
        );
        let _writer = Store::open(&path)?;
        let list = Store::open_reader(&path)?.list_sessions(&SessionFilter::default())?;
        assert_eq!(list.total, 2);
        assert!(!format!("{list:?}").contains("hidden"), "{list:?}");
    }
    Ok(())
}

#[test]
fn version_12_rereads_only_the_logs_of_sessions_with_launches() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("v11.db");
    drop(Store::open(&path)?);
    let db = Connection::open(&path)?;
    for name in ["launches", "plain"] {
        let summary = SessionSummary::new(HarnessKind::ClaudeCode, name, format!("/logs/{name}"));
        db.execute(
            "INSERT INTO sessions(id,summary) VALUES(?,?)",
            params![summary.id, serde_json::to_string(&summary)?],
        )?;
    }
    db.execute_batch(
        "INSERT INTO invocations(parent_id,event_index,call_id,target,native)
            VALUES('claude:launches',0,'call','grok',0);
         INSERT INTO sources VALUES('/logs/launches',7,1,8,1), ('/logs/plain',7,1,8,1);
         DROP TABLE printed;
         PRAGMA user_version = 11;",
    )?;
    // The second open must not reread anything again.
    for expected in [[(-1, 0), (7, 8)], [(7, 8), (7, 8)]] {
        drop(Store::open(&path)?);
        let mut stmt = db.prepare("SELECT modified_ns,file_id FROM sources ORDER BY path")?;
        let rows = stmt.query_map([], |r| r.try_into())?;
        let stamps: Vec<(i64, i64)> = rows.collect::<rusqlite::Result<_>>()?;
        assert_eq!(stamps, expected);
        db.execute_batch("UPDATE sources SET modified_ns=7,file_id=8;")?;
    }
    Ok(())
}

#[test]
fn version_13_rereads_codex_logs_once_and_finds_compressed_ones_by_their_old_path() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("v12.db");
    drop(Store::open(&path)?);
    let db = Connection::open(&path)?;
    for (harness, log) in [
        (HarnessKind::Codex, "/logs/codex/rollout-a.jsonl"),
        (HarnessKind::ClaudeCode, "/logs/claude.jsonl"),
        (HarnessKind::Codex, r"\\?\C:\logs\rollout-b.jsonl.zst"),
    ] {
        let summary = SessionSummary::new(harness, log, log);
        db.execute(
            "INSERT INTO sessions(id,summary) VALUES(?,?)",
            params![summary.id, serde_json::to_string(&summary)?],
        )?;
        db.execute("INSERT INTO sources VALUES(?,7,1,8,1)", [log])?;
    }
    // Version 4 introduced this column as it was until version 12.
    let (_, old) = TO_V4[4]
        .split_once("ALTER TABLE sessions ADD COLUMN rollout_path")
        .unwrap();
    let (old, _) = old.split_once(");").unwrap();
    db.execute_batch(&format!(
        "DROP INDEX by_rollout;
         ALTER TABLE sessions DROP COLUMN rollout_path;
         ALTER TABLE sessions DROP COLUMN plain_source;
         ALTER TABLE sessions ADD COLUMN rollout_path{old});
         CREATE INDEX by_rollout ON sessions(rollout_path);
         PRAGMA user_version = 12;"
    ))?;
    // The second open must not reread anything again.
    for codex in [(-1, 0), (7, 8)] {
        drop(Store::open(&path)?);
        let mut stmt = db.prepare(
            "SELECT rollout_path,modified_ns,file_id FROM sessions JOIN sources ON path=source_path
             ORDER BY rollout_path",
        )?;
        let rows = stmt.query_map([], |r| Ok((r.get(0)?, (r.get(1)?, r.get(2)?))))?;
        let rows: Vec<(String, (i64, i64))> = rows.collect::<rusqlite::Result<_>>()?;
        assert_eq!(
            rows,
            [
                ("/logs/claude.jsonl".into(), (7, 8)),
                ("/logs/codex/rollout-a.jsonl".into(), codex),
                ("C:/logs/rollout-b.jsonl".into(), codex),
            ]
        );
        db.execute_batch("UPDATE sources SET modified_ns=7,file_id=8;")?;
    }
    Ok(())
}

#[test]
fn version_14_rereads_only_the_logs_that_mention_the_shared_launcher() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("v13.db");
    drop(Store::open(&path)?);
    let db = Connection::open(&path)?;
    for (pk, (name, preview, payload)) in [
        ("a-call", "dispatch_worker worker-reviewer grok", "{}"),
        (
            "b-script",
            "clipped",
            "python3 record_dispatch_grant.py --cli grok",
        ),
        ("c-output", "child-session: {", "{}"),
        // A variable holds the path of the launcher.
        (
            "d-variable",
            "clipped",
            "python3 $LAUNCH --cli=codex --argv-json x",
        ),
        ("e-plain", "a child session", "dispatch"),
    ]
    .into_iter()
    .enumerate()
    {
        let log = format!("/logs/{name}");
        let summary = SessionSummary::new(HarnessKind::ClaudeCode, name, &log);
        db.execute(
            "INSERT INTO sessions(id,summary) VALUES(?,?)",
            params![summary.id, serde_json::to_string(&summary)?],
        )?;
        db.execute(
            "INSERT INTO events VALUES(?,?,0,?)",
            params![pk, summary.id, preview],
        )?;
        db.execute("INSERT INTO payloads VALUES(?,?)", params![pk, payload])?;
        db.execute("INSERT INTO sources VALUES(?,7,1,8,1)", [log])?;
    }
    db.execute_batch("PRAGMA user_version = 13;")?;
    // The second open must not reread anything again.
    for expected in [[-1, -1, -1, -1, 7], [7; 5]] {
        drop(Store::open(&path)?);
        let mut stmt = db.prepare("SELECT modified_ns FROM sources ORDER BY path")?;
        let stamps: Vec<i64> = stmt
            .query_map([], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        assert_eq!(stamps, expected);
        db.execute_batch("UPDATE sources SET modified_ns=7,file_id=8;")?;
    }
    Ok(())
}

#[test]
fn versions_10_and_11_each_reread_one_kind_of_log_once() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("v9.db");
    drop(Store::open(&path)?);
    let db = Connection::open(&path)?;
    for (harness, log) in [
        (HarnessKind::Codex, "/logs/codex.jsonl"),
        (HarnessKind::ClaudeCode, "/logs/claude.jsonl"),
    ] {
        let summary = SessionSummary::new(harness, "s", log);
        db.execute(
            "INSERT INTO sessions(id,summary) VALUES(?,?)",
            params![summary.id, serde_json::to_string(&summary)?],
        )?;
    }
    let stamps = || -> Result<Vec<(i64, i64)>> {
        let mut stmt = db.prepare("SELECT modified_ns,file_id FROM sources ORDER BY path")?;
        let rows = stmt.query_map([], |r| r.try_into())?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    };
    for (version, claude, codex) in [
        (9, (-1, 0), (-1, 0)),
        (10, (7, 8), (-1, 0)),
        (11, (7, 8), (7, 8)),
    ] {
        db.execute_batch(
            "INSERT OR REPLACE INTO sources VALUES
                ('/logs/claude.jsonl',7,1,8,1), ('/logs/codex.jsonl',7,1,8,1);",
        )?;
        db.pragma_update(None, "user_version", version)?;
        drop(Store::open(&path)?);
        assert_eq!(stamps()?, [claude, codex], "from v{version}");
    }
    Ok(())
}
