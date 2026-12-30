//! Apply before deriving summaries, previews, search text or lazy payloads.
use regex::Regex;
use serde_json::Value;
use std::{borrow::Cow, path::Path, sync::LazyLock};

const MASK: &str = "[REDACTED]";

pub fn is_sensitive(path: &Path) -> bool {
    // Real xAI keys are far longer than a name such as `xai-inference`, which
    // must not hide a project's logs.
    let text = path.to_string_lossy();
    text.split("xai-")
        .skip(1)
        .any(|rest| rest.chars().take_while(char::is_ascii_alphanumeric).count() >= 40)
        || contains_secret(&text.replace("xai-", "-"))
        || text.split(['/', '\\']).any(|part| {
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
    matches!(mask(input), Cow::Owned(_))
}

// ASCII token boundaries keep searches fast on long multilingual tool output.
// The first two captures retain names of headers and assignments and CLI flags,
// never their values. The third keeps quotes balanced.
static SECRETS: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r#"(?ix)
    # Cookie headers hold several pairs, so mask through the last one. After an
    # unquoted `COOKIE=`, the value ends at a space.
    ((?-u:\b)(?:set-|[a-z0-9_]+_)?cookies?2?\\*["']?\s*(?::\s*\\*["']?|=\s*\\*["']))
        [^\s=;,"'\\]+=(?:"(?:\\.|[^"\\\r\n])*"|\\+"(?:[^"\\\r\n]|\\+[^"\\\r\n])*\\+"|[^;\r\n"'\\]*)
        (?:;[\ \t]*[^=;\r\n"'\\]*(?:=(?:"(?:\\.|[^"\\\r\n])*"|\\+"(?:[^"\\\r\n]|\\+[^"\\\r\n])*\\+"|[^;\r\n"'\\]*))?)*
    |((?-u:\b)(?:[a-z0-9_]+_)?(?:api[_-]?key|(?:access[_-]?|refresh[_-]?|auth[_-]?|private[_-]?)?token|password|passwd|(?:client[_-]?)?secret|secret_access_key|secret[_-]?key|credential(?:[_-]?id)?|authorization|cookies?)(?-u:\b)["']?\s*[:=]\s*|--(?:api-key|password|token|secret|cookie)\s+)
    (?:"(?:\\.|[^"\\])*"|'[^']*'|(?:(?:bearer|basic)\s+)?["']?[^\s,;}"'&]+)
    |(?-u:\b)bearer\s+[a-z0-9._~+/=-]+
    # No boundary: an escape such as `\n` or `%3D` can precede the key.
    |xai-(["']{0,2})[a-z0-9_-]{8,}
    |(?-u:\b)(?:(?:sk-|rk-|key-|glpat-|hf_)[a-z0-9_-]{8,}|gh[pousr]_[a-z0-9_]{8,}|github_pat_[a-z0-9_]+|xox[baprs]-[a-z0-9-]+|AKIA[A-Z0-9]{16}|AIza[a-z0-9_-]{30,}|eyJ[a-z0-9_-]+\.[a-z0-9_-]+\.[a-z0-9_-]+)
        "#,
    ).unwrap()
});

// Credentials in URLs, between the scheme and the `@` before the host. Slashes
// can be escaped, as some programs do in JSON. This is a
// separate search because an unfinished password would otherwise be rescanned
// after every other match on the same line.
static URLS: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r#"(?ix)
    # A password may contain an unescaped `@`, and in database URLs also a `/`.
    # Excluding `?` there keeps a port apart from an `@` in the query.
    ((?:postgres|mysql|mariadb|mongodb|redis|amqp)[a-z0-9+]*:\\*/\\*/)[^\s:/"'`<>\\]*:[^\s?"'`<>\\]*(@)
    |(:\\*/\\*/)[^\s:/"'`<>\\]*:[^\s/"'`<>\\]*(@)
    # Git hosts accept a token alone in place of the user name.
    |(https?:\\*/\\*/)[^\s/?\#"'`<>\\]+(@)
        "#,
    )
    .unwrap()
});

// The same, percent-encoded inside another URL. `%2F` ends the host.
static ENCODED_URLS: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)(%3A%2F%2F)(?:[a-z0-9._~!$*+'()-]|%[013-9a-f][0-9a-f]|%2[0-9a-e])*(%40)")
        .unwrap()
});

// Many programs have a `-b` flag. For curl it can hold cookies.
static CURL_COOKIE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r#"(?xmR)(\s-b\s*)(?:
        # More text can follow a closing quote directly, but not a new command. An
        # unclosed quote ends with the line, or crafted text would be rescanned.
        (?:"[^"=\r\n]+=(?:\\.|[^"\\\r\n])*\\?(?:"|$)|'[^'=\r\n]+=[^'\r\n]*(?:'|$))
            (?:[^\s"';&|<>()`]|"(?:\\.|[^"\\\r\n])*\\?(?:"|$)|'[^'\r\n]*(?:'|$))*
        |[^\s"'=]+=(?:[^\s"']|"(?:\\.|[^"\\\r\n])*\\?(?:"|$)|'[^'\r\n]*(?:'|$))+)"#,
    )
    .unwrap()
});

fn mask(input: &str) -> Cow<'_, str> {
    let mut text = Cow::Borrowed(input);
    let mut apply = |pattern: &Regex, kept: &str| {
        if let Cow::Owned(masked) = pattern.replace_all(&text, kept) {
            text = Cow::Owned(masked);
        }
    };
    apply(&PEM, MASK);
    apply(&URLS, "${1}${3}${5}[REDACTED]${2}${4}${6}");
    apply(&ENCODED_URLS, "${1}[REDACTED]${2}");
    if input.contains("curl") {
        apply(&CURL_COOKIE, "${1}[REDACTED]");
    }
    apply(&SECRETS, "${1}${2}[REDACTED]${3}");
    text
}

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
    let masked = mask(input);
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
                    // Without a separator, as in `sessionCookie`.
                    "cookie",
                    "cookies",
                ]
                .iter()
                .any(|suffix| key.ends_with(suffix))
                {
                    *item = Value::String(MASK.into());
                }
                true
            });
            // Recorded HTTP headers can be lists of names and values.
            let header = map.get("name").and_then(Value::as_str);
            if header.is_some_and(|name| {
                name.eq_ignore_ascii_case("cookie") || name.eq_ignore_ascii_case("set-cookie")
            }) {
                if let Some(value) = map.get_mut("value") {
                    *value = Value::String(MASK.into());
                }
            }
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
    fn redacts_xai_keys_inside_json_and_urls() {
        let key = "xai-hidden0123456789";
        let mut data = json!({
            "note": format!("use {key} here"),
            "encoded": format!(r#"{{"args":["{key}"]}}"#),
            "url": format!("https://api.example.com/v1?k={key}&page=2"),
        });
        value(&mut data);
        assert!(!data.to_string().contains("hidden"), "{data}");
        assert_eq!(
            data["url"],
            "https://api.example.com/v1?k=[REDACTED]&page=2"
        );
        for (input, expected) in [
            // Clipped JSON stays text, so an escape can precede the key.
            (
                format!(r#"{{"out":"line\n{key}"#),
                r#"{"out":"line\n[REDACTED]"#,
            ),
            (
                format!("https://example.com/?next=%3Fk%3D{key}"),
                "https://example.com/?next=%3Fk%3D[REDACTED]",
            ),
            (
                format!("{key}-Cookie: sid=hidden1"),
                "[REDACTED]: sid=hidden1",
            ),
            (
                "curl -H \"X-Key: xai-\"hidden0123 u".into(),
                "curl -H \"X-Key: [REDACTED]\" u",
            ),
            ("the xai-org account".into(), "the xai-org account"),
        ] {
            assert_eq!(text(&input), expected);
        }
        let long = format!("/logs/xai-{}.jsonl", "a1".repeat(40));
        assert!(is_sensitive(Path::new(&long)));
        assert!(is_sensitive(Path::new(&long.to_uppercase())));
        assert!(!is_sensitive(Path::new(
            "/logs/-work-xai-inference/a.jsonl"
        )));
        assert!(!is_sensitive(Path::new(
            "/logs/-work-xai-inference-service-with-a-very-long-project-name/a.jsonl"
        )));
        assert!(is_sensitive(Path::new(
            "/logs/xai-cache-sk-hidden1234/a.jsonl"
        )));
        assert!(is_sensitive(Path::new(
            "/logs/rollout-fooxai-sk-hidden1234.jsonl"
        )));
        assert!(is_sensitive(Path::new(
            "/logs/xai-cache-AKIAABCDEFGHIJKLMNOP/a.jsonl"
        )));
    }

    #[test]
    fn redacts_credentials_in_urls_only() {
        for (input, expected) in [
            (
                "postgresql://app:hidden@db:5432/main",
                "postgresql://[REDACTED]@db:5432/main",
            ),
            (
                "postgresql+psycopg2://app:hid/den@h@db/main?ssl=1",
                "postgresql+psycopg2://[REDACTED]@db/main?ssl=1",
            ),
            (
                r#"response={"dsn":"postgres:\/\/app:hidden@db\/main"}"#,
                r#"response={"dsn":"postgres:\/\/[REDACTED]@db\/main"}"#,
            ),
            ("redis://:hidden@cache/0", "redis://[REDACTED]@cache/0"),
            (
                "mongodb+srv://a:hidden@h1:1,h2:2/x",
                "mongodb+srv://[REDACTED]@h1:1,h2:2/x",
            ),
            (
                "git clone https://bot:hid@den@example.com/a.git",
                "git clone https://[REDACTED]@example.com/a.git",
            ),
            (
                "https://hidden@example.com/a.git",
                "https://[REDACTED]@example.com/a.git",
            ),
            (
                "ftp://me:hid?den#1@example.com",
                "ftp://[REDACTED]@example.com",
            ),
            (
                "https://p.example/?u=https%3A%2F%2Fbot%3Ahidden%40git.example%2Fa",
                "https://p.example/?u=https%3A%2F%2F[REDACTED]%40git.example%2Fa",
            ),
            (
                "https://p.example/?u=https%3A%2F%2Fa%3Ahid(den)'s%40db.example",
                "https://p.example/?u=https%3A%2F%2F[REDACTED]%40db.example",
            ),
            (
                r#"psql \"postgres://a:hidden@h/d\" -c x"#,
                r#"psql \"postgres://[REDACTED]@h/d\" -c x"#,
            ),
        ] {
            assert_eq!(text(input), expected);
            // Masked text can be masked again, for example on export.
            assert_eq!(text(expected), expected);
            let mut data = json!({"items": [input]});
            value(&mut data);
            assert_eq!(data["items"][0], expected);
        }
        for plain in [
            "http://localhost:4873/@scope/pkg",
            "postgres://db:5432/main?application_name=a@b",
            "ssh://git@example.com/a.git",
            "https://example.com/a?mail=b@c.example",
            "https://example.com?mail=b@c.example",
            "git@example.com:a/b.git",
            "https://p.example/?u=https%3A%2F%2Fgit.example%2Fa%3Fm%3Db%40c",
            "https://medium.example/@author",
        ] {
            assert_eq!(text(plain), plain);
        }
    }

    #[test]
    fn masking_stays_linear_on_a_line_without_spaces() {
        let line = "postgres://u:pxai-abcdefgh/https%3A%2F%2Fu%3Ap%40h/".repeat(20_000);
        let start = std::time::Instant::now();
        assert!(!text(&line).contains("abcdefgh"));
        // About a second in a debug build. Quadratic scanning takes minutes.
        assert!(start.elapsed().as_secs() < 30);
    }

    #[test]
    fn redacts_cookies_in_headers_flags_and_json() {
        for (input, expected) in [
            (
                "Cookie: sid=hidden1; theme=hidden2\r\nHost: example.com",
                "Cookie: [REDACTED]\r\nHost: example.com",
            ),
            (
                "Set-Cookie: sid=\"hidden 1\"; Path=/; HttpOnly\nx",
                "Set-Cookie: [REDACTED]\nx",
            ),
            (
                "curl -H 'Cookie: a=hidden1; b=hidden2' https://example.com",
                "curl -H 'Cookie: [REDACTED]' https://example.com",
            ),
            (
                r#"curl -H "cookie: a=hidden1; b=hidden2" "https://example.com""#,
                r#"curl -H "cookie: [REDACTED]" "https://example.com""#,
            ),
            (
                "curl --cookie 'a=hidden1; b=hidden2' -b 'c=hidden3; d=hidden4' -b e=hidden5 u",
                "curl --cookie [REDACTED] -b [REDACTED] -b [REDACTED] u",
            ),
            (
                r#"Cookie: a="hidden1\hidden2"; b=hidden3"#,
                "Cookie: [REDACTED]",
            ),
            (
                r#"curl -H "Cookie: a=\"hidden1\\hidden2\"; b=hidden3" https://example.com"#,
                r#"curl -H "Cookie: [REDACTED]" https://example.com"#,
            ),
            (
                r#"curl -H "Cookie: a=\"hidden1\"; b=hidden2" https://example.com"#,
                r#"curl -H "Cookie: [REDACTED]" https://example.com"#,
            ),
            (
                r#"-d "{\"Cookie\": \"a=hidden1; b=hidden2\"}""#,
                r#"-d "{\"Cookie\": \"[REDACTED]\"}""#,
            ),
            (
                "curl -ba=hidden1 -b b='hidden 2' -b c=\"hidden 3\"hidden4 u",
                "curl -b[REDACTED] -b [REDACTED] -b [REDACTED] u",
            ),
            (
                "curl -b 'sid=hidden1;'theme=hidden2 -b \"a=hidden3;\"'b=hidden4' u",
                "curl -b [REDACTED] -b [REDACTED] u",
            ),
            (
                "curl -b 'sid=hidden1';echo ok && curl -b \"a=hidden2\"|wc",
                "curl -b [REDACTED];echo ok && curl -b [REDACTED]|wc",
            ),
            (
                r#"$(curl -b 'a=hidden1;'"b=hidden2\" hidden3") curl -b 'a=hidden4'>out"#,
                "$(curl -b [REDACTED]) curl -b [REDACTED]>out",
            ),
            (
                "curl -b 'a=hidden1\r\ncurl -b a=\"hidden2 \\\nok",
                "curl -b [REDACTED]\r\ncurl -b [REDACTED]\nok",
            ),
            (
                r#"curl -b "sid=\"hidden1\"; theme=hidden2" u"#,
                "curl -b [REDACTED] u",
            ),
            ("COOKIE=sid=hidden1 npm test", "COOKIE=[REDACTED] npm test"),
            (
                "SESSION_COOKIE=hidden1 run",
                "SESSION_COOKIE=[REDACTED] run",
            ),
        ] {
            assert_eq!(text(input), expected);
            assert_eq!(text(expected), expected);
        }
        let mut data = json!({
            "headers": {"Cookie": "a=hidden", "set-cookie": ["b=hidden"], "Accept": "*/*"},
            "cookies": [{"name": "sid", "value": "hidden"}],
            "sessionCookie": "c=hidden; d=hidden",
            "body": r#"{"cookie":"a=hidden"}"#,
            "har": [{"name": "Cookie", "value": "a=hidden"}],
            "remotes": {"https://bot:hidden@example.com": 1, "https%3A%2F%2Fb%3Ahidden%40h": 2},
        });
        value(&mut data);
        assert!(!data.to_string().contains("hidden"), "{data}");
        assert_eq!(data["headers"]["Accept"], "*/*");
        for plain in [
            "git checkout -b feature=cleanup",
            "curl --cookie-jar jar.txt -b jar.txt u",
            "Clear your cookies, then retry",
        ] {
            assert_eq!(text(plain), plain);
        }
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
