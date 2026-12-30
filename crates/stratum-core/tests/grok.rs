//! Grok sessions from log files to the index, using synthetic logs.
use anyhow::Result;
use rusqlite::Connection;
use serde_json::{json, Value};
use std::{
    fs,
    path::{Path, PathBuf},
};
use stratum_adapters::{claude_code::ClaudeCode, grok::Grok};
use stratum_core::Store;
use stratum_types::*;

const START: i64 = 1_767_323_000;
const LEAD: &str = "00000000-0000-4000-8000-000000000001";
const CHILD: &str = "00000000-0000-4000-8000-000000000002";

fn home(path: &str) -> String {
    normalize_cwd(None, &format!("~/{path}")).unwrap()
}

fn row(session: &str, second: i64, update: Value) -> String {
    let row =
        json!({"timestamp": START + second, "params": {"sessionId": session, "update": update}});
    format!("{row}\n")
}

fn prompt(text: &str) -> Value {
    json!({"sessionUpdate": "user_message_chunk", "content": {"type": "text", "text": text}})
}

fn spawn(id: &str) -> Value {
    json!({"sessionUpdate": "tool_call", "toolCallId": id,
        "rawInput": {"prompt": "look", "subagent_type": "explore", "background": true},
        "_meta": {"x.ai/tool": {"name": "spawn_subagent"}}})
}

fn result(id: &str, status: &str, text: &str) -> Value {
    json!({"sessionUpdate": "tool_call_update", "toolCallId": id, "status": status,
        "content": [{"type": "content", "content": {"type": "text", "text": text}}],
        "rawOutput": {"type": "Text", "text": text}})
}

fn session(root: &Path, id: &str, kind: &str, cwd: &str, log: &str) -> Result<PathBuf> {
    let dir = root.join("sessions/project").join(id);
    fs::create_dir_all(&dir)?;
    fs::write(
        dir.join("summary.json"),
        json!({"info": {"id": id, "cwd": cwd}, "session_kind": kind, "current_model_id": "tiny"})
            .to_string(),
    )?;
    let path = dir.join("updates.jsonl");
    fs::write(&path, log)?;
    Ok(path)
}

/// A Claude session that runs one shell command, after writing a script.
fn claude(root: &Path, cwd: &str, script: &str, command: &str) -> Result<PathBuf> {
    let at = |second: i64| {
        let time = START + second;
        assert_eq!(time / 86_400, START / 86_400);
        let (h, m, s) = (time / 3600 % 24, time / 60 % 60, time % 60);
        format!("2026-01-02T{h:02}:{m:02}:{s:02}Z")
    };
    let mut log = String::new();
    for (i, (second, command)) in [(-60, script), (0, command)].into_iter().enumerate() {
        let id = format!("call-{i}");
        for (role, block) in [
            (
                "assistant",
                json!({"type": "tool_use", "id": id, "name": "Bash", "input": {"command": command}}),
            ),
            (
                "user",
                json!({"type": "tool_result", "tool_use_id": id, "content": "ok"}),
            ),
        ] {
            log += &json!({"type": role, "sessionId": "lead", "cwd": cwd,
                "timestamp": at(second), "message": {"content": [block]}})
            .to_string();
            log.push('\n');
        }
    }
    let path = root.join("projects/app/lead.jsonl");
    fs::create_dir_all(path.parent().unwrap())?;
    fs::write(&path, log)?;
    Ok(path)
}

