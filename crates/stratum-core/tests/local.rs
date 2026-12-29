use anyhow::Result;
use std::{
    fs,
    io::Write,
    sync::{mpsc, Arc, Mutex},
    time::Duration,
};
use stratum_adapters::{claude_code::ClaudeCode, codex::Codex};
use stratum_core::{watch_sessions, Store};
use stratum_types::*;

const CODEX: &str = include_str!("../../../fixtures/codex/rollout-main.jsonl");
const CLAUDE: &str = include_str!("../../../fixtures/claude_code/review.jsonl");
const CHILD: &str = include_str!("../../../fixtures/claude_code/agent-reader.jsonl");

#[test]
fn only_discover_session_files_and_refuse_credentials() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    let codex = Codex(root.into());
    let claude = ClaudeCode(root.into());
    for path in [
        "archived_sessions/rollout-archive.jsonl",
        "sessions/y/m/d/rollout-live.jsonl",
        "sessions/y/ignore.jsonl",
        "projects/demo/one.jsonl",
        "projects/demo/one/subagents/agent-one.jsonl",
        "projects/demo/one/ignore.jsonl",
        "projects/demo/one/subagents/other.jsonl",
    ] {
        let file = root.join(path);
        fs::create_dir_all(file.parent().unwrap())?;
        fs::write(file, "")?;
    }
    let auth = root.join("auth.json");
    fs::write(&auth, "")?;
    assert!(codex.parse(&auth, 0, &[]).is_err());
    #[cfg(unix)]
    {
        let link = root.join("sessions/rollout-link.jsonl");
        std::os::unix::fs::symlink(&auth, &link)?;
        assert!(codex.parse(&link, 0, &[]).is_err());
    }
    assert_eq!(codex.discover()?.len(), 2);
    assert_eq!(claude.discover()?.len(), 2);
    Ok(())
}

#[test]
fn resolves_across_split_writes_and_native_fork_in_either_order() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    let codex = Codex(root.into());
    let claude = ClaudeCode(root.into());
    let main = root.join("rollout-main.jsonl");
    let parent = root.join("review.jsonl");
    let child = root.join("agent-reader.jsonl");
    fs::write(&child, CHILD)?;
    let mut store = Store::open(":memory:")?;
    store.sync_file(&claude, &child, false)?;
    let reader = store.session_for_export("claude:reader")?;
    assert_eq!(
        reader.summary.parent_session_id.as_deref(),
        Some("claude:review")
    );
    assert_eq!(reader.summary.error_count, 1);
    assert!(!format!("{reader:?}").contains("hidden"));
    for (adapter, path, data, marker) in [
        (
            &codex as &dyn HarnessAdapter,
            &main,
            CODEX,
            "function_call_output",
        ),
        (
            &claude as &dyn HarnessAdapter,
            &parent,
            CLAUDE,
            "toolUseResult",
        ),
    ] {
        let split = data.find(marker).unwrap();
        fs::write(path, &data[..split])?;
        let first = adapter.parse(path, 0, &[])?;
        assert_eq!(
            first.next_offset as usize,
            data[..split].rfind('\n').unwrap() + 1
        );
        assert_eq!(first.sessions[0].events.len(), 3);
        store.sync_file(adapter, path, false)?;
        fs::write(path, data)?;
        store.sync_file(adapter, path, false)?;
        assert!(store.sync_file(adapter, path, false)?.is_none());
    }
    let tree = store.get_lineage_tree("claude:reader")?;
    assert_eq!(tree.root_session_id, "codex:main");
    assert_eq!(tree.sessions.len(), 3);
    assert_eq!(tree.edges.len(), 2);
    for (id, relation) in [
        ("codex:main", Relation::CrossHarnessHeadless),
        ("claude:review", Relation::NativeSubagent),
    ] {
        let edge = tree
            .edges
            .iter()
            .find(|e| e.parent_session_id == id)
            .unwrap();
        assert_eq!(edge.parent_event_index, 2);
        assert_eq!(edge.relation, relation);
        assert_eq!(edge.confidence, 1.);
        let parsed = store.session_for_export(id)?;
        assert_eq!(parsed.summary.status, SessionStatus::Completed);
        assert_eq!(parsed.summary.step_count, 5);
        assert_eq!(parsed.summary.reasoning_step_count, 1);
        assert_eq!(parsed.summary.tool_call_count, 1);
        assert_eq!(
            parsed.summary.token_usage.input_tokens,
            if id.starts_with("codex") { 72 } else { 44 }
        );
        assert!(!format!("{parsed:?}").contains("hidden"));
        assert_eq!(parsed.events[3].index, 3);
        assert_eq!(parsed.events[3].turn_index, 1);
        assert!(
            matches!(&parsed.events[3].kind,EventKind::ToolResult{tool_name,..} if tool_name!="tool")
        );
    }
    assert!(store
        .search_global("hidden", &Default::default(), None)?
        .is_empty());
    assert_eq!(
        store
            .list_sessions(&SessionFilter {
                only_roots: true,
                ..Default::default()
            })?
            .total,
        1
    );
    store.sync_file(&codex, &main, true)?;
    assert_eq!(store.get_lineage_tree("codex:main")?.edges, tree.edges);
    Ok(())
}

