use super::*;
use std::collections::{BTreeMap, HashSet};

pub struct Codex(pub PathBuf);

impl HarnessAdapter for Codex {
    fn harness(&self) -> HarnessKind {
        HarnessKind::Codex
    }
    fn supports_append(&self) -> bool {
        true
    }

    fn discover(&self) -> Result<Vec<PathBuf>> {
        let mut paths = vec![];
        if !self.0.is_symlink() {
            for dir in ["sessions", "archived_sessions"] {
                paths.extend(discover_logs(&self.0.join(dir), |path| {
                    path.file_name()
                        .and_then(|n| n.to_str())
                        .is_some_and(|n| n.starts_with("rollout-") && n.ends_with(".jsonl"))
                })?);
            }
        }
        Ok(paths)
    }

    fn parse(&self, path: &Path, offset: u64, previous: &[SessionSummary]) -> Result<ParseBatch> {
        // A forked subagent's log opens with a copy of its parent's history.
        let own = if previous
            .first()
            .is_none_or(|s| s.parent_session_id.is_some())
        {
            history_start(path)?
        } else {
            0
        };
        let mut commands = Commands::before(path, offset)?;
        read_log(path, offset, u64::MAX, previous, |slot, mut row| {
            let inherited = row["ordinal"].as_u64().is_some_and(|n| n < own);
            let Some(kind) = string(&row["type"]) else {
                return;
            };
            let ts = timestamp(&row["timestamp"]);
            let Some(p) = row.get_mut("payload") else {
                return;
            };
            match kind.as_str() {
                "session_meta" if slot.is_none() => {
                    redact::value(p);
                    let Some(id) = string(&p["id"]).or_else(|| string(&p["session_id"])) else {
                        return;
                    };
                    let mut s = SessionSummary::new(self.harness(), id, path.to_string_lossy());
                    s.cwd = string(&p["cwd"]);
                    s.model = string(&p["model"]);
                    s.provider = string(&p["model_provider"]);
                    s.git_branch = string(&p["git"]["branch"]);
                    s.parent_session_id =
                        string(&p["source"]["subagent"]["thread_spawn"]["parent_thread_id"])
                            .or_else(|| string(&p["forked_from_id"]))
                            .or_else(|| string(&p["parent_thread_id"]))
                            .map(|id| format!("codex:{id}"));
                    touch(&mut s, timestamp(&p["timestamp"]).or(ts));
                    let mut session = ParsedSession::new(s);
                    // The parent's call only reports the last part of this path.
                    if let Some(detail) = string(&p["agent_path"]) {
                        push(
                            &mut session,
                            None,
                            EventKind::SystemOrState {
                                label: "agent-path".into(),
                                detail,
                            },
                        );
                    }
                    *slot = Some(session);
                }
                "turn_context" | "response_item" | "event_msg" | "token_usage_record" => {
                    let Some(session) = slot else { return };
                    // Copied rows may be older than the session they were copied to.
                    let ts = match inherited {
                        true => ts.max(Some(session.summary.started_at_ms)),
                        false => ts,
                    };
                    touch(&mut session.summary, ts);
                    for failure in commands.note(&kind, p) {
                        push(session, ts, failure);
                    }
                    match kind.as_str() {
                        "turn_context" => {
                            if let Some(model) = string(&p["model"]) {
                                session.summary.model = Some(redact::text(&model));
                            }
                        }
                        "response_item" => response(session, ts, p, inherited, &mut commands),
                        // Copied history can end with this record, although the turn
                        // goes on in the parent.
                        _ if inherited && p["type"] == "turn_aborted" => {}
                        _ => {
                            state(&mut session.summary, p);
                            if p["type"] == "turn_aborted" {
                                let reason = string(&p["reason"]);
                                push(
                                    session,
                                    ts,
                                    EventKind::SystemOrState {
                                        label: "turn-aborted".into(),
                                        detail: reason.unwrap_or_else(|| "interrupted".into()),
                                    },
                                );
                            }
                        }
                    }
                }
                _ => {}
            }
        })
    }
}

