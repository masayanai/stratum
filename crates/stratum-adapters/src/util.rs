use super::redact;
use anyhow::{ensure, Context, Result};
use serde_json::{Map, Value};
use std::{
    borrow::Cow,
    fs,
    io::BufReader,
    path::{Path, PathBuf},
};
use stratum_types::{
    preview, EventFullPayload, EventKind, HarnessKind, ParsedSession, SessionSummary, SpawnHint,
    ToolCategory, TrajectoryEvent,
};
use time::OffsetDateTime;

pub(crate) fn collect_matching(
    root: &Path,
    matches: &dyn Fn(&Path) -> bool,
) -> Result<Vec<PathBuf>> {
    if !root.exists() {
        return Ok(Vec::new());
    }
    let mut output = Vec::new();
    collect_inner(root, matches, &mut output)?;
    output.sort();
    Ok(output)
}

fn collect_inner(
    path: &Path,
    matches: &dyn Fn(&Path) -> bool,
    output: &mut Vec<PathBuf>,
) -> Result<()> {
    let metadata = fs::symlink_metadata(path)?;
    if metadata.file_type().is_symlink() || redact::is_sensitive(path) {
        return Ok(());
    }
    if metadata.is_file() {
        if matches(path) {
            output.push(path.to_path_buf());
        }
        return Ok(());
    }
    if metadata.is_dir() {
        for entry in fs::read_dir(path)? {
            collect_inner(&entry?.path(), matches, output)?;
        }
    }
    Ok(())
}

pub(crate) fn parse_json(bytes: &[u8]) -> Result<Value> {
    serde_json::from_slice(bytes).map_err(|error| anyhow::anyhow!(redact::text(&error.to_string())))
}

pub(crate) fn read_json(path: &Path) -> Result<Value> {
    ensure!(!redact::is_sensitive(path), "refusing credential file");
    let file = fs::File::open(path).with_context(|| format!("open {}", path.display()))?;
    serde_json::from_reader(BufReader::new(file))
        .map_err(|error| anyhow::anyhow!(redact::text(&error.to_string())))
}

pub(crate) fn string(value: Option<&Value>) -> Option<String> {
    value.and_then(|value| match value {
        Value::String(text) if !text.is_empty() => Some(redact::text(text)),
        Value::Number(number) => Some(number.to_string()),
        _ => None,
    })
}

pub(crate) fn field<'a>(value: &'a Value, names: &[&str]) -> Option<&'a Value> {
    let object = value.as_object()?;
    names.iter().find_map(|name| object.get(*name))
}

pub(crate) fn nested<'a>(value: &'a Value, path: &[&str]) -> Option<&'a Value> {
    path.iter().try_fold(value, |value, key| value.get(*key))
}

pub(crate) fn timestamp(value: Option<&Value>) -> Option<i64> {
    match value? {
        Value::Number(number) => number.as_i64(),
        Value::String(text) => text.parse::<i64>().ok().or_else(|| iso_timestamp(text)),
        _ => None,
    }
}

pub(crate) fn iso_timestamp(text: &str) -> Option<i64> {
    OffsetDateTime::parse(text, &time::format_description::well_known::Rfc3339)
        .ok()
        .map(|time| time.unix_timestamp_nanos() / 1_000_000)
        .and_then(|value| value.try_into().ok())
}

pub(crate) fn content_text(value: Option<&Value>) -> String {
    fn collect(value: &Value, open_key: &mut bool, output: &mut Vec<String>) {
        match value {
            Value::String(text) if !text.is_empty() => {
                let rest = redact::rest_of_key(text, open_key);
                output.push(redact::text(rest.as_deref().unwrap_or(text)));
            }
            Value::Array(items) => items
                .iter()
                .for_each(|item| collect(item, open_key, output)),
            Value::Object(object) => {
                for key in ["text", "content", "output", "thinking", "message"] {
                    if let Some(value) = object.get(key) {
                        collect(value, open_key, output);
                        return;
                    }
                }
            }
            _ => {}
        }
    }
    let mut parts = Vec::new();
    if let Some(value) = value {
        collect(value, &mut false, &mut parts);
    }
    if parts.len() == 1 {
        parts.pop().unwrap()
    } else {
        parts.join("\n")
    }
}

pub(crate) fn json_text(value: Option<&Value>) -> String {
    match value {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(text)) => redact::text(text),
        Some(value) => {
            let mut value = value.clone();
            redact::value(&mut value);
            serde_json::to_string(&value).unwrap_or_default()
        }
    }
}