#[test]
fn watcher_commits_complete_appends_before_notification() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path().canonicalize()?;
    let sessions = root.join("sessions");
    fs::create_dir(&sessions)?;
    let path = sessions.join("rollout-main.jsonl");
    let store = Arc::new(Mutex::new(Store::open(":memory:")?));
    let (send, recv) = mpsc::channel();
    let codex = Codex(root);
    fs::write(&path, CODEX)?;
    store.lock().unwrap().sync_file(&codex, &path, false)?;
    let _watch = watch_sessions(
        store.clone(),
        vec![Box::new(codex)],
        vec![(HarnessKind::Codex, sessions)],
        move |id| {
            let _ = send.send(id);
        },
    )?;
    let mut file = fs::OpenOptions::new().append(true).open(&path)?;
    writeln!(
        file,
        r#"{{"type":"response_item","payload":{{"type":"message","role":"user","content":"next"}}}}"#
    )?;
    file.sync_data()?;
    assert_eq!(recv.recv_timeout(Duration::from_secs(8))?, "codex:main");
    assert_eq!(
        store
            .lock()
            .unwrap()
            .session_for_export("codex:main")?
            .events
            .len(),
        6
    );
    Ok(())
}

#[test]
fn fork_links_to_agent_before_result_arrives() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    let adapter = ClaudeCode(root.into());
    let mut store = Store::open(":memory:")?;
    let parent = root.join("review.jsonl");
    let child = root.join("agent-reader.jsonl");
    fs::write(&parent, &CLAUDE[..CLAUDE.find("toolUseResult").unwrap()])?;
    fs::write(&child, CHILD)?;
    store.sync_file(&adapter, &parent, false)?;
    store.sync_file(&adapter, &child, false)?;
    let tree = store.get_lineage_tree("claude:review")?;
    assert_eq!(tree.edges.len(), 1);
    let edge = &tree.edges[0];
    assert_eq!(edge.child_session_id, "claude:reader");
    assert_eq!(edge.parent_event_index, 2);
    assert_eq!(edge.relation, Relation::NativeSubagent);
    assert!(edge.evidence_reason.contains("fork-context-ref"));
    Ok(())
}

#[test]
fn watcher_discovers_new_files_without_a_prior_cursor() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path().canonicalize()?;
    let sessions = root.join("sessions");
    fs::create_dir(&sessions)?;
    let (send, recv) = mpsc::channel();
    let _watch = watch_sessions(
        Arc::new(Mutex::new(Store::open(":memory:")?)),
        vec![Box::new(Codex(root))],
        vec![(HarnessKind::Codex, sessions.clone())],
        move |id| {
            let _ = send.send(id);
        },
    )?;
    fs::write(sessions.join("rollout-main.jsonl"), CODEX)?;
    assert_eq!(recv.recv_timeout(Duration::from_secs(8))?, "codex:main");
    Ok(())
}

