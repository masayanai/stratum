use anyhow::Result;
use std::{
    fs,
    path::{Path, PathBuf},
    sync::Mutex,
};
use stratum_core::{Store, PREVIEW_BYTES};
use stratum_types::*;

struct TestAnalytics;
impl Analytics for TestAnalytics {
    fn analyze(&self, trajectory: &Trajectory) -> TrajectoryInsights {
        TrajectoryInsights {
            digest: trajectory.summary.title.clone(),
            ..Default::default()
        }
    }

    fn cohort(&self, trajectories: &[Trajectory]) -> CohortAnalytics {
        CohortAnalytics {
            session_count: trajectories.len(),
            ..Default::default()
        }
    }
}

fn event(index: u32, kind: EventKind) -> TrajectoryEvent {
    TrajectoryEvent {
        id: format!("e{index}"),
        index,
        turn_index: 0,
        timestamp_ms: None,
        duration_ms: None,
        kind,
    }
}

fn session(name: &str) -> ParsedSession {
    ParsedSession::new(SessionSummary::new(
        HarnessKind::Codex,
        name,
        "sample.jsonl",
    ))
}

#[test]
fn previews_are_utf8_bounded_and_full_text_remains_searchable() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("index.sqlite");
    let mut store = Store::open(&path)?;
    let reader = Store::open_reader(&path)?;
    let mut sample = session("lazy");
    let text = format!("{} tailneedle", "語".repeat(PREVIEW_BYTES));
    sample.events.push(event(
        1,
        EventKind::ToolResult {
            call_id: "c".into(),
            tool_name: "bash".into(),
            is_error: false,
            exit_code: Some(0),
            output_preview: text.clone(),
            output_byte_len: 0,
            has_more: false,
            diff_preview: Some(text.clone()),
        },
    ));
    sample.events.push(event(
        0,
        EventKind::ToolCall {
            call_id: "c".into(),
            tool_name: "bash".into(),
            category: ToolCategory::Shell,
            arguments_preview: "short".into(),
            command: None,
            target_path: None,
            spawn_hint: None,
        },
    ));
    let original_args = EventFullPayload {
        session_id: sample.summary.id.clone(),
        event_index: 0,
        arguments: Some("longarg".into()),
        raw: Some(serde_json::json!({"custom": "payload_only"})),
        ..Default::default()
    };
    sample.payloads.push(original_args.clone());
    store.upsert_sessions(&[sample])?;
    let detail = reader.get_session_detail("codex:lazy", &TestAnalytics)?;
    assert_eq!(detail.insights.digest, "lazy");
    assert_eq!(detail.events[0].index, 0);
    let EventKind::ToolResult {
        output_preview,
        output_byte_len,
        has_more,
        diff_preview,
        ..
    } = &detail.events[1].kind
    else {
        panic!()
    };
    assert!(*has_more && output_preview.len() <= PREVIEW_BYTES && output_preview.ends_with('…'));
    assert!(diff_preview.as_ref().unwrap().len() <= PREVIEW_BYTES);
    assert_eq!(*output_byte_len, text.len());
    assert_eq!(
        reader.get_event_full_payload("codex:lazy", 0)?,
        original_args
    );
    let payload = reader.get_event_full_payload("codex:lazy", 1)?;
    assert_eq!(payload.output.as_ref(), Some(&text));
    assert_eq!(payload.diff.as_ref(), Some(&text));
    assert!(reader.get_event_full_payload("codex:lazy", 2).is_err());
    let hits = reader.search_global("tailnee", &SessionFilter::default(), None)?;
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].event_index, 1);
    assert!(reader
        .search_global("payload_only", &SessionFilter::default(), None)?
        .is_empty());
    assert_eq!(
        reader
            .search_global("longarg", &SessionFilter::default(), None)?
            .len(),
        1
    );
    let export = reader.session_for_export("codex:lazy")?;
    assert_eq!(export.payloads.len(), 2);
    assert_eq!(export.payloads[0], original_args);
    assert_eq!(export.payloads[1].output.as_ref(), Some(&text));
    drop(store);
    let mut reopened = Store::open(path)?;
    reopened.upsert_sessions(&[session("lazy")])?;
    // Another connection can write without changing the active reader snapshot.
    assert_eq!(reader.get_event_full_payload("codex:lazy", 1)?, payload);
    assert!(reopened
        .search_global("tailneedle", &SessionFilter::default(), None)?
        .is_empty());
    assert!(reopened.get_event_full_payload("codex:lazy", 1).is_err());
    Ok(())
}

