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
    fs::{self, File},
    io::{BufRead, BufReader, Read, Seek, SeekFrom},
    path::{Path, PathBuf},
};
use stratum_types::{EventKind, HarnessAdapter, HarnessKind, ParseBatch, SessionSummary};

pub struct PiAdapter;

impl HarnessAdapter for PiAdapter {
    fn harness(&self) -> HarnessKind {
        HarnessKind::Pi
    }

    fn discover(&self) -> Result<Vec<PathBuf>> {
        let Some(root) = stratum_types::home_dir().map(|home| home.join(".pi/agent/sessions"))
        else {
            return Ok(Vec::new());
        };
        util::collect_matching(&root, &|path| {
            path.extension().is_some_and(|ext| ext == "jsonl")
        })
    }

    fn supports_append(&self) -> bool {
        true
    }

    fn parse(&self, path: &Path, offset: u64, previous: &[SessionSummary]) -> Result<ParseBatch> {
        parse_file(path, offset, previous)
            .map_err(|error| anyhow::anyhow!(redact::text(&error.to_string())))
    }
}

fn native_id(path: &Path) -> String {
    let stem = path.file_stem().unwrap_or_default().to_string_lossy();
    stem.split_once('_')
        .map(|(_, id)| id.to_owned())
        .unwrap_or_else(|| stem.into_owned())
}

fn parse_file(path: &Path, offset: u64, previous: &[SessionSummary]) -> Result<ParseBatch> {
    ensure!(
        path.extension().is_some_and(|ext| ext == "jsonl"),
        "not a Pi JSONL file"
    );
    ensure!(
        !redact::is_sensitive(path) && fs::symlink_metadata(path)?.is_file(),
        "unsafe session file"
    );
    let mut input = BufReader::new(File::open(path)?);
    input.seek(SeekFrom::Start(offset))?;
    let mut session = None;
    let mut next_offset = offset;
    let mut line = Vec::new();
    let mut payloads = PayloadBudget::default();
    for record in 0.. {
        line.clear();
        let decoded = (next_offset - offset) as usize;
        let remaining = (MAX_DECODED_BYTES - decoded).min(MAX_RECORD_BYTES);
        input
            .by_ref()
            .take(remaining as u64 + 1)
            .read_until(b'\n', &mut line)?;
        ensure!(
            line.len() <= remaining,
            "Pi decoded byte or record limit exceeded"
        );
        // Preserve the live cursor on a partial UTF-8/JSON tail.
        if line.last() != Some(&b'\n') {
            break;
        }
        ensure!(record < MAX_RECORDS, "Pi record count limit exceeded");
        ensure!(fits_json_budget(&line), "Pi JSON structure limit exceeded");
        let position = next_offset;
        next_offset += line.len() as u64;
        if position == 0 {
            let header = util::parse_json(&line).context("parse Pi session header")?;
            let mut initial = util::new_session(HarnessKind::Pi, native_id(path), path);
            parse_header(&header, &mut initial.summary)?;
            ensure!(
                initial.summary.id.len() <= MAX_ID_BYTES,
                "Pi session ID too long"
            );
            session = Some(initial);
            continue;
        }
        if session.is_none() {
            let summary = previous
                .first()
                .context("Pi append parse requires the previous summary")?;
            ensure!(
                summary.harness == HarnessKind::Pi,
                "unexpected previous Pi summary"
            );
            ensure!(summary.id.len() <= MAX_ID_BYTES, "Pi session ID too long");
            let mut summary = summary.clone();
            if !valid_date(summary.started_at_ms) {
                summary.started_at_ms = 0;
            }
            summary.ended_at_ms = summary.ended_at_ms.filter(|&ms| valid_date(ms));
            session = Some(stratum_types::ParsedSession::new(summary));
        }
        if let Ok(mut entry) = serde_json::from_slice::<Value>(&line) {
            scrub_dates(&mut entry, &["timestamp"]);
            if let Some(message) = entry.get_mut("message") {
                scrub_dates(message, &["timestamp"]);
                // Each block becomes an event of its own.
                if let Some(Value::Array(blocks)) = message.get_mut("content") {
                    redact::rest_of_keys(blocks);
                }
            }
            let session = session.as_mut().unwrap();
            let blocks = entry
                .pointer("/message/content")
                .and_then(Value::as_array)
                .map_or(1, Vec::len);
            ensure!(
                (session.summary.step_count as usize).saturating_add(blocks.max(1)) <= MAX_EVENTS,
                "Pi event limit exceeded"
            );
            let before = session.payloads.len();
            parse_entry(&entry, session)?;
            payloads.add(&session.payloads[before..])?;
        }
    }
    if let Some(session) = &mut session {
        util::finish(session);
    }
    Ok(ParseBatch {
        sessions: session.into_iter().collect(),
        next_offset,
    })
}