#[test]
fn watcher_discovers_and_watches_a_late_root() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path().canonicalize()?;
    let sessions = root.join("sessions");
    let (send, recv) = mpsc::channel();
    let _watch = watch_sessions(
        Arc::new(Mutex::new(Store::open(":memory:")?)),
        vec![Box::new(Codex(root.clone()))],
        vec![(HarnessKind::Codex, sessions.clone())],
        move |id| {
            let _ = send.send(id);
        },
    )?;
    let staging = root.join("staging");
    fs::create_dir(&staging)?;
    fs::write(staging.join("rollout-main.jsonl"), CODEX)?;
    fs::rename(staging, &sessions)?;
    assert_eq!(recv.recv_timeout(Duration::from_secs(8))?, "codex:main");
    fs::write(
        sessions.join("rollout-second.jsonl"),
        CODEX.replace("main", "second"),
    )?;
    assert_eq!(recv.recv_timeout(Duration::from_secs(8))?, "codex:second");
    Ok(())
}

#[test]
fn appended_fork_after_user_event_links_before_agent_result() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    let adapter = ClaudeCode(root.into());
    let mut store = Store::open(":memory:")?;
    let parent = root.join("review.jsonl");
    let child = root.join("agent-reader.jsonl");
    fs::write(&parent, &CLAUDE[..CLAUDE.find("toolUseResult").unwrap()])?;
    store.sync_file(&adapter, &parent, false)?;
    let (fork, rest) = CHILD.split_once('\n').unwrap();
    fs::write(&child, format!("{}\n", rest.lines().next().unwrap()))?;
    store.sync_file(&adapter, &child, false)?;
    assert!(store.get_lineage_tree("claude:review")?.edges.is_empty());
    writeln!(fs::OpenOptions::new().append(true).open(&child)?, "{fork}")?;
    for force in [false, true] {
        store.sync_file(&adapter, &child, force)?;
        let tree = store.get_lineage_tree("claude:review")?;
        assert_eq!(tree.edges.len(), 1);
        assert_eq!(tree.edges[0].child_session_id, "claude:reader");
        assert_eq!(tree.edges[0].parent_event_index, 2);
        assert!(tree.edges[0].evidence_reason.contains("fork-context-ref"));
    }
    Ok(())
}

#[test]
fn pi_waits_for_header_skips_bad_rows_and_continues_turns() -> Result<()> {
    use stratum_adapters::pi::PiAdapter;
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("live.jsonl");
    let header = r#"{"type":"session","version":3,"id":"live"}"#;
    let user = r#"{"type":"message","message":{"role":"user","content":"check"}} "#;
    let call = r#"{"type":"message","message":{"role":"assistant","content":[{"type":"toolCall","id":"a","name":"task"}]}}"#;
    let result =
        r#"{"type":"message","message":{"role":"toolResult","toolCallId":"a","content":"done"}}"#;
    let mut store = Store::open(":memory:")?;
    fs::write(&path, &header[..5])?;
    assert_eq!(store.sync_file(&PiAdapter, &path, false)?, Some(vec![]));
    let first = format!("{header}\n{user}\nbroken\n{call}\n");
    fs::write(&path, &first)?;
    store.sync_file(&PiAdapter, &path, false)?;
    let complete = format!("{first}{result}\n{user}\ncorrupt\n");
    fs::write(&path, format!("{complete}partial"))?;
    store.sync_file(&PiAdapter, &path, false)?;
    let session = store.session_for_export("pi:live")?;
    assert_eq!(
        session
            .events
            .iter()
            .map(|e| e.turn_index)
            .collect::<Vec<_>>(),
        [1, 1, 1, 2]
    );
    assert_eq!(session.summary.subagent_count, 1);
    assert!(
        matches!(&session.events[2].kind, EventKind::ToolResult {tool_name, ..} if tool_name=="task")
    );
    assert_eq!(
        PiAdapter.parse(&path, 0, &[])?.next_offset,
        complete.len() as u64
    );
    fs::write(&path, "bad header\n")?;
    assert!(PiAdapter.parse(&path, 0, &[]).is_err());
    Ok(())
}

