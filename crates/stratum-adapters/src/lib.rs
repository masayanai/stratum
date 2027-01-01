//! Local agent logs and Hugging Face-compatible datasets.
pub mod claude_code;
pub mod codex;
mod compressed;
pub mod dsh;
pub mod grok;
mod hf_dataset;
pub mod mini_swe;
pub mod opencode;
pub mod pi;
pub mod redact;
mod util;

pub use hf_dataset::{export_dataset, export_dataset_stream, import_dataset};

use anyhow::{ensure, Result};
use serde_json::Value;
use std::{
    fs::{self, File},
    io::{BufRead, BufReader, Read, Seek, SeekFrom},
    path::{Path, PathBuf},
};
use stratum_types::*;

// Initial discovery and live notifications must cover the same directories.
fn data_roots(name: &str) -> Vec<PathBuf> {
    let mut roots = Vec::new();
    for key in ["XDG_DATA_HOME", "LOCALAPPDATA", "APPDATA"] {
        if !cfg!(windows) && key != "XDG_DATA_HOME" {
            continue;
        }
        if let Some(path) = std::env::var_os(key)
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
        {
            roots.push(path.join(name));
        }
    }
    if let Some(home) = home_dir() {
        roots.push(home.join(".local/share").join(name));
    }
    roots.sort();
    roots.dedup();
    roots
}

fn mini_swe_roots() -> Vec<PathBuf> {
    let mut roots = data_roots("mini-swe-agent");
    if let Some(home) = home_dir() {
        roots.push(home.join(".mini-swe-agent"));
    }
    roots
}

pub fn watch_roots() -> Vec<(HarnessKind, PathBuf)> {
    use HarnessKind::*;
    let mut roots = Vec::new();
    if let Some(home) = home_dir() {
        roots.extend([
            (Codex, home.join(".codex/sessions")),
            (Codex, home.join(".codex/archived_sessions")),
            (ClaudeCode, home.join(".claude/projects")),
            (Pi, home.join(".pi/agent/sessions")),
            (DeepseekHarness, home.join(".dsh/sessions")),
            (Grok, home.join(".grok/sessions")),
            (Grok, home.join(".grok/agent-host/sessions")),
        ]);
    }
    roots.extend(data_roots("opencode").into_iter().map(|p| (OpenCode, p)));
    roots.extend(mini_swe_roots().into_iter().map(|p| (MiniSweAgent, p)));
    roots
}

pub fn registry() -> Vec<Box<dyn HarnessAdapter>> {
    let mut adapters: Vec<Box<dyn HarnessAdapter>> = Vec::new();
    if let Some(home) = stratum_types::home_dir() {
        adapters.push(Box::new(codex::Codex(home.join(".codex"))));
        adapters.push(Box::new(claude_code::ClaudeCode(home.join(".claude"))));
        adapters.push(Box::new(grok::Grok(home.join(".grok"))));
    }
    adapters.push(Box::new(opencode::OpenCodeAdapter));
    adapters.push(Box::new(pi::PiAdapter));
    adapters.push(Box::new(mini_swe::MiniSweAgentAdapter));
    adapters.push(Box::new(dsh::DeepSeekHarnessAdapter));
    adapters
}

fn discover_logs(root: &Path, accept: fn(&Path) -> bool) -> Result<Vec<PathBuf>> {
    util::collect_matching(root, &|path| path.strip_prefix(root).is_ok_and(accept))
}

fn read_log(
    path: &Path,
    offset: u64,
    limit: u64,
    previous: &[SessionSummary],
    record: impl FnMut(&mut Option<ParsedSession>, Value),
) -> Result<ParseBatch> {
    let mut input = BufReader::new(open_log(path)?);
    input.seek(SeekFrom::Start(offset))?;
    read_records(input, offset, limit, previous, record)
}

fn open_log(path: &Path) -> Result<File> {
    ensure!(
        !redact::is_sensitive(path) && fs::symlink_metadata(path)?.is_file(),
        "unsafe session file"
    );
    Ok(File::open(path)?)
}