#[test]
fn combined_filters_sort_pagination_and_literal_search() -> Result<()> {
    let mut store = Store::open(":memory:")?;
    let mut first = session("first");
    first.summary.title = "Test suite".into();
    first.summary.error_count = 2;
    first.summary.status = SessionStatus::Failed;
    first.summary.subagent_count = 1;
    let mut second = ParsedSession::new(SessionSummary::new(
        HarnessKind::HfDataset,
        "bench:2",
        "bench.jsonl",
    ));
    second.summary.dataset_name = Some("bench".into());
    second.events.push(event(
        0,
        EventKind::UserPrompt {
            content: "test prompt".into(),
        },
    ));
    second.summary.started_at_ms = 20;
    second.summary.title = "Test only".into();
    store.upsert_sessions(&[first, second])?;
    let filter: SessionFilter = serde_json::from_value(serde_json::json!({
        "query":"test","sort_by":"error_count","limit":1
    }))?;
    let page = store.list_sessions(&filter)?;
    assert_eq!(page.total, 2);
    assert_eq!(page.sessions.len(), 1);
    assert_eq!(page.sessions[0].native_id, "first");
    assert_eq!(store.cohort(&filter, &TestAnalytics)?.session_count, 2);
    let filter2 = SessionFilter {
        offset: Some(1),
        ..filter.clone()
    };
    assert_eq!(
        store.list_sessions(&filter2)?.sessions[0].harness,
        HarnessKind::HfDataset
    );
    let local = SessionFilter {
        status: Some(SessionStatus::Failed),
        has_subagents: Some(true),
        has_errors: Some(true),
        source_kind: Some(SourceKind::Local),
        ..filter.clone()
    };
    assert_eq!(store.list_sessions(&local)?.total, 1);
    let imported = SessionFilter {
        harnesses: vec![HarnessKind::Pi, HarnessKind::HfDataset],
        source_kind: Some(SourceKind::Imported),
        dataset_name: Some("bench".into()),
        has_errors: Some(false),
        has_subagents: Some(false),
        ..filter
    };
    assert_eq!(store.list_sessions(&imported)?.total, 1);
    assert_eq!(
        store.search_global("test", &imported, None)?[0].harness,
        HarnessKind::HfDataset
    );
    for query in [
        "",
        "  ",
        "\" OR 1=1 --",
        "name:(*)",
        "(",
        "AND",
        "test NEAR",
        "'",
    ] {
        assert!(store
            .search_global(query, &Default::default(), None)?
            .is_empty());
    }
    Ok(())
}

#[test]
fn lineage_includes_native_parent_and_cross_harness_child_once() -> Result<()> {
    let mut store = Store::open(":memory:")?;
    let parent = session("parent");
    let mut child = session("child");
    child.summary.parent_session_id = Some(parent.summary.id.clone());
    let grandchild = ParsedSession::new(SessionSummary::new(
        HarnessKind::ClaudeCode,
        "last",
        "last.jsonl",
    ));
    let edge = LineageEdge {
        parent_session_id: child.summary.id.clone(),
        parent_event_index: 1,
        child_session_id: grandchild.summary.id.clone(),
        relation: Relation::CrossHarnessHeadless,
        confidence: 1.0,
        evidence_reason: "explicit id".into(),
    };
    child
        .events
        .push(event(1, EventKind::SubagentSpawn { link: edge.clone() }));
    child.edges.push(edge.clone());
    store.upsert_sessions(&[parent, child, grandchild, session("other")])?;
    let tree = store.get_lineage_tree("claude:last")?;
    assert_eq!(tree.sessions.len(), 3);
    assert_eq!(tree.root_session_id, "codex:parent");
    assert_eq!(tree.edges, vec![edge]);
    assert_eq!(
        store
            .list_sessions(&SessionFilter {
                only_roots: true,
                ..Default::default()
            })?
            .total,
        2
    );
    assert!(store.get_lineage_tree("missing").is_err());
    Ok(())
}

// Test adapter records every byte cursor and only consumes newline-terminated records.
#[derive(Default)]
struct Lines(Mutex<Vec<u64>>);
impl HarnessAdapter for Lines {
    fn harness(&self) -> HarnessKind {
        HarnessKind::Codex
    }
    fn discover(&self) -> Result<Vec<PathBuf>> {
        Ok(vec![])
    }
    fn supports_append(&self) -> bool {
        true
    }
    fn parse(&self, path: &Path, offset: u64, previous: &[SessionSummary]) -> Result<ParseBatch> {
        self.0.lock().unwrap().push(offset);
        let data = fs::read_to_string(path)?;
        let mut parsed = session("tail");
        if let Some(summary) = previous.first() {
            parsed.summary = summary.clone();
        }
        let mut next_offset = offset;
        for line in data[offset as usize..]
            .split_inclusive('\n')
            .filter(|s| s.ends_with('\n'))
        {
            next_offset += line.len() as u64;
            let index = if line == "duplicate\n" {
                0
            } else {
                parsed.summary.step_count
            };
            parsed.events.push(event(
                index,
                EventKind::UserPrompt {
                    content: line.trim().into(),
                },
            ));
            parsed.summary.step_count += 1;
        }
        Ok(ParseBatch {
            sessions: vec![parsed],
            next_offset,
        })
    }
}

#[test]
fn cursor_survives_reopen_partial_tail_and_failed_transaction() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("session.jsonl");
    let db = dir.path().join("history.db");
    let mut store = Store::open(&db)?;
    let adapter = Lines::default();
    fs::write(&path, "first\nsec")?;
    assert!(store.sync_file(&adapter, &path, false)?.is_some());
    assert!(store.sync_file(&adapter, &path, false)?.is_none());
    drop(store);
    let mut store = Store::open(&db)?;
    fs::write(&path, "first\nsecond\nduplicate\n")?;
    assert!(store.sync_file(&adapter, &path, false).is_err());
    assert_eq!(
        store.list_sessions(&Default::default())?.sessions[0].step_count,
        1
    );
    assert!(store
        .search_global("second", &Default::default(), None)?
        .is_empty());
    fs::write(&path, "first\nsecond\n")?;
    store.sync_file(&adapter, &path, false)?;
    assert_eq!(
        store
            .get_session_detail("codex:tail", &TestAnalytics)?
            .events
            .len(),
        2
    );
    store.sync_file(&adapter, &path, true)?;
    fs::write(&path, "new\n")?;
    store.sync_file(&adapter, &path, false)?;
    assert!(store
        .search_global("first", &Default::default(), None)?
        .is_empty());
    assert_eq!(*adapter.0.lock().unwrap(), vec![0, 6, 6, 0, 0]);
    Ok(())
}