fn parse_header(header: &Value, summary: &mut SessionSummary) -> Result<()> {
    ensure!(
        header.get("type").and_then(Value::as_str) == Some("session"),
        "missing Pi session header"
    );
    if let Some(version) = header.get("version").and_then(Value::as_u64) {
        ensure!(version == 3, "unsupported Pi session version {version}");
    }
    if let Some(id) = util::string(header.get("sessionId").or_else(|| header.get("id"))) {
        summary.native_id = id.clone();
        summary.id = format!("pi:{id}");
        summary.title = id;
    }
    summary.cwd = util::string(header.get("cwd"));
    summary.started_at_ms = util::timestamp(header.get("timestamp"))
        .filter(|&ms| valid_date(ms))
        .unwrap_or(0);
    if let Some(parent) = header
        .get("parentSession")
        .or_else(|| header.get("parent_session"))
    {
        let parent = util::string(Some(parent))
            .or_else(|| util::string(parent.get("id").or_else(|| parent.get("sessionId"))));
        summary.parent_session_id = parent.map(|id| {
            if id.starts_with("pi:") {
                id
            } else {
                format!("pi:{id}")
            }
        });
    }
    Ok(())
}

fn parse_entry(entry: &Value, session: &mut stratum_types::ParsedSession) -> Result<()> {
    let kind = entry
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let timestamp = util::timestamp(entry.get("timestamp")).filter(|&ms| valid_date(ms));
    match kind {
        "message" => parse_message(entry, timestamp, session),
        "model_change" => {
            let model = util::string(entry.get("modelId").or_else(|| entry.get("model")))
                .or_else(|| util::string(entry.get("model").and_then(|model| model.get("id"))));
            let provider = util::string(entry.get("provider"));
            if let Some(model) = &model {
                session.summary.model = Some(model.clone());
            }
            if let Some(provider) = &provider {
                session.summary.provider = Some(provider.clone());
            }
            let detail = [provider.as_deref(), model.as_deref()]
                .into_iter()
                .flatten()
                .collect::<Vec<_>>()
                .join("/");
            util::push(
                session,
                EventKind::SystemOrState {
                    label: "model_change".into(),
                    detail,
                },
                timestamp,
                None,
                Some(entry.clone()),
            );
        }
        "thinking_level_change" | "compaction" | "branch_summary" => {
            let detail = match kind {
                "thinking_level_change" => util::string(entry.get("thinkingLevel"))
                    .unwrap_or_else(|| "Thinking level changed".into()),
                "compaction" => "Conversation context compacted".into(),
                _ => util::content_text(entry.get("summary")),
            };
            util::push(
                session,
                EventKind::SystemOrState {
                    label: kind.into(),
                    detail,
                },
                timestamp,
                None,
                Some(entry.clone()),
            );
        }
        "context_edit" => {
            let target = util::string(entry.get("targetId")).unwrap_or_else(|| "unknown".into());
            let removed = entry.get("replacement").is_some_and(Value::is_null);
            util::push(
                session,
                EventKind::SystemOrState {
                    label: "context_edit".into(),
                    detail: if removed {
                        format!("Target {target} is hidden from the model context")
                    } else {
                        format!("Target {target} was replaced in the model context")
                    },
                },
                timestamp,
                None,
                Some(entry.clone()),
            );
        }
        "session_info" => {
            if let Some(title) = util::string(entry.get("title")) {
                session.summary.title = title;
            }
        }
        _ => {}
    }
    Ok(())
}

