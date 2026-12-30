//! Apply before deriving summaries, previews, search text or lazy payloads.
use regex::Regex;
use serde_json::Value;
use std::{path::Path, sync::LazyLock};

const MASK: &str = "[REDACTED]";

pub fn is_sensitive(path: &Path) -> bool {
    contains_secret(&path.to_string_lossy())
        || path.to_string_lossy().split(['/', '\\']).any(|part| {
            let name = part.to_ascii_lowercase();
            [
                "auth.json",
                ".credentials.yaml",
                ".credentials.json",
                "service.json",
                ".env",
            ]
            .iter()
            .any(|base| {
                name == *base
                    || name
                        .strip_prefix(base)
                        .is_some_and(|tail| tail.starts_with(['.', '-']))
            })
        })
}

// Mask the entire block first. An assignment can consume the opening
// delimiter, and clipped previews may be missing the closing one.
static PEM: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?is)-----BEGIN\s[^-\r\n]*PRIVATE\sKEY-----.*?(?:-----END\s[^-\r\n]*PRIVATE\sKEY-----|\z)").unwrap()
});

fn contains_secret(input: &str) -> bool {
    PEM.is_match(input) || SECRETS.is_match(input)
}

// ASCII token boundaries keep searches fast on long multilingual tool output.
// The first capture retains assignment names and CLI flags, never their values.
static SECRETS: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r#"(?ix)
    ((?-u:\b)(?:[a-z0-9_]+_)?(?:api[_-]?key|(?:access[_-]?|refresh[_-]?|auth[_-]?|private[_-]?)?token|password|passwd|(?:client[_-]?)?secret|secret_access_key|secret[_-]?key|credential(?:[_-]?id)?|authorization)(?-u:\b)["']?\s*[:=]\s*|--(?:api-key|password|token|secret)\s+)
    (?:"(?:\\.|[^"\\])*"|'[^']*'|(?:(?:bearer|basic)\s+)?["']?[^\s,;}"'&]+)
    |(?-u:\b)bearer\s+[a-z0-9._~+/=-]+
    |(?-u:\b)(?:(?:sk-|rk-|key-|glpat-|hf_)[a-z0-9_-]{8,}|gh[pousr]_[a-z0-9_]{8,}|github_pat_[a-z0-9_]+|xox[baprs]-[a-z0-9-]+|AKIA[A-Z0-9]{16}|AIza[a-z0-9_-]{30,}|eyJ[a-z0-9_-]+\.[a-z0-9_-]+\.[a-z0-9_-]+)
        "#,
    ).unwrap()
});