/// Reads records from `input`, which starts at `offset`.
fn read_records(
    input: impl BufRead,
    offset: u64,
    limit: u64,
    previous: &[SessionSummary],
    mut record: impl FnMut(&mut Option<ParsedSession>, Value),
) -> Result<ParseBatch> {
    let mut session = previous.first().cloned().map(ParsedSession::new);
    let next_offset = read_complete_lines(input, offset, limit, |_, line| {
        // Where records have a length limit, their decoded size has one too.
        if limit != u64::MAX && !hf_dataset::fits_json_budget(line) {
            return Ok(());
        }
        // A corrupt line must not stall the live cursor or expose its contents in errors.
        if let Ok(row) = serde_json::from_slice(line) {
            record(&mut session, row);
        }
        Ok(())
    })?;
    Ok(ParseBatch {
        sessions: session.into_iter().collect(),
        next_offset,
    })
}

// Live JSONL writers may stop anywhere, including partway through a UTF-8 character.
// Only advance the byte cursor past a complete, newline-terminated record. Records
// longer than `limit` bytes are skipped without holding them in memory.
fn read_complete_lines(
    mut input: impl BufRead,
    offset: u64,
    limit: u64,
    mut record: impl FnMut(u64, &[u8]) -> Result<()>,
) -> Result<u64> {
    let mut line = Vec::new();
    let mut next_offset = offset;
    loop {
        line.clear();
        let mut length = 0;
        while line.last() != Some(&b'\n') {
            line.clear();
            let read = (&mut input).take(limit).read_until(b'\n', &mut line)?;
            if read == 0 {
                return Ok(next_offset);
            }
            length += read as u64;
        }
        if length <= limit {
            record(next_offset, &line)?;
        }
        next_offset += length;
    }
}

fn string(v: &Value) -> Option<String> {
    v.as_str().filter(|s| !s.is_empty()).map(str::to_owned)
}

fn timestamp(v: &Value) -> Option<i64> {
    util::timestamp(Some(v))
}

fn content(v: &Value) -> String {
    match v {
        Value::Array(items) => items
            .iter()
            .filter_map(|item| item["text"].as_str())
            .collect::<Vec<_>>()
            .join("\n"),
        Value::String(s) => s.clone(),
        Value::Null => String::new(),
        _ => v.to_string(),
    }
}

fn tool_call(id: &Value, name: &Value, input: &Value) -> EventKind {
    util::tool_call(
        id.as_str().unwrap_or_default().into(),
        name.as_str().unwrap_or("tool").into(),
        Some(input),
    )
}

/// "tool" stands for a call that an earlier append already stored.
fn called_tool<'a>(session: &'a ParsedSession, id: &str) -> &'a str {
    let name = session.events.iter().rev().find_map(|e| match &e.kind {
        EventKind::ToolCall {
            call_id, tool_name, ..
        } if call_id == id => Some(tool_name.as_str()),
        _ => None,
    });
    name.unwrap_or("tool")
}

fn result(
    session: &ParsedSession,
    id: &Value,
    output: String,
    error: bool,
    exit_code: Option<i32>,
) -> EventKind {
    let call_id = id.as_str().unwrap_or_default();
    util::tool_result(
        call_id.into(),
        called_tool(session, call_id).into(),
        output,
        error,
        exit_code,
        None,
    )
}

fn touch(summary: &mut SessionSummary, ts: Option<i64>) {
    util::touch(summary, ts, None);
}

