use anyhow::Result;
use rusqlite::{params, Connection};
use serde_json::json;
use std::{fs, path::Path};
use stratum_adapters::{export_dataset, redact};
use stratum_analytics::Engine;
use stratum_core::Store;
use stratum_types::*;

const SECRET: &str = "migrationsecret";

fn sample(row: usize) -> ParsedSession {
    let mut summary = SessionSummary::new(
        HarnessKind::HfDataset,
        format!("legacy:{row}:sk-{SECRET}"),
        format!("sk-{SECRET}.jsonl"),
    );
    summary.dataset_name = Some("legacy".into());
    summary.model = Some(format!("sk-{SECRET}"));
    summary.title = format!("row {row} password={SECRET}");
    summary.step_count = 1;
    let mut session = ParsedSession::new(summary);
    session.events.push(event(
        0,
        EventKind::UserPrompt {
            content: format!("visible prompt sk-{SECRET}"),
        },
    ));
    session
}

fn event(index: u32, kind: EventKind) -> TrajectoryEvent {
    TrajectoryEvent {
        id: format!("sk-{SECRET}-{index}"),
        index,
        turn_index: 0,
        timestamp_ms: None,
        duration_ms: None,
        kind,
    }
}

fn destination(session: &ParsedSession) -> Result<String> {
    let mut clean = ParsedSession::new(session.summary.clone());
    redact::parsed_session(&mut clean)?;
    Ok(clean.summary.id)
}

fn seed_v5(path: &Path, sessions: &[ParsedSession]) -> Result<Connection> {
    // Exercise production preview clipping, search, payload and profile storage.
    Store::open(path)?.upsert_sessions(sessions)?;
    let db = Connection::open(path)?;
    db.execute_batch("DROP TABLE hf_redactions; PRAGMA user_version=5;")?;
    Ok(db)
}

fn clean(text: &str) {
    assert!(!text.contains(SECRET), "legacy credential survived");
}

#[test]
fn cleanup_rebuilds_clipped_payloads_search_analytics_and_raw_export() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("legacy.db");
    let mut session = sample(1);
    let old = session.summary.id.clone();
    let new = destination(&session)?;
    assert_ne!(old, new);
    let full = format!("{} sk-{SECRET} searchabletail", "語".repeat(PREVIEW_BYTES));
    session.events[0].kind = EventKind::UserPrompt {
        content: full.clone(),
    };
    session.payloads.push(EventFullPayload {
        session_id: old.clone(),
        event_index: 0,
        raw: Some(json!({"role":"user","content":full,"secret_access_key":SECRET})),
        ..Default::default()
    });
    let args = json!({"token": SECRET.repeat(PREVIEW_BYTES), "safe":"toolneedle"}).to_string();
    session.events.push(event(
        3,
        EventKind::ToolCall {
            tool_name: "bash".into(),
            call_id: "call".into(),
            category: ToolCategory::Shell,
            arguments_preview: preview(&args),
            command: None,
            target_path: None,
            spawn_hint: None,
        },
    ));
    session.payloads.push(EventFullPayload {
        session_id: old.clone(),
        event_index: 3,
        arguments: Some(args.clone()),
        raw: Some(json!({"arguments":args})),
        ..Default::default()
    });
    let mut stable = sample(2);
    stable.summary.id = "hf:legacy:stable".into();
    stable.summary.native_id = "legacy:stable".into();
    let db = seed_v5(&path, &[session, stable])?;
    assert!(db
        .prepare("SELECT 1 FROM search WHERE instr(body,?)>0")?
        .exists([SECRET])?);
    assert!(Store::open_reader(&path).is_err());
    let _writer = Store::open(&path)?;
    let reader = Store::open_reader(&path)?;
    let filter = SessionFilter::default();
    assert!(reader.session_for_export(&old).is_err());
    let list = reader.list_sessions(&filter)?;
    assert_eq!(list.total, 2);
    assert!(list.sessions.iter().any(|s| s.id == "hf:legacy:stable"));
    assert_eq!(
        reader
            .list_sessions(&SessionFilter {
                query: Some(SECRET.into()),
                ..Default::default()
            })?
            .total,
        0
    );
    assert!(reader.search_global(SECRET, &filter, None)?.is_empty());
    for query in ["searchabletail", "toolneedle"] {
        let hits = reader.search_global(query, &filter, None)?;
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].session_id, new);
        clean(&serde_json::to_string(&hits)?);
    }
    let payload = reader.get_event_full_payload(&new, 3)?;
    assert_eq!(payload.session_id, new);
    assert!(payload.arguments.as_ref().unwrap().contains("[REDACTED]"));
    let surfaces = json!([
        list,
        reader.list_projects(&filter)?,
        reader.cohort(&filter, &Engine)?,
        reader.get_session_detail(&new, &Engine)?,
        reader.get_session_events(&new, 10, 0)?,
        reader.get_event_full_payload(&new, 0)?,
        payload,
        reader.get_rollout_analysis(&new)?
    ]);
    clean(&surfaces.to_string());
    let export = dir.path().join("plain.jsonl");
    export_dataset(&[reader.session_for_export(&new)?], &export, false)?;
    let text = fs::read_to_string(export)?;
    clean(&text);
    assert!(text.contains("searchabletail") && text.contains("toolneedle"));
    for sql in [
        "SELECT id||summary FROM sessions",
        "SELECT session_id||preview FROM events",
        "SELECT payload FROM payloads",
        "SELECT body||session_id FROM search",
        "SELECT profile||insights FROM session_analytics",
    ] {
        let mut statement = db.prepare(sql)?;
        for row in statement.query_map([], |r| r.get::<_, String>(0))? {
            clean(&row?);
        }
    }
    assert!(!db.prepare("PRAGMA foreign_key_check")?.exists([])?);
    db.execute_batch("INSERT INTO search(search) VALUES('integrity-check');")?;
    Ok(())
}