/// The first ordinal that belongs to a forked subagent itself, or zero.
fn history_start(path: &Path) -> Result<u64> {
    ensure!(
        !redact::is_sensitive(path) && fs::symlink_metadata(path)?.is_file(),
        "unsafe session file"
    );
    let mut line = Vec::new();
    BufReader::new(File::open(path)?).read_until(b'\n', &mut line)?;
    let row = serde_json::from_slice::<Value>(&line).unwrap_or_default();
    Ok(row["payload"]["subagent_history_start_ordinal"]
        .as_u64()
        .unwrap_or_default())
}

/// Tracks failed commands. The newer `exec` tool runs a script that can start several
/// commands, and only their own records say how each one ended.
#[derive(Default)]
struct Commands {
    /// Calls in the conversation that have no output yet, and those that have.
    open: HashSet<String>,
    answered: HashSet<String>,
    /// Failed commands that are such an open call themselves. Its output follows.
    failed: BTreeMap<String, EventKind>,
}

/// An open call gets no output after one of these.
const TURN_ENDS: [&str; 4] = [
    "turn_aborted",
    "turn_failed",
    "turn_completed",
    "task_complete",
];

impl Commands {
    /// The state that the log before `offset` leaves behind.
    fn before(path: &Path, offset: u64) -> Result<Self> {
        let mut commands = Self::default();
        if offset == 0 {
            return Ok(commands);
        }
        ensure!(
            !redact::is_sensitive(path) && fs::symlink_metadata(path)?.is_file(),
            "unsafe session file"
        );
        let mut input = BufReader::new(File::open(path)?).take(offset);
        let mut line = Vec::new();
        while input.read_until(b'\n', &mut line)? > 0 {
            // Skip long messages without decoding them.
            let relevant = std::str::from_utf8(&line).is_ok_and(|line| {
                line.contains("_call")
                    || line.contains("CommandExecution")
                    || TURN_ENDS.iter().any(|kind| line.contains(kind))
            });
            if relevant {
                let row = serde_json::from_slice::<Value>(&line).unwrap_or_default();
                if let Some(kind) = row["type"].as_str() {
                    commands.note(kind, &row["payload"]);
                    commands.close(kind, &row["payload"]);
                }
            }
            line.clear();
        }
        Ok(commands)
    }

    /// Returns the failures that no output in the conversation will report.
    fn note(&mut self, kind: &str, p: &Value) -> Vec<EventKind> {
        let name = p["type"].as_str().unwrap_or_default();
        if kind == "response_item" {
            if matches!(name, "function_call" | "custom_tool_call") {
                self.open.extend(string(&p["call_id"]));
            }
            return vec![];
        }
        if TURN_ENDS.contains(&name) {
            return std::mem::take(&mut self.failed).into_values().collect();
        }
        let item = &p["item"];
        if name != "item_completed"
            || item["type"] != "CommandExecution"
            || item["status"] != "failed"
        {
            return vec![];
        }
        let id = item["id"].as_str().unwrap_or_default();
        // A second result with the ID of the call could change what it is linked to.
        let suffix = if self.answered.contains(id) {
            ":end"
        } else {
            ""
        };
        let event = util::tool_result(
            format!("{id}{suffix}"),
            "exec_command".into(),
            item["aggregated_output"].as_str().unwrap_or_default(),
            true,
            exit_code(item),
            None,
        );
        if self.open.contains(id) {
            self.failed.insert(id.into(), event);
            return vec![];
        }
        vec![event]
    }

    /// If this record is the output of a call, returns the failure of that call.
    fn close(&mut self, kind: &str, p: &Value) -> Option<EventKind> {
        let output = matches!(
            p["type"].as_str(),
            Some("function_call_output" | "custom_tool_call_output")
        );
        let id = p["call_id"].as_str()?;
        if kind != "response_item" || !output {
            return None;
        }
        self.open.remove(id);
        self.answered.insert(id.into());
        self.failed.remove(id)
    }
}

fn exit_code(v: &Value) -> Option<i32> {
    v["exit_code"].as_i64().and_then(|n| n.try_into().ok())
}

