use super::*;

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
                    match kind.as_str() {
                        "turn_context" => {
                            if let Some(model) = string(&p["model"]) {
                                session.summary.model = Some(redact::text(&model));
                            }
                        }
                        "response_item" => response(session, ts, p, inherited),
                        _ => state(&mut session.summary, p),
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

// event_msg mirrors conversation items. Only consume its lifecycle and usage metadata.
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

fn response(session: &mut ParsedSession, ts: Option<i64>, p: &mut Value, inherited: bool) {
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
            let code = p["output"]["exit_code"]
                .as_i64()
                .and_then(|n| n.try_into().ok())
                .or_else(|| {
                    output.lines().take(6).find_map(|line| {
                        line.strip_prefix("Process exited with code ")
                            .or_else(|| line.strip_prefix("Exit code: "))?
                            .trim()
                            .parse()
                            .ok()
                    })
                });
            result(session, &p["call_id"], output, p["is_error"] == true, code)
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