fn parse_message(
    entry: &Value,
    timestamp: Option<i64>,
    session: &mut stratum_types::ParsedSession,
) {
    let Some(message) = entry.get("message") else {
        return;
    };
    let timestamp = util::timestamp(message.get("timestamp"))
        .filter(|&ms| valid_date(ms))
        .or(timestamp);
    let role = message
        .get("role")
        .and_then(Value::as_str)
        .unwrap_or_default();
    match role {
        "user" => {
            let content = util::content_text(message.get("content"));
            if !content.is_empty() {
                util::push(
                    session,
                    EventKind::UserPrompt { content },
                    timestamp,
                    None,
                    Some(entry.clone()),
                );
            }
        }
        "system" => {
            util::push(
                session,
                EventKind::SystemOrState {
                    label: "system".into(),
                    detail: util::content_text(message.get("content")),
                },
                timestamp,
                None,
                Some(entry.clone()),
            );
        }
        "assistant" => parse_assistant(entry, message, timestamp, session),
        "toolResult" => {
            let call_id = util::string(message.get("toolCallId")).unwrap_or_default();
            let tool_name = util::string(message.get("toolName")).unwrap_or_else(|| "tool".into());
            let output = util::tool_output(message.get("content"));
            util::push(
                session,
                util::tool_result(
                    call_id,
                    tool_name,
                    output,
                    message
                        .get("isError")
                        .and_then(Value::as_bool)
                        .unwrap_or(false),
                    None,
                    None,
                ),
                timestamp,
                duration_ms(message, timestamp),
                Some(entry.clone()),
            );
        }
        _ => {}
    }
}

fn duration_ms(message: &Value, timestamp: Option<i64>) -> Option<i64> {
    util::timestamp(message.get("durationMs")).filter(|&duration| {
        timestamp
            .unwrap_or(0)
            .checked_add(duration.max(0))
            .is_some_and(valid_date)
    })
}