#[test]
fn collision_preflight_protects_other_imports_and_unrelated_owners() -> Result<()> {
    for imported in [true, false] {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("collision.db");
        let mut sessions = (0..20).map(sample).collect::<Vec<_>>();
        let mut owner = sessions[19].clone();
        redact::parsed_session(&mut owner)?;
        if !imported {
            owner.summary.harness = HarnessKind::Codex;
            owner.summary.source_kind = SourceKind::Local;
        }
        owner.summary.title = "preserved owner".into();
        sessions.push(owner);
        let db = seed_v5(&path, &sessions)?;
        let contents = || -> rusqlite::Result<Vec<String>> {
            db.prepare("SELECT summary FROM sessions ORDER BY pk")?
                .query_map([], |r| r.get(0))?
                .collect()
        };
        let before = contents()?;
        let error = Store::open(&path).err().expect("collision accepted");
        clean(&format!("{error:#}"));
        assert!(error.to_string().contains("destination"));
        assert_eq!(contents()?, before);
        assert_eq!(
            db.query_one("PRAGMA user_version", [], |r| r.get::<_, i32>(0))?,
            5
        );
        assert!(!db
            .prepare("SELECT 1 FROM sqlite_schema WHERE name='hf_redactions'")?
            .exists([])?);
    }
    Ok(())
}

