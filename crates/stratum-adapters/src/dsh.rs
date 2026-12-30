use crate::{
    hf_dataset::{
        fits_json_budget, scrub_dates, valid_date, PayloadBudget, MAX_DECODED_BYTES, MAX_EVENTS,
        MAX_ID_BYTES, MAX_RECORDS, MAX_RECORD_BYTES,
    },
    redact, util,
};
use anyhow::{ensure, Context, Result};
use serde_json::Value;
use std::{
    collections::{HashMap, HashSet},
    fs::File,
    io::{BufRead, BufReader, ErrorKind, Read},
    path::{Path, PathBuf},
};
use stratum_types::{
    EventKind, HarnessAdapter, HarnessKind, LineageEdge, ParseBatch, Relation, SessionStatus,
};

pub struct DeepSeekHarnessAdapter;

#[derive(Clone)]
struct ToolCallMetadata {
    name: String,
    index: u32,
    delegation: bool,
}

impl HarnessAdapter for DeepSeekHarnessAdapter {
    fn harness(&self) -> HarnessKind {
        HarnessKind::DeepseekHarness
    }

    fn discover(&self) -> Result<Vec<PathBuf>> {
        let Some(root) = stratum_types::home_dir().map(|home| home.join(".dsh/sessions")) else {
            return Ok(Vec::new());
        };
        util::collect_matching(&root, &|path| {
            path.file_name()
                .is_some_and(|name| name == "session.v3.jsonl.zstd")
        })
    }

    fn parse(
        &self,
        path: &Path,
        offset: u64,
        _previous: &[stratum_types::SessionSummary],
    ) -> Result<ParseBatch> {
        ensure!(offset == 0, "DSH zstd streams restart at byte zero");
        ensure!(
            path.file_name()
                .is_some_and(|name| name == "session.v3.jsonl.zstd"),
            "not a DSH v3 session"
        );
        parse_file(path)
            .map(|session| ParseBatch {
                sessions: vec![session],
                next_offset: 0,
            })
            .map_err(|error| anyhow::anyhow!(redact::text(&error.to_string())))
    }
}

fn parse_file(path: &Path) -> Result<stratum_types::ParsedSession> {
    let file = File::open(path).with_context(|| format!("open {}", path.display()))?;
    let mut decoder = zstd::stream::read::Decoder::new(file).context("open DSH zstd stream")?;
    decoder.window_log_max(MAX_DECODED_BYTES.ilog2())?;
    let mut input = BufReader::with_capacity(64 * 1024, decoder);
    let fallback_id = path
        .parent()
        .and_then(Path::file_name)
        .unwrap_or_default()
        .to_string_lossy()
        .into_owned();
    let mut session = util::new_session(HarnessKind::DeepseekHarness, fallback_id, path);
    let mut calls = HashMap::<String, ToolCallMetadata>::new();
    let mut spawned = HashSet::<String>::new();
    let mut position = 0;
    let mut decoded = 0;
    let mut payloads = PayloadBudget::default();
    let mut line = Vec::new();
    loop {
        // Keep slice decoding for multi-MiB tool outputs. If the previous
        // object was incomplete, double the buffered prefix before retrying
        // so a pretty-printed object is never reparsed once per line.
        let target = (line.len() * 2).min(MAX_RECORD_BYTES).max(line.len() + 1);
        let mut eof = false;
        while line.len() < target {
            let remaining = (MAX_DECODED_BYTES - decoded).min(MAX_RECORD_BYTES - line.len());
            let before = line.len();
            let result = input
                .by_ref()
                .take(remaining as u64 + 1)
                .read_until(b'\n', &mut line);
            let added = line.len() - before;
            ensure!(
                added <= remaining,
                "DSH decoded byte or record limit exceeded"
            );
            decoded += added;
            match result {
                Ok(0) => eof = true,
                Err(error) if error.kind() == ErrorKind::UnexpectedEof => eof = true,
                Err(error) => return Err(error.into()),
                Ok(_) => continue,
            }
            break;
        }
        ensure!(fits_json_budget(&line), "DSH JSON structure limit exceeded");
        let mut records = serde_json::Deserializer::from_slice(&line).into_iter::<Value>();
        for record in records.by_ref() {
            let mut record = match record {
                Ok(record) => record,
                Err(error) if error.is_eof() => break,
                Err(error) => {
                    return Err(error).with_context(|| format!("parse DSH record {}", position + 1))
                }
            };
            ensure!(position < MAX_RECORDS, "DSH record count limit exceeded");
            if position == 0 {
                parse_header(&record, &mut session)?;
                ensure!(
                    session.summary.id.len() <= MAX_ID_BYTES,
                    "DSH session ID too long"
                );
            } else {
                scrub_dates(&mut record, &["time"]);
                let data = record.get("data").unwrap_or(&record);
                let stream = data
                    .get("stream")
                    .and_then(Value::as_array)
                    .map_or(0, Vec::len);
                ensure!(
                    session.events.len() + stream <= MAX_EVENTS,
                    "DSH event limit exceeded"
                );
                if record["type"] == "tool/call" {
                    ensure!(
                        data.get("name")
                            .and_then(Value::as_str)
                            .is_none_or(|name| name.len() <= MAX_ID_BYTES),
                        "DSH tool name too long"
                    );
                }
                let before = session.payloads.len();
                parse_record(&record, &mut session, &mut calls, &mut spawned);
                ensure!(
                    session
                        .summary
                        .model
                        .as_ref()
                        .is_none_or(|name| name.len() <= MAX_ID_BYTES),
                    "DSH model name too long"
                );
                payloads.add(&session.payloads[before..])?;
                ensure!(
                    session.events.len() <= MAX_EVENTS,
                    "DSH event limit exceeded"
                );
            }
            position += 1;
        }
        if eof {
            break;
        }
        line.drain(..records.byte_offset());
    }
    ensure!(position > 0, "empty DSH session");
    util::finish(&mut session);
    Ok(session)
}