#[test]
fn credential_files_never_reach_parser() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let mut store = Store::open(":memory:")?;
    let adapter = Lines::default();
    for name in [
        ".env",
        ".env.local",
        "auth.json",
        ".credentials.yaml",
        "SERVICE.JSON",
    ] {
        let path = dir.path().join(name);
        fs::write(&path, "ignored")?;
        assert!(store.sync_file(&adapter, &path, true).is_err());
    }
    assert!(adapter.0.lock().unwrap().is_empty());
    Ok(())
}

#[test]
fn tied_pages_are_stable_for_every_sort() -> Result<()> {
    let mut store = Store::open(":memory:")?;
    for name in ["z", "b", "a"] {
        let mut s = session(name);
        s.summary.title = "equal".into();
        store.upsert_sessions(&[s])?;
    }
    for sort_by in [
        SessionSort::StartedAtMs,
        SessionSort::DurationMs,
        SessionSort::StepCount,
        SessionSort::ErrorCount,
        SessionSort::Title,
    ] {
        for (offset, id) in ["a", "b", "z"].into_iter().enumerate() {
            let page = store.list_sessions(&SessionFilter {
                sort_by,
                limit: Some(1),
                offset: Some(offset as u32),
                ..Default::default()
            })?;
            assert_eq!(page.sessions[0].native_id, id);
        }
    }
    Ok(())
}

fn caller(cmd: &str) -> ParsedSession {
    let mut parent = session("parent");
    parent.summary.cwd = Some("/work/base".into());
    let mut call = event(
        4,
        EventKind::ToolCall {
            call_id: "a".into(),
            tool_name: "Bash".into(),
            category: ToolCategory::Shell,
            command: Some(cmd.into()),
            target_path: None,
            arguments_preview: "{}".into(),
            spawn_hint: None,
        },
    );
    call.timestamp_ms = Some(100_000);
    call.duration_ms = Some(20_000);
    parent.events.push(call);
    parent
}

fn candidate(harness: HarnessKind, id: &str, time: i64) -> ParsedSession {
    let mut child = ParsedSession::new(SessionSummary::new(
        harness,
        id,
        format!("/logs/rollout-{id}.jsonl"),
    ));
    child.summary.started_at_ms = time;
    child.summary.cwd = Some("/work/repo/./".into());
    child.summary.model = Some("tiny".into());
    child
}

#[test]
fn accepts_only_headless_commands_matching_directory_time_and_model() -> Result<()> {
    use HarnessKind::*;
    for (cmd, harness) in [
        ("codex exec -C ../repo -m tiny", Codex),
        (
            "cd ../repo && /usr/bin/claude -p 'go' --model=tiny",
            ClaudeCode,
        ),
        ("cd ../repo;claude --print", ClaudeCode),
        ("cd /work/repo && opencode run", OpenCode),
        ("cd ../repo && pi -p", Pi),
        ("bash -lc 'cd ../repo && pi --mode json'", Pi),
        ("cd ../repo && dsh --profile headless", DeepseekHarness),
    ] {
        let mut store = Store::open(":memory:")?;
        let mut wrong = candidate(harness, "wrong", 100_000);
        wrong.summary.cwd = Some("/elsewhere".into());
        store.upsert_sessions(&[
            caller(cmd),
            wrong,
            candidate(harness, "early", 94_999),
            candidate(harness, "late", 150_001),
        ])?;
        assert!(store.get_lineage_tree("codex:parent")?.edges.is_empty());
        store.upsert_sessions(&[candidate(harness, "first", 95_000)])?;
        let edges = store.get_lineage_tree("codex:parent")?.edges;
        assert_eq!(edges.len(), 1, "{cmd}");
        assert_eq!(edges[0].parent_event_index, 4);
        assert!((0.70..=0.95).contains(&edges[0].confidence));
        assert!(edges[0].evidence_reason.contains("-5000 ms"));
        store.upsert_sessions(&[candidate(harness, "second", 150_000)])?;
        assert!(
            store.get_lineage_tree("codex:parent")?.edges.is_empty(),
            "ambiguous {cmd}"
        );
    }
    for cmd in [
        "echo 'claude -p'",
        "echo ok && claude",
        "claude -p --model other",
        "printf 'x; claude -p'",
        "codex exec",
    ] {
        let mut store = Store::open(":memory:")?;
        store.upsert_sessions(&[
            candidate(ClaudeCode, "c", 101_000),
            caller(&format!("cd ../repo && {cmd}")),
        ])?;
        assert!(
            store.get_lineage_tree("codex:parent")?.edges.is_empty(),
            "{cmd}"
        );
    }
    Ok(())
}