#[test]
fn cold_scan_releases_writer_during_discovery_parsing_and_notifications() -> Result<()> {
    use std::path::{Path, PathBuf};
    struct Probe(Arc<Mutex<Store>>, PathBuf);
    impl HarnessAdapter for Probe {
        fn harness(&self) -> HarnessKind {
            HarnessKind::Codex
        }
        fn discover(&self) -> Result<Vec<PathBuf>> {
            assert!(self.0.try_lock().is_ok());
            Codex(self.1.clone()).discover()
        }
        fn parse(
            &self,
            path: &Path,
            offset: u64,
            previous: &[SessionSummary],
        ) -> Result<ParseBatch> {
            // Only one worker probes the lock, so probes cannot race each other.
            if path.ends_with("rollout-one.jsonl") {
                assert!(self.0.try_lock().is_ok(), "writer held during parse");
            }
            Codex(self.1.clone()).parse(path, offset, previous)
        }
    }
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    fs::create_dir(root.join("sessions"))?;
    for id in ["one", "two"] {
        fs::write(
            root.join(format!("sessions/rollout-{id}.jsonl")),
            CODEX.replace("main", id),
        )?;
    }
    let writer = Arc::new(Mutex::new(Store::open(":memory:")?));
    let adapters: Vec<Box<dyn HarnessAdapter>> = vec![Box::new(Probe(writer.clone(), root.into()))];
    let mut updates = 0;
    let report = stratum_core::discover_and_sync(&writer, &adapters, false, |_| {
        let mut store = writer.try_lock().expect("writer held between files");
        if updates == 0 {
            store
                .upsert_sessions(&[ParsedSession::new(SessionSummary::new(
                    HarnessKind::HfDataset,
                    "import",
                    "sample",
                ))])
                .unwrap();
        }
        updates += 1;
    });
    assert_eq!(report.updated, 2);
    assert_eq!(updates, 2);
    assert_eq!(
        writer
            .lock()
            .unwrap()
            .list_sessions(&SessionFilter::default())?
            .total,
        3
    );
    Ok(())
}

#[test]
fn export_preserves_distinct_long_pi_blocks() -> Result<()> {
    use serde_json::json;
    use stratum_adapters::{export_dataset, pi::PiAdapter};
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("blocks.jsonl");
    let output = dir.path().join("export.jsonl");
    let reasoning = format!("{} THOUGHT", "r".repeat(5100));
    let answer = format!("{} ANSWER", "a".repeat(5100));
    let row = json!({"type":"message","message":{"role":"assistant","content":[
        {"type":"thinking","thinking":reasoning},
        {"type":"text","text":answer},
        {"type":"text","text":"closing"}
    ]}});
    fs::write(
        &path,
        format!("{{\"type\":\"session\",\"id\":\"blocks\"}}\n{row}\n"),
    )?;
    let mut store = Store::open(":memory:")?;
    store.sync_file(&PiAdapter, &path, false)?;
    export_dataset(&[store.session_for_export("pi:blocks")?], &output, true)?;
    let data: serde_json::Value = serde_json::from_slice(&fs::read(output)?)?;
    assert_eq!(data["messages"][0]["reasoning_content"], reasoning);
    assert_eq!(
        data["messages"][0]["content"],
        format!("{answer}\n\nclosing")
    );
    Ok(())
}

#[test]
fn larger_replacement_is_not_an_append() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("rollout-current.jsonl");
    let adapter = Codex(dir.path().into());
    let mut store = Store::open(":memory:")?;
    fs::write(&path, CODEX)?;
    store.sync_file(&adapter, &path, false)?;
    fs::rename(&path, dir.path().join("old"))?;
    fs::write(&path, CODEX.replace("main", "replacement"))?;
    store.sync_file(&adapter, &path, false)?;
    assert_eq!(
        store.session_for_export("codex:replacement")?.events.len(),
        5
    );
    Ok(())
}