fn parse_header(header: &Value, session: &mut stratum_types::ParsedSession) -> Result<()> {
    ensure!(
        header.get("type").and_then(Value::as_str) == Some("session"),
        "missing DSH session header"
    );
    let data = header.get("data").unwrap_or(header);
    if let Some(id) = util::string(data.get("id")) {
        session.summary.native_id = id.clone();
        session.summary.id = format!("dsh:{id}");
        session.summary.title = id;
    }
    session.summary.cwd = util::string(data.get("cwd"));
    session.summary.started_at_ms = util::timestamp(data.get("createdAt"))
        .filter(|&ms| valid_date(ms))
        .unwrap_or(0);
    session.summary.parent_session_id = ["parentSessionId", "parent_session_id", "parentId"]
        .into_iter()
        .find_map(|key| util::string(data.get(key)))
        .map(|id| {
            if id.starts_with("dsh:") {
                id
            } else {
                format!("dsh:{id}")
            }
        });
    if let Some(version) = data.get("version").and_then(Value::as_u64) {
        ensure!(version == 3, "unsupported DSH session version {version}");
    }
    Ok(())
}

fn parse_record(
    record: &Value,
    session: &mut stratum_types::ParsedSession,
    calls: &mut HashMap<String, ToolCallMetadata>,
    spawned: &mut HashSet<String>,
) {
    let kind = record
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let data = record.get("data").unwrap_or(record);
    let timestamp = util::timestamp(record.get("time")).filter(|&ms| valid_date(ms));
    match kind {
        "user/message" => {
            let message = data.get("message").unwrap_or(data);
            let content =
                util::content_text(message.get("content").or_else(|| message.get("text")));
            if !content.is_empty() {
                let index = util::push(
                    session,
                    EventKind::UserPrompt { content },
                    timestamp,
                    None,
                    Some(record.clone()),
                );
                stamp(session, index, record);
            }
        }
        "system/message" => {
            let message = data.get("message").unwrap_or(data);
            let index = util::push(
                session,
                EventKind::SystemOrState {
                    label: "system".into(),
                    detail: util::content_text(
                        message.get("content").or_else(|| message.get("text")),
                    ),
                },
                timestamp,
                None,
                Some(record.clone()),
            );
            stamp(session, index, record);
        }
        "assistant/message" => parse_assistant(record, data, timestamp, session),
        "tool/call" => {
            let call_id = util::string(data.get("callId").or_else(|| data.get("call_id")))
                .map(|id| id.trim().to_owned())
                .filter(|id| !id.is_empty())
                .unwrap_or_default();
            let name = util::string(data.get("name")).unwrap_or_else(|| "tool".into());
            let arguments = normalized_arguments(data.get("arguments"));
            let kind = util::tool_call(call_id.clone(), name.clone(), arguments.as_ref());
            // Foreign shell calls are resolved against real child sessions by core lineage.
            let delegation = is_subagent_tool(&name)
                || matches!(
                    &kind,
                    EventKind::ToolCall {
                        spawn_hint: Some(stratum_types::SpawnHint {
                            harness: HarnessKind::DeepseekHarness,
                            ..
                        }),
                        ..
                    }
                );
            let index = util::push(session, kind, timestamp, None, Some(record.clone()));
            stamp(session, index, record);
            if !call_id.is_empty() {
                calls.insert(
                    call_id.clone(),
                    ToolCallMetadata {
                        name: name.clone(),
                        index,
                        delegation,
                    },
                );
            }
            if delegation {
                if let Some(child) = explicit_child_id(data) {
                    push_spawn(session, record, index, &name, &child, timestamp, spawned);
                }
            }
        }
        "tool/result" => {
            let message = data.get("message").unwrap_or(data);
            let call_id = util::nested(message, &["source", "callId"])
                .or_else(|| message.get("callId"))
                .or_else(|| data.get("callId"))
                .and_then(|value| util::string(Some(value)))
                .map(|id| id.trim().to_owned())
                .filter(|id| !id.is_empty())
                .unwrap_or_default();
            let call = if call_id.is_empty() {
                None
            } else {
                calls.get(&call_id).cloned()
            };
            let (name, call_index, delegation) = call.map_or_else(
                || {
                    (
                        util::string(message.get("toolName").or_else(|| message.get("name")))
                            .unwrap_or_else(|| "tool".into()),
                        0,
                        false,
                    )
                },
                |call| (call.name, call.index, call.delegation),
            );
            let mut output =
                util::tool_output(message.get("content").or_else(|| message.get("text")));
            if output.is_empty() {
                output = util::tool_output(data.get("output"));
            }
            let is_error = data
                .get("error")
                .is_some_and(|error| !(error.is_null() || error == &Value::Bool(false)))
                || message
                    .get("isError")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
            let exit_code = util::nested(data, &["meta", "exitCode"])
                .or_else(|| util::nested(message, &["meta", "exitCode"]))
                .and_then(Value::as_i64)
                .and_then(|value| i32::try_from(value).ok());
            let child = if delegation {
                explicit_child_id(data)
                    .or_else(|| explicit_child_id(message))
                    .or_else(|| {
                        util::parse_json(redact::text(&output).as_bytes())
                            .ok()
                            .and_then(|value| output_child_id(&value))
                    })
            } else {
                None
            };
            let index = util::push(
                session,
                util::tool_result(call_id, name.clone(), output, is_error, exit_code, None),
                timestamp,
                None,
                Some(record.clone()),
            );
            stamp(session, index, record);
            if let Some(child) = child.filter(|child| child != &session.summary.native_id) {
                push_spawn(
                    session, record, call_index, &name, &child, timestamp, spawned,
                );
            }
        }
        "session/title" => {
            if let Some(title) = util::string(data.get("title").or_else(|| data.get("text"))) {
                session.summary.title = title;
            }
        }
        "model/selection" => {
            session.summary.model = util::string(data.get("model").or_else(|| data.get("modelId")))
                .or(session.summary.model.take());
            session.summary.provider =
                util::string(data.get("provider").or_else(|| data.get("providerId")))
                    .or(session.summary.provider.take());
            let index = util::push(
                session,
                EventKind::SystemOrState {
                    label: kind.into(),
                    detail: session.summary.model.clone().unwrap_or_default(),
                },
                timestamp,
                None,
                Some(record.clone()),
            );
            stamp(session, index, record);
        }
        "session/end" => session.summary.status = SessionStatus::Completed,
        "session/error" => {
            session.summary.status = SessionStatus::Failed;
            let index = util::push(
                session,
                EventKind::SystemOrState {
                    label: kind.into(),
                    detail: util::json_text(data.get("error")),
                },
                timestamp,
                None,
                Some(record.clone()),
            );
            stamp(session, index, record);
        }
        "approval/asked"
        | "approval/decided"
        | "approval/policy"
        | "llm/retry"
        | "agent/inbox/spliced" => {
            let index = util::push(
                session,
                EventKind::SystemOrState {
                    label: kind.into(),
                    detail: util::content_text(
                        data.get("message").or_else(|| data.get("description")),
                    ),
                },
                timestamp,
                None,
                Some(record.clone()),
            );
            stamp(session, index, record);
        }
        _ => {}
    }
}