#[test]
fn exact_output_overrides_guess_even_beyond_preview_and_in_reverse_order() -> Result<()> {
    for (cmd, harness, output) in [
        (
            "codex exec",
            HarnessKind::Codex,
            r#"{"thread_id":"actual"}"#,
        ),
        (
            "opencode run",
            HarnessKind::OpenCode,
            r#"{"sessionID":"actual"}"#,
        ),
        ("claude -p", HarnessKind::ClaudeCode, "session_id: actual"),
        (
            "codex exec",
            HarnessKind::Codex,
            "/logs/rollout-actual.jsonl",
        ),
        (
            "codex exec",
            HarnessKind::Codex,
            r"C:\logs\rollout-actual.jsonl",
        ),
        (
            "codex exec",
            HarnessKind::Codex,
            r"\\?\unc\Host\Share\rollout-actual.jsonl",
        ),
        (
            "codex exec",
            HarnessKind::Codex,
            r"\\?\UnC\Host\Share\rollout-actual.jsonl",
        ),
    ] {
        let mut store = Store::open(":memory:")?;
        let mut parent = caller(&format!("cd ../repo && {cmd}"));
        parent.events.push(event(
            5,
            EventKind::ToolResult {
                call_id: "a".into(),
                tool_name: "Bash".into(),
                is_error: false,
                exit_code: Some(0),
                output_preview: "short".into(),
                output_byte_len: 0,
                has_more: true,
                diff_preview: None,
            },
        ));
        parent.payloads.push(EventFullPayload {
            session_id: parent.summary.id.clone(),
            event_index: 5,
            output: Some(format!("{} {output}", "x".repeat(5000))),
            ..Default::default()
        });
        store.upsert_sessions(&[candidate(harness, "guess", 100_000), parent])?;
        assert!(store.get_lineage_tree("codex:parent")?.edges.is_empty());
        let mut actual = candidate(harness, "actual", 999_999);
        if output.starts_with(r"\\?\") {
            actual.summary.source_path = output.into();
        } else if output.starts_with("C:") {
            actual.summary.source_path = r"\\?\C:\logs\rollout-actual.jsonl".into();
        }
        let id = actual.summary.id.clone();
        store.upsert_sessions(&[actual])?;
        let tree = store.get_lineage_tree(&id)?;
        assert_eq!(tree.edges.len(), 1);
        assert_eq!(tree.edges[0].confidence, 1.);
        assert_eq!(tree.edges[0].child_session_id, id);
        assert_eq!(tree.edges[0].parent_event_index, 4);
    }
    Ok(())
}

#[test]
fn hf_separate_imports_preserve_ownership_and_redaction_after_reopen() -> Result<()> {
    use serde_json::json;
    use stratum_adapters::{export_dataset, import_dataset};
    use stratum_analytics::Engine;
    let dir = tempfile::tempdir()?;
    let db = dir.path().join("store.db");
    let path = dir.path().join("data.jsonl");
    let paths = [path.display().to_string()];
    let mut store = Store::open(&db)?;
    let secret = "sk-privatetestexample";
    let mut ingest = |dataset: &str, source: &str, text: &str| -> Result<String> {
        let row = json!({"id":source,"model":secret,"repo":secret,"started_at_ms":i64::MIN,
            "messages":[{"role":"user","content":format!("{text} {secret}")},
                {"role":"assistant","tool_calls":[{"name":"bash","arguments":
                    json!({"secret_access_key":"privatetestexample","command":format!("echo {secret}")}).to_string()}]},
                {"role":"tool","content":secret,"timestamp":i64::MAX}]});
        fs::write(&path, format!("{row}\n{row}\n"))?;
        let (report, sessions) = import_dataset(&paths, Some(dataset))?;
        assert!(report.errors.is_empty());
        assert_eq!(report.imported, 2);
        assert!(sessions[1].summary.id.ends_with(".duplicate-2"));
        assert_ne!(sessions[0].summary.id, sessions[1].summary.id);
        store.upsert_sessions(&sessions)?;
        Ok(sessions[0].summary.id.clone())
    };
    let first = ingest("test:v1", "result", "firstcontent")?;
    let second = ingest("test", "v1:result", "secondcontent")?;
    assert_ne!(first, second);
    assert_ne!(ingest("test%3Av1", "result", "literalpercent")?, first);
    let literal_suffix = ingest("test", "v1:result:duplicate-2", "literalsuffix")?;
    assert!(!literal_suffix.ends_with(".duplicate-2"));
    assert_eq!(ingest("test", "v1:result", "newcontent")?, second);
    drop(store);
    let reader = Store::open_reader(&db)?;
    let filter = SessionFilter::default();
    let listed = reader.list_sessions(&filter)?;
    assert_eq!(listed.total, 8);
    for (term, expected) in [
        ("firstcontent", 2),
        ("secondcontent", 0),
        ("newcontent", 2),
        ("privatetestexample", 0),
    ] {
        assert_eq!(reader.search_global(term, &filter, None)?.len(), expected);
        assert_eq!(
            reader
                .list_sessions(&SessionFilter {
                    query: Some(term.into()),
                    ..Default::default()
                })?
                .total,
            expected as u64
        );
    }
    let detail = reader.get_session_detail(&first, &Engine)?;
    assert_eq!(detail.summary.started_at_ms, 0);
    assert_eq!(detail.summary.ended_at_ms, None);
    assert!(detail.events.iter().all(|e| e.timestamp_ms.is_none()));
    let reads = serde_json::to_string(&(
        listed,
        detail,
        reader.get_session_events(&first, 10, 0)?,
        reader.get_rollout_analysis(&first)?,
        reader.cohort(&filter, &Engine)?,
        reader.get_event_full_payload(&first, 1)?,
        reader.get_event_full_payload(&first, 2)?,
    ))?;
    assert!(!reads.contains("privatetestexample"));
    let output = dir.path().join("redacted.jsonl");
    export_dataset(&[reader.session_for_export(&first)?], &output, true)?;
    assert!(!fs::read_to_string(&output)?.contains("privatetestexample"));
    let (_, again) = import_dataset(&[output.display().to_string()], Some("test:v1"))?;
    assert_eq!(again[0].summary.id, first);
    Ok(())
}