// event_msg mirrors conversation items. Apart from failed commands and aborted turns,
// only consume its lifecycle and usage metadata.
fn state(s: &mut SessionSummary, p: &Value) {
    match p["type"].as_str() {
        Some("task_started" | "turn_started") => s.status = SessionStatus::Running,
        Some("task_complete" | "turn_completed") => s.status = SessionStatus::Completed,
        Some("turn_aborted") => s.status = SessionStatus::Interrupted,
        Some("error" | "turn_failed") => s.status = SessionStatus::Failed,
        _ => {}
    }
    if let Some(t) = p["info"]
        .get("total_token_usage")
        .or_else(|| p.get("total_token_usage"))
        .filter(|v| v.is_object())
    {
        let u = &mut s.token_usage;
        u.input_tokens = t["input_tokens"].as_u64().unwrap_or_default();
        u.output_tokens = t["output_tokens"].as_u64().unwrap_or_default();
        u.cached_tokens = t["cached_input_tokens"].as_u64().unwrap_or_default();
        u.reasoning_tokens = t["reasoning_output_tokens"].as_u64().unwrap_or_default();
    }
}

fn response(
    session: &mut ParsedSession,
    ts: Option<i64>,
    p: &mut Value,
    inherited: bool,
    commands: &mut Commands,
) {
    // Some rollout files contain just a compaction. Never index its opaque blob.
    if p["type"] == "compaction" {
        push(
            session,
            ts,
            EventKind::SystemOrState {
                label: "compaction".into(),
                detail: "Conversation context compacted".into(),
            },
        );
        return;
    }
    let failure = commands.close("response_item", p);
    if let Some(item) = p.as_object_mut() {
        item.remove("encrypted_content");
    }
    // Decode stringified arguments before stripping nested credential keys.
    if let Some(args) = p["arguments"]
        .as_str()
        .and_then(|s| serde_json::from_str::<Value>(s).ok())
    {
        p["arguments"] = args;
    }
    redact::value(p);
    let mut event = match p["type"].as_str() {
        Some("message") => {
            let content = content(&p["content"]);
            if content.is_empty() {
                return;
            }
            match p["role"].as_str() {
                Some("user") => EventKind::UserPrompt { content },
                Some("assistant") => {
                    if p["phase"] == "final_answer" {
                        session.summary.status = SessionStatus::Completed;
                    }
                    EventKind::AssistantOutput { content }
                }
                _ => return,
            }
        }
        Some("reasoning") => {
            let summary = content(&p["summary"]);
            let body = content(&p["content"]);
            if body.is_empty() && summary.is_empty() {
                return;
            }
            EventKind::Reasoning {
                content: if body.is_empty() {
                    summary.clone()
                } else {
                    body
                },
                summary: (!summary.is_empty()).then_some(summary),
                phase: None,
                token_count: None,
            }
        }
        Some("function_call") => tool_call(&p["call_id"], &p["name"], &p["arguments"]),
        Some("custom_tool_call") => tool_call(&p["call_id"], &p["name"], &p["input"]),
        Some("function_call_output" | "custom_tool_call_output") => {
            let output = content(&p["output"]);
            let failed = failure.is_some();
            let known = match failure {
                Some(EventKind::ToolResult { exit_code, .. }) => exit_code,
                _ => None,
            };
            let code = exit_code(&p["output"]).or(known).or_else(|| {
                output.lines().take(6).find_map(|line| {
                    line.strip_prefix("Process exited with code ")
                        .or_else(|| line.strip_prefix("Exit code: "))?
                        .trim()
                        .parse()
                        .ok()
                })
            });
            let error = p["is_error"] == true || failed;
            result(session, &p["call_id"], output, error, code)
        }
        _ => return,
    };
    if let EventKind::ToolCall {
        category,
        spawn_hint,
        ..
    } = &mut event
    {
        // The parent made this call, and its own log records what it started.
        if inherited && matches!(category, ToolCategory::Subagent | ToolCategory::Shell) {
            *category = ToolCategory::Other;
            *spawn_hint = None;
        }
    }
    if session.summary.status == SessionStatus::Unknown
        || matches!(
            event,
            EventKind::UserPrompt { .. } | EventKind::ToolCall { .. }
        )
    {
        session.summary.status = SessionStatus::Running;
    }
    push(session, ts, event);
}