fn parse_assistant(
    record: &Value,
    data: &Value,
    timestamp: Option<i64>,
    session: &mut stratum_types::ParsedSession,
) {
    if let Some(usage) = data.get("usage") {
        let tokens = &mut session.summary.token_usage;
        tokens.input_tokens += usage
            .get("input")
            .or_else(|| usage.get("input_tokens"))
            .and_then(Value::as_u64)
            .unwrap_or(0);
        tokens.output_tokens += usage
            .get("output")
            .or_else(|| usage.get("output_tokens"))
            .and_then(Value::as_u64)
            .unwrap_or(0);
        tokens.reasoning_tokens += usage
            .get("reasoning")
            .or_else(|| usage.get("reasoning_tokens"))
            .and_then(Value::as_u64)
            .unwrap_or(0);
        tokens.cached_tokens += usage
            .get("cacheRead")
            .or_else(|| usage.get("cached_tokens"))
            .and_then(Value::as_u64)
            .unwrap_or(0);
        if let Some(cost) = usage.get("cost").and_then(Value::as_f64) {
            tokens.cost_usd = Some(tokens.cost_usd.unwrap_or(0.0) + cost);
        }
    }
    let message = data.get("message").unwrap_or(data);
    if let Some(model) = util::string(message.get("model")) {
        session.summary.model = Some(model);
    }
    let mut emitted_text = false;
    if let Some(stream) = data.get("stream").and_then(Value::as_array) {
        for item in stream {
            let stream_kind = item.get("type").and_then(Value::as_str).unwrap_or("chunk");
            let content = stream_text(item);
            if content.is_empty() && matches!(stream_kind, "reasoning-chunks" | "text-chunks") {
                continue;
            }
            emitted_text |= stream_kind == "text-chunks";
            let event_kind = match stream_kind {
                "reasoning-chunks" => EventKind::Reasoning {
                    content,
                    summary: None,
                    phase: None,
                    token_count: None,
                },
                "text-chunks" => EventKind::AssistantOutput { content },
                "tool-call-chunks" => EventKind::SystemOrState {
                    label: "assistant/tool-call-chunks".into(),
                    detail: content,
                },
                _ => EventKind::SystemOrState {
                    label: format!("assistant/{stream_kind}"),
                    detail: content,
                },
            };
            // Preserve the stream shape needed to restore clipped previews.
            let raw = if stream.len() == 1 {
                record.clone()
            } else {
                serde_json::json!({
                    "type":"assistant/message","seq":record["seq"].as_u64(),
                    "time":timestamp,"data":{"turn":data["turn"].as_u64(),"stream":[item]}
                })
            };
            let index = util::push(session, event_kind, timestamp, None, Some(raw));
            stamp(session, index, record);
        }
    }
    if !emitted_text {
        let content = util::content_text(message.get("content"));
        if !content.is_empty() {
            let index = util::push(
                session,
                EventKind::AssistantOutput { content },
                timestamp,
                None,
                Some(record.clone()),
            );
            stamp(session, index, record);
        }
    }
}