#[test]
fn hf_qualified_attempts_and_sensitive_owners_survive_separate_upserts() -> Result<()> {
    use serde_json::json;
    use stratum_adapters::{export_dataset, import_dataset};

    let dir = tempfile::tempdir()?;
    let db = dir.path().join("index.db");
    let input = dir.path().join("one.jsonl");
    let secret_a = "sk-identityprivate11111";
    let secret_b = "sk-identityprivate22222";
    let cases = [
        (
            "bench",
            json!({"instance_id":"issue","session_id":"attempt"}),
        ),
        (
            "bench",
            json!({"instance_id":"issue","session_id":"hf:attempt"}),
        ),
        (
            "bench",
            json!({"instance_id":"issue","session_id":"hf:issue"}),
        ),
        ("bench", json!({"instance_id":"issue"})),
        ("bench", json!({"instance_id":"a","session_id":"b"})),
        (
            "bench",
            json!({"instance_id":"bench:a:b","session_id":"hf:bench:a:b",
            "harness":"hf_dataset","dataset_name":"bench"}),
        ),
        ("bench", json!({"session_id":"hf:bench:a:b"})),
        (
            "bench",
            json!({"instance_id":"bench:a:b","session_id":"hf:bench:a:b"}),
        ),
        ("test:v1", json!({"instance_id":"a","session_id":"b"})),
        (
            "test:v1",
            json!({"instance_id":"test:v1:a:b","session_id":"hf:test:v1:a:b",
            "harness":"hf_dataset","dataset_name":"test:v1"}),
        ),
        ("test%3Av1", json!({"instance_id":"a","session_id":"b"})),
        ("test", json!({"id":"v1:a:b"})),
        (secret_a, json!({"id":"same"})),
        (secret_b, json!({"id":"same"})),
        ("[REDACTED]", json!({"id":"same"})),
        ("bench", json!({"id":secret_a})),
        ("bench", json!({"id":secret_b})),
        ("bench", json!({"id":"[REDACTED]"})),
        ("bench", json!({"instance_id":"a","session_id":secret_a})),
        ("bench", json!({"instance_id":"a","session_id":secret_b})),
        ("bench", json!({"instance_id":secret_a,"session_id":"a"})),
        ("bench", json!({"instance_id":secret_b,"session_id":"a"})),
        ("bench", json!({"instance_id":"a:b","session_id":"c"})),
        ("bench", json!({"instance_id":"a","session_id":"b:c"})),
    ];
    let mut ids = Vec::new();
    for pass in 0..2 {
        for (index, (dataset, fields)) in cases.iter().enumerate() {
            let mut row = fields.clone();
            row["messages"] =
                json!([{"role":"user","content":format!("case-{index}-pass-{pass}")}]);
            fs::write(&input, row.to_string())?;
            let (report, sessions) = import_dataset(&[input.display().to_string()], Some(dataset))?;
            assert_eq!(report.imported, 1, "{:?}", report.errors);
            let session = &sessions[0];
            let id = &session.summary.id;
            assert!(!id.contains("[REDACTED]"));
            if pass == 0 {
                assert!(
                    !ids.contains(id),
                    "case {index} would replace another owner"
                );
                ids.push(id.clone());
            } else {
                assert_eq!(id, &ids[index]);
            }
            if index == 1 {
                assert_eq!(session.summary.title, "issue:hf:attempt");
            }
            if *dataset == secret_a || *dataset == secret_b {
                assert_eq!(report.dataset_name, "[REDACTED]");
            }
            Store::open(&db)?.upsert_sessions(&sessions)?;
        }
        let reader = Store::open_reader(&db)?;
        let listed = reader.list_sessions(&SessionFilter::default())?;
        assert_eq!(listed.total, cases.len() as u64);
        let stored = serde_json::to_string(&listed)?;
        assert!(!stored.contains(secret_a) && !stored.contains(secret_b));
        for (index, id) in ids.iter().enumerate() {
            let session = reader.session_for_export(id)?;
            assert!(
                matches!(&session.events[0].kind, EventKind::UserPrompt {content}
                if content == &format!("case-{index}-pass-{pass}"))
            );
            assert_eq!(&session.payloads[0].session_id, id);
            if pass == 1 {
                let output = dir.path().join(format!("roundtrip-{index}.jsonl"));
                export_dataset(&[session], &output, true)?;
                let data = fs::read_to_string(&output)?;
                assert!(!data.contains(secret_a) && !data.contains(secret_b));
                let (_, again) =
                    import_dataset(&[output.display().to_string()], Some(cases[index].0))?;
                assert_eq!(&again[0].summary.id, id);
            }
        }
    }
    Ok(())
}

