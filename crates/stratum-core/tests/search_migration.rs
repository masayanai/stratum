use anyhow::Result;
use rusqlite::{params, Connection};
use stratum_core::Store;
use stratum_types::{HarnessKind, SessionFilter, SessionSummary};

#[test]
fn v4_unicode61_rebuild_preserves_bodies_keys_cursors_and_deletes() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let path = tmp.path().join("v4.db");
    let mut summary = SessionSummary::new(HarnessKind::Codex, "old", "/missing/old.jsonl");
    summary.title = "これは詳細設定です".into();
    {
        let db = Connection::open(&path)?;
        // Install the actual v4 tokenizer before schema.sql's IF NOT EXISTS.
        db.execute_batch(
            "CREATE VIRTUAL TABLE search USING fts5(
                body, session_id UNINDEXED, event_index UNINDEXED, tokenize='unicode61'
            );",
        )?;
        for sql in [
            include_str!("../src/schema.sql"),
            include_str!("../src/v1.sql"),
            include_str!("../src/v2.sql"),
            include_str!("../src/v3.sql"),
            include_str!("../src/v4.sql"),
        ] {
            db.execute_batch(sql)?;
        }
        db.execute(
            "INSERT INTO sessions(pk,id,summary) VALUES(27,?,?)",
            params![summary.id, serde_json::to_string(&summary)?],
        )?;
        db.execute_batch(r#"
            INSERT INTO sources VALUES('/missing/old.jsonl', 1234, 500, 7, 456);
            INSERT INTO database_cursors VALUES(27, 9876, -321);
            INSERT INTO events VALUES
                (41,'codex:old',3,'{"id":"e3","index":3,"turn_index":0,"kind":"user_prompt","content":"これは…"}'),
                (99,'codex:old',5,'{"id":"e5","index":5,"turn_index":0,"kind":"user_prompt","content":"二番目"}');
            INSERT INTO search(rowid,body,session_id,event_index) VALUES
                (-27,'これは詳細設定です','codex:old',0),
                (41,'これは量子化の検証です','codex:old',3),
                (99,'二番目','codex:old',5);
        "#)?;
        assert_eq!(
            db.query_row("PRAGMA user_version", [], |r| r.get::<_, i64>(0))?,
            4
        );
        assert!(!db
            .prepare("SELECT 1 FROM search WHERE search MATCH ?")?
            .exists(["\"量子化\"*"])?);
    }

    let mut schema_version = None;
    for _ in 0..2 {
        let store = Store::open(&path)?;
        let db = Connection::open(&path)?;
        assert_eq!(
            db.query_row("PRAGMA user_version", [], |r| r.get::<_, i64>(0))?,
            12
        );
        let version: i64 = db.query_row("PRAGMA schema_version", [], |r| r.get(0))?;
        assert_eq!(*schema_version.get_or_insert(version), version);
        assert_eq!(
            db.query_row("PRAGMA integrity_check", [], |r| r.get::<_, String>(0))?,
            "ok"
        );
        assert!(!db.prepare("PRAGMA foreign_key_check")?.exists([])?);
        db.execute_batch("INSERT INTO search(search) VALUES('integrity-check');")?;
        // v7 and v8 mark local logs to be read again, but keep the byte offset.
        assert!(db
            .prepare(
                "SELECT 1 FROM sources WHERE path='/missing/old.jsonl' AND modified_ns=-1
                AND size=500 AND file_id=0 AND next_offset=456",
            )?
            .exists([])?);
        assert!(db
            .prepare(
                "SELECT 1 FROM database_cursors
                 WHERE session_pk=27 AND updated_ms=9876 AND fingerprint=-321",
            )?
            .exists([])?);
        let rows: Vec<(i64, String, u32)> = db
            .prepare(
                "SELECT rowid,body,event_index FROM search
                 WHERE session_id='codex:old' ORDER BY rowid",
            )?
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
            .collect::<rusqlite::Result<_>>()?;
        assert_eq!(
            rows,
            [
                (-27, summary.title.clone(), 0),
                (41, "これは量子化の検証です".into(), 3),
                (99, "二番目".into(), 5),
            ]
        );
        let filter = SessionFilter {
            query: Some("詳細設定".into()),
            ..Default::default()
        };
        assert_eq!(store.list_sessions(&filter)?.sessions, [summary.clone()]);
        assert!(store.search_global("詳細設定", &filter, None)?.is_empty());
        let hits = store.search_global("量子化 検証", &SessionFilter::default(), None)?;
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].event_index, 3);
        assert!(hits[0].snippet.contains("量子化"));
    }

    let db = Connection::open(path)?;
    db.execute_batch("PRAGMA foreign_keys=ON; DELETE FROM events WHERE pk=99;")?;
    assert!(!db
        .prepare("SELECT 1 FROM search WHERE rowid=99")?
        .exists([])?);
    assert_eq!(
        db.query_row("SELECT count(*) FROM search", [], |r| r.get::<_, usize>(0))?,
        2
    );
    db.execute("DELETE FROM sessions WHERE pk=27", [])?;
    assert!(!db.prepare("SELECT 1 FROM search")?.exists([])?);
    assert!(!db.prepare("SELECT 1 FROM events")?.exists([])?);
    assert!(!db.prepare("PRAGMA foreign_key_check")?.exists([])?);
    db.execute_batch("INSERT INTO search(search) VALUES('integrity-check');")?;
    Ok(())
}