pub(crate) fn stream_text(item: &Value) -> String {
    let value = item.get("chunks").or_else(|| {
        item.get("text")
            .or_else(|| item.get("content").or_else(|| item.get("arguments")))
    });
    let content = util::content_text(value);
    if content.is_empty() && item.get("type").and_then(Value::as_str) == Some("tool-call-chunks") {
        util::json_text(value)
    } else {
        content
    }
}

fn stamp(session: &mut stratum_types::ParsedSession, index: u32, record: &Value) {
    if let Some(event) = session.events.get_mut(index as usize) {
        // Append parsing is disabled, so the vector index is the absolute event index.
        if let Some(seq) = record.get("seq").and_then(Value::as_u64) {
            event.id = format!("{}:{seq}:{index}", session.summary.id);
        }
        event.turn_index = record
            .get("data")
            .and_then(|data| data.get("turn"))
            .and_then(Value::as_u64)
            .and_then(|turn| u32::try_from(turn).ok())
            .unwrap_or(event.turn_index);
    }
}

fn normalized_arguments(arguments: Option<&Value>) -> Option<Value> {
    match arguments {
        Some(Value::String(encoded)) => util::parse_json(encoded.as_bytes())
            .ok()
            .or_else(|| arguments.cloned()),
        _ => arguments.cloned(),
    }
}