fn claude_row(agent: Option<&str>, second: u32, kind: &str, block: serde_json::Value) -> String {
    let mut row = serde_json::json!({
        "type": kind, "sessionId": "lead", "cwd": "/demo",
        "timestamp": format!("2026-01-01T00:00:{second:02}Z"),
        "message": {"content": [block]}
    });
    if let Some(agent) = agent {
        row["agentId"] = agent.into();
        row["isSidechain"] = true.into();
    }
    format!("{row}\n")
}

fn tool_use(id: &str, name: &str) -> serde_json::Value {
    serde_json::json!({"type":"tool_use","id":id,"name":name,"input":{"message":"example"}})
}

fn tool_result(id: &str, error: bool) -> serde_json::Value {
    serde_json::json!({"type":"tool_result","tool_use_id":id,"content":"example","is_error":error})
}

fn prompt() -> serde_json::Value {
    serde_json::json!({"type":"text","text":"Do the work."})
}

/// Claude's adapter, requiring every read after the first to be an append.
struct Appending(ClaudeCode, std::sync::atomic::AtomicBool);

impl Appending {
    fn new(root: &std::path::Path) -> Self {
        Self(ClaudeCode(root.into()), false.into())
    }
}

impl HarnessAdapter for Appending {
    fn harness(&self) -> HarnessKind {
        self.0.harness()
    }
    fn supports_append(&self) -> bool {
        self.0.supports_append()
    }
    fn discover(&self) -> Result<Vec<std::path::PathBuf>> {
        self.0.discover()
    }
    fn parse(
        &self,
        path: &std::path::Path,
        offset: u64,
        previous: &[SessionSummary],
    ) -> Result<ParseBatch> {
        let again = self.1.swap(true, std::sync::atomic::Ordering::SeqCst);
        assert_eq!(offset > 0, again, "expected an append");
        self.0.parse(path, offset, previous)
    }
}

#[test]
fn a_denied_agent_call_is_not_counted_even_when_the_result_is_appended() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("lead.jsonl");
    let adapter = Appending::new(dir.path());
    let start = claude_row(None, 1, "user", prompt())
        + &claude_row(None, 2, "assistant", tool_use("denied", "Agent"))
        + &claude_row(None, 3, "assistant", tool_use("started", "Agent"));
    let mut denied = tool_result("denied", true);
    denied["content"] = "Permission denied for session_id: lead".into();
    let results = claude_row(None, 4, "user", denied)
        + &claude_row(None, 5, "user", tool_result("started", false));
    let later = claude_row(None, 6, "assistant", prompt());
    let mut store = Store::open(":memory:")?;
    let mut data = String::new();
    for (chunk, count) in [(&start, 2), (&results, 1), (&later, 1)] {
        data += chunk;
        fs::write(&path, &data)?;
        store.sync_file(&adapter, &path, false)?;
        let summary = store.session_for_export("claude:lead")?.summary;
        assert_eq!(summary.subagent_count, count);
    }
    // A full read gives the same count, and the digest repeats it.
    store.sync_file(&adapter.0, &path, true)?;
    let detail = store.get_session_detail("claude:lead", &stratum_analytics::Engine)?;
    assert_eq!(detail.summary.subagent_count, 1);
    assert!(detail
        .insights
        .digest
        .to_lowercase()
        .contains("delegated 1 child"));
    Ok(())
}