#[test]
fn custom_tool_and_partial_multibyte_tail() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("rollout-child.jsonl");
    let adapter = Codex(dir.path().into());
    let data = concat!(
        "{\"type\":\"session_meta\",\"payload\":{\"id\":\"child\",\"source\":{\"subagent\":{\"thread_spawn\":{\"parent_thread_id\":\"main\"}}}}}\n",
        "{\"type\":\"response_item\",\"payload\":{\"type\":\"custom_tool_call\",\"name\":\"apply_patch\",\"call_id\":\"patch\",\"input\":\"change\"}}\n",
        "{\"type\":\"response_item\",\"payload\":{\"type\":\"custom_tool_call_output\",\"call_id\":\"patch\",\"output\":\"Exit code: 1\\n失敗\"}}\n"
    );
    fs::write(&path, &data.as_bytes()[..data.find('失').unwrap() + 1])?;
    let batch = adapter.parse(&path, 0, &[])?;
    let s = &batch.sessions[0];
    assert_eq!(s.summary.parent_session_id.as_deref(), Some("codex:main"));
    assert!(matches!(
        s.events[0].kind,
        EventKind::ToolCall {
            category: ToolCategory::FileEdit,
            ..
        }
    ));
    fs::write(&path, data)?;
    let next = adapter.parse(&path, batch.next_offset, std::slice::from_ref(&s.summary))?;
    assert_eq!(next.sessions[0].summary.error_count, 1);
    assert_eq!(next.sessions[0].events[0].index, 1);
    assert_eq!(next.next_offset, data.len() as u64);
    Ok(())
}

#[test]
fn compaction_only_rollout_has_a_visible_marker_without_opaque_data() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("rollout-compact.jsonl");
    fs::write(&path, concat!(
        "{\"type\":\"session_meta\",\"payload\":{\"id\":\"compact\"}}\n",
        "{\"type\":\"response_item\",\"payload\":{\"type\":\"compaction\",\"encrypted_content\":\"hidden\"}}\n"
    ))?;
    let batch = Codex(dir.path().into()).parse(&path, 0, &[])?;
    let session = &batch.sessions[0];
    assert_eq!(session.summary.step_count, 1);
    assert!(
        matches!(&session.events[0].kind, EventKind::SystemOrState { label, .. } if label == "compaction")
    );
    assert!(!format!("{session:?}").contains("hidden"));
    Ok(())
}