fn parse_assistant(
    entry: &Value,
    message: &Value,
    timestamp: Option<i64>,
    session: &mut stratum_types::ParsedSession,
) {
    session.summary.model = util::string(message.get("model")).or(session.summary.model.take());
    session.summary.provider =
        util::string(message.get("provider")).or(session.summary.provider.take());
    if let Some(usage) = message.get("usage") {
        let tokens = &mut session.summary.token_usage;
        tokens.input_tokens += usage.get("input").and_then(Value::as_u64).unwrap_or(0);
        tokens.output_tokens += usage.get("output").and_then(Value::as_u64).unwrap_or(0);
        tokens.cached_tokens += usage.get("cacheRead").and_then(Value::as_u64).unwrap_or(0);
        if let Some(cost) = util::nested(usage, &["cost", "total"]).and_then(Value::as_f64) {
            tokens.cost_usd = Some(tokens.cost_usd.unwrap_or(0.0) + cost);
        }
    }
    let duration = duration_ms(message, timestamp);
    let Some(blocks) = message.get("content").and_then(Value::as_array) else {
        let content = util::content_text(message.get("content"));
        if !content.is_empty() {
            util::push(
                session,
                EventKind::AssistantOutput { content },
                timestamp,
                duration,
                Some(entry.clone()),
            );
        }
        return;
    };
    for (block_index, block) in blocks.iter().enumerate() {
        // Keep the shape used by full_text, without copying sibling blocks.
        let raw = || {
            if blocks.len() == 1 {
                entry.clone()
            } else {
                serde_json::json!({"type":"message","message":{"role":"assistant","content":[block]}})
            }
        };
        match block
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or_default()
        {
            "thinking" => {
                let content = util::string(block.get("thinking"))
                    .or_else(|| util::string(block.get("text")))
                    .unwrap_or_default();
                if !content.is_empty() {
                    util::push(
                        session,
                        EventKind::Reasoning {
                            content,
                            summary: None,
                            phase: None,
                            token_count: None,
                        },
                        timestamp,
                        duration,
                        Some(raw()),
                    );
                }
            }
            "text" => {
                let content = util::content_text(Some(block));
                if !content.is_empty() {
                    util::push(
                        session,
                        EventKind::AssistantOutput { content },
                        timestamp,
                        duration,
                        Some(raw()),
                    );
                }
            }
            "toolCall" => {
                let call_id = util::string(block.get("id")).unwrap_or_else(|| {
                    format!("pi-call-{}-{block_index}", session.summary.step_count)
                });
                let name = util::string(block.get("name")).unwrap_or_else(|| "tool".into());
                util::push(
                    session,
                    util::tool_call(call_id, name, block.get("arguments")),
                    timestamp,
                    duration,
                    Some(raw()),
                );
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn fixture() -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/pi/pi-session.jsonl")
    }

    #[test]
    fn parses_v3_reasoning_tools_state_and_redacts() {
        let batch = PiAdapter.parse(&fixture(), 0, &[]).unwrap();
        let session = &batch.sessions[0];
        assert_eq!(session.summary.id, "pi:pi-fixture-session");
        assert_eq!(session.summary.cwd.as_deref(), Some("/work/example"));
        assert_eq!(session.summary.model.as_deref(), Some("example-model"));
        assert_eq!(
            session.summary.provider.as_deref(),
            Some("example-provider")
        );
        assert_eq!(
            session.summary.parent_session_id.as_deref(),
            Some("pi:parent-fixture")
        );
        assert_eq!(session.summary.reasoning_step_count, 1);
        assert_eq!(session.summary.tool_call_count, 1);
        assert_eq!(session.summary.token_usage.input_tokens, 12);
        assert_eq!(session.summary.token_usage.output_tokens, 7);
        assert!(session.events.iter().any(|event| matches!(
            &event.kind,
            EventKind::SystemOrState { label, detail }
                if label == "context_edit" && detail.contains("hidden")
        )));
        let call = session
            .events
            .iter()
            .find(|event| matches!(event.kind, EventKind::ToolCall { .. }))
            .unwrap();
        let EventKind::ToolCall {
            command,
            spawn_hint,
            ..
        } = &call.kind
        else {
            unreachable!()
        };
        assert_eq!(
            command.as_deref(),
            Some("dsh --profile headless --session-id child-fixture")
        );
        assert_eq!(
            spawn_hint.as_ref().unwrap().native_id.as_deref(),
            Some("child-fixture")
        );
        let serialized =
            serde_json::to_string(&(&session.summary, &session.events, &session.payloads)).unwrap();
        assert!(!serialized.contains("sk-fixture123456"));
        assert!(!serialized.contains("credential-fixture-id"));
    }

    #[test]
    fn a_private_key_stays_masked_across_blocks_that_become_events() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("key.jsonl");
        let key = serde_json::json!([
            {"type": "text", "text": "-----BEGIN PRIVATE KEY-----\nhidden"},
            {"type": "text", "text": "hidden\n-----END PRIVATE KEY-----\nafter"},
        ]);
        let log = [
            serde_json::json!({"type": "session", "version": 3, "id": "key"}),
            serde_json::json!({"type": "message", "message": {"role": "assistant", "content": key}}),
            serde_json::json!({"type": "message", "message": {"role": "user", "content": key}}),
        ];
        fs::write(&path, log.map(|row| format!("{row}\n")).concat())?;
        let batch = PiAdapter.parse(&path, 0, &[])?;
        let shown = format!("{batch:?}");
        assert_eq!(batch.sessions[0].events.len(), 3, "{shown}");
        assert!(
            !shown.contains("hidden") && shown.contains("after"),
            "{shown}"
        );
        Ok(())
    }

    #[test]
    fn append_returns_only_new_absolute_events_and_stops_before_partial_tail() {
        let bytes = fs::read(fixture()).unwrap();
        let offset = bytes
            .iter()
            .enumerate()
            .filter(|(_, byte)| **byte == b'\n')
            .nth(3)
            .map(|(index, _)| index as u64 + 1)
            .unwrap();
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("20260101_pi-fixture-session.jsonl");
        fs::write(&path, &bytes[..offset as usize]).unwrap();
        let first = PiAdapter.parse(&path, 0, &[]).unwrap();
        assert_eq!(first.next_offset, offset);
        let old_count = first.sessions[0].summary.step_count;

        let mut appended = bytes.clone();
        appended.extend_from_slice(b"{\"type\":\"message\"");
        fs::write(&path, appended).unwrap();
        let next = PiAdapter
            .parse(&path, offset, &[first.sessions[0].summary.clone()])
            .unwrap();
        assert_eq!(next.next_offset, bytes.len() as u64);
        assert!(next.sessions[0]
            .events
            .iter()
            .all(|event| event.index >= old_count));
        assert_eq!(
            next.sessions[0].summary.step_count,
            old_count + next.sessions[0].events.len() as u32
        );
    }

    #[test]
    fn large_utf8_record_keeps_only_a_preview_and_retries_a_torn_tail() -> Result<()> {
        use stratum_types::PREVIEW_BYTES;
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("sample.jsonl");
        let output = "結果".repeat(20_000);
        let row = serde_json::json!({"type":"message","message":{
            "role":"toolResult","toolCallId":"call","content":output
        }});
        let complete = format!("{{\"type\":\"session\",\"id\":\"live\"}}\r\nbroken\n{row}\r\n");
        let suffix = r#"{"type":"message","message":{"role":"user","content":"続き"}}
"#;
        let mut bytes = complete.as_bytes().to_vec();
        bytes.extend_from_slice(&suffix.as_bytes()[..suffix.find('続').unwrap() + 1]);
        fs::write(&path, bytes)?;
        let batch = PiAdapter.parse(&path, 0, &[])?;
        assert_eq!(batch.next_offset, complete.len() as u64);
        let session = &batch.sessions[0];
        assert_eq!(session.events.len(), 1);
        let EventKind::ToolResult {
            output_preview,
            output_byte_len,
            has_more,
            ..
        } = &session.events[0].kind
        else {
            panic!("missing tool result")
        };
        assert!(*has_more && output_preview.ends_with('…'));
        assert_eq!(*output_byte_len, output.len());
        assert!(output_preview.len() <= PREVIEW_BYTES);
        assert!(output_preview.capacity() < output.len());
        assert_eq!(session.payloads[0].output.as_ref(), Some(&output));
        let full = complete + suffix;
        fs::write(&path, &full)?;
        let next = PiAdapter.parse(
            &path,
            batch.next_offset,
            std::slice::from_ref(&session.summary),
        )?;
        assert_eq!(next.next_offset, full.len() as u64);
        assert_eq!(next.sessions[0].events[0].index, 1);
        Ok(())
    }

    #[test]
    fn high_fanout_preserves_each_block_once_and_bounded_tails() -> Result<()> {
        use serde_json::json;
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("fanout.jsonl");
        let mut blocks = vec![json!({"type":"text","text":"short"}); 4096];
        blocks[0] = json!({"type":"thinking","thinking":"a".repeat(5000)});
        blocks[1] = json!({"type":"toolCall","id":"call","name":"read","arguments":{"path":"one"}});
        let entry = json!({"type":"message","message":{"role":"assistant","content":blocks,
            "timestamp":8_640_000_000_000_000_i64,"durationMs":1}});
        let input = format!(
            "{{\"type\":\"session\",\"id\":\"pi\",\"timestamp\":{}}}\n{entry}\n",
            i64::MIN
        );
        fs::write(&path, &input)?;
        let start = std::time::Instant::now();
        let batch = PiAdapter.parse(&path, 0, &[])?;
        let elapsed = start.elapsed();
        let session = &batch.sessions[0];
        assert_eq!(session.events.len(), 4096);
        assert_eq!(session.summary.ended_at_ms, Some(8_640_000_000_000_000));
        assert_eq!(session.events[0].duration_ms, None);
        assert!(session
            .payloads
            .iter()
            .all(
                |payload| payload.raw.as_ref().unwrap()["message"]["content"]
                    .as_array()
                    .unwrap()
                    .len()
                    == 1
            ));
        assert_eq!(
            session.payloads[0].raw.as_ref().unwrap()["message"]["content"][0]["thinking"]
                .as_str()
                .unwrap()
                .len(),
            5000
        );
        let bytes: usize = session
            .payloads
            .iter()
            .map(|p| p.raw.as_ref().unwrap().to_string().len())
            .sum();
        assert!(bytes < input.len() * 5);
        eprintln!(
            "Pi 4096 blocks: {elapsed:?}, {} input bytes, {bytes} raw bytes",
            input.len()
        );
        File::create(&path)?.set_len(MAX_RECORD_BYTES as u64 + 1)?;
        assert!(PiAdapter
            .parse(&path, 0, &[])
            .unwrap_err()
            .to_string()
            .contains("limit"));
        Ok(())
    }

    #[test]
    fn rejects_non_jsonl_and_credentials() {
        assert!(PiAdapter.parse(Path::new("service.json"), 0, &[]).is_err());
        assert!(PiAdapter.parse(Path::new("session.json"), 0, &[]).is_err());
    }
}
