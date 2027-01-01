use anyhow::Result;
use rusqlite::Connection;
use stratum_core::Store;

fn user_version(db: &Connection) -> rusqlite::Result<i32> {
    db.query_row("PRAGMA user_version", [], |row| row.get(0))
}

fn schema(db: &Connection) -> rusqlite::Result<Vec<String>> {
    let mut stmt = db.prepare("SELECT sql FROM sqlite_schema ORDER BY name")?;
    let rows = stmt.query_map([], |row| row.get(0))?;
    rows.collect()
}

#[test]
fn bundled_sqlite_matches_headers_and_is_at_least_3_54_0() -> Result<()> {
    let db = Connection::open_in_memory()?;
    let version: String = db.query_row("SELECT sqlite_version()", [], |row| row.get(0))?;
    eprintln!("Bundled SQLite {version}");
    assert_eq!(version, rusqlite::ffi::SQLITE_VERSION.to_str()?);
    assert!(rusqlite::version_number() >= 3_054_000, "SQLite {version}");
    Ok(())
}

#[test]
fn unsupported_version_preserves_schema_data_and_journal_mode() -> Result<()> {
    let dir = tempfile::tempdir()?;
    for version in [14, -1] {
        let path = dir.path().join(format!("unsupported-{version}.db"));
        let db = Connection::open(&path)?;
        db.execute_batch(
            "PRAGMA journal_mode = DELETE;
             CREATE TABLE sentinel(value TEXT);
             INSERT INTO sentinel VALUES('original');",
        )?;
        db.pragma_update(None, "user_version", version)?;
        drop(db);
        let original = std::fs::read(&path)?;

        let error = Store::open(&path).err().expect("unsupported index opened");
        assert_eq!(
            error.to_string(),
            format!("unsupported index version {version}")
        );

        let db = Connection::open(&path)?;
        assert_eq!(user_version(&db)?, version);
        assert_eq!(schema(&db)?, ["CREATE TABLE sentinel(value TEXT)"]);
        assert_eq!(
            db.query_row("PRAGMA journal_mode", [], |r| r.get::<_, String>(0))?,
            "delete"
        );
        assert_eq!(
            db.query_row("SELECT value FROM sentinel", [], |r| r.get::<_, String>(0))?,
            "original"
        );
        assert!(std::fs::read(&path)? == original, "index bytes changed");
    }
    Ok(())
}

#[test]
fn failed_v5_rebuild_rolls_back_bootstrap_and_all_migrations() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("rollback.db");
    // Conflict only at the final FTS migration, after versions 1 through 4 ran.
    Connection::open(&path)?.execute_batch("CREATE TABLE search_v5(sentinel TEXT);")?;
    let error = Store::open(&path).err().expect("expected a name conflict");
    assert!(error.to_string().contains("search_v5"), "{error}");
    let db = Connection::open(&path)?;
    assert_eq!(user_version(&db)?, 0);
    assert_eq!(schema(&db)?, ["CREATE TABLE search_v5(sentinel TEXT)"]);
    db.execute_batch("DROP TABLE search_v5;")?;
    drop(db);
    let _store = Store::open(&path)?;
    let db = Connection::open(&path)?;
    assert_eq!(user_version(&db)?, 13);
    db.execute_batch("INSERT INTO search(search) VALUES('integrity-check');")?;
    Ok(())
}

#[test]
fn v2_reader_keeps_its_wal_snapshot_during_upgrade() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("v2.db");
    let mut db = Connection::open(&path)?;
    db.execute_batch(include_str!("../src/schema.sql"))?;
    db.execute_batch(include_str!("../src/v1.sql"))?;
    db.execute_batch(include_str!("../src/v2.sql"))?;
    db.execute_batch("INSERT INTO sources VALUES('/opencode.db', 42, 100, 1, 73);")?;
    let cursor = |db: &Connection| -> rusqlite::Result<(i64, u64)> {
        db.query_one("SELECT modified_ns, next_offset FROM sources", [], |row| {
            row.try_into()
        })
    };

    let snapshot = db.transaction()?;
    assert_eq!(user_version(&snapshot)?, 2);
    assert_eq!(cursor(&snapshot)?, (42, 73));
    let _writer = Store::open(&path)?;
    assert_eq!(user_version(&snapshot)?, 2);
    assert_eq!(cursor(&snapshot)?, (42, 73));
    snapshot.commit()?;
    // v4 invalidates the OpenCode stamp without losing the byte offset.
    assert_eq!(user_version(&db)?, 13);
    assert_eq!(cursor(&db)?, (-1, 73));
    Ok(())
}
