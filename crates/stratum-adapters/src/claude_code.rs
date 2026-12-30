use super::*;
use regex::bytes::Regex;
use std::{collections::HashMap, sync::LazyLock};

pub struct ClaudeCode(pub PathBuf);

impl HarnessAdapter for ClaudeCode {
    fn harness(&self) -> HarnessKind {
        HarnessKind::ClaudeCode
    }
    fn supports_append(&self) -> bool {
        true
    }

    fn discover(&self) -> Result<Vec<PathBuf>> {
        if self.0.is_symlink() {
            return Ok(vec![]);
        }
        discover_logs(&self.0.join("projects"), |path| {
            if path.extension().is_none_or(|s| s != "jsonl") {
                return false;
            }
            match path.components().count() {
                2 => true,
                4 => {
                    path.parent().is_some_and(|dir| dir.ends_with("subagents"))
                        && path
                            .file_name()
                            .unwrap()
                            .to_string_lossy()
                            .starts_with("agent-")
                }
                _ => false,
            }
        })
    }

    fn parse(&self, path: &Path, offset: u64, previous: &[SessionSummary]) -> Result<ParseBatch> {
        let file_agent = path
            .parent()
            .filter(|dir| dir.ends_with("subagents"))
            .and_then(|_| path.file_stem()?.to_str()?.strip_prefix("agent-"));
        // Resumed/forked transcripts may begin with messages copied from another
        // session. The first such ID must not overwrite that session in the index.
        let transcript = path.file_stem().and_then(|s| s.to_str()).filter(|id| {
            id.len() == 36
                && id.bytes().enumerate().all(|(i, b)| match i {
                    8 | 13 | 18 | 23 => b == b'-',
                    _ => b.is_ascii_hexdigit(),
                })
        });
        // A fork's log opens with a reference to its parent, then a copy of the
        // call that created the fork, then the fork's own prompt.
        let mut inherits = awaits_prompt(path, offset, transcript)?;
        let mut messages = HashMap::new();
        let mut batch = read_log(path, offset, u64::MAX, previous, |slot, mut row| {
            // Never retain request blobs, routing credentials, owner data or attachments.
            let Some("user" | "assistant" | "fork-context-ref" | "custom-title") =
                row["type"].as_str()
            else {
                return;
            };
            if let (Some(expected), Some(actual)) = (transcript, row["sessionId"].as_str()) {
                if actual != expected {
                    return;
                }
            }
            let message = string(&row["message"]["id"]);
            redact::value(&mut row);
            let agent = string(&row["agentId"]).or_else(|| file_agent.map(redact::text));
            if slot.is_none() {
                let Some(id) = agent.clone().or_else(|| string(&row["sessionId"])) else {
                    return;
                };
                *slot = Some(ParsedSession::new(SessionSummary::new(
                    self.harness(),
                    id,
                    path.to_string_lossy(),
                )));
            }
            let session = slot.as_mut().unwrap();
            let s = &mut session.summary;
            if agent.is_some() && s.parent_session_id.is_none() {
                s.parent_session_id = string(&row["parentSessionId"])
                    .or_else(|| string(&row["sessionId"]))
                    .filter(|id| *id != s.native_id)
                    .map(|id| format!("claude:{id}"));
            }
            if row["type"] == "fork-context-ref" {
                if let Some(detail) = string(&row["parentLastUuid"]) {
                    push(
                        session,
                        None,
                        EventKind::SystemOrState {
                            label: "fork-context-ref".into(),
                            detail,
                        },
                    );
                }
                return;
            }
            if row["type"] == "custom-title" {
                if let Some(title) = string(&row["customTitle"]) {
                    s.title = title;
                }
                return;
            }
            let ts = timestamp(&row["timestamp"]);
            touch(s, ts);
            if s.cwd.is_none() {
                s.cwd = string(&row["cwd"]);
            }
            if s.git_branch.is_none() {
                s.git_branch = string(&row["gitBranch"]);
            }
            let msg = &row["message"];
            let assistant = row["type"] == "assistant";
            if assistant {
                if let Some(model) = string(&msg["model"]) {
                    s.model = Some(model);
                }
                let usage = Usage::read(&msg["usage"]);
                match message {
                    Some(id) => messages.entry(id).or_insert(Usage::default()).raise(usage),
                    None => usage.add_to(&mut s.token_usage),
                }
            }
            s.status = match msg["stop_reason"].as_str() {
                Some("end_turn" | "stop_sequence" | "max_tokens") => SessionStatus::Completed,
                Some("error") => SessionStatus::Failed,
                _ => SessionStatus::Running,
            };
            let body = &msg["content"];
            let blocks = body
                .as_array()
                .map(Vec::as_slice)
                .unwrap_or(std::slice::from_ref(body));
            // A fork points to a parent message, which may have several tools.
            // Only assign the source UUID when it identifies one spawn.
            let mut spawn_uuid = string(&row["uuid"]).filter(|_| {
                blocks
                    .iter()
                    .filter(|b| {
                        b["type"] == "tool_use"
                            && matches!(b["name"].as_str(), Some("Agent" | "Task"))
                    })
                    .count()
                    == 1
            });
            for block in blocks {
                inherits &= assistant || !is_prompt(block);
                let mut event = match block["type"].as_str() {
                    Some("thinking") => EventKind::Reasoning {
                        content: content(&block["thinking"]),
                        summary: None,
                        phase: None,
                        token_count: None,
                    },
                    Some("tool_use") => tool_call(&block["id"], &block["name"], &block["input"]),
                    Some("tool_result") => {
                        let event = result(
                            session,
                            &block["tool_use_id"],
                            content(&block["content"]),
                            block["is_error"] == true,
                            None,
                        );
                        if let Some(agent) = string(&row["toolUseResult"]["agentId"]) {
                            session.payloads.push(EventFullPayload {
                                session_id: session.summary.id.clone(),
                                event_index: session.summary.step_count,
                                raw: Some(serde_json::json!({"agentId":agent})),
                                ..Default::default()
                            });
                        }
                        event
                    }
                    _ => {
                        let Some(content) = string(block).or_else(|| string(&block["text"])) else {
                            continue;
                        };
                        if assistant {
                            EventKind::AssistantOutput { content }
                        } else {
                            EventKind::UserPrompt { content }
                        }
                    }
                };
                if let EventKind::ToolCall { category, .. } = &mut event {
                    if inherits && *category == ToolCategory::Subagent {
                        *category = ToolCategory::Other;
                    }
                }
                let spawn = matches!(
                    event,
                    EventKind::ToolCall {
                        category: ToolCategory::Subagent,
                        ..
                    }
                );
                push(session, ts, event);
                if spawn {
                    if let Some(uuid) = spawn_uuid.take() {
                        session.events.last_mut().unwrap().id = uuid;
                    }
                }
            }
        })?;
        if let Some(session) = batch.sessions.first_mut() {
            // Without a summary, nothing before `offset` was counted.
            let offset = if previous.is_empty() { 0 } else { offset };
            let counted = counted_before(path, offset, transcript, &messages)?;
            for (id, usage) in &messages {
                let counted = counted.get(id).copied().unwrap_or_default();
                usage
                    .beyond(counted)
                    .add_to(&mut session.summary.token_usage);
            }
        }
        Ok(batch)
    }
}