static HOME: LazyLock<Regex> = LazyLock::new(|| {
    // The optional separator lets a Windows profile contain spaces. Keep
    // that separator when replacing the profile portion of the path.
    Regex::new(r#"(?i:(?:[\\/]{2}\?[\\/])?[a-z]:[\\/]+users[\\/]+(?:[^\\/\r\n"':]+([\\/]|$)|[^\\/\s"':]+))|/(?:Users|home)/[^/\s"':]+"#).unwrap()
});

pub fn text(input: &str) -> String {
    clean(input, false, 0)
}

// Tool arguments and nested payloads are often JSON encoded inside a string.
// Redact decoded fields so escaping stays valid when the JSON is exported.
fn clean(input: &str, hide_home: bool, depth: usize) -> String {
    if input.trim_start().starts_with(['{', '[', '"']) {
        // Each string decode restarts serde_json's own nesting counter.
        if depth >= 128 || !crate::hf_dataset::fits_json_budget(input.as_bytes()) {
            return MASK.to_owned();
        }
        if let Ok(mut decoded) = serde_json::from_str::<Value>(input) {
            sanitize(&mut decoded, hide_home, depth + 1);
            return decoded.to_string();
        }
    }
    let pem = PEM.replace_all(input, MASK);
    let masked = SECRETS.replace_all(&pem, "${1}[REDACTED]");
    if hide_home {
        HOME.replace_all(&masked, "~$1").into_owned()
    } else {
        masked.into_owned()
    }
}

pub fn value(v: &mut Value) {
    sanitize(v, false, 0);
}

/// Scrub a previously indexed session, including all loaded lazy payloads.
/// The caller must load the complete session and replace the old key/index
/// entries transactionally. Preflight the old-to-new key map (a summary-only
/// ParsedSession suffices), reject duplicate destinations or unrelated owners,
/// and remap lineage from the original keys before rebuilding FTS/analytics.
/// Never upsert a changed key over another owner during a partial migration.
pub fn parsed_session(session: &mut stratum_types::ParsedSession) -> anyhow::Result<()> {
    use crate::hf_dataset::{cleaned_native_id, full_text, scrub_dates, set_native_id, valid_date};
    use stratum_types::{EventKind, HarnessKind};

    let hf = session.summary.harness == HarnessKind::HfDataset;
    let native_id = hf.then(|| cleaned_native_id(&session.summary));
    // Process one record at a time so a large session does not need a
    // second complete copy. The wire form covers spawn hints and raw JSON.
    macro_rules! scrub {
        ($item:expr) => {{
            let mut encoded = serde_json::to_value(&$item)?;
            value(&mut encoded);
            $item = serde_json::from_value(encoded)?;
        }};
    }
    scrub!(session.summary);
    // Restore clipped text before sanitizing. A clipped JSON string or PEM
    // body is not necessarily recognizable in isolation.
    if hf {
        let raw: std::collections::HashMap<_, _> = session
            .payloads
            .iter()
            .filter_map(|p| p.raw.as_ref().map(|v| (p.event_index, v)))
            .collect();
        for event in &mut session.events {
            let (content, reasoning) = match &mut event.kind {
                EventKind::UserPrompt { content }
                | EventKind::AssistantOutput { content }
                | EventKind::SystemOrState {
                    detail: content, ..
                } => (content, false),
                EventKind::Reasoning { content, .. } => (content, true),
                _ => continue,
            };
            if let std::borrow::Cow::Owned(full) = full_text(
                content,
                raw.get(&event.index).copied(),
                HarnessKind::HfDataset,
                reasoning,
            ) {
                *content = full;
            }
        }
    }
    for payload in &mut session.payloads {
        scrub!(*payload);
        if hf {
            if let Some(raw) = &mut payload.raw {
                scrub_dates(raw, &["timestamp", "timestamp_ms", "started_at_ms"]);
            }
        }
    }
    for edge in &mut session.edges {
        scrub!(*edge);
    }
    let payloads: std::collections::HashMap<_, _> = session
        .payloads
        .iter()
        .map(|payload| (payload.event_index, payload))
        .collect();
    for event in &mut session.events {
        scrub!(*event);
        event.timestamp_ms = event.timestamp_ms.filter(|&ms| valid_date(ms));
        if let Some(payload) = payloads.get(&event.index) {
            // A clipped JSON preview may end inside an escaped credential.
            // Rebuild it from the already cleaned full value.
            match &mut event.kind {
                EventKind::ToolCall {
                    arguments_preview, ..
                } => {
                    if let Some(args) = &payload.arguments {
                        *arguments_preview = stratum_types::preview(args);
                    }
                }
                EventKind::ToolResult {
                    output_preview,
                    output_byte_len,
                    diff_preview,
                    has_more,
                    ..
                } => {
                    if let Some(output) = &payload.output {
                        *output_preview = stratum_types::preview(output);
                        *output_byte_len = output.len();
                        *has_more = output.len() > output_preview.len();
                    }
                    if let Some(diff) = &payload.diff {
                        *diff_preview = Some(stratum_types::preview(diff));
                        *has_more |= diff.len() > stratum_types::PREVIEW_BYTES;
                    }
                }
                _ => {}
            }
        }
    }
    if let Some(native_id) = native_id {
        set_native_id(session, native_id);
        if !valid_date(session.summary.started_at_ms) {
            session.summary.started_at_ms = 0;
        }
        session.summary.ended_at_ms = session.summary.ended_at_ms.filter(|&ms| valid_date(ms));
        session.summary.duration_ms = session
            .summary
            .ended_at_ms
            .map(|end| end.saturating_sub(session.summary.started_at_ms).max(0));
    }
    Ok(())
}

pub(crate) fn export(v: &mut Value) {
    sanitize(v, true, 0);
}

fn sanitize(v: &mut Value, hide_home: bool, depth: usize) {
    match v {
        Value::Object(map) => {
            match map.get("type").and_then(Value::as_str) {
                Some("session-owner") => {
                    map.clear();
                    return;
                }
                Some("api-request-blob") => {
                    map.remove("message");
                }
                _ => {}
            }
            map.retain(|key, item| {
                if contains_secret(key) {
                    return false;
                }
                let key = key.to_ascii_lowercase().replace('-', "_");
                if key.starts_with("session_owner.")
                    || matches!(
                        key.as_str(),
                        "api_request_route.credential"
                            | "api_request_blob.message"
                            | "credential"
                            | "credentialid"
                            | "credential_id"
                            | "authorization"
                            | "signature"
                    )
                {
                    return false;
                }
                if matches!(
                    key.as_str(),
                    "apikey"
                        | "api_key"
                        | "token"
                        | "authtoken"
                        | "secret_key"
                        | "secret_access_key"
                        | "secretaccesskey"
                        | "secretkey"
                        | "passwd"
                        | "clientsecret"
                        | "accesstoken"
                        | "refreshtoken"
                        | "password"
                        | "secret"
                        | "private_key"
                ) || [
                    "_api_key",
                    "_token",
                    "_password",
                    "_secret",
                    "_secret_access_key",
                ]
                .iter()
                .any(|suffix| key.ends_with(suffix))
                {
                    *item = Value::String(MASK.into());
                }
                true
            });
            map.values_mut()
                .for_each(|item| sanitize(item, hide_home, depth + 1));
        }
        Value::Array(items) => items
            .iter_mut()
            .for_each(|item| sanitize(item, hide_home, depth + 1)),
        Value::String(s)
            if hide_home || s.trim_start().starts_with(['{', '[', '"']) || contains_secret(s) =>
        {
            *s = clean(s, hide_home, depth)
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn redacts_assigned_pem_and_nested_encoded_keys_idempotently() {
        let block =
            "-----BEGIN RSA PRIVATE KEY-----\r\nprivate-body\r\n-----END RSA PRIVATE KEY-----";
        let nested = json!({"secret_access_key":"hidden key","safe":"visible"});
        let mut data = json!([
            {"secret_access_key":"hidden structured", "AWS_SECRET_ACCESS_KEY":"hidden aws"},
            {"args":serde_json::to_string(&nested.to_string()).unwrap()},
            format!("TOKEN={block} after"),
            format!("password=\"{block}\" after"),
            format!("--secret {block} after"),
            "-----BEGIN PRIVATE KEY-----\nprivate-body…",
        ]);
        value(&mut data);
        let once = data.clone();
        value(&mut data);
        assert_eq!(once, data);
        assert_eq!(data[0]["secret_access_key"], MASK);
        assert_eq!(data[2], "TOKEN=[REDACTED] after");
        assert_eq!(data[3], "password=[REDACTED] after");
        assert_eq!(data[4], "--secret [REDACTED] after");
        for sensitive in ["private-body", "hidden", "PRIVATE KEY"] {
            assert!(!data.to_string().contains(sensitive));
        }
        let encoded: String = serde_json::from_str(data[1]["args"].as_str().unwrap()).unwrap();
        let decoded: Value = serde_json::from_str(&encoded).unwrap();
        assert_eq!(decoded, json!({"secret_access_key":MASK,"safe":"visible"}));
        export(&mut data);
        assert_eq!(data, once);
    }

    #[test]
    fn windows_profiles_and_cross_platform_credential_paths() {
        let mut data = json!([
            r"\\?\C:\Users\Alex Doe\repo",
            "c:/users/alex/repo",
            r"D:\Users\Alex\src"
        ]);
        export(&mut data);
        assert_eq!(data, json!([r"~\repo", "~/repo", r"~\src"]));
        assert!(is_sensitive(Path::new(r"C:\repo\.env.local")));
    }

    #[test]
    fn redacts_tokens_adjacent_to_multilingual_text_and_pem_blocks() {
        let clean = text("確認用sk-hidden123456 を確認\n-----BEGIN PRIVATE KEY-----\nhidden\n-----END PRIVATE KEY-----");
        assert!(!clean.contains("hidden"));
        assert!(clean.starts_with("確認用[REDACTED]"));
    }

    #[test]
    fn nested_and_inline_credentials_are_removed() {
        let mut data = json!([
            {"type":"api-request-route","credential":{"id":"hidden"}},
            {"type":"session-owner","accountUuid":"hidden"},
            {"type":"api-request-blob","message":"hidden"},
            {"credentialID":"hidden","name":"visible","access_token":"hidden"},
            "API_KEY='hidden value' GITHUB_TOKEN=hidden Authorization: Bearer hidden",
            "Authorization: Basic hidden",
            "sk-proj-hidden0000 ghp_hidden12345 --password hidden Bearer hidden",
            r#"{"apiKey":"hidden"}"#,
        ]);
        value(&mut data);
        assert!(!data.to_string().contains("hidden"));
        assert_eq!(data[3]["name"], "visible");
        for name in [
            "auth.json",
            ".credentials.yaml",
            "service.json",
            ".env",
            ".env.local",
            "AUTH.JSON.bak-1",
            "rollout-sk-proj-hidden1234.jsonl",
        ] {
            assert!(is_sensitive(Path::new(name)));
        }
    }
    #[test]
    fn redacts_text_and_removes_opencode_credentials() {
        let mut record = json!({
            "credentialID": "credential-fixture-id",
            "command": "TOKEN=sk-fixture123456 bearer abcdefghijkl",
            "nested": {"authorization": "Bearer fixture-token"}
        });
        value(&mut record);
        assert!(record.get("credentialID").is_none());
        let encoded = record.to_string();
        assert!(!encoded.contains("sk-fixture123456"));
        assert!(!encoded.contains("abcdefghijkl"));
        assert!(!encoded.contains("fixture-token"));
        assert!(is_sensitive(Path::new("service.json")));
    }

    #[test]
    fn recursively_redacts_structured_and_json_encoded_secrets() {
        let mut record = json!({
            "token": "opaque-token",
            "nested": {
                "secret_key": "opaque-secret-key",
                "accessToken": "opaque-access-token"
            },
            "arguments": "{\"password\":\"opaque-password\",\"credentialID\":\"private-example\",\"nested\":{\"token\":\"opaque-nested-token\"}}",
            "items": ["{\"auth_token\":\"opaque-array-token\"}"]
        });
        value(&mut record);
        let encoded = record.to_string();
        for secret in [
            "opaque-token",
            "opaque-secret-key",
            "opaque-access-token",
            "opaque-password",
            "private-example",
            "opaque-nested-token",
            "opaque-array-token",
        ] {
            assert!(!encoded.contains(secret), "leaked {secret}: {encoded}");
        }
        assert_eq!(record["token"], "[REDACTED]");
        assert_eq!(record["nested"]["secret_key"], "[REDACTED]");
        let arguments: Value = serde_json::from_str(record["arguments"].as_str().unwrap()).unwrap();
        assert_eq!(arguments["password"], "[REDACTED]");
        assert!(arguments.get("credentialID").is_none());
        assert_eq!(arguments["nested"]["token"], "[REDACTED]");
        let malformed = text("{\"password\":\"opaque-unparsed\"");
        assert!(malformed.contains("[REDACTED]"));
        assert!(!malformed.contains("opaque-unparsed"));
    }
}