#[test]
fn links_headless_runs_started_directly_or_through_a_script() -> Result<()> {
    let script = "cat > ~/jobs/one/ask.sh <<'EOF'\ncd ~/worktrees/three && timeout 900 grok --sandbox read-only --prompt-file \"$1\" --output-format json\nEOF";
    for (command, cwd, confidence) in [
        ("grok -p 'check it' -m tiny", "jobs/one", Some(0.95)),
        ("grok --prompt-file brief.md", "jobs/one", Some(0.75)),
        ("bash ~/jobs/one/ask.sh brief.md", "jobs/one/wt", Some(0.6)),
        (
            "bash ~/jobs/one/ask.sh brief.md",
            "worktrees/three",
            Some(0.6),
        ),
        ("bash ~/jobs/one/ask.sh brief.md", "jobs/two/wt", None),
        ("bash ~/jobs/one/other.sh brief.md", "worktrees/three", None),
        ("grok --help", "jobs/one", None),
    ] {
        for grok_first in [false, true] {
            let dir = tempfile::tempdir()?;
            let lead = claude(dir.path(), &home("jobs/one"), script, command)?;
            let run = row(CHILD, 3, prompt("check it"));
            let run = session(dir.path(), CHILD, "headless", &home(cwd), &run)?;
            let mut store = Store::open(":memory:")?;
            let (claude, grok) = (ClaudeCode(dir.path().into()), Grok(dir.path().into()));
            if grok_first {
                store.sync_file(&grok, &run, false)?;
            }
            store.sync_file(&claude, &lead, false)?;
            if !grok_first {
                store.sync_file(&grok, &run, false)?;
            }
            let edges = store.get_lineage_tree(&format!("grok:{CHILD}"))?.edges;
            let found = edges.first().map(|edge| {
                assert_eq!(edge.parent_session_id, "claude:lead");
                assert_eq!(edge.relation, Relation::CrossHarnessHeadless);
                edge.confidence
            });
            assert_eq!(found, confidence, "{command} in {cwd}");
        }
    }
    Ok(())
}

#[test]
fn links_native_subagents_and_counts_only_real_ones() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let cwd = home("jobs/one");
    let log = [
        (0, prompt("begin")),
        (1, spawn("a")),
        (
            2,
            result(
                "a",
                "completed",
                &format!("Started.\nsubagent_id: {CHILD}\n"),
            ),
        ),
        (3, spawn("b")),
        (4, result("b", "failed", "Subagents are disabled")),
    ]
    .map(|(second, update)| row(LEAD, second, update))
    .concat();
    let lead = session(dir.path(), LEAD, "headless", &cwd, &log)?;
    let log = row(CHILD, 2, prompt("look"));
    let child = session(dir.path(), CHILD, "subagent", &cwd, &log)?;
    let meta = lead.with_file_name("subagents").join(CHILD);
    fs::create_dir_all(&meta)?;
    fs::write(
        meta.join("meta.json"),
        json!({"parent_session_id": LEAD, "child_session_id": CHILD, "prompt": "hidden"})
            .to_string(),
    )?;
    let adapter = Grok(dir.path().into());
    for order in [[&lead, &child], [&child, &lead]] {
        let index = dir.path().join("index.db");
        let mut store = Store::open(&index)?;
        for path in order {
            store.sync_file(&adapter, path, false)?;
        }
        let parent = format!("grok:{LEAD}");
        let tree = store.get_lineage_tree(&parent)?;
        assert_eq!(tree.edges.len(), 1);
        assert_eq!(tree.edges[0].child_session_id, format!("grok:{CHILD}"));
        assert_eq!(tree.edges[0].relation, Relation::NativeSubagent);
        assert_eq!(tree.edges[0].parent_event_index, 1);
        assert_eq!(tree.edges[0].confidence, 1.0);
        let sessions = store.list_sessions(&SessionFilter::default())?.sessions;
        for s in sessions {
            let is_lead = s.id == parent;
            assert_eq!(s.subagent_count, u32::from(is_lead));
            assert_eq!(s.parent_session_id, (!is_lead).then(|| parent.clone()));
        }
        drop(store);
        for suffix in ["", "-wal", "-shm"] {
            let _ = fs::remove_file(dir.path().join(format!("index.db{suffix}")));
        }
    }
    Ok(())
}

