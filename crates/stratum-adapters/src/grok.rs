//! Grok Build sessions, stored as `sessions/<encoded cwd>/<session ID>/`. Grok 2
//! writes to `agent-host/` instead, which the module `agent_host` reads.
//!
//! A session directory also holds the system prompt, project instructions, hook
//! output and encrypted reasoning. Only `updates.jsonl`, `summary.json` and
//! `subagents/<child ID>/meta.json` are ever opened, and only the record types
//! and fields named here are kept.
use super::*;
use anyhow::Context;
use std::borrow::Cow;

mod agent_host;

pub struct Grok(pub PathBuf);

/// The longest record seen in practice is well below 1 MiB.
const MAX_RECORD: u64 = 16 * 1024 * 1024;
/// `summary.json` and `meta.json` hold about 1 KiB.
const MAX_DETAILS: u64 = 1024 * 1024;

impl HarnessAdapter for Grok {
    fn harness(&self) -> HarnessKind {
        HarnessKind::Grok
    }
    fn supports_append(&self) -> bool {
        true
    }

    fn discover(&self) -> Result<Vec<PathBuf>> {
        let mut paths = vec![];
        if !self.0.is_symlink() {
            for project in directories(&self.0.join("sessions"))? {
                for session in directories(&project)? {
                    let log = session.join("updates.jsonl");
                    if !redact::is_sensitive(&log)
                        && fs::symlink_metadata(&log).is_ok_and(|meta| meta.is_file())
                    {
                        paths.push(log);
                    }
                }
            }
        }
        paths.sort();
        // Later files win if Grok 2 continued an older session under the same ID.
        paths.extend(agent_host::discover(&self.0)?);
        Ok(paths)
    }

    fn parse(&self, path: &Path, offset: u64, previous: &[SessionSummary]) -> Result<ParseBatch> {
        let below: Vec<_> = path.strip_prefix(&self.0)?.iter().collect();
        if let [host, sessions, id, file] = below[..] {
            if host == "agent-host" && sessions == "sessions" && file == agent_host::DATABASE {
                ensure!(offset == 0, "Grok session databases restart at byte zero");
                self.refuse_links(path)?;
                return agent_host::read(path, id.to_str().unwrap_or_default());
            }
        }
        ensure!(
            matches!(below[..], [top, _, _, log] if top == "sessions" && log == "updates.jsonl"),
            "not a Grok session log"
        );
        self.refuse_links(path)?;
        let dir = path.parent().unwrap_or(path);
        let id = dir
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or_default();
        let mut batch = read_log(path, offset, MAX_RECORD, previous, |slot, mut row| {
            // A forked session may copy records from the one it continues.
            if row["params"]["sessionId"]
                .as_str()
                .is_some_and(|own| own != id)
            {
                return;
            }
            let ts = timestamp(&row["params"]["_meta"]["agentTimestampMs"])
                .or_else(|| Some(row["timestamp"].as_i64()?.saturating_mul(1000)));
            let Some(update) = row.pointer_mut("/params/update").map(Value::take) else {
                return;
            };
            let Some(kind) = update["sessionUpdate"].as_str() else {
                return;
            };
            // Hook records and everything unknown end here.
            if !KEPT.contains(&kind) {
                return;
            }
            let session =
                slot.get_or_insert_with(|| util::new_session(HarnessKind::Grok, id, path));
            record(session, kind, ts, &update);
        })?;
        for session in &mut batch.sessions {
            // Grok rewrites this file while the session runs.
            self.describe(&mut session.summary, dir, id);
            util::finish(session);
        }
        Ok(batch)
    }
}

const KEPT: &[&str] = &[
    "user_message_chunk",
    "agent_thought_chunk",
    "agent_message_chunk",
    "tool_call",
    "tool_call_update",
    "turn_completed",
    "auto_compact_completed",
];

impl Grok {
    /// Every directory from the root down must be a real one. Discovery checks
    /// this too, but a directory can be replaced before it is read.
    fn refuse_links(&self, path: &Path) -> Result<()> {
        ensure!(!redact::is_sensitive(path), "refusing credential file");
        let below = path.strip_prefix(&self.0)?;
        ensure!(
            below
                .components()
                .all(|part| matches!(part, std::path::Component::Normal(_))),
            "refusing a path that leaves its folder"
        );
        let mut at = self.0.clone();
        for part in std::iter::once(Path::new("")).chain(below.iter().map(Path::new)) {
            if !part.as_os_str().is_empty() {
                at.push(part);
            }
            let kind = fs::symlink_metadata(&at)?.file_type();
            ensure!(!kind.is_symlink(), "refusing a symbolic link");
            // Opening a named pipe would wait forever.
            ensure!(kind.is_dir() || kind.is_file(), "refusing a special file");
        }
        Ok(())
    }