#[test]
fn handbacks_and_copied_fork_calls_are_not_spawns() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let adapter = Appending::new(dir.path());
    let fork = "\n{\"type\":\"fork-context-ref\",\"agentId\":\"fork\",\"parentSessionId\":\"lead\",\"parentLastUuid\":\"x\"}\n";
    let agent = Some("fork");
    let copied = claude_row(agent, 2, "assistant", tool_use("call", "Agent"))
        + &claude_row(agent, 2, "user", tool_result("call", false));
    // A title or a prompt that equals the ID must not hide where the prompt is.
    let named = serde_json::json!({"type":"text","text":"fork"});
    let title = "{\"type\":\"custom-title\",\"agentId\":\"fork\",\"customTitle\":\"Named\"}\n";
    let copied = format!("{title}{copied}");
    let rest = claude_row(agent, 3, "user", named)
        + &claude_row(agent, 4, "assistant", tool_use("back", "SubagentHandback"));
    let path = dir.path().join("agent-fork.jsonl");
    let mut store = Store::open(":memory:")?;
    // The copied call may arrive in a later read than what precedes it.
    let thought = serde_json::json!({"type":"thinking","thinking":"Split the work."});
    let empty = serde_json::json!({"type":"text","text":""});
    let empty = claude_row(agent, 1, "user", empty);
    let thought = claude_row(agent, 1, "assistant", thought);
    let mut data = String::new();
    for chunk in [fork, &thought, &empty, &copied, &rest] {
        data += chunk;
        fs::write(&path, &data)?;
        store.sync_file(&adapter, &path, false)?;
    }
    let session = store.session_for_export("claude:fork")?;
    assert_eq!(session.summary.tool_call_count, 2);
    assert_eq!(session.summary.subagent_count, 0);
    // Its own spawn after the prompt still counts.
    data += &claude_row(agent, 5, "assistant", tool_use("own", "Agent"));
    fs::write(&path, &data)?;
    store.sync_file(&adapter, &path, false)?;
    let session = store.session_for_export("claude:fork")?;
    assert_eq!(session.summary.subagent_count, 1);
    Ok(())
}

#[test]
fn a_failed_call_counts_once_its_fork_proves_it_started_in_any_order() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let adapter = ClaudeCode(dir.path().into());
    let parent = dir.path().join("review.jsonl");
    let child = dir.path().join("agent-reader.jsonl");
    // The error arrives without the agent ID that a started child reports.
    let failed = CLAUDE
        .replace("\"toolUseResult\":{\"agentId\":\"reader\"},", "")
        .replace(
            "\"tool_use_id\":\"call-b\"",
            "\"is_error\":true,\"tool_use_id\":\"call-b\"",
        );
    assert_ne!(failed, CLAUDE);
    let before = &failed[..failed.find("\"is_error\"").unwrap()];
    fs::write(&child, CHILD)?;
    for order in [
        ["child", "call", "all"],
        ["call", "all", "child"],
        ["call", "child", "all"],
    ] {
        let mut store = Store::open(":memory:")?;
        for step in order {
            match step {
                "child" => store.sync_file(&adapter, &child, false)?,
                "call" => {
                    fs::write(&parent, before)?;
                    store.sync_file(&adapter, &parent, false)?
                }
                _ => {
                    fs::write(&parent, &failed)?;
                    store.sync_file(&adapter, &parent, false)?
                }
            };
        }
        // Rereading either side must not count the child twice.
        for path in [None, Some(&child), Some(&parent), Some(&child)] {
            if let Some(path) = path {
                store.sync_file(&adapter, path, true)?;
            }
            let tree = store.get_lineage_tree("claude:review")?;
            assert_eq!(tree.edges.len(), 1, "{order:?}");
            let summary = store.session_for_export("claude:review")?.summary;
            assert_eq!(summary.subagent_count, 1, "{order:?}");
        }
    }
    Ok(())
}

#[test]
fn two_forks_of_a_failed_call_are_ambiguous_in_any_order() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let adapter = ClaudeCode(dir.path().into());
    let failed = CLAUDE
        .replace("\"toolUseResult\":{\"agentId\":\"reader\"},", "")
        .replace(
            "\"tool_use_id\":\"call-b\"",
            "\"is_error\":true,\"tool_use_id\":\"call-b\"",
        );
    let mut paths = vec![];
    for (name, data) in [
        ("review", failed),
        ("agent-reader", CHILD.into()),
        ("agent-other", CHILD.replace("reader", "other")),
    ] {
        paths.push(dir.path().join(format!("{name}.jsonl")));
        fs::write(paths.last().unwrap(), data)?;
    }
    for order in [[0, 1, 2], [1, 2, 0], [1, 0, 2]] {
        let mut store = Store::open(":memory:")?;
        for i in order {
            store.sync_file(&adapter, &paths[i], false)?;
        }
        let summary = store.session_for_export("claude:review")?.summary;
        assert_eq!(summary.subagent_count, 0, "{order:?}");
        let edges = store.get_lineage_tree("claude:review")?.edges;
        assert!(edges.is_empty(), "{order:?}");
    }
    Ok(())
}