pub(crate) fn tool_category(name: &str) -> ToolCategory {
    let name = name.to_ascii_lowercase();
    // Match spawning tools exactly. Harnesses also name tools that report back
    // from, wait for or stop a subagent. An MCP tool named only `task` or `agent`
    // may do anything.
    let tool = match name.rsplit_once("__") {
        Some((_, tool)) if !matches!(tool, "agent" | "task" | "delegate") => tool,
        _ => &name,
    };
    if matches!(
        tool,
        "agent"
            | "task"
            | "delegate"
            | "spawn_agent"
            | "spawn_subagent"
            | "subagent"
            | "subagent_fork"
            | "subagent_spawn"
            | "run_subagent"
            | "runsubagent"
    ) {
        ToolCategory::Subagent
    } else if matches!(name.as_str(), "exec" | "run" | "execute" | "terminal")
        || name.contains("command")
        || name.contains("bash")
        || name.contains("shell")
    {
        ToolCategory::Shell
    } else if name.contains("edit")
        || name.contains("write")
        || name.contains("patch")
        || name.contains("str_replace")
    {
        ToolCategory::FileEdit
    } else if name.contains("read") || name.contains("open") || name.contains("view") {
        ToolCategory::FileRead
    } else if name.contains("web") || name.contains("fetch") || name.contains("browser") {
        ToolCategory::Web
    } else if name.contains("search")
        || name.contains("grep")
        || name.contains("find")
        || name.contains("glob")
    {
        ToolCategory::Search
    } else {
        ToolCategory::Other
    }
}

pub(crate) fn tool_call(call_id: String, name: String, arguments: Option<&Value>) -> EventKind {
    let empty = Value::Object(Map::new());
    let arguments = arguments.unwrap_or(&empty);
    let arguments_preview = json_text(Some(arguments));
    let command_value = field(arguments, &["command", "cmd"]);
    let command = string(command_value);
    let target_path = string(field(
        arguments,
        &["path", "file_path", "filePath", "filename", "target_path"],
    ));
    let category = tool_category(&name);
    let spawn_hint = if category == ToolCategory::Shell {
        SpawnHint::from_shell(command.as_deref(), arguments, None).map(|mut hint| {
            for field in [&mut hint.native_id, &mut hint.cwd, &mut hint.model]
                .into_iter()
                .flatten()
            {
                *field = redact::text(field);
            }
            hint
        })
    } else {
        None
    };
    EventKind::ToolCall {
        call_id: redact::text(&call_id),
        category,
        tool_name: redact::text(&name),
        arguments_preview,
        command,
        target_path,
        spawn_hint,
    }
}

// Borrow plain output until tool_result redacts it. Structured content still
// needs per-block redaction before joining, including nested JSON strings.
pub(crate) fn tool_output(value: Option<&Value>) -> Cow<'_, str> {
    match value {
        Some(Value::String(text)) => Cow::Borrowed(text),
        _ => Cow::Owned(content_text(value)),
    }
}

pub(crate) fn tool_result(
    call_id: String,
    tool_name: String,
    output: impl AsRef<str>,
    is_error: bool,
    exit_code: Option<i32>,
    diff: Option<String>,
) -> EventKind {
    let output = redact::text(output.as_ref());
    EventKind::ToolResult {
        call_id: redact::text(&call_id),
        tool_name: redact::text(&tool_name),
        is_error: is_error || exit_code.is_some_and(|code| code != 0),
        exit_code,
        output_byte_len: output.len(),
        has_more: false,
        output_preview: output,
        diff_preview: diff.map(|diff| redact::text(&diff)),
    }
}

pub(crate) fn touch(
    summary: &mut SessionSummary,
    timestamp_ms: Option<i64>,
    duration_ms: Option<i64>,
) {
    if let Some(timestamp_ms) = timestamp_ms {
        if summary.started_at_ms == 0 || timestamp_ms < summary.started_at_ms {
            summary.started_at_ms = timestamp_ms;
        }
        let end = timestamp_ms.saturating_add(duration_ms.unwrap_or(0).max(0));
        let end = summary.ended_at_ms.unwrap_or(end).max(end);
        summary.ended_at_ms = Some(end);
        summary.duration_ms = Some(end.saturating_sub(summary.started_at_ms));
    }
}

fn counts_as_spawn(kind: &EventKind) -> bool {
    matches!(kind, EventKind::ToolCall { call_id, category, spawn_hint, .. }
        if !call_id.trim().is_empty() && (*category == ToolCategory::Subagent || spawn_hint.is_some()))
}