    /// The named top-level fields of a JSON file. The rest of it, such as Git
    /// remotes or a subagent's prompt, is dropped here.
    fn fields<const N: usize>(&self, path: &Path, names: [&str; N]) -> Option<[Value; N]> {
        self.refuse_links(path).ok()?;
        let mut bytes = vec![];
        let file = File::open(path).ok()?;
        file.take(MAX_DETAILS + 1).read_to_end(&mut bytes).ok()?;
        if bytes.len() as u64 > MAX_DETAILS {
            return None;
        }
        let mut file: Value = serde_json::from_slice(&bytes).ok()?;
        Some(names.map(|name| file.get_mut(name).map(Value::take).unwrap_or_default()))
    }

    fn describe(&self, s: &mut SessionSummary, dir: &Path, id: &str) {
        // The file can be missing or half written while a session starts.
        let Some([info, model, title, kind, branch, created]) = self.fields(
            &dir.join("summary.json"),
            [
                "info",
                "current_model_id",
                "generated_title",
                "session_kind",
                "head_branch",
                "created_at",
            ],
        ) else {
            return;
        };
        touch(s, timestamp(&created));
        s.provider = Some("xai".into());
        for (field, value) in [
            (&mut s.cwd, &info["cwd"]),
            (&mut s.model, &model),
            (&mut s.git_branch, &branch),
        ] {
            if let Some(value) = util::string(Some(value)) {
                *field = Some(value);
            }
        }
        if let Some(title) = util::string(Some(&title)) {
            s.title = title;
        }
        if kind == "subagent" && s.parent_session_id.is_none() {
            s.parent_session_id = self.parent(dir, id).map(|id| format!("grok:{id}"));
        }
    }

    /// Only the parent's directory records which session started a subagent.
    /// The two can have different working directories.
    fn parent(&self, dir: &Path, id: &str) -> Option<String> {
        let here = dir.parent()?.to_path_buf();
        let others = directories(&self.0.join("sessions")).unwrap_or_default();
        let others = others.into_iter().filter(|project| *project != here);
        for project in std::iter::once(here.clone()).chain(others) {
            for session in directories(&project).unwrap_or_default() {
                let agents = session.join("subagents");
                if !fs::symlink_metadata(&agents).is_ok_and(|meta| meta.is_dir()) {
                    continue;
                }
                let meta = agents.join(id).join("meta.json");
                let Some([parent, child]) =
                    self.fields(&meta, ["parent_session_id", "child_session_id"])
                else {
                    continue;
                };
                if child == id {
                    return util::string(Some(&parent)).filter(|parent| parent != id);
                }
            }
        }
        None
    }
}

/// The real directories in `path`, without following symbolic links.
fn directories(path: &Path) -> Result<Vec<PathBuf>> {
    // A session can be deleted while its project is being listed.
    let missing = |err: &std::io::Error| err.kind() == std::io::ErrorKind::NotFound;
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.is_dir() => {}
        Err(err) if !missing(&err) => return Err(err.into()),
        _ => return Ok(vec![]),
    }
    let entries = match fs::read_dir(path) {
        Err(err) if missing(&err) => return Ok(vec![]),
        entries => entries?,
    };
    let mut found = vec![];
    for entry in entries {
        let entry = entry?;
        if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
            found.push(entry.path());
        }
    }
    found.sort();
    Ok(found)
}