#[test]
fn store_export_preserves_long_message_fields_and_redacts_after_recovery() -> Result<()> {
    use serde_json::json;
    use stratum_adapters::{export_dataset, import_dataset};

    let dir = tempfile::tempdir()?;
    let input = dir.path().join("long.jsonl");
    let text = |role: &str| {
        format!(
            "{} {role}_TAIL /Users/alice/project API_KEY=hiddenvalue",
            "語".repeat(1800)
        )
    };
    let messages = json!([
        {"role":"system","content":text("system")},
        {"role":"user","content":text("user")},
        {"role":"assistant","content":text("assistant"),"reasoning_content":text("reasoning")}
    ]);
    fs::write(&input, json!({"messages":messages}).to_string())?;
    let (_, imported) = import_dataset(&[input.display().to_string()], Some("long"))?;
    let mut store = Store::open(":memory:")?;
    store.upsert_sessions(&imported)?;
    // Local readers without a harness-specific record use the normalized event as raw.
    let mut normalized = imported[0].clone();
    normalized.summary.id = "codex:normalized".into();
    normalized.summary.harness = HarnessKind::Codex;
    normalized.payloads.clear();
    store.upsert_sessions(&[normalized])?;
    for (case, id) in [&imported[0].summary.id[..], "codex:normalized"]
        .into_iter()
        .enumerate()
    {
        let session = store.session_for_export(id)?;
        assert!(
            matches!(&session.events[1].kind, EventKind::UserPrompt {content} if content.ends_with('…') && content.len() <= PREVIEW_BYTES)
        );
        for redact in [false, true] {
            let output = dir.path().join(format!("export-{case}-{redact}.jsonl"));
            export_dataset(std::slice::from_ref(&session), &output, redact)?;
            let encoded = fs::read_to_string(&output)?;
            assert!(export_dataset(std::slice::from_ref(&session), &output, !redact).is_err());
            assert_eq!(fs::read_to_string(&output)?, encoded);
            let row: serde_json::Value = serde_json::from_str(&encoded)?;
            for (index, field, role) in [
                (0, "content", "system"),
                (1, "content", "user"),
                (2, "content", "assistant"),
                (2, "reasoning_content", "reasoning"),
            ] {
                let mut expected = text(role).replace("hiddenvalue", "[REDACTED]");
                if redact {
                    expected = expected.replace("/Users/alice", "~");
                }
                assert_eq!(row["messages"][index][field], expected);
            }
            if redact {
                assert!(!encoded.contains("hiddenvalue") && !encoded.contains("/Users/alice"));
            }
            let (_, roundtrip) = import_dataset(&[output.display().to_string()], Some("again"))?;
            assert_eq!(roundtrip[0].events.len(), 4);
        }
    }
    Ok(())
}

#[test]
fn shell_session_flags_resolve_exact_children_without_output() -> Result<()> {
    // `--session-id` creates a session, so an older one with that ID is unrelated.
    let id = "00000000-0000-4000-8000-00000000000a";
    for (flag, older) in [
        (format!("--session-id '{id}'"), false),
        (format!("--resume {id}"), true),
        (format!("--resume={}", id.to_uppercase()), true),
    ] {
        let mut store = Store::open(":memory:")?;
        let mut parent = caller(&format!("cd ../repo && claude -p {flag}"));
        parent.summary.harness = HarnessKind::DeepseekHarness;
        parent.summary.id = "dsh:parent".into();
        store.upsert_sessions(&[parent, candidate(HarnessKind::ClaudeCode, "guess", 100_000)])?;
        assert!(store.get_lineage_tree("dsh:parent")?.edges.is_empty());
        store.upsert_sessions(&[candidate(HarnessKind::ClaudeCode, id, 1)])?;
        let edges = store.get_lineage_tree("dsh:parent")?.edges;
        assert_eq!(edges.len(), usize::from(older), "{flag}");
        store.upsert_sessions(&[candidate(HarnessKind::ClaudeCode, id, 101_000)])?;
        let edges = store.get_lineage_tree("dsh:parent")?.edges;
        assert_eq!(edges.len(), 1);
        assert_eq!(edges[0].child_session_id, format!("claude:{id}"));
        assert_eq!(edges[0].confidence, 1.0);
    }
    Ok(())
}

fn printed(text: &str) -> TrajectoryEvent {
    event(
        5,
        EventKind::ToolResult {
            call_id: "a".into(),
            tool_name: "Bash".into(),
            is_error: false,
            exit_code: Some(0),
            output_preview: text.into(),
            output_byte_len: text.len(),
            has_more: false,
            diff_preview: None,
        },
    )
}

#[test]
fn printed_ids_never_link_sessions_that_started_before_the_call() -> Result<()> {
    // The call starts at 100 s and output from it may name any session.
    // A log without timestamps reports zero, which proves nothing.
    for (started, linked) in [(94_999, false), (95_000, true), (130_000, true), (0, true)] {
        for parent_first in [true, false] {
            let mut store = Store::open(":memory:")?;
            let mut parent = caller("cd ../repo && codex exec");
            parent.events.push(printed("session id: seen"));
            let child = candidate(HarnessKind::Codex, "seen", started);
            let order = if parent_first {
                [parent, child]
            } else {
                [child, parent]
            };
            for session in order {
                store.upsert_sessions(&[session])?;
            }
            let edges = store.get_lineage_tree("codex:parent")?.edges;
            assert_eq!(edges.len(), usize::from(linked), "{started}");
        }
    }
    Ok(())
}