/// Claude logs one row per content block, and each repeats the usage of the whole
/// message. Input, output and cached tokens, in this order.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct Usage([u64; 3]);

impl Usage {
    fn read(usage: &Value) -> Self {
        Self(
            ["input_tokens", "output_tokens", "cache_read_input_tokens"]
                .map(|key| usage[key].as_u64().unwrap_or_default()),
        )
    }

    /// A row written while the message was streaming can hold less than a later one.
    fn raise(&mut self, other: Self) {
        for (own, other) in self.0.iter_mut().zip(other.0) {
            *own = other.max(*own);
        }
    }

    fn beyond(mut self, counted: Self) -> Self {
        for (own, counted) in self.0.iter_mut().zip(counted.0) {
            *own = own.saturating_sub(counted);
        }
        self
    }

    fn add_to(self, total: &mut TokenUsage) {
        let [input, output, cached] = self.0;
        total.input_tokens += input;
        total.output_tokens += output;
        total.cached_tokens += cached;
    }
}

/// What the log before `offset` already holds for these messages. A message can
/// continue in an append, sometimes long after its first row.
fn counted_before(
    path: &Path,
    offset: u64,
    transcript: Option<&str>,
    messages: &HashMap<String, Usage>,
) -> Result<HashMap<String, Usage>> {
    // Decoding every row again would be slow in a long log that is still growing.
    static ID: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#""id"\s*:\s*"([^"\\]+)""#).unwrap());

    let mut counted = HashMap::new();
    if offset == 0 || messages.is_empty() {
        return Ok(counted);
    }
    let mut input = BufReader::new(File::open(path)?).take(offset);
    let mut line = Vec::new();
    while input.read_until(b'\n', &mut line)? > 0 {
        let known = ID
            .captures_iter(&line)
            .any(|found| std::str::from_utf8(&found[1]).is_ok_and(|id| messages.contains_key(id)));
        let row = match known {
            true => serde_json::from_slice::<Value>(&line).unwrap_or_default(),
            false => Value::Null,
        };
        line.clear();
        // The reader skips these rows, so their usage was never counted.
        let foreign = transcript
            .zip(row["sessionId"].as_str())
            .is_some_and(|(own, id)| own != id);
        if row["type"] != "assistant" || foreign {
            continue;
        }
        if let Some(id) = string(&row["message"]["id"]) {
            let usage = Usage::read(&row["message"]["usage"]);
            counted.entry(id).or_insert(Usage::default()).raise(usage);
        }
    }
    Ok(counted)
}