#[test]
fn interrupted_batch_resumes_once_and_retains_cross_batch_lineage() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("resume.db");
    let mut sessions = (0..18).map(sample).collect::<Vec<_>>();
    let (first, last) = (&sessions[0], &sessions[17]);
    let (parent, child) = (destination(first)?, destination(last)?);
    let link = LineageEdge {
        parent_session_id: first.summary.id.clone(),
        child_session_id: last.summary.id.clone(),
        parent_event_index: 1,
        relation: Relation::NativeSubagent,
        confidence: 1.,
        evidence_reason: format!("spawn sk-{SECRET} {}", "x".repeat(PREVIEW_BYTES)),
    };
    sessions[17].summary.parent_session_id = Some(link.parent_session_id.clone());
    sessions[0]
        .events
        .push(event(1, EventKind::SubagentSpawn { link: link.clone() }));
    sessions[17].edges.push(link.clone());
    let mut local = ParsedSession::new(SessionSummary::new(
        HarnessKind::Codex,
        "local",
        "local.jsonl",
    ));
    local.summary.parent_session_id = Some(link.child_session_id.clone());
    let external = LineageEdge {
        parent_session_id: local.summary.id.clone(),
        evidence_reason: "local".repeat(PREVIEW_BYTES),
        ..link
    };
    local.events.push(TrajectoryEvent {
        id: "local".into(),
        ..event(
            1,
            EventKind::SubagentSpawn {
                link: external.clone(),
            },
        )
    });
    sessions.push(local);
    let db = seed_v5(&path, &sessions)?;
    db.execute(
        "INSERT INTO invocations(parent_id,event_index,call_id,target,native,edge)
        VALUES ('codex:local',1,'call','hf_dataset',1,?)",
        [serde_json::to_string(&external)?],
    )?;
    db.execute_batch(
        "CREATE TRIGGER interruption BEFORE UPDATE OF id ON sessions WHEN old.pk=18
        BEGIN SELECT RAISE(ABORT,'interrupted'); END;",
    )?;
    assert!(Store::open(&path)
        .err()
        .unwrap()
        .to_string()
        .contains("interrupted"));
    assert!(Store::open_reader(&path).is_err());
    assert_eq!(
        db.query_one("SELECT count(*) FROM hf_redactions", [], |r| r
            .get::<_, i32>(0))?,
        2
    );
    assert!(db
        .prepare("SELECT 1 FROM sessions WHERE id=?")?
        .exists([&parent])?);
    assert!(db
        .prepare("SELECT 1 FROM events WHERE session_id=?")?
        .exists([&sessions[16].summary.id])?);
    db.execute_batch("DROP TRIGGER interruption")?;

    // A destination occupied *after* preflight must still never be replaced.
    let mut unrelated = SessionSummary::new(HarnessKind::Codex, "other", "other.jsonl");
    unrelated.id.clone_from(&child);
    db.execute(
        "INSERT INTO sessions(id,summary) VALUES (?,?)",
        params![child, serde_json::to_string(&unrelated)?],
    )?;
    assert!(Store::open(&path).is_err());
    assert!(db
        .prepare("SELECT 1 FROM sessions WHERE id=? AND harness='codex'")?
        .exists([&child])?);
    db.execute("DELETE FROM sessions WHERE id=?", [&child])?;
    db.execute_batch(
        "CREATE TRIGGER no_repeat BEFORE UPDATE OF id ON sessions WHEN old.pk<=16
        BEGIN SELECT RAISE(ABORT,'repeated'); END;",
    )?;
    drop(Store::open(&path)?);
    assert!(!db.prepare("SELECT 1 FROM hf_redactions")?.exists([])?);
    db.execute_batch(
        "CREATE TRIGGER no_reindex BEFORE UPDATE OF id ON sessions
        BEGIN SELECT RAISE(ABORT,'repeated'); END;",
    )?;
    let store = Store::open(&path)?;
    assert_eq!(store.list_sessions(&Default::default())?.total, 19);
    let tree = store.get_lineage_tree(&parent)?;
    clean(&serde_json::to_string(&tree)?);
    assert_eq!(tree.sessions.len(), 3);
    assert!(tree
        .edges
        .iter()
        .any(|e| e.parent_session_id == parent && e.child_session_id == child));
    assert_eq!(
        store.session_for_export(&child)?.summary.parent_session_id,
        Some(parent.clone())
    );
    for id in [&parent, "codex:local"] {
        let session = store.session_for_export(id)?;
        let EventKind::SubagentSpawn { link } = &session.events.last().unwrap().kind else {
            panic!()
        };
        assert_eq!(link.child_session_id, child);
        let raw = store.get_event_full_payload(id, 1)?.raw.unwrap();
        clean(&raw.to_string());
        assert_eq!(raw["link"]["child_session_id"], child);
        assert_eq!(raw["link"]["parent_session_id"], id);
        for edge in session.edges {
            assert_eq!(edge.child_session_id, child);
        }
    }
    assert!(!db.prepare("PRAGMA foreign_key_check")?.exists([])?);
    Ok(())
}
