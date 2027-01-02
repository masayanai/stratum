//! SQLite versions disagree about text after a NUL, which breaks an index that two of
//! them write. See `search::indexable`.
use anyhow::Result;
use rusqlite::Connection;
use std::path::Path;
use stratum_core::Store;
use stratum_types::*;

const BODY: &str = "before\0\0after the separator";

fn session(name: &str, content: &str) -> ParsedSession {
    let mut session =
        ParsedSession::new(SessionSummary::new(HarnessKind::Codex, name, "test.jsonl"));
    session.events.push(TrajectoryEvent {
        id: "e0".into(),
        index: 0,
        turn_index: 0,
        timestamp_ms: None,
        duration_ms: None,
        kind: EventKind::UserPrompt {
            content: content.into(),
        },
    });
    session
}

fn is_sound(path: &Path) -> Result<bool> {
    let db = Connection::open(path)?;
    let pragma: String = db.query_row("PRAGMA integrity_check", [], |r| r.get(0))?;
    let fts = db.execute_batch("INSERT INTO search(search) VALUES('integrity-check');");
    assert_eq!(pragma == "ok", fts.is_ok(), "{pragma}");
    Ok(fts.is_ok())
}

fn stored_nuls(path: &Path) -> Result<i64> {
    Ok(Connection::open(path)?.query_row(
        "SELECT count(*) FROM search WHERE instr(body, char(0)) > 0",
        [],
        |r| r.get(0),
    )?)
}

/// An index from before the repair, whose bodies hold a NUL.
fn old_index(path: &Path) -> Result<()> {
    Store::open(path)?.upsert_sessions(&[session("nul", "x"), session("plain", "plain text")])?;
    let db = Connection::open(path)?;
    db.execute_batch("DROP TABLE search_repairs;")?;
    db.execute(
        "UPDATE search SET body=? WHERE session_id='codex:nul' AND rowid>0",
        [BODY],
    )?;
    Ok(())
}

/// What `rebuild` by SQLite 3.46.1 leaves: the whole body, indexed up to the NUL.
fn rebuild_like_older_sqlite(path: &Path) -> Result<()> {
    let db = Connection::open(path)?;
    let row: i64 = db.query_row(
        "SELECT rowid FROM search WHERE instr(body, char(0)) > 0",
        [],
        |r| r.get(0),
    )?;
    let indexed = BODY.split('\0').next().unwrap();
    db.execute("UPDATE search SET body=? WHERE rowid=?", (indexed, row))?;
    db.execute("UPDATE search_content SET c0=? WHERE id=?", (BODY, row))?;
    Ok(())
}

#[test]
fn a_new_index_stores_no_nul_and_survives_a_reread() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("index.db");
    let mut store = Store::open(&path)?;
    let mut titled = session("nul", BODY);
    titled.summary.title = "a\0title".into();
    for _ in 0..2 {
        store.upsert_sessions(std::slice::from_ref(&titled))?;
        assert_eq!(stored_nuls(&path)?, 0);
        assert!(is_sound(&path)?);
    }
    let hits = store.search_global("separator", &SessionFilter::default(), None)?;
    assert_eq!(hits.len(), 1);
    assert!(hits[0].snippet.contains("before after"));
    // Only the search text changes. The event keeps what the log holds.
    let page = store.get_session_events("codex:nul", 10, 0)?;
    assert!(matches!(&page.events[0].kind, EventKind::UserPrompt { content } if content == BODY));
    Ok(())
}

#[test]
fn an_index_that_an_older_sqlite_rebuilt_is_repaired_before_a_reread() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("index.db");
    old_index(&path)?;
    assert!(is_sound(&path)?);
    rebuild_like_older_sqlite(&path)?;
    assert!(!is_sound(&path)?);

    for _ in 0..2 {
        let mut store = Store::open(&path)?;
        assert!(is_sound(&path)?);
        assert_eq!(stored_nuls(&path)?, 0);
        for (query, count) in [("separator", 1), ("before", 1), ("plain", 1)] {
            let hits = store.search_global(query, &SessionFilter::default(), None)?;
            assert_eq!(hits.len(), count, "{query}");
        }
        store.upsert_sessions(&[session("nul", BODY)])?;
        assert!(is_sound(&path)?);
    }
    Ok(())
}

#[test]
fn a_sound_index_only_loses_its_nuls() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("index.db");
    old_index(&path)?;
    assert_eq!(stored_nuls(&path)?, 1);
    assert!(Store::open_reader(&path).is_err());
    let store = Store::open(&path)?;
    Store::open_reader(&path)?;
    assert_eq!(stored_nuls(&path)?, 0);
    assert!(is_sound(&path)?);
    let hits = store.search_global("separator", &SessionFilter::default(), None)?;
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].snippet.trim(), "before after the separator");
    Ok(())
}

#[test]
fn the_check_of_the_whole_index_runs_once() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("index.db");
    old_index(&path)?;
    rebuild_like_older_sqlite(&path)?;
    let broken = std::fs::read(&path)?;
    drop(Store::open(&path)?);
    assert!(is_sound(&path)?);
    std::fs::write(&path, broken)?;
    Connection::open(&path)?.execute_batch(
        "CREATE TABLE search_repairs (revision INTEGER PRIMARY KEY);
         INSERT INTO search_repairs VALUES(1);",
    )?;
    drop(Store::open(&path)?);
    assert!(!is_sound(&path)?);
    Ok(())
}