/// Whether a block of a user message is input rather than a tool result.
fn is_prompt(block: &Value) -> bool {
    match block["type"].as_str() {
        Some("thinking" | "tool_use" | "tool_result") => false,
        Some("image" | "document") => true,
        _ => string(block).or_else(|| string(&block["text"])).is_some(),
    }
}

/// Whether the log before `offset` is a fork that has not reached its own prompt.
/// The prompt is among the first records, so an append only rereads those.
fn awaits_prompt(path: &Path, offset: u64, transcript: Option<&str>) -> Result<bool> {
    ensure!(
        !redact::is_sensitive(path) && fs::symlink_metadata(path)?.is_file(),
        "unsafe session file"
    );
    let mut input = BufReader::new(File::open(path)?);
    let mut line = Vec::new();
    let mut at = 0;
    let mut fork = false;
    loop {
        line.clear();
        input.read_until(b'\n', &mut line)?;
        let row = serde_json::from_slice::<Value>(&line).unwrap_or_default();
        if line.last() != Some(&b'\n') {
            return Ok(fork || row["type"] == "fork-context-ref");
        }
        // The reader skips malformed lines too.
        if !fork && !row.is_null() {
            if row["type"] != "fork-context-ref" {
                return Ok(false);
            }
            fork = true;
        }
        if fork && at >= offset {
            return Ok(true);
        }
        let body = &row["message"]["content"];
        let blocks = body
            .as_array()
            .map(Vec::as_slice)
            .unwrap_or(std::slice::from_ref(body));
        // The reader also skips messages copied from another session.
        let foreign = transcript
            .zip(row["sessionId"].as_str())
            .is_some_and(|(own, id)| own != id);
        if at < offset && row["type"] == "user" && !foreign && blocks.iter().any(is_prompt) {
            return Ok(false);
        }
        at += line.len() as u64;
    }
}