// Transfer the original allocation to the lazy payload. Only copy a preview,
// even for multi-megabyte tool outputs.
fn take_full_text(text: &mut String) -> String {
    let short = preview(text);
    std::mem::replace(text, short)
}

pub(crate) fn push(
    session: &mut ParsedSession,
    mut kind: EventKind,
    timestamp_ms: Option<i64>,
    duration_ms: Option<i64>,
    raw: Option<Value>,
) -> u32 {
    sanitize_kind(&mut kind);
    let summary = &mut session.summary;
    let index = summary.step_count;
    let mut turn_index = session.events.last().map_or(0, |event| event.turn_index);
    touch(summary, timestamp_ms, duration_ms);
    match &kind {
        EventKind::Reasoning { .. } => summary.reasoning_step_count += 1,
        EventKind::ToolCall { .. } => {
            summary.tool_call_count += 1;
            summary.subagent_count += u32::from(counts_as_spawn(&kind));
        }
        EventKind::ToolResult { is_error: true, .. } => summary.error_count += 1,
        // A DSH child record confirms the preceding call, not a second spawn.
        EventKind::SubagentSpawn { link } => {
            let counted = session
                .events
                .get(link.parent_event_index as usize)
                .is_some_and(|call| counts_as_spawn(&call.kind));
            summary.subagent_count += u32::from(!counted);
        }
        EventKind::UserPrompt { content } => {
            turn_index += 1;
            if summary.title == summary.native_id && !content.trim().is_empty() {
                summary.title = content
                    .trim()
                    .lines()
                    .next()
                    .unwrap_or_default()
                    .chars()
                    .take(120)
                    .collect();
            }
        }
        _ => {}
    }
    // For normalized-only records the index fills tool payloads from the event.
    if let Some(mut raw) = raw {
        redact::value(&mut raw);
        let mut payload = EventFullPayload {
            session_id: summary.id.clone(),
            event_index: index,
            raw: Some(raw),
            ..Default::default()
        };
        // Keep one normalized full copy alongside the original raw record.
        // The event itself only needs the same bounded preview the index serves.
        match &mut kind {
            EventKind::ToolCall {
                arguments_preview, ..
            } => payload.arguments = Some(take_full_text(arguments_preview)),
            EventKind::ToolResult {
                output_preview,
                diff_preview,
                has_more,
                output_byte_len,
                ..
            } => {
                *output_byte_len = (*output_byte_len).max(output_preview.len());
                payload.output = Some(take_full_text(output_preview));
                *has_more |= *output_byte_len > output_preview.len();
                if let Some(diff) = diff_preview {
                    let len = diff.len();
                    payload.diff = Some(take_full_text(diff));
                    *has_more |= len > diff.len();
                }
            }
            _ => {}
        }
        session.payloads.push(payload);
    }
    summary.step_count += 1;
    session.events.push(TrajectoryEvent {
        id: format!("{}:{index}", summary.id),
        index,
        turn_index,
        timestamp_ms,
        duration_ms,
        kind,
    });
    index
}

fn sanitize_kind(kind: &mut EventKind) {
    match kind {
        EventKind::UserPrompt { content }
        | EventKind::AssistantOutput { content }
        | EventKind::Reasoning { content, .. } => *content = redact::text(content),
        // The shared constructors sanitize tool fields before hints or payloads are derived.
        EventKind::ToolCall { .. } | EventKind::ToolResult { .. } => {}
        EventKind::SubagentSpawn { link } => {
            link.evidence_reason = redact::text(&link.evidence_reason);
        }
        EventKind::SystemOrState { label, detail } => {
            *label = redact::text(label);
            *detail = redact::text(detail);
        }
    }
}

pub(crate) fn finish(session: &mut ParsedSession) {
    session.summary.title = redact::text(session.summary.title.trim());
    session.summary.cwd = session.summary.cwd.take().map(|cwd| redact::text(&cwd));
    session.summary.model = session
        .summary
        .model
        .take()
        .map(|model| redact::text(&model));
    session.summary.provider = session
        .summary
        .provider
        .take()
        .map(|provider| redact::text(&provider));
    session.summary.duration_ms = session
        .summary
        .ended_at_ms
        .map(|end| end.saturating_sub(session.summary.started_at_ms));
}

pub(crate) fn new_session(
    harness: HarnessKind,
    native_id: impl Into<String>,
    source_path: &Path,
) -> ParsedSession {
    ParsedSession::new(SessionSummary::new(
        harness,
        redact::text(&native_id.into()),
        source_path.to_string_lossy(),
    ))
}