fn is_subagent_tool(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    // Tools that poll, message or stop a subagent do not start one.
    util::tool_category(&name) == stratum_types::ToolCategory::Subagent
        || matches!(
            name.as_str(),
            "spawn" | "delegate_task" | "delegate_subagent"
        )
}

fn explicit_child_id(value: &Value) -> Option<String> {
    let object = value.as_object()?;
    for key in ["childSessionId", "child_session_id", "childSessionID"] {
        if let Some(id) = object
            .get(key)
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty())
        {
            return Some(redact::text(id));
        }
    }
    object
        .get("meta")
        .or_else(|| object.get("metadata"))
        .and_then(explicit_child_id)
}

fn output_child_id(value: &Value) -> Option<String> {
    match value {
        Value::Object(object) => {
            if let Some(id) = explicit_child_id(value) {
                return Some(id);
            }
            for key in ["sessionId", "session_id"] {
                if let Some(id) = object
                    .get(key)
                    .and_then(Value::as_str)
                    .filter(|id| !id.is_empty())
                {
                    return Some(redact::text(id));
                }
            }
            object.values().find_map(output_child_id)
        }
        Value::Array(items) => items.iter().find_map(output_child_id),
        _ => None,
    }
}

fn push_spawn(
    session: &mut stratum_types::ParsedSession,
    record: &Value,
    parent_event_index: u32,
    tool_name: &str,
    child: &str,
    timestamp: Option<i64>,
    spawned: &mut HashSet<String>,
) {
    if !spawned.insert(child.to_owned()) {
        return;
    }
    let child_session_id = if child.starts_with("dsh:") {
        child.to_owned()
    } else {
        format!("dsh:{child}")
    };
    let relation = if is_subagent_tool(tool_name) {
        Relation::NativeSubagent
    } else {
        Relation::CrossHarnessHeadless
    };
    let index = util::push(
        session,
        EventKind::SubagentSpawn {
            link: LineageEdge {
                parent_session_id: session.summary.id.clone(),
                parent_event_index,
                child_session_id,
                relation,
                confidence: 1.0,
                evidence_reason: "Explicit child session ID captured in the DSH tool record".into(),
            },
        },
        timestamp,
        None,
        Some(record.clone()),
    );
    stamp(session, index, record);
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::{fs, io::Cursor};

    fn source() -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/dsh/session.v3.jsonl")
    }

    fn compressed_fixture() -> (tempfile::TempDir, PathBuf) {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("session.v3.jsonl.zstd");
        let bytes = fs::read(source()).unwrap();
        let compressed = zstd::stream::encode_all(Cursor::new(bytes), 3).unwrap();
        fs::write(&path, compressed).unwrap();
        (directory, path)
    }

    fn compressed_records(records: &[Value]) -> (tempfile::TempDir, PathBuf) {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("session.v3.jsonl.zstd");
        let bytes = records
            .iter()
            .map(|record| serde_json::to_string(record).unwrap())
            .collect::<Vec<_>>()
            .join("\n");
        let compressed = zstd::stream::encode_all(Cursor::new(bytes), 3).unwrap();
        fs::write(&path, compressed).unwrap();
        (directory, path)
    }

    #[test]
    fn streams_seq_time_chunks_and_source_call_linkage() {
        let (_directory, path) = compressed_fixture();
        let batch = DeepSeekHarnessAdapter.parse(&path, 0, &[]).unwrap();
        let session = &batch.sessions[0];
        assert_eq!(session.summary.id, "dsh:dsh-fixture");
        assert_eq!(session.summary.cwd.as_deref(), Some("/work/example"));
        assert_eq!(session.summary.started_at_ms, 1_767_225_600_000);
        assert_eq!(session.summary.reasoning_step_count, 1);
        assert_eq!(session.summary.tool_call_count, 1);
        assert!(session
            .events
            .iter()
            .any(|event| event.id.starts_with("dsh:dsh-fixture:2:")
                && event.timestamp_ms == Some(1_767_225_600_002)
                && matches!(event.kind, EventKind::Reasoning { .. })));
        assert!(session.events.iter().any(|event| matches!(&event.kind, EventKind::SystemOrState { label, detail } if label == "assistant/tool-call-chunks" && detail.contains("child-fixture"))));
        assert!(session.events.iter().any(|event| matches!(&event.kind, EventKind::ToolResult { call_id, output_preview, .. } if call_id == "call-dsh-1" && output_preview.contains("child-fixture"))));
        assert_eq!(session.summary.token_usage.reasoning_tokens, 3);
        let serialized =
            serde_json::to_string(&(&session.summary, &session.events, &session.payloads)).unwrap();
        assert!(!serialized.contains("sk-fixture123456"));
    }

    #[test]
    fn creates_exact_spawn_only_from_explicit_child_id() {
        let (_directory, path) = compressed_fixture();
        let batch = DeepSeekHarnessAdapter.parse(&path, 0, &[]).unwrap();
        let session = &batch.sessions[0];
        assert_eq!(
            session.summary.parent_session_id, None,
            "delegationDepth is not parentage"
        );
        let spawn = session
            .events
            .iter()
            .find_map(|event| match &event.kind {
                EventKind::SubagentSpawn { link } => Some(link),
                _ => None,
            })
            .unwrap();
        assert_eq!(session.summary.subagent_count, 1);
        assert_eq!(spawn.child_session_id, "dsh:child-fixture");
        assert_eq!(spawn.confidence, 1.0);
        let call_index = session.events.iter().find(|event| matches!(&event.kind, EventKind::ToolCall { call_id, .. } if call_id == "call-dsh-1")).unwrap().index;
        assert_eq!(spawn.parent_event_index, call_index);
        assert_eq!(spawn.relation, Relation::CrossHarnessHeadless);
    }

    #[test]
    fn foreign_shell_invocations_never_create_dsh_children() {
        for command in ["claude -p --session-id child", "codex exec --session child"] {
            let (_directory, path) = compressed_records(&[
                json!({"type":"session","id":"parent","version":3}),
                json!({"type":"tool/call","data":{"callId":"shell","name":"bash","childSessionId":"child","arguments":{"command":command}}}),
                json!({"type":"tool/result","data":{"message":{"source":{"callId":"shell"},"content":"{\"session_id\":\"child\"}"}}}),
            ]);
            let batch = DeepSeekHarnessAdapter.parse(&path, 0, &[]).unwrap();
            let session = &batch.sessions[0];
            assert!(
                matches!(&session.events[0].kind, EventKind::ToolCall {spawn_hint: Some(hint), ..} if hint.harness != HarnessKind::DeepseekHarness)
            );
            assert!(!session
                .events
                .iter()
                .any(|e| matches!(e.kind, EventKind::SubagentSpawn { .. })));
        }
    }

    #[test]
    fn ignores_child_ids_from_unrelated_and_unmatched_results() {
        let (_directory, path) = compressed_records(&[
            json!({"type":"session","id":"parent","version":3}),
            json!({"type":"tool/call","data":{"callId":"read-call","name":"read","childSessionId":"unrelated-call","arguments":{"path":"notes.txt"}}}),
            json!({"type":"tool/result","data":{"childSessionId":"unrelated-metadata","message":{"source":{"callId":"read-call"},"content":"{\"session_id\":\"unrelated\"}"}}}),
            json!({"type":"tool/result","data":{"childSessionId":"orphan-metadata","message":{"source":{"callId":"missing-call"},"name":"subagent","content":"{\"session_id\":\"orphan-output\"}"}}}),
        ]);
        let batch = DeepSeekHarnessAdapter.parse(&path, 0, &[]).unwrap();
        let session = &batch.sessions[0];
        assert_eq!(session.summary.subagent_count, 0);
        assert!(!session
            .events
            .iter()
            .any(|event| matches!(&event.kind, EventKind::SubagentSpawn { .. })));
    }

    #[test]
    fn does_not_match_subagent_results_with_missing_or_blank_call_ids() {
        let (_directory, path) = compressed_records(&[
            json!({"type":"session","id":"parent","version":3}),
            json!({"type":"tool/call","data":{"name":"subagent","arguments":{}}}),
            json!({"type":"tool/result","data":{"message":{"name":"read","content":"{\"session_id\":\"missing-id-child\"}"}}}),
            json!({"type":"tool/call","data":{"callId":"   ","name":"subagent","arguments":{}}}),
            json!({"type":"tool/result","data":{"message":{"source":{"callId":"\t"},"name":"read","content":"{\"session_id\":\"blank-id-child\"}"}}}),
        ]);
        let batch = DeepSeekHarnessAdapter.parse(&path, 0, &[]).unwrap();
        let session = &batch.sessions[0];
        assert_eq!(session.summary.subagent_count, 0);
        assert!(!session
            .events
            .iter()
            .any(|event| matches!(&event.kind, EventKind::SubagentSpawn { .. })));
    }

    #[test]
    fn decodes_arguments_and_redacts_events_and_raw_payloads() {
        let (_directory, path) = compressed_records(&[
            json!({"type":"session","id":"parent","version":3}),
            json!({"type":"tool/call","data":{
                "callId":"delegate-call",
                "name":"bash",
                "arguments":"{\"command\":\"dsh --profile headless --session-id encoded-child\",\"token\":\"opaque-argument-token\",\"secret_key\":\"opaque-secret-key\"}"
            }}),
            json!({"type":"tool/result","data":{"message":{
                "source":{"callId":"delegate-call"},
                "content":"{\"session_id\":\"encoded-child\",\"password\":\"opaque-result-password\"}"
            }}}),
        ]);
        let batch = DeepSeekHarnessAdapter.parse(&path, 0, &[]).unwrap();
        let session = &batch.sessions[0];
        let call = session
            .events
            .iter()
            .find_map(|event| match &event.kind {
                EventKind::ToolCall {
                    command,
                    spawn_hint,
                    arguments_preview,
                    ..
                } => Some((command, spawn_hint, arguments_preview)),
                _ => None,
            })
            .unwrap();
        assert_eq!(
            call.0.as_deref(),
            Some("dsh --profile headless --session-id encoded-child")
        );
        assert_eq!(
            call.1.as_ref().and_then(|hint| hint.native_id.as_deref()),
            Some("encoded-child")
        );
        assert!(call.2.contains("[REDACTED]"));
        assert!(session.events.iter().any(|event| matches!(&event.kind, EventKind::SubagentSpawn { link } if link.child_session_id == "dsh:encoded-child")));
        let serialized =
            serde_json::to_string(&(&session.summary, &session.events, &session.payloads)).unwrap();
        for secret in [
            "opaque-argument-token",
            "opaque-secret-key",
            "opaque-result-password",
        ] {
            assert!(
                !serialized.contains(secret),
                "leaked {secret}: {serialized}"
            );
        }
    }

    #[test]
    fn links_explicit_child_from_subagent_tool() {
        let (_directory, path) = compressed_records(&[
            json!({"type":"session","id":"parent","version":3}),
            json!({"type":"tool/call","data":{"callId":"subagent-call","name":"subagent_fork","childSessionId":"native-child","arguments":{}}}),
        ]);
        let batch = DeepSeekHarnessAdapter.parse(&path, 0, &[]).unwrap();
        let session = &batch.sessions[0];
        let spawn = session
            .events
            .iter()
            .find_map(|event| match &event.kind {
                EventKind::SubagentSpawn { link } => Some(link),
                _ => None,
            })
            .unwrap();
        assert_eq!(session.summary.subagent_count, 1);
        assert_eq!(spawn.child_session_id, "dsh:native-child");
        assert_eq!(spawn.relation, Relation::NativeSubagent);
        assert_eq!(spawn.parent_event_index, 0);
    }

    #[test]
    fn polling_a_subagent_is_not_a_delegation() {
        let (_directory, path) = compressed_records(&[
            json!({"type":"session","id":"parent","version":3}),
            json!({"type":"tool/call","data":{"callId":"poll","name":"get_command_or_subagent_output","arguments":{}}}),
            json!({"type":"tool/result","data":{"message":{"source":{"callId":"poll"},"content":"{\"session_id\":\"worker\"}"}}}),
        ]);
        let batch = DeepSeekHarnessAdapter.parse(&path, 0, &[]).unwrap();
        let session = &batch.sessions[0];
        assert_eq!(session.summary.subagent_count, 0);
        assert!(!session
            .events
            .iter()
            .any(|event| matches!(&event.kind, EventKind::SubagentSpawn { .. })));
    }

    #[test]
    fn preserves_multiline_records_and_concatenated_frames_without_newlines() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("session.v3.jsonl.zstd");
        let first = r#"{"type":"session","id":"framed"}{"type":"user/message",
            "data":{"message":{"content":"first"}}}"#;
        let second = r#"{"type":"user/message","data":{"message":{"content":"second"}}}"#;
        let mut compressed = zstd::stream::encode_all(first.as_bytes(), 1).unwrap();
        compressed.extend(zstd::stream::encode_all(second.as_bytes(), 1).unwrap());
        fs::write(&path, compressed).unwrap();
        let batch = DeepSeekHarnessAdapter.parse(&path, 0, &[]).unwrap();
        let session = &batch.sessions[0];
        assert_eq!(session.summary.native_id, "framed");
        assert_eq!(session.events.len(), 2);
        assert_eq!(session.summary.title, "first");
        assert!(
            matches!(&session.events[1].kind, EventKind::UserPrompt { content } if content == "second")
        );
    }

    #[test]
    fn incomplete_frame_can_be_retried_from_zero() {
        let records = [
            json!({"type":"session","id":"retry-parent","version":3}),
            json!({"type":"user/message","data":{"message":{"content":"retry this snapshot"}}}),
            json!({"type":"assistant/message","data":{"message":{"content":"complete after retry"}}}),
        ];
        let prefix = records[..2]
            .iter()
            .map(|record| serde_json::to_string(record).unwrap())
            .collect::<Vec<_>>()
            .join("\n");
        let suffix = serde_json::to_string(&records[2]).unwrap();
        let mut compressed = zstd::stream::encode_all(Cursor::new(prefix + "\n"), 3).unwrap();
        compressed.extend(zstd::stream::encode_all(Cursor::new(suffix), 3).unwrap());
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("session.v3.jsonl.zstd");
        let mut truncated = compressed.clone();
        truncated.truncate(truncated.len() - 4);
        fs::write(&path, truncated).unwrap();

        let partial = DeepSeekHarnessAdapter.parse(&path, 0, &[]).unwrap();
        assert_eq!(partial.next_offset, 0);
        assert_eq!(partial.sessions[0].summary.native_id, "retry-parent");

        fs::write(&path, compressed).unwrap();
        let complete = DeepSeekHarnessAdapter.parse(&path, 0, &[]).unwrap();
        assert!(complete.sessions[0].events.iter().any(|event| matches!(&event.kind, EventKind::AssistantOutput { content } if content == "complete after retry")));
    }

    #[test]
    fn high_fanout_preserves_each_stream_item_once_and_bounds_decoding() -> Result<()> {
        let mut stream = vec![json!({"type":"text-chunks","chunks":["ok"]}); 4096];
        stream[0] = json!({"type":"reasoning-chunks","chunks":["a".repeat(5000)]});
        let records = [
            json!({"type":"session","id":"dsh","createdAt":i64::MIN}),
            json!({"type":"assistant/message","seq":42,"time":i64::MAX,
                "data":{"turn":3,"stream":stream}}),
        ];
        let input_len = records[1].to_string().len();
        let (_dir, path) = compressed_records(&records);
        let start = std::time::Instant::now();
        let batch = DeepSeekHarnessAdapter.parse(&path, 0, &[])?;
        let elapsed = start.elapsed();
        let session = &batch.sessions[0];
        assert_eq!(session.events.len(), 4096);
        assert_eq!(session.summary.started_at_ms, 0);
        assert!(session
            .events
            .iter()
            .all(|e| e.timestamp_ms.is_none() && e.turn_index == 3));
        assert!(session
            .payloads
            .iter()
            .all(|payload| payload.raw.as_ref().unwrap()["data"]["stream"]
                .as_array()
                .unwrap()
                .len()
                == 1));
        let first = &session.payloads[0].raw.as_ref().unwrap()["data"]["stream"][0];
        assert_eq!(stream_text(first).len(), 5000);
        let bytes: usize = session
            .payloads
            .iter()
            .map(|p| p.raw.as_ref().unwrap().to_string().len())
            .sum();
        assert!(bytes < input_len * 5);
        eprintln!(
            "DSH 4096 stream entries: {elapsed:?}, {input_len} input bytes, {bytes} raw bytes"
        );
        zstd::stream::copy_encode(
            std::io::repeat(b' ').take((MAX_RECORD_BYTES * 2) as u64),
            File::create(&path)?,
            1,
        )?;
        assert!(DeepSeekHarnessAdapter
            .parse(&path, 0, &[])
            .unwrap_err()
            .to_string()
            .contains("limit"));
        Ok(())
    }

    #[test]
    fn rejects_non_snapshot_names() {
        assert!(DeepSeekHarnessAdapter
            .parse(Path::new("session.json"), 0, &[])
            .is_err());
    }
}