#[test]
fn an_append_continues_turns_tools_and_usage() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let usage = json!({"sessionUpdate": "turn_completed", "stop_reason": "end_turn",
        "usage": {"inputTokens": 10, "outputTokens": 1}});
    let call = json!({"sessionUpdate": "tool_call", "toolCallId": "a",
        "rawInput": {"command": "make"}, "_meta": {"x.ai/tool": {"name": "run_terminal_command"}}});
    let first = [
        row(LEAD, 0, prompt("one")),
        row(LEAD, 1, usage.clone()),
        row(LEAD, 2, prompt("two")),
        row(LEAD, 3, call),
    ]
    .concat();
    let more = [
        row(LEAD, 4, result("a", "completed", "built")),
        row(LEAD, 5, usage),
    ]
    .concat();
    let path = session(dir.path(), LEAD, "headless", "/work/app", &first)?;
    let adapter = Grok(dir.path().into());
    let mut store = Store::open(":memory:")?;
    store.sync_file(&adapter, &path, false)?;
    fs::write(&path, format!("{first}{more}"))?;
    store.sync_file(&adapter, &path, false)?;
    let appended = store.session_for_export(&format!("grok:{LEAD}"))?;
    let mut fresh = Store::open(":memory:")?;
    fresh.sync_file(&adapter, &path, false)?;
    let whole = fresh.session_for_export(&format!("grok:{LEAD}"))?;
    assert_eq!(appended.summary, whole.summary);
    assert_eq!(appended.events, whole.events);
    assert_eq!(whole.summary.token_usage.input_tokens, 20);
    assert_eq!(whole.events[3].turn_index, 2);
    assert!(
        matches!(&whole.events[3].kind, EventKind::ToolResult { tool_name, .. } if tool_name == "run_terminal_command")
    );
    Ok(())
}

#[test]
fn hooks_and_secrets_never_reach_the_index() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let secrets = "xai-hidden0123456789 postgres://app:hidden@db/x Cookie: a=hidden; b=hidden";
    let call = json!({"sessionUpdate": "tool_call", "toolCallId": "a",
        "rawInput": {"command": format!("echo '{secrets}'"), "api_key": "hidden"},
        "_meta": {"x.ai/tool": {"name": "run_terminal_command"}}});
    let log = [
        json!({"sessionUpdate": "hook_execution", "runs": [{"name": "hidden"}]}),
        json!({"sessionUpdate": "hook_annotation", "message": "hidden"}),
        prompt(&format!("visible {secrets}")),
        call,
        result("a", "completed", secrets),
    ]
    .map(|update| row(LEAD, 0, update))
    .concat();
    let path = session(dir.path(), LEAD, "headless", "/work/app", &log)?;
    fs::write(
        path.with_file_name("summary.json"),
        json!({"info": {"cwd": "/work/app"}, "generated_title": secrets,
            "git_remotes": ["https://a:hidden@example.com"]})
        .to_string(),
    )?;
    fs::write(path.with_file_name("system_prompt.txt"), "hidden")?;
    let index = dir.path().join("index.db");
    let mut store = Store::open(&index)?;
    store.sync_file(&Grok(dir.path().into()), &path, false)?;
    let filter = SessionFilter::default();
    assert!(store.search_global("hidden", &filter, None)?.is_empty());
    assert_eq!(store.search_global("visible", &filter, None)?.len(), 1);
    // Every text column of every table, not only what queries return.
    let db = Connection::open(&index)?;
    let tables: Vec<String> = db
        .prepare("SELECT name FROM sqlite_schema WHERE type='table' AND name NOT LIKE 'search_%'")?
        .query_map([], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    assert!(tables.len() > 5);
    for table in tables {
        let mut rows = db.prepare(&format!("SELECT * FROM \"{table}\""))?;
        let width = rows.column_count();
        let mut rows = rows.query([])?;
        while let Some(row) = rows.next()? {
            for i in 0..width {
                let value = format!("{:?}", row.get::<_, rusqlite::types::Value>(i)?);
                assert!(!value.contains("hidden"), "{table}");
            }
        }
    }
    Ok(())
}