#[test]
fn failed_commands_count_once_even_across_appends() -> Result<()> {
    let row = |kind: &str, payload: Value| {
        serde_json::json!({"type": kind, "payload": payload}).to_string() + "\n"
    };
    let item = |id: &str, status: &str, code: Value| {
        row(
            "event_msg",
            serde_json::json!({"type": "item_completed", "item": {
                "type": "CommandExecution", "id": id, "status": status, "exit_code": code,
                "command": ["bash", "-lc", "hidden"], "aggregated_output": "token=hidden"}}),
        )
    };
    let call = |id: &str, name: &str| {
        row(
            "response_item",
            serde_json::json!({"type": "function_call", "call_id": id, "name": name, "arguments": "{}"}),
        )
    };
    let output = |id: &str, text: &str| {
        row(
            "response_item",
            serde_json::json!({"type": "function_call_output", "call_id": id, "output": text}),
        )
    };
    let log = [
        row("session_meta", serde_json::json!({"id": "s"})),
        // One script that runs three commands. Its own output has no exit code.
        call("script", "exec"),
        item("a", "failed", 2.into()),
        item("b", "completed", 0.into()),
        item("c", "failed", Value::Null),
        output("script", "Script completed"),
        // The command is the call itself, with and without an exit code in its output.
        call("d", "exec_command"),
        item("d", "failed", 1.into()),
        output("d", "no match"),
        call("e", "exec_command"),
        item("e", "failed", 127.into()),
        output("e", "Process exited with code 127\n"),
        call("f", "exec_command"),
        item("f", "completed", 0.into()),
        output("f", "Process exited with code 0\n"),
        // Finished after the script that started it, and after its own first output.
        item("g", "failed", 1.into()),
        item("f", "failed", 9.into()),
        // The turn ends before the output.
        call("h", "exec_command"),
        item("h", "failed", 3.into()),
        row("event_msg", serde_json::json!({"type": "turn_aborted"})),
        row("event_msg", serde_json::json!({"type": "task_started"})),
    ];
    let expected = [
        ("a", "exec_command", true, Some(2)),
        ("c", "exec_command", true, None),
        ("script", "exec", false, None),
        ("d", "exec_command", true, Some(1)),
        ("e", "exec_command", true, Some(127)),
        ("f", "exec_command", false, Some(0)),
        ("g", "exec_command", true, Some(1)),
        ("f:end", "exec_command", true, Some(9)),
        ("h", "exec_command", true, Some(3)),
    ];
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("rollout-failed.jsonl");
    let adapter = Codex(dir.path().into());
    for split in 1..=log.len() {
        fs::write(&path, log[..split].concat())?;
        let first = adapter.parse(&path, 0, &[])?;
        fs::write(&path, log.concat())?;
        let previous = [first.sessions[0].summary.clone()];
        let next = adapter.parse(&path, first.next_offset, &previous)?;
        assert_eq!(next.sessions[0].summary.error_count, 7, "{split}");
        assert_eq!(next.sessions[0].summary.tool_call_count, 5, "{split}");
        let events = [&first.sessions[0].events[..], &next.sessions[0].events].concat();
        assert!(!format!("{events:?}").contains("hidden"));
        let results: Vec<_> = events
            .iter()
            .filter_map(|e| match &e.kind {
                EventKind::ToolResult {
                    call_id,
                    tool_name,
                    is_error,
                    exit_code,
                    ..
                } => Some((call_id.as_str(), tool_name.as_str(), *is_error, *exit_code)),
                _ => None,
            })
            .collect();
        assert_eq!(results.len(), expected.len(), "{split}");
        for (found, expected) in results.iter().zip(expected) {
            // The index restores the name of a call from an earlier append.
            let name = if found.1 == "tool" {
                expected.1
            } else {
                found.1
            };
            assert_eq!((found.0, name, found.2, found.3), expected, "{split}");
        }
    }
    Ok(())
}

#[test]
fn aborted_turns_stay_visible_but_copied_ones_do_not_count() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("rollout-aborted.jsonl");
    let log = |start: u64, rest: &str| {
        format!(
            concat!(
                r#"{{"ordinal":0,"type":"session_meta","payload":{{"id":"s","forked_from_id":"p","subagent_history_start_ordinal":{}}}}}"#,
                "\n",
                r#"{{"ordinal":1,"type":"event_msg","payload":{{"type":"task_started"}}}}"#,
                "\n",
                r#"{{"ordinal":2,"type":"event_msg","payload":{{"type":"turn_aborted","reason":"interrupted"}}}}"#,
                "\n{}"
            ),
            start, rest
        )
    };
    let next = "{\"ordinal\":3,\"type\":\"event_msg\",\"payload\":{\"type\":\"task_complete\"}}\n";
    for (start, rest, status, aborted) in [
        (0, "", SessionStatus::Interrupted, 1),
        (0, next, SessionStatus::Completed, 1),
        (3, "", SessionStatus::Running, 0),
        (3, next, SessionStatus::Completed, 0),
    ] {
        fs::write(&path, log(start, rest))?;
        let batch = Codex(dir.path().into()).parse(&path, 0, &[])?;
        let session = &batch.sessions[0];
        assert_eq!(session.summary.status, status, "{start} {rest}");
        let found = session.events.iter().filter(|e| {
            matches!(&e.kind, EventKind::SystemOrState { label, detail }
                if label == "turn-aborted" && detail == "interrupted")
        });
        assert_eq!(found.count(), aborted, "{start} {rest}");
    }
    Ok(())
}