#[test]
fn a_resumed_session_may_be_older_whatever_else_the_command_prints() -> Result<()> {
    let id = "00000000-0000-4000-8000-00000000000b";
    let upper = id.to_uppercase();
    for (target, output, child) in [
        (id, format!("session id: {id}"), Some(id)),
        (&upper, format!("session id: {id}"), Some(id)),
        (id, format!("/logs/rollout-{id}.jsonl"), Some(id)),
        (id, format!("/{id}/rollout-other.jsonl"), Some(id)),
        (id, "no id here".into(), Some(id)),
        (id, "session id: other".into(), Some(id)),
        ("--last", "session id: other".into(), Some("other")),
        ("--last", "no id here".into(), None),
    ] {
        let mut store = Store::open(":memory:")?;
        let mut elsewhere = candidate(HarnessKind::Codex, "elsewhere", 1);
        elsewhere.summary.source_path = format!("/{id}/rollout-other.jsonl");
        let mut parent = caller(&format!(
            "cd ../repo && codex exec resume {target} 'continue'"
        ));
        parent.events.push(printed(&output));
        store.upsert_sessions(&[
            parent,
            candidate(HarnessKind::Codex, id, 1),
            candidate(HarnessKind::Codex, "other", 1),
            // A resumed session is never one that only just started.
            candidate(HarnessKind::Codex, "nearby", 101_000),
            elsewhere,
        ])?;
        let edges = store.get_lineage_tree("codex:parent")?.edges;
        let linked: Vec<_> = edges.iter().map(|e| &e.child_session_id[6..]).collect();
        assert_eq!(linked, Vec::from_iter(child), "{output}");
    }
    // Claude can continue a session under a new ID, but not under an old one.
    for (started, linked) in [(1, false), (101_000, true)] {
        let mut store = Store::open(":memory:")?;
        let mut parent = caller(&format!("claude -p --resume {id} 'continue'"));
        parent.events.push(printed("session_id: other"));
        store.upsert_sessions(&[
            parent,
            candidate(HarnessKind::ClaudeCode, id, 1),
            candidate(HarnessKind::ClaudeCode, "other", started),
        ])?;
        let edges = store.get_lineage_tree("codex:parent")?.edges;
        assert_eq!(edges.len(), usize::from(linked));
        assert!(edges.iter().all(|e| e.child_session_id == "claude:other"));
    }
    // A fork gets a new ID, but its log can start with older, copied messages.
    let mut store = Store::open(":memory:")?;
    let mut parent = caller("opencode run --session ses_original --fork 'continue'");
    parent.events.push(printed("\"sessionID\":\"ses_fork\""));
    store.upsert_sessions(&[
        parent,
        candidate(HarnessKind::OpenCode, "ses_original", 1),
        candidate(HarnessKind::OpenCode, "ses_fork", 1),
    ])?;
    let edges = store.get_lineage_tree("codex:parent")?.edges;
    assert_eq!(edges.len(), 1);
    assert_eq!(edges[0].child_session_id, "opencode:ses_fork");
    Ok(())
}

#[test]
fn help_output_is_not_a_launch() -> Result<()> {
    for command in ["codex exec --help", "codex exec -h; codex --version"] {
        let mut store = Store::open(":memory:")?;
        let mut parent = caller(&format!("cd ../repo && {command}"));
        parent.events.push(printed("session id: nearby"));
        store.upsert_sessions(&[parent, candidate(HarnessKind::Codex, "nearby", 101_000)])?;
        assert!(store.get_lineage_tree("codex:parent")?.edges.is_empty());
    }
    Ok(())
}

#[test]
fn detail_matches_recent_trajectories_excluding_self_and_old_candidates() -> Result<()> {
    let mut store = Store::open(":memory:")?;
    let sessions: Vec<_> = (0..=151)
        .map(|i| {
            let mut s = session(&format!("sample-{i}"));
            s.summary.started_at_ms = i;
            if matches!(i, 0 | 1 | 151) {
                s.events.push(event(
                    0,
                    EventKind::UserPrompt {
                        content: "Investigate SQLite replication lag after checkpoint".into(),
                    },
                ));
            }
            s
        })
        .collect();
    store.upsert_sessions(&sessions)?;
    let detail = store.get_session_detail("codex:sample-0", &stratum_analytics::Engine)?;
    let similar = detail.insights.similar_sessions;
    assert_eq!(similar[0].session_id, "codex:sample-151");
    assert!(similar[0].score > 0.9);
    assert!(similar
        .iter()
        .all(|s| s.session_id != "codex:sample-1" && s.session_id != detail.summary.id));
    Ok(())
}