fn record(session: &mut ParsedSession, kind: &str, ts: Option<i64>, update: &Value) {
    let text = || {
        let content = &update["content"];
        let text = content["text"].as_str().unwrap_or_default();
        (content["type"] == "text").then(|| text.to_owned())
    };
    let event = match kind {
        "user_message_chunk" => {
            let Some(content) = text().map(|text| without_reminders(&text).to_owned()) else {
                return;
            };
            EventKind::UserPrompt { content }
        }
        "agent_thought_chunk" => EventKind::Reasoning {
            content: text().unwrap_or_default(),
            summary: None,
            phase: None,
            token_count: None,
        },
        "agent_message_chunk" => EventKind::AssistantOutput {
            content: text().unwrap_or_default(),
        },
        "tool_call" => call(update),
        "tool_call_update" => {
            // An update without a final status only repeats the input.
            let Some(failed) = (match update["status"].as_str() {
                Some("completed") => Some(false),
                Some("failed") => Some(true),
                _ => None,
            }) else {
                return;
            };
            outcome(session, update, failed)
        }
        "auto_compact_completed" => EventKind::SystemOrState {
            label: "compaction".into(),
            detail: "Conversation context compacted".into(),
        },
        "turn_completed" => {
            touch(&mut session.summary, ts);
            finish_turn(&mut session.summary, update);
            return;
        }
        _ => return,
    };
    if let EventKind::UserPrompt { content }
    | EventKind::Reasoning { content, .. }
    | EventKind::AssistantOutput { content } = &event
    {
        if content.trim().is_empty() {
            return;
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

/// Grok can put text of its own, such as project instructions or hook output,
/// in front of a prompt.
fn without_reminders(text: &str) -> &str {
    let mut rest = text.trim_start();
    while let Some(block) = rest.strip_prefix("<system-reminder>") {
        let end = "</system-reminder>";
        rest = match block.find(end) {
            Some(at) => block[at + end.len()..].trim_start(),
            None => "",
        };
    }
    rest
}

fn call(update: &Value) -> EventKind {
    let input = &update["rawInput"];
    // Server-side tools have no name. Their title can quote the input.
    let name = match &update["_meta"]["x.ai/tool"]["name"] {
        Value::Null => &input["variant"],
        name => name,
    };
    let mut call = tool_call(&update["toolCallId"], name, input);
    if let EventKind::ToolCall {
        tool_name,
        category,
        target_path,
        ..
    } = &mut call
    {
        match tool_name.as_str() {
            "search_replace" => *category = ToolCategory::FileEdit,
            // These manage calls that were counted when they started.
            "todo_write" | "get_command_or_subagent_output" | "kill_command_or_subagent" => {
                *category = ToolCategory::Other
            }
            _ => {}
        }
        if target_path.is_none() {
            *target_path = util::string(util::field(input, &["target_file", "target_directory"]));
        }
    }
    call
}

fn outcome(session: &mut ParsedSession, update: &Value, failed: bool) -> EventKind {
    let raw = &update["rawOutput"];
    let mut parts = Vec::new();
    let mut diff = String::new();
    for item in update["content"].as_array().into_iter().flatten() {
        if let Some(text) = item["content"]["text"].as_str() {
            parts.push(text);
        }
        if item["type"] == "diff" {
            for (mark, side) in [('-', "oldText"), ('+', "newText")] {
                // The marks would hide JSON and its secret keys from the masking.
                for line in redact::text(item[side].as_str().unwrap_or_default()).lines() {
                    diff.push(mark);
                    diff.push_str(&redact::text(line));
                    diff.push('\n');
                }
            }
        }
    }
    let mut output = joined(&parts);
    if output.trim().is_empty() {
        output = joined(&shown(raw));
    }
    // Both kinds of result name the session of the subagent that was started.
    if matches!(raw["type"].as_str(), Some("Text" | "SubagentCompleted")) {
        let named = raw["subagent_id"].as_str().or_else(|| {
            let line = output
                .lines()
                .find_map(|l| l.strip_prefix("subagent_id:"))?;
            Some(line.trim())
        });
        if let Some(child) = named.filter(|id| !id.is_empty()) {
            session.payloads.push(EventFullPayload {
                session_id: session.summary.id.clone(),
                event_index: session.summary.step_count,
                raw: Some(serde_json::json!({"agentId": redact::text(child)})),
                ..Default::default()
            });
        }
    }
    // `grep` also has an exit code, but 1 only means that nothing matched.
    let exit_code = raw["exit_code"]
        .as_i64()
        .filter(|_| raw["type"] == "Bash")
        .and_then(|code| code.try_into().ok());
    let call_id = update["toolCallId"].as_str().unwrap_or_default();
    util::tool_result(
        call_id.into(),
        called_tool(session, call_id).into(),
        output,
        failed,
        exit_code,
        (!diff.is_empty()).then_some(diff),
    )
}

/// Text next to JSON would hide the JSON and its secret keys from the masking, so
/// JSON is masked before it is joined. Other secrets can continue in the next part.
fn joined(parts: &[&str]) -> String {
    joined_shown(parts.iter().map(|part| (true, *part)))
}

/// `joined` for parts that are not all shown. A private key can begin in one that
/// is dropped and continue in the next one, so dropped parts have to be passed too.
fn joined_shown<'a>(parts: impl Iterator<Item = (bool, &'a str)>) -> String {
    let mut output: Vec<Cow<str>> = Vec::new();
    let mut key = false;
    for (show, part) in parts.filter(|(_, part)| !part.is_empty()) {
        // JSON is masked on its own, so a private key has to be followed across it.
        let part = redact::rest_of_key(part, &mut key).map_or(Cow::Borrowed(part), Cow::Owned);
        if !show {
            continue;
        }
        let json = match part.trim_start().as_bytes().first() {
            // The masking replaces JSON that would take too much memory.
            Some(b'{' | b'[') => {
                !hf_dataset::fits_json_budget(part.as_bytes())
                    || serde_json::from_str::<Value>(&part).is_ok()
            }
            // A quote can also begin a table, so only a whole JSON string counts.
            Some(b'"') => serde_json::from_str::<String>(&part).is_ok(),
            _ => false,
        };
        output.push(match json || key {
            true => redact::text(&part).into(),
            false => part,
        });
    }
    output.join("\n")
}

/// What a structured result shows the model. Each tool nests it differently.
fn shown(value: &Value) -> Vec<&str> {
    match value {
        Value::String(text) => vec![text],
        Value::Array(items) => items.iter().flat_map(shown).collect(),
        Value::Object(fields) => [
            "output_for_prompt",
            "tool_output_for_prompt_concise",
            "tool_output_for_prompt",
            "summary_for_prompt",
            "text",
            "content",
            "output",
            "message",
            "error",
        ]
        .iter()
        .filter_map(|key| fields.get(*key)?.as_str())
        .find(|text| !text.is_empty())
        .map(|text| vec![text])
        .unwrap_or_else(|| {
            let nested = fields.values().filter(|v| v.is_object() || v.is_array());
            nested
                .map(shown)
                .find(|parts| parts.iter().any(|text| !text.is_empty()))
                .unwrap_or_default()
        }),
        _ => vec![],
    }
}

fn finish_turn(s: &mut SessionSummary, update: &Value) {
    s.status = match update["stop_reason"].as_str() {
        Some("cancelled") => SessionStatus::Interrupted,
        Some("error") => SessionStatus::Failed,
        _ => SessionStatus::Completed,
    };
    // Usage covers one turn. Input includes cached tokens.
    let count = |key: &str| update["usage"][key].as_u64().unwrap_or_default();
    let u = &mut s.token_usage;
    for (total, key) in [
        (&mut u.input_tokens, "inputTokens"),
        (&mut u.output_tokens, "outputTokens"),
        (&mut u.cached_tokens, "cachedReadTokens"),
        (&mut u.reasoning_tokens, "reasoningTokens"),
    ] {
        *total = total.saturating_add(count(key));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const ID: &str = "00000000-0000-4000-8000-000000000001";
    const CHILD: &str = "00000000-0000-4000-8000-000000000002";

    #[test]
    fn a_large_table_next_to_text_is_not_taken_for_json() {
        let table = format!("\"name\"{}", ",".repeat(3 << 20));
        assert!(!hf_dataset::fits_json_budget(table.as_bytes()));
        assert_eq!(joined(&["status", &table]), format!("status\n{table}"));
        let secret = Value::from(r#"{"password":"hunter22"}"#).to_string();
        assert!(!joined(&["status", &secret]).contains("hunter22"));
    }

    fn row(session: &str, second: i64, update: Value) -> String {
        let row = json!({
            "timestamp": second,
            "method": "session/update",
            "params": {
                "sessionId": session,
                "update": update,
                "_meta": {"agentTimestampMs": second * 1000 + 5},
            },
        });
        format!("{row}\n")
    }

    fn text(kind: &str, text: &str) -> Value {
        json!({"sessionUpdate": kind, "content": {"type": "text", "text": text}})
    }

    fn started(id: &str, name: &str, input: Value) -> Value {
        json!({"sessionUpdate": "tool_call", "toolCallId": id, "title": "a title",
            "rawInput": input, "_meta": {"x.ai/tool": {"name": name}}})
    }

    fn done(id: &str, status: &str, output: &str, raw: Value) -> Value {
        json!({"sessionUpdate": "tool_call_update", "toolCallId": id, "status": status,
            "content": [{"type": "content", "content": {"type": "text", "text": output}}],
            "rawOutput": raw})
    }

    /// Writes a session directory with every private file that Grok keeps there.
    fn session(root: &Path, project: &str, id: &str, log: &str) -> Result<PathBuf> {
        let dir = root.join("sessions").join(project).join(id);
        fs::create_dir_all(&dir)?;
        for name in [
            "system_prompt.txt",
            "prompt_context.json",
            "chat_history.jsonl",
            "events.jsonl",
        ] {
            fs::write(dir.join(name), "{\"hidden\":\"private\"}\n")?;
        }
        fs::write(
            dir.join("summary.json"),
            json!({
                "info": {"id": id, "cwd": "/work/app"},
                "created_at": "2026-01-02T03:04:05.000000Z",
                "current_model_id": "tiny",
                "generated_title": "Review the change",
                "session_kind": "headless",
                "head_branch": "topic",
                "git_remotes": ["https://bot:hidden@example.com/a.git"],
                "session_summary": "hidden",
            })
            .to_string(),
        )?;
        let path = dir.join("updates.jsonl");
        fs::write(&path, log)?;
        Ok(path)
    }

    #[test]
    fn reads_every_kept_record_and_drops_the_rest() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let start = 1_767_323_046;
        let hook = |kind: &str| {
            json!({"sessionUpdate": kind, "event_name": "pre_tool_use", "message": "hidden",
                "content": {"type": "text", "text": "hidden"},
                "runs": [{"name": "hidden", "status": {"error": "hidden"}}]})
        };
        let updates = [
            hook("hook_execution"),
            text(
                "user_message_chunk",
                "<system-reminder>hidden</system-reminder>\nCheck the tests",
            ),
            hook("hook_annotation"),
            text("agent_thought_chunk", "Look at them first"),
            started(
                "a",
                "run_terminal_command",
                json!({"command": "make test", "description": "Test"}),
            ),
            json!({"sessionUpdate": "tool_call_update", "toolCallId": "a",
                "rawInput": {"command": "make test", "variant": "Bash"}}),
            done(
                "a",
                "completed",
                "1 failed",
                json!({"type": "Bash", "exit_code": 2}),
            ),
            started("b", "read_file", json!({"target_file": "/work/app/a.rs"})),
            done(
                "b",
                "completed",
                "",
                json!({"type": "ReadFile", "FileContent": {"absolute_path": "/x", "content": "fn a"}}),
            ),
            started(
                "c",
                "search_replace",
                json!({"file_path": "a.rs", "old_string": "1", "new_string": "2"}),
            ),
            json!({"sessionUpdate": "tool_call_update", "toolCallId": "c", "status": "completed",
                "content": [{"type": "diff", "path": "a.rs", "oldText": "1\n", "newText": "2\n"}],
                "rawOutput": {"type": "SearchReplace",
                    "EditsApplied": {"tool_output_for_prompt": "Edited"}}}),
            started("d", "grep", json!({"pattern": "x"})),
            done(
                "d",
                "completed",
                "No matches",
                json!({"type": "GrepSearch", "exit_code": 1}),
            ),
            started(
                "e",
                "get_command_or_subagent_output",
                json!({"task_ids": ["t"]}),
            ),
            done("e", "failed", "No such task", Value::Null),
            json!({"sessionUpdate": "subagent_finished", "output": "hidden"}),
            json!({"sessionUpdate": "task_completed", "task_snapshot": {"output": "hidden"}}),
            json!({"sessionUpdate": "something_new", "text": "hidden"}),
            json!({"sessionUpdate": "auto_compact_completed", "summary_preview": "hidden"}),
            text("agent_message_chunk", "Fixed"),
            json!({"sessionUpdate": "turn_completed", "stop_reason": "end_turn", "usage":
                {"inputTokens": 10, "outputTokens": 4, "cachedReadTokens": 6, "reasoningTokens": 3}}),
        ];
        let mut log = String::new();
        for (i, update) in updates.into_iter().enumerate() {
            log += &row(ID, start + i as i64, update);
        }
        // Records copied from another session.
        log += &row(CHILD, start, text("agent_message_chunk", "hidden"));
        let path = session(dir.path(), "%2Fwork%2Fapp", ID, &log)?;
        let adapter = Grok(dir.path().into());
        assert_eq!(adapter.discover()?, std::slice::from_ref(&path));
        let batch = adapter.parse(&path, 0, &[])?;
        assert!(!format!("{batch:?}").contains("hidden"), "{batch:?}");
        let s = &batch.sessions[0].summary;
        assert_eq!(s.id, format!("grok:{ID}"));
        assert_eq!(s.title, "Review the change");
        assert_eq!(s.cwd.as_deref(), Some("/work/app"));
        assert_eq!(s.model.as_deref(), Some("tiny"));
        assert_eq!(s.git_branch.as_deref(), Some("topic"));
        assert_eq!(s.status, SessionStatus::Completed);
        assert_eq!(s.started_at_ms, 1_767_323_045_000);
        assert_eq!(s.ended_at_ms, Some((start + 20) * 1000 + 5));
        assert_eq!((s.tool_call_count, s.error_count), (5, 2));
        assert_eq!((s.reasoning_step_count, s.subagent_count), (1, 0));
        assert_eq!(s.token_usage.input_tokens, 10);
        assert_eq!(s.token_usage.reasoning_tokens, 3);
        let events = &batch.sessions[0].events;
        assert!(
            matches!(&events[0].kind, EventKind::UserPrompt { content } if content == "Check the tests")
        );
        let calls: Vec<_> = events
            .iter()
            .filter_map(|e| match &e.kind {
                EventKind::ToolCall {
                    category,
                    target_path,
                    ..
                } => Some((*category, target_path.as_deref())),
                _ => None,
            })
            .collect();
        assert_eq!(
            calls,
            [
                (ToolCategory::Shell, None),
                (ToolCategory::FileRead, Some("/work/app/a.rs")),
                (ToolCategory::FileEdit, Some("a.rs")),
                (ToolCategory::Search, None),
                (ToolCategory::Other, None),
            ]
        );
        let results: Vec<_> = events
            .iter()
            .filter_map(|e| match &e.kind {
                EventKind::ToolResult {
                    tool_name,
                    output_preview,
                    is_error,
                    diff_preview,
                    ..
                } => Some((
                    tool_name.as_str(),
                    output_preview.as_str(),
                    *is_error,
                    diff_preview.as_deref(),
                )),
                _ => None,
            })
            .collect();
        assert_eq!(
            results,
            [
                ("run_terminal_command", "1 failed", true, None),
                ("read_file", "fn a", false, None),
                ("search_replace", "Edited", false, Some("-1\n+2\n")),
                ("grep", "No matches", false, None),
                ("get_command_or_subagent_output", "No such task", true, None),
            ]
        );
        Ok(())
    }

    #[test]
    fn masks_secrets_everywhere_and_never_reads_other_files() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let key = "xai-hidden0123456789";
        let url = "postgres://app:hidden@db/main";
        let mut log = String::new();
        for update in [
            text("user_message_chunk", &format!("Use {key}")),
            text("agent_thought_chunk", &format!("The key is {key}")),
            started(
                key,
                "run_terminal_command",
                json!({"command": format!("psql {url} -c x"), "env": {"API_KEY": "hidden"}}),
            ),
            done(
                key,
                "completed",
                &format!("Cookie: a=hidden; b=hidden\n{url}"),
                json!({"type": "Bash", "exit_code": 0, "output_for_prompt": key}),
            ),
            started("w", "write", json!({"file_path": key, "content": url})),
            json!({"sessionUpdate": "tool_call_update", "toolCallId": "w", "status": "completed",
                "content": [{"type": "diff", "oldText": url,
                    "newText": "{\"sessionCookie\":\"hidden\",\"sessionCookie\":\"\"}\n{\"ok\":true}"}],
                "rawOutput": {"message": key}}),
            json!({"sessionUpdate": "tool_call_update", "toolCallId": "w", "status": "completed",
                "content": [{"content": {"text": "{\"sessionCookie\":\"hidden\"}"}},
                    {"content": {"text": "Done"}}]}),
            json!({"sessionUpdate": "tool_call_update", "toolCallId": "w", "status": "completed",
                "rawOutput": ["{\"sessionCookie\":\"hidden\"}", "Done"]}),
            json!({"sessionUpdate": "tool_call_update", "toolCallId": "w", "status": "completed",
                "rawOutput": ["-----BEGIN PRIVATE KEY-----\n", ["hidden\n-----END PRIVATE KEY-----"]]}),
            json!({"sessionUpdate": "tool_call_update", "toolCallId": "w", "status": "completed",
                "rawOutput": ["password=\"hidden", "hidden\""]}),
            json!({"sessionUpdate": "tool_call_update", "toolCallId": "w", "status": "completed",
                "rawOutput": ["{\"out\":\"-----BEGIN PRIVATE KEY-----\\nhidden\"}",
                    "{\"out\":\"hidden\"}", "hidden\n-----END PRIVATE KEY-----\n", "Finished"]}),
            text("agent_message_chunk", &format!("Done with {url}")),
        ] {
            log += &row(ID, 1_767_323_046, update);
        }
        let path = session(dir.path(), "p", ID, &log)?;
        fs::write(
            path.with_file_name("summary.json"),
            json!({"info": {"cwd": format!("/work/{key}")}, "generated_title": url,
                "current_model_id": key, "head_branch": key})
            .to_string(),
        )?;
        let batch = Grok(dir.path().into()).parse(&path, 0, &[])?;
        assert_eq!(batch.sessions[0].events.len(), 12);
        assert!(!format!("{batch:?}").contains("hidden"), "{batch:?}");
        assert!(
            format!("{batch:?}").contains("+{\\\"ok\\\":true}"),
            "{batch:?}"
        );
        assert!(format!("{batch:?}").contains("Finished"), "{batch:?}");
        for name in ["chat_history.jsonl", "events.jsonl", "system_prompt.txt"] {
            let other = path.with_file_name(name);
            assert!(other.is_file());
            assert!(Grok(dir.path().into()).parse(&other, 0, &[]).is_err());
        }
        let outside = dir.path().join("x/updates.jsonl");
        fs::create_dir_all(outside.parent().unwrap())?;
        fs::copy(&path, &outside)?;
        let around = dir.path().join("sessions/../x/updates.jsonl");
        assert!(around.is_file());
        assert!(Grok(dir.path().into()).parse(&around, 0, &[]).is_err());
        Ok(())
    }

    #[test]
    fn resumes_after_unfinished_broken_and_oversized_lines() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let first = row(ID, 1_767_323_046, text("user_message_chunk", "one"));
        let next = row(ID, 1_767_323_047, text("agent_message_chunk", "二つ"));
        let path = session(dir.path(), "p", ID, "")?;
        let adapter = Grok(dir.path().into());
        assert!(adapter.parse(&path, 0, &[])?.sessions.is_empty());
        let cut = next.find('二').unwrap() + 1;
        let mut bytes = format!("{first}{{broken}}\n").into_bytes();
        let complete = bytes.len() as u64;
        bytes.extend(&next.as_bytes()[..cut]);
        fs::write(&path, &bytes)?;
        let batch = adapter.parse(&path, 0, &[])?;
        assert_eq!(batch.next_offset, complete);
        assert_eq!(batch.sessions[0].events.len(), 1);
        bytes.extend(&next.as_bytes()[cut..]);
        let huge = "x".repeat(MAX_RECORD as usize);
        bytes.extend(row(ID, 1_767_323_048, text("agent_message_chunk", &huge)).bytes());
        bytes.extend(next.bytes());
        fs::write(&path, &bytes)?;
        let summary = batch.sessions[0].summary.clone();
        let batch = adapter.parse(&path, complete, &[summary])?;
        assert_eq!(batch.next_offset, bytes.len() as u64);
        let events = &batch.sessions[0].events;
        assert_eq!(events.iter().map(|e| e.index).collect::<Vec<_>>(), [1, 2]);
        // An unfinished record is deferred however long it is.
        bytes.extend(huge.bytes().chain(huge.bytes()));
        fs::write(&path, &bytes)?;
        let batch = adapter.parse(&path, 0, &[])?;
        assert_eq!(batch.sessions[0].events.len(), 3);
        assert_eq!(batch.next_offset, (bytes.len() - 2 * huge.len()) as u64);
        Ok(())
    }

    #[test]
    fn records_of_the_wrong_shape_do_no_harm() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let usage = |count: u64| json!({"sessionUpdate": "turn_completed", "usage": {"inputTokens": count}});
        let mut log = String::from("[]\n1\n{\"params\":[]}\n{\"params\":{\"update\":[]}}\n");
        for update in [
            json!({"sessionUpdate": "tool_call", "rawInput": []}),
            // Skipped: small on disk, but large once decoded.
            json!({"sessionUpdate": "tool_call", "rawInput": vec![0; 2_100_000]}),
            json!({"sessionUpdate": "tool_call_update", "status": "completed", "content": {}}),
            text("user_message_chunk", "one"),
            usage(u64::MAX),
            usage(1),
        ] {
            log += &row(ID, 1_767_323_046, update);
        }
        let path = session(dir.path(), "p", ID, &log)?;
        let padded = format!(r#"{{"info":{{"cwd":"/x"}}{}}}"#, " ".repeat(1 << 20));
        for summary in ["[]", "1", "{", r#"{"info":[]}"#, &padded] {
            fs::write(path.with_file_name("summary.json"), summary)?;
            let batch = Grok(dir.path().into()).parse(&path, 0, &[])?;
            assert_eq!(batch.sessions[0].summary.cwd, None);
            assert_eq!(batch.sessions[0].events.len(), 3);
            assert_eq!(batch.sessions[0].summary.token_usage.input_tokens, u64::MAX);
        }
        Ok(())
    }

    #[test]
    fn finds_the_parent_of_a_subagent_in_another_project() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let log = row(CHILD, 1_767_323_046, text("user_message_chunk", "explore"));
        let child = session(dir.path(), "child", CHILD, &log)?;
        let summary = child.with_file_name("summary.json");
        fs::write(&summary, r#"{"session_kind":"subagent"}"#)?;
        let adapter = Grok(dir.path().into());
        let read = || -> Result<SessionSummary> {
            Ok(adapter.parse(&child, 0, &[])?.sessions.remove(0).summary)
        };
        assert_eq!(read()?.parent_session_id, None);
        let parent = session(dir.path(), "parent", ID, "")?;
        let meta = parent.with_file_name("subagents").join(CHILD);
        fs::create_dir_all(&meta)?;
        fs::write(
            meta.join("meta.json"),
            json!({"parent_session_id": ID, "child_session_id": CHILD, "prompt": "hidden"})
                .to_string(),
        )?;
        let found = read()?;
        assert_eq!(found.parent_session_id, Some(format!("grok:{ID}")));
        assert!(!format!("{found:?}").contains("hidden"));
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn follows_no_symbolic_links() -> Result<()> {
        use std::os::unix::fs::symlink;
        let (dir, outside) = (tempfile::tempdir()?, tempfile::tempdir()?);
        let log = row(ID, 1_767_323_046, text("user_message_chunk", "hidden"));
        let target = session(outside.path(), "p", ID, &log)?;
        let adapter = Grok(dir.path().into());
        let sessions = dir.path().join("sessions");
        fs::create_dir_all(sessions.join("real").join(CHILD))?;
        symlink(outside.path().join("sessions/p"), sessions.join("project"))?;
        symlink(target.parent().unwrap(), sessions.join("real").join(ID))?;
        let own = sessions.join("real").join(CHILD).join("updates.jsonl");
        symlink(&target, &own)?;
        assert!(adapter.discover()?.is_empty());
        for path in [
            sessions.join("project").join(ID).join("updates.jsonl"),
            sessions.join("real").join(ID).join("updates.jsonl"),
            own.clone(),
        ] {
            assert!(adapter.parse(&path, 0, &[]).is_err(), "{}", path.display());
        }
        // Linked metadata is ignored, but the session itself still appears.
        fs::remove_file(&own)?;
        fs::write(
            &own,
            row(CHILD, 1_767_323_046, text("user_message_chunk", "mine")),
        )?;
        symlink(
            target.with_file_name("summary.json"),
            own.with_file_name("summary.json"),
        )?;
        let batch = adapter.parse(&own, 0, &[])?;
        assert_eq!(batch.sessions[0].summary.title, "mine");
        assert_eq!(batch.sessions[0].summary.cwd, None);
        // A named pipe would block the reader for ever.
        let pipe = own.with_file_name("summary.json");
        fs::remove_file(&pipe)?;
        assert!(std::process::Command::new("mkfifo")
            .arg(&pipe)
            .status()?
            .success());
        assert_eq!(adapter.parse(&own, 0, &[])?.sessions[0].summary.cwd, None);
        // The same holds when the root itself is a link.
        let root = dir.path().join("linked");
        symlink(outside.path(), &root)?;
        assert!(Grok(root).discover()?.is_empty());
        Ok(())
    }
}