fn push(session: &mut ParsedSession, ts: Option<i64>, kind: EventKind) {
    util::push(session, kind, ts, None, None);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn registers_all_adapters_and_detects_only_headless_commands() {
        let harnesses = registry()
            .iter()
            .map(|adapter| adapter.harness())
            .collect::<Vec<_>>();
        assert_eq!(
            harnesses,
            vec![
                HarnessKind::Codex,
                HarnessKind::ClaudeCode,
                HarnessKind::Grok,
                HarnessKind::OpenCode,
                stratum_types::HarnessKind::Pi,
                stratum_types::HarnessKind::MiniSweAgent,
                stratum_types::HarnessKind::DeepseekHarness,
            ]
        );
        for command in [
            "dsh --profile interactive",
            "pi --session child",
            r#"echo "claude -p --session-id child""#,
            r#"git commit -m "fix codex exec""#,
            "rg 'prefix ; claude -p example' .",
            "codex exec --help",
            "codex exec -h | head",
            "codex --version; codex help exec",
            "claude -p --help",
            "opencode run --help && claude --print --version",
            "grok --prompt-file brief.md --help",
            "grok --version",
            "grok 'fix the tests'",
        ] {
            let kind = util::tool_call(
                "call".into(),
                "bash".into(),
                Some(&serde_json::json!({"command":command})),
            );
            assert!(
                matches!(
                    kind,
                    EventKind::ToolCall {
                        spawn_hint: None,
                        ..
                    }
                ),
                "{command}"
            );
        }
        for command in [
            "dsh --profile headless --session-id child",
            "claude -p --session='child'",
            "opencode run -s child",
            "grok -p go -s child",
            "grok --prompt-file=brief.md --session-id child --sandbox read-only",
            "grok --single go --resume old --fork-session -s child",
            "codex exec --help; claude -p --session-id child",
        ] {
            let kind = util::tool_call(
                "call".into(),
                "bash".into(),
                Some(&serde_json::json!({"command":command})),
            );
            assert!(
                matches!(kind, EventKind::ToolCall {spawn_hint: Some(hint), ..} if hint.native_id.as_deref()==Some("child")),
                "{command}"
            );
        }
        // Codex has no session flag. `-s` selects its sandbox.
        let id = "00000000-0000-4000-8000-00000000000a";
        for (command, expected) in [
            ("bash -lc 'codex exec -s read-only'".into(), None),
            ("codex exec --sandbox read-only -- --help".into(), None),
            ("codex exec resume --last".into(), None),
            (format!("codex exec resume {id} 'go on'"), Some(id)),
            (format!("codex exec -- resume {id}"), None),
            (format!("codex exec -C resume {id}"), None),
            (format!("codex exec 'fix it' resume {id}"), None),
            (format!("codex exec -m tiny --json resume {id}"), Some(id)),
            (
                format!("codex exec resume --json -m tiny {id} go"),
                Some(id),
            ),
            (format!("codex exec resume --last {id}x"), None),
            (
                format!("codex exec resume {} go", id.to_uppercase()),
                Some(id),
            ),
            (format!("claude -p --resume {id} --fork-session go"), None),
            (
                format!("claude -p --resume title --fork-session --session-id {id} go"),
                Some(id),
            ),
            (format!("claude -p -r {id}"), Some(id)),
            ("claude -p --resume title".into(), None),
            ("grok --prompt-json '[]' --sandbox read-only".into(), None),
            (format!("grok -p go --resume {id}"), Some(id)),
            ("grok -p go -r title".into(), None),
            (format!("grok -p go --fork {id}"), None),
        ] {
            let kind = util::tool_call(
                "call".into(),
                "bash".into(),
                Some(&serde_json::json!({"command":command})),
            );
            assert!(
                matches!(&kind, EventKind::ToolCall {spawn_hint: Some(hint), ..} if hint.native_id.as_deref()==expected),
                "{command}"
            );
        }
    }

    #[test]
    fn only_spawning_tools_are_subagent_calls() {
        for name in [
            "Agent",
            "Task",
            "spawn_agent",
            "subagent",
            "subagent_fork",
            "mcp__helpers__spawn_subagent",
        ] {
            assert_eq!(util::tool_category(name), ToolCategory::Subagent, "{name}");
        }
        for name in [
            "SubagentHandback",
            "get_command_or_subagent_output",
            "stop_subagent",
            "mcp__helpers__stop_subagent",
            "mcp__todo__task",
            "TaskOutput",
        ] {
            assert_ne!(util::tool_category(name), ToolCategory::Subagent, "{name}");
        }
    }

    #[test]
    fn sanitizes_json_encoded_arguments_and_raw_payloads() {
        let arguments = serde_json::Value::String(
            "{\"token\":\"opaque-tool-token\",\"nested\":{\"secret_key\":\"opaque-tool-secret\"}}"
                .into(),
        );
        let kind = util::tool_call("call-private".into(), "tool".into(), Some(&arguments));
        let mut session = util::new_session(
            stratum_types::HarnessKind::MiniSweAgent,
            "private-fixture",
            Path::new("private.traj.json"),
        );
        util::push(
            &mut session,
            kind,
            None,
            None,
            Some(serde_json::json!({
                "arguments": arguments,
                "credentialID": "opaque-credential-id",
                "password": "opaque-raw-password"
            })),
        );
        let serialized = serde_json::to_string(&(&session.events, &session.payloads)).unwrap();
        for secret in [
            "opaque-tool-token",
            "opaque-tool-secret",
            "opaque-credential-id",
            "opaque-raw-password",
        ] {
            assert!(
                !serialized.contains(secret),
                "leaked {secret}: {serialized}"
            );
        }
        assert!(serialized.contains("[REDACTED]"));
    }
}