#[test]
fn only_its_own_prompt_ends_the_history_a_fork_copied() -> Result<()> {
    let id = "00000000-0000-4000-8000-00000000000c";
    let dir = tempfile::tempdir()?;
    let adapter = Appending::new(dir.path());
    let path = dir.path().join(format!("{id}.jsonl"));
    let own =
        |row: String| row.replace("\"sessionId\":\"lead\"", &format!("\"sessionId\":\"{id}\""));
    let fork = format!(
        "{{\"type\":\"fork-context-ref\",\"sessionId\":\"{id}\",\"parentLastUuid\":\"x\"}}\n"
    );
    let text = serde_json::json!({"type":"text","text":"Copied"});
    let foreign = claude_row(None, 1, "user", text.clone());
    let copied = own(claude_row(None, 2, "assistant", tool_use("call", "Agent")));
    let prompt = own(claude_row(None, 3, "user", text));
    let spawn = own(claude_row(None, 4, "assistant", tool_use("own", "Agent")));
    assert!(foreign.contains("\"lead\"") && copied.contains(id));
    let mut store = Store::open(":memory:")?;
    let mut data = String::new();
    for (chunk, count) in [
        (fork, 0),
        (foreign, 0),
        (copied, 0),
        (prompt, 0),
        (spawn, 1),
    ] {
        data += &chunk;
        fs::write(&path, &data)?;
        store.sync_file(&adapter, &path, false)?;
        let summary = store.session_for_export(&format!("claude:{id}"))?.summary;
        assert_eq!(summary.subagent_count, count);
    }
    // A prompt can also be only an image, in one read or in several.
    let image = serde_json::json!({"type":"image"});
    let image = own(claude_row(None, 3, "user", image));
    let spawn = own(claude_row(None, 4, "assistant", tool_use("own", "Agent")));
    let fork = data.lines().next().unwrap();
    fs::write(&path, format!("{fork}\n{image}"))?;
    store.sync_file(&adapter.0, &path, true)?;
    fs::write(&path, format!("{fork}\n{image}{spawn}"))?;
    store.sync_file(&adapter, &path, false)?;
    let summary = store.session_for_export(&format!("claude:{id}"))?.summary;
    assert_eq!(summary.subagent_count, 1);
    store.sync_file(&adapter.0, &path, true)?;
    let summary = store.session_for_export(&format!("claude:{id}"))?.summary;
    assert_eq!(summary.subagent_count, 1);
    Ok(())
}

#[test]
fn a_failed_call_that_reports_its_agent_id_keeps_its_child() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let adapter = ClaudeCode(dir.path().into());
    let mut result = tool_result("call", true);
    result["content"] = "Interrupted. agentId: worker".into();
    let lead = claude_row(None, 1, "user", prompt())
        + &claude_row(None, 2, "assistant", tool_use("call", "Agent"))
        + &claude_row(None, 4, "user", result);
    let mut store = Store::open(":memory:")?;
    for (name, data) in [
        ("lead", lead),
        (
            "agent-worker",
            claude_row(Some("worker"), 3, "user", prompt()),
        ),
    ] {
        let path = dir.path().join(format!("{name}.jsonl"));
        fs::write(&path, data)?;
        store.sync_file(&adapter, &path, false)?;
    }
    let edges = store.get_lineage_tree("claude:lead")?.edges;
    assert_eq!(edges.len(), 1);
    assert_eq!(edges[0].child_session_id, "claude:worker");
    let summary = store.session_for_export("claude:lead")?.summary;
    assert_eq!(summary.subagent_count, 1);
    Ok(())
}