#[test]
fn unknown_and_private_rows_never_become_events() -> Result<()> {
    let data = include_str!("../../../fixtures/claude_code/review.jsonl");
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("review.jsonl");
    fs::write(
        &path,
        format!("{{\"type\":\"unknown\",\"message\":\"hidden\"}}\n{data}"),
    )?;
    let batch = ClaudeCode(dir.path().into()).parse(&path, 0, &[])?;
    let session = &batch.sessions[0];
    assert_eq!(session.summary.id, "claude:review");
    assert_eq!(session.summary.step_count, 5);
    assert_eq!(session.summary.duration_ms, Some(700));
    assert!(!format!("{batch:?}").contains("hidden"));
    Ok(())
}

#[test]
fn copied_history_does_not_replace_the_original_session() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir
        .path()
        .join("00000000-0000-4000-8000-000000000001.jsonl");
    fs::write(&path, concat!(
        "{\"type\":\"user\",\"sessionId\":\"original\",\"message\":{\"content\":\"copied\"}}\n",
        "{\"type\":\"user\",\"sessionId\":\"00000000-0000-4000-8000-000000000001\",\"message\":{\"content\":\"new work\"}}\n"
    ))?;
    let batch = ClaudeCode(dir.path().into()).parse(&path, 0, &[])?;
    let session = &batch.sessions[0];
    assert_eq!(
        session.summary.native_id,
        "00000000-0000-4000-8000-000000000001"
    );
    assert_eq!(session.summary.title, "new work");
    assert_eq!(session.events.len(), 1);
    Ok(())
}

#[test]
fn usage_counts_once_per_message_even_across_appends() -> Result<()> {
    let id = "00000000-0000-4000-8000-000000000001";
    let row = |session: &str, message: &str, output: u64| {
        format!(
            r#"{{"type":"assistant","sessionId":"{session}","message":{{{message}"content":[{{"type":"tool_use","id":"m1","name":"Read","input":{{}}}}],"usage":{{"input_tokens":3,"output_tokens":{output},"cache_read_input_tokens":100}}}}}}"#
        ) + "\n"
    };
    let user = format!(
        r#"{{"type":"user","sessionId":"{id}","message":{{"content":[{{"type":"tool_result","tool_use_id":"m1","content":"\"id\":\"m1\""}}]}}}}"#
    ) + "\n";
    let log = [
        // Copied from another session, which counts it.
        row("other", r#""id":"m2","#, 900),
        // Rows of one message, the first written before it was complete.
        row(id, r#""id":"m1","#, 1),
        user.clone(),
        row(id, r#""id":"m1","#, 20),
        row(id, r#""id":"m2","#, 5),
        user,
        // A late repeat, after another message.
        row(id, r#""id":"m1","#, 20),
        // Without an ID, every row counts.
        row(id, "", 7),
        row(id, "", 7),
    ];
    let expected = TokenUsage {
        input_tokens: 12,
        output_tokens: 39,
        cached_tokens: 400,
        ..Default::default()
    };
    let dir = tempfile::tempdir()?;
    let path = dir.path().join(format!("{id}.jsonl"));
    let adapter = ClaudeCode(dir.path().into());
    fs::write(&path, log.concat())?;
    let whole = adapter.parse(&path, 0, &[])?;
    assert_eq!(whole.sessions[0].summary.token_usage, expected);
    // Without the summary of the first part, all of the second one counts.
    let part = adapter.parse(&path, log[..6].concat().len() as u64, &[])?;
    assert_eq!(part.sessions[0].summary.token_usage.output_tokens, 34);
    for split in 1..log.len() {
        fs::write(&path, log[..split].concat())?;
        let first = adapter.parse(&path, 0, &[])?;
        fs::write(&path, log.concat())?;
        let previous: Vec<_> = first.sessions.into_iter().map(|s| s.summary).collect();
        let next = adapter.parse(&path, first.next_offset, &previous)?;
        assert_eq!(
            next.sessions[0].summary, whole.sessions[0].summary,
            "{split}"
        );
    }
    Ok(())
}