#[test]
fn projects_group_normalized_paths_and_ignore_page_and_selection() -> Result<()> {
    let mut store = Store::open(":memory:")?;
    let sessions: Vec<_> = [
        Some("/work/a/repo///"),
        Some("/work/a/repo"),
        Some(r"C:\work\repo\"),
        Some("/"),
        Some(r"C:\"),
        None,
    ]
    .into_iter()
    .enumerate()
    .map(|(i, cwd)| {
        let mut s = session(&i.to_string());
        s.summary.cwd = cwd.map(String::from);
        s.summary.started_at_ms = if i < 3 { 50 } else { i as i64 };
        s.summary.error_count = if i == 0 { 4 } else { 0 };
        s.summary.model = Some(" model ".into());
        s
    })
    .collect();
    store.upsert_sessions(&sessions)?;
    let mut filter = SessionFilter {
        project: Some("/work/a/repo/".into()),
        limit: Some(1),
        offset: Some(1),
        ..Default::default()
    };
    let rows = store.list_projects(&filter)?;
    let keys = rows.iter().map(|p| p.cwd.as_str()).collect::<Vec<_>>();
    assert_eq!(keys, ["/work/a/repo", "C:/work/repo", "", "C:/", "/"]);
    assert_eq!(rows[0].name, "repo");
    assert_eq!(rows[0].parent_hint.as_deref(), Some("/work/a"));
    assert_eq!(rows[0].session_count, 2);
    assert_eq!(rows[0].error_session_count, 1);
    assert_eq!(rows[0].latest_started_at_ms, 50);
    assert_eq!(rows[1].name, "repo");
    assert_eq!(rows[1].parent_hint.as_deref(), Some("C:/work"));
    assert_eq!(store.list_sessions(&filter)?.total, 2);
    for row in &rows {
        filter.project = Some(row.cwd.replace('/', "\\"));
        assert_eq!(
            store.list_sessions(&filter)?.total,
            u64::from(row.session_count)
        );
    }
    filter.project = Some("excluded".into());
    filter.harnesses = vec![HarnessKind::Codex];
    filter.source_kind = Some(SourceKind::Local);
    filter.model = Some("model".into());
    filter.has_errors = Some(true);
    filter.only_roots = true;
    filter.has_subagents = Some(false);
    let rows = store.list_projects(&filter)?;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].session_count, 1);
    filter.status = Some(SessionStatus::Failed);
    assert!(store.list_projects(&filter)?.is_empty());
    Ok(())
}

#[test]
fn short_previews_need_no_payload_rows() -> Result<()> {
    let mut store = Store::open(":memory:")?;
    let mut s = caller("echo hello");
    s.events.push(event(
        5,
        EventKind::ToolResult {
            call_id: "a".into(),
            tool_name: "Bash".into(),
            is_error: false,
            exit_code: Some(0),
            output_preview: "hello".into(),
            output_byte_len: 5,
            has_more: false,
            diff_preview: Some("+hi".into()),
        },
    ));
    store.upsert_sessions(&[s])?;
    assert!(store
        .session_for_export("codex:parent")?
        .payloads
        .is_empty());
    let call = store.get_event_full_payload("codex:parent", 4)?;
    assert_eq!(call.arguments.as_deref(), Some("{}"));
    let result = store.get_event_full_payload("codex:parent", 5)?;
    assert_eq!(result.output.as_deref(), Some("hello"));
    assert_eq!(result.diff.as_deref(), Some("+hi"));
    Ok(())
}

#[test]
fn batch_rolls_back_only_the_bad_file_and_retries_its_cursor() -> Result<()> {
    struct Files(Vec<PathBuf>);
    impl HarnessAdapter for Files {
        fn harness(&self) -> HarnessKind {
            HarnessKind::Codex
        }
        fn discover(&self) -> Result<Vec<PathBuf>> {
            Ok(self.0.clone())
        }
        fn parse(&self, path: &Path, _: u64, _: &[SessionSummary]) -> Result<ParseBatch> {
            let mut batch = Lines::default().parse(path, 0, &[])?;
            batch.sessions[0].summary.id =
                format!("codex:{}", path.file_stem().unwrap().to_string_lossy());
            Ok(batch)
        }
    }
    let dir = tempfile::tempdir()?;
    let files = ["a", "b", "c"].map(|name| dir.path().join(name));
    fs::write(&files[0], "alpha\n")?;
    fs::write(&files[1], "bad\nduplicate\n")?;
    fs::write(&files[2], "gamma\n")?;
    let adapters: Vec<Box<dyn HarnessAdapter>> = vec![Box::new(Files(files.to_vec()))];
    let mut store = Store::open(":memory:")?;
    let mut ids = Vec::new();
    let report = store.discover_and_sync(&adapters, false, |id| ids.push(id));
    assert_eq!(ids, ["codex:a", "codex:c"]);
    assert_eq!(report.updated, 2);
    assert_eq!(report.errors.len(), 1);
    assert!(store
        .search_global("bad", &Default::default(), None)?
        .is_empty());
    let retry = store.discover_and_sync(&adapters, false, |_| {});
    assert_eq!((retry.skipped, retry.errors.len()), (2, 1));
    fs::write(&files[1], "beta\n")?;
    let retry = store.discover_and_sync(&adapters, false, |_| {});
    assert_eq!((retry.skipped, retry.updated), (2, 1));
    assert_eq!(store.list_sessions(&Default::default())?.total, 3);
    Ok(())
}

#[test]
fn windows_extended_paths_match_projects_and_lineage() -> Result<()> {
    let mut store = Store::open(":memory:")?;
    let mut parent = caller(r"C:\bin\claude.exe -p");
    parent.summary.cwd = Some(r"\\?\C:\repo\".into());
    let mut child = candidate(HarnessKind::ClaudeCode, "win-child", 100_000);
    child.summary.cwd = Some("C:/repo".into());
    store.upsert_sessions(&[parent, child])?;
    let filter = SessionFilter {
        project: Some(r"\\?\C:\repo".into()),
        ..Default::default()
    };
    let projects = store.list_projects(&filter)?;
    assert_eq!(projects.len(), 1);
    assert_eq!(projects[0].cwd, "C:/repo");
    assert_eq!(projects[0].parent_hint.as_deref(), Some("C:/"));
    assert_eq!(store.list_sessions(&filter)?.total, 2);
    assert_eq!(store.get_lineage_tree("codex:parent")?.edges.len(), 1);
    Ok(())
}
