//! Random secrets in random places must not reach the index or an export.
//!
//! Each case writes one text with a made-up secret into logs of several harnesses,
//! syncs them into a database file and exports the sessions. No part of the secret
//! may remain in any table, in the database file or in the exported file, which is
//! written once with and once without the additional masking of exports.
//!
//! The cases are the same in every run. To search further:
//! `PROPTEST_CASES=5000 PROPTEST_RNG_SEED=7 cargo test -p stratum-core --test masking_properties`
use anyhow::{ensure, Context, Result};
use proptest::{
    collection::vec,
    prelude::*,
    sample::select,
    test_runner::{RngSeed, TestCaseError, TestRunner},
};
use rusqlite::{params, types::ValueRef, Connection, OpenFlags};
use serde_json::{json, Value};
use std::{
    fs,
    path::{Path, PathBuf},
};
use stratum_adapters::{
    claude_code::ClaudeCode, codex::Codex, export_dataset, grok::Grok, pi::PiAdapter,
};
use stratum_core::Store;
use stratum_types::HarnessAdapter;

/// In front of every secret, to prove that the text around it was indexed.
const KEPT: &str = "kept-before-the-secret";
/// Behind every secret, to prove that the masking ends.
const AFTER: &str = "kept-after-the-secret";
const ID: &str = "00000000-0000-4000-8000-000000000001";
const CASES: u32 = 48;

// ---------------------------------------------------------------- the check

/// One content block of a tool result. Grok 2 drops some kinds of blocks.
#[derive(Clone, Debug)]
struct Block {
    text: String,
    dropped: Option<Dropped>,
}

#[derive(Clone, Copy, Debug)]
enum Dropped {
    /// A block of a type that is not shown, with its text in the usual field.
    Hook,
    /// The text is deep inside other fields.
    Nested,
    /// Not even an object.
    Bare,
}

impl Block {
    fn shown(text: &str) -> Self {
        Self {
            text: text.into(),
            dropped: None,
        }
    }

    fn json(&self) -> Value {
        let text = &self.text;
        match self.dropped {
            None => json!({"type": "text", "text": text}),
            Some(Dropped::Hook) => json!({"type": "hook", "text": text}),
            Some(Dropped::Nested) => json!({"type": "hook", "data": {"lines": ["a", text]}}),
            Some(Dropped::Bare) => json!(text),
        }
    }
}

/// What one case writes into the logs.
#[derive(Clone, Debug)]
struct Case {
    /// The text that holds the whole secret.
    text: String,
    /// The output of a tool in several blocks.
    blocks: Vec<Block>,
    /// The words of a command that a script of Codex ran without a shell.
    argv: Vec<String>,
    /// The same as the input of a tool.
    words: Vec<String>,
    /// Every part of the secret that is random. None of it may remain.
    secret: Vec<String>,
}

impl Case {
    fn new(text: String, secret: Vec<String>) -> Self {
        let blocks = vec![Block::shown(&text)];
        Self {
            text,
            blocks,
            argv: vec![],
            words: vec![],
            secret,
        }
    }
}

/// Returns the places where a part of the secret remains.
fn leaks(case: &Case) -> Result<Vec<String>> {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    let database = root.join("index.sqlite3");
    let mut store = Store::open(&database)?;
    let logs: [(&dyn HarnessAdapter, PathBuf); 5] = [
        (
            &Codex(root.into()),
            compressed(codex(root, "packed", case)?)?,
        ),
        (&ClaudeCode(root.into()), claude(root, case)?),
        (&Codex(root.into()), codex(root, "codex", case)?),
        (&PiAdapter, pi(root, case)?),
        (&Grok(root.into()), grok(root, case)?),
    ];
    let mut sessions = vec![];
    for (adapter, log) in &logs {
        let ids = store.sync_file(*adapter, log, false)?.context("skipped")?;
        for id in ids {
            let session = store.session_for_export(&id)?;
            ensure!(
                [KEPT, AFTER]
                    .iter()
                    .all(|kept| format!("{session:?}").contains(kept)),
                "{id} lacks the text around the secret"
            );
            sessions.push(session);
        }
    }
    ensure!(sessions.len() == logs.len(), "a log was not indexed");

    let mut places = vec![];
    for redact in [true, false] {
        let path = root.join(format!("export-{redact}.jsonl"));
        export_dataset(&sessions, &path, redact)?;
        places.push((format!("export, redact={redact}"), fs::read(path)?));
    }
    places.extend(tables(&database)?);
    drop(store);
    // What a table no longer shows can still be in the file.
    for entry in fs::read_dir(root)? {
        let path = entry?.path();
        let name = path.file_name().unwrap().to_string_lossy().into_owned();
        if name.starts_with("index.sqlite3") {
            places.push((format!("file {name}"), fs::read(path)?));
        }
    }
    Ok(places
        .into_iter()
        .filter(|(_, bytes)| remains(bytes, &case.secret))
        .map(|(place, _)| place)
        .collect())
}

/// Searches for pieces of eight characters, so a masked half does not hide the rest.
fn remains(bytes: &[u8], secret: &[String]) -> bool {
    let text = String::from_utf8_lossy(bytes);
    let mut pieces = secret.iter().flat_map(|part| {
        assert!(part.is_ascii() && part.len() >= 8);
        (0..=part.len() - 8).map(|i| &part[i..][..8])
    });
    pieces.any(|piece| text.contains(piece))
}

/// Every value of every table, including the ones behind the search.
fn tables(path: &Path) -> Result<Vec<(String, Vec<u8>)>> {
    let db = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    let names = db
        .prepare("SELECT name FROM sqlite_schema WHERE type='table'")?
        .query_map([], |row| row.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    ensure!(names.iter().any(|name| name == "payloads"));
    let mut found = vec![];
    for name in names {
        let mut bytes = vec![];
        let mut statement = db.prepare(&format!("SELECT * FROM \"{name}\""))?;
        let columns = statement.column_count();
        let mut rows = statement.query([])?;
        while let Some(row) = rows.next()? {
            for column in 0..columns {
                if let ValueRef::Text(value) | ValueRef::Blob(value) = row.get_ref(column)? {
                    bytes.extend(value);
                    bytes.push(b'\n');
                }
            }
        }
        found.push((format!("table {name}"), bytes));
    }
    Ok(found)
}

fn holds(case: Case) -> Result<(), TestCaseError> {
    let places = leaks(&case).map_err(|err| TestCaseError::fail(format!("{err:#}")))?;
    prop_assert!(places.is_empty(), "LEAK into {places:?}");
    Ok(())
}

/// Fixed cases, so that a pull request cannot fail because of a text it did not touch.
fn check(cases: impl Strategy<Value = Case>) {
    let mut config = ProptestConfig {
        failure_persistence: None,
        ..ProptestConfig::default()
    };
    if std::env::var_os("PROPTEST_CASES").is_none() {
        config.cases = CASES;
    }
    config.cases = config.cases.max(1);
    if config.rng_seed == RngSeed::Random {
        config.rng_seed = RngSeed::Fixed(1);
    }
    let seed = config.rng_seed;
    if let Err(err) = TestRunner::new(config).run(&cases, holds) {
        panic!("{seed:?}: {err}");
    }
}

// ----------------------------------------------------------------- the logs

fn write_log(path: PathBuf, rows: &[Value]) -> Result<PathBuf> {
    fs::create_dir_all(path.parent().unwrap())?;
    let log: String = rows.iter().map(|row| format!("{row}\n")).collect();
    fs::write(&path, log)?;
    Ok(path)
}

/// Harnesses other than Grok 2 get every block as text.
fn text_blocks(case: &Case) -> Vec<Value> {
    let shown = |block: &Block| Block::shown(&block.text).json();
    case.blocks.iter().map(shown).collect()
}

fn claude(root: &Path, case: &Case) -> Result<PathBuf> {
    let text = &case.text;
    let row = |role: &str, content: Value| {
        json!({"type": role, "sessionId": "claude", "cwd": "/work",
            "timestamp": "2026-01-02T00:00:00Z", "message": {"content": content}})
    };
    let result = |id: &str, content: Value| {
        row(
            "user",
            json!([{"type": "tool_result", "tool_use_id": id, "content": content}]),
        )
    };
    let rows = [
        row("user", json!(text)),
        row("assistant", json!([{"type": "thinking", "thinking": text}])),
        row("assistant", json!([{"type": "text", "text": text}])),
        row(
            "assistant",
            json!([{"type": "tool_use", "id": "a", "name": "Bash", "input": {"command": text}}]),
        ),
        result("a", json!(text)),
        row(
            "assistant",
            json!([{"type": "tool_use", "id": "b", "name": "Note", "input": {"lines": [text]}}]),
        ),
        result("b", json!(text_blocks(case))),
        row(
            "assistant",
            json!([{"type": "tool_use", "id": "c", "name": "Run", "input": {"argv": case.words}}]),
        ),
        json!({"type": "custom-title", "sessionId": "claude", "customTitle": text}),
    ];
    write_log(root.join("projects/app/claude.jsonl"), &rows)
}

/// Codex compresses logs that it no longer writes to.
fn compressed(log: PathBuf) -> Result<PathBuf> {
    let packed = log.with_extension("jsonl.zst");
    fs::write(&packed, zstd::encode_all(&*fs::read(&log)?, 3)?)?;
    fs::remove_file(log)?;
    Ok(packed)
}

fn codex(root: &Path, id: &str, case: &Case) -> Result<PathBuf> {
    let text = &case.text;
    let item = |payload: Value| json!({"timestamp": "2026-01-02T00:00:00Z", "type": "response_item", "payload": payload});
    let ran = |id: &str, argv: Value| {
        json!({"timestamp": "2026-01-02T00:00:00Z", "type": "event_msg", "payload": {
            "type": "item_completed", "item": {"type": "CommandExecution", "id": id,
            "command": argv, "cwd": "/work", "status": "failed", "exit_code": 1,
            "aggregated_output": text}}})
    };
    let rows = [
        json!({"type": "session_meta", "payload": {"id": id, "cwd": "/work"}}),
        item(json!({"type": "message", "role": "user",
            "content": [{"type": "input_text", "text": text}]})),
        item(json!({"type": "reasoning", "summary": [{"type": "summary_text", "text": text}]})),
        item(
            json!({"type": "function_call", "call_id": "a", "name": "exec_command",
            "arguments": json!({"cmd": text}).to_string()}),
        ),
        item(json!({"type": "function_call_output", "call_id": "a", "output": text})),
        item(
            json!({"type": "custom_tool_call", "call_id": "b", "name": "apply_patch",
            "input": text}),
        ),
        item(json!({"type": "custom_tool_call_output", "call_id": "b",
            "output": text_blocks(case)})),
        item(
            json!({"type": "function_call", "call_id": "e", "name": "shell",
            "arguments": json!({"command": case.words}).to_string()}),
        ),
        ran("c", json!(["bash", "-lc", text])),
        ran("d", json!(case.argv)),
    ];
    write_log(root.join(format!("sessions/rollout-{id}.jsonl")), &rows)
}

fn pi(root: &Path, case: &Case) -> Result<PathBuf> {
    let text = &case.text;
    let message = |message: Value| json!({"type": "message", "message": message});
    let rows = [
        json!({"type": "session", "version": 3, "id": "pi", "cwd": "/work"}),
        message(json!({"role": "user", "content": text})),
        message(json!({"role": "assistant", "content": [
            {"type": "toolCall", "id": "a", "name": "bash", "arguments": {"command": text}}]})),
        message(
            json!({"role": "toolResult", "toolCallId": "a", "toolName": "bash",
            "content": text_blocks(case)}),
        ),
        // Each of these blocks becomes an event of its own.
        message(json!({"role": "assistant", "content": text_blocks(case)})),
    ];
    write_log(root.join("pi/pi.jsonl"), &rows)
}

/// One protobuf message.
#[derive(Default)]
struct Record(Vec<u8>);

impl Record {
    fn varint(&mut self, mut value: u64) {
        while value > 0x7f {
            self.0.push((value as u8) | 0x80);
            value >>= 7;
        }
        self.0.push(value as u8);
    }

    fn bytes(mut self, field: u64, value: impl AsRef<[u8]>) -> Self {
        self.varint((field << 3) | 2);
        self.varint(value.as_ref().len() as u64);
        self.0.extend(value.as_ref());
        self
    }
}

/// A Grok 2 session with a prompt, a text, and one tool call with its result.
fn grok(root: &Path, case: &Case) -> Result<PathBuf> {
    let path = root
        .join("agent-host/sessions")
        .join(ID)
        .join("session.sqlite");
    fs::create_dir_all(path.parent().unwrap())?;
    let db = Connection::open(&path)?;
    db.execute_batch(
        "CREATE TABLE ItemTable(key TEXT UNIQUE ON CONFLICT REPLACE, value BLOB);
         CREATE TABLE cursorDiskKV(key TEXT UNIQUE ON CONFLICT REPLACE, value BLOB);",
    )?;
    let mut count = 0;
    let mut save = |value: &[u8]| -> Result<[u8; 32]> {
        count += 1;
        let key = format!("agentKv:blob:{}", format!("{count:02x}").repeat(32));
        db.execute("INSERT INTO cursorDiskKV VALUES(?,?)", params![key, value])?;
        Ok([count; 32])
    };
    let blocks: Vec<_> = case.blocks.iter().map(Block::json).collect();
    let messages = [
        json!({"role": "assistant", "content": [{"type": "tool-call", "toolCallId": "a",
            "toolName": "Shell", "args": {"command": case.text}}]}),
        json!({"role": "tool", "content": [{"type": "tool-result", "toolCallId": "a",
            "toolName": "Shell", "result": blocks}]}),
    ];
    let prompt = save(&Record::default().bytes(1, &case.text).0)?;
    let text = Record::default().bytes(1, &case.text);
    let text = save(&Record::default().bytes(1, text.0).0)?;
    let tool = save(
        &Record::default()
            .bytes(2, Record::default().bytes(57, "a").0)
            .0,
    )?;
    let turn = Record::default()
        .bytes(1, prompt)
        .bytes(2, text)
        .bytes(2, tool);
    let turn = save(&Record::default().bytes(1, turn.0).0)?;
    let mut list = Record::default();
    for message in messages {
        list = list.bytes(1, save(message.to_string().as_bytes())?);
    }
    save(&list.bytes(8, turn).0)?;
    let root = format!("{count:02x}").repeat(32);
    let manifest = json!({"sessionId": ID, "latestRootBlobIdHex": root, "createdAtMs": 1});
    db.execute(
        "INSERT INTO ItemTable VALUES('agentHost:sessionManifest',?)",
        [manifest.to_string()],
    )?;
    db.close().map_err(|(_, err)| err)?;
    Ok(path)
}

// -------------------------------------------------------------- the secrets

/// A random part of a secret. Shrinking would only turn it into repeated letters.
fn part() -> impl Strategy<Value = String> {
    "[a-z][a-z0-9]{9,15}".no_shrink()
}

/// How a shell word is written.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Quotes {
    None,
    Single,
    Double,
    /// `$'..'`
    Ansi,
    /// `a"..."`, which the shell joins to one word.
    Joined,
}

const QUOTES: [Quotes; 4] = [Quotes::None, Quotes::Single, Quotes::Double, Quotes::Ansi];
const JOINED: [Quotes; 5] = [
    Quotes::None,
    Quotes::Single,
    Quotes::Double,
    Quotes::Ansi,
    Quotes::Joined,
];

impl Quotes {
    /// What can separate two parts of a value. The first is always harmless.
    fn separators(self) -> &'static [&'static str] {
        match self {
            Quotes::None => &["-", ",", r"\ ", r"\;\ ", r"\'", "\\\n"],
            Quotes::Single => &["-", " ", "\n", "; ", "\"", r"'\''"],
            Quotes::Double | Quotes::Joined => &["-", " ", "\n", "; ", "'", "\\\""],
            Quotes::Ansi => &["-", " ", "\n", "; ", r"\n", r"\'", r"\x20"],
        }
    }

    fn word(self, value: &str) -> String {
        match self {
            Quotes::None => value.into(),
            Quotes::Single => format!("'{value}'"),
            Quotes::Double => format!("\"{value}\""),
            Quotes::Ansi => format!("$'{value}'"),
            Quotes::Joined => format!("a\"{value}\""),
        }
    }
}

/// The text around a secret.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Place {
    /// On a line of its own.
    Line,
    /// In the middle of a line.
    Inline,
    /// In a string of a JSON document, which is the whole text.
    Json,
    /// The same, but the document is itself a string in another one.
    JsonTwice,
    /// In a string of a JSON document that follows other text.
    JsonInText,
    /// The same, and the secret ends the string.
    JsonInTextEnd,
    /// The same, one level deeper.
    JsonTwiceInText,
}

const PLACES: [Place; 7] = [
    Place::Line,
    Place::Inline,
    Place::Json,
    Place::JsonTwice,
    Place::JsonInText,
    Place::JsonInTextEnd,
    Place::JsonTwiceInText,
];

impl Place {
    /// Whether the text looks like JSON but cannot be decoded as a whole.
    fn embedded(self) -> bool {
        matches!(
            self,
            Place::JsonInText | Place::JsonInTextEnd | Place::JsonTwiceInText
        )
    }

    fn put(self, text: &str) -> String {
        let json = |out: String| json!({"note": KEPT, "out": out, "rest": AFTER}).to_string();
        let middle = json(format!("run {text} next"));
        match self {
            Place::Line => format!("{KEPT}\n{text}\n{AFTER}"),
            Place::Inline => format!("{KEPT} 実行 {text} {AFTER}"),
            Place::Json => middle,
            Place::JsonTwice => json!({"log": middle}).to_string(),
            Place::JsonInText => format!("{KEPT} result: {middle}"),
            Place::JsonInTextEnd => format!("{KEPT} result: {}", json(text.into())),
            Place::JsonTwiceInText => format!("{KEPT} result: {}", json!({"log": middle})),
        }
    }
}

const PREFIXES: [&str; 16] = [
    "sk_live_",
    "rk_test_",
    "sk-proj-",
    "sk-",
    "rk-",
    "key-",
    "glpat-",
    "hf_",
    "ghp_",
    "gho_",
    "github_pat_",
    "xoxb-",
    "AKIA",
    "AIza",
    "eyJ",
    "xai-",
];
const TOKEN_FORMS: [&str; 8] = [
    "Authorization: token {}",
    r"a\ntoken={}",
    "export GITHUB_TOKEN={}",
    "OPENAI_API_KEY={}",
    "tool --token {}",
    "tool --api-key {}",
    "tool --token={}",
    "secret: {}",
];
const PASSWORD_FORMS: [&str; 10] = [
    "export DB_PASSWORD={}",
    "PGPASSWORD={} psql -h db",
    "MYSQL_PWD={} mysql db",
    "SSHPASS={} sshpass -e ssh host",
    r"a\nPASSWORD={}",
    "password={}",
    "password: {}",
    "tool --password {}",
    "tool --password={}",
    "PASSWD={}",
];
/// Arguments of programs whose flags do not say that a password follows.
const ARGUMENT_FORMS: [&str; 17] = [
    "curl -su user:{} https://example.com",
    "curl -sMu user:{} https://example.com",
    "curl -sbu user:{} https://example.com",
    "sshpass -p {} ssh user@host",
    "sshpass -v -p{} ssh user@host",
    "mysql -u root -p{} db",
    "sshpass \\\n  -p {} ssh user@host",
    "mysqldump -h db -uroot -p{} db > out.sql",
    "docker exec db mariadb -p{} -e 'select 1; select 2'",
    "curl -u user:{} https://example.com",
    "curl -sSu user:{} https://example.com",
    "curl -X POST --user user:{} https://example.com",
    "curl --user=user:{} -d 'a; b' https://example.com",
    "cd /a && curl -H 'A: b' -uuser:{} https://example.com",
    r"a\nmysql -p{} db",
    "curl\t-s\t-u\tuser:{} https://example.com",
    "curl -s \\\n  -u \\\n  user:{} https://example.com",
];
const COOKIE_FORMS: [&str; 5] = [
    "curl -b {} https://example.com",
    "curl --cookie {} https://example.com",
    "curl --cookie={} https://example.com",
    "curl -H {C} https://example.com",
    "curl --header {C} https://example.com",
];

/// `value` is random, made of the parts with the separator between them.
fn fill(form: &str, quotes: Quotes, value: &str) -> String {
    if form.contains("{C}") {
        // The header is one word, so an unquoted space has to be escaped.
        let space = if quotes == Quotes::None { r"\ " } else { " " };
        return form.replace("{C}", &quotes.word(&format!("Cookie:{space}{value}")));
    }
    form.replace("{}", &quotes.word(value))
}

fn prefixed(prefix: &str, parts: &[String]) -> (String, Vec<String>) {
    let body = parts.concat();
    let body = match prefix {
        "AKIA" => body[..16].to_uppercase(),
        "AIza" => format!("{body}{body}{body}"),
        "eyJ" => {
            return (
                format!("eyJ{}.{}.{}", parts[0], parts[1], parts[0]),
                parts.to_vec(),
            )
        }
        _ => body,
    };
    (format!("{prefix}{body}"), vec![body])
}

/// The lines of a private key, and the random part of them.
fn key() -> impl Strategy<Value = (Vec<String>, Vec<String>)> {
    (
        select(vec!["", "RSA ", "EC ", "OPENSSH ", "ENCRYPTED ", "PGP "]),
        vec("[A-Za-z0-9]{64}".no_shrink(), 1..6),
    )
        .prop_map(|(label, body)| {
            let end = if label == "PGP " { " BLOCK" } else { "" };
            let mut lines = vec![format!("-----BEGIN {label}PRIVATE KEY{end}-----")];
            lines.extend(body.iter().cloned());
            lines.push(format!("-----END {label}PRIVATE KEY{end}-----"));
            (lines, body)
        })
}

/// A private key in the output of a tool, cut into blocks at random places. Some of
/// the blocks are not shown.
fn key_across_blocks() -> impl Strategy<Value = Case> {
    let kind = select(vec![
        None,
        Some(Dropped::Hook),
        Some(Dropped::Nested),
        Some(Dropped::Bare),
    ]);
    (
        key(),
        select(vec!["\n", "\r\n"]),
        vec((any::<prop::sample::Index>(), kind.clone()), 1..5),
        kind,
    )
        .prop_map(|((lines, secret), newline, cuts, first)| {
            let key = lines.join(newline);
            // A first line that is itself cut is a known limit.
            let begin = lines[0].len();
            let mut cuts: Vec<_> = cuts
                .into_iter()
                .map(|(at, kind)| (begin + at.index(key.len() - begin), kind))
                .collect();
            cuts.sort_by_key(|(at, _)| *at);
            let mut blocks = vec![Block::shown(KEPT)];
            let (mut start, mut dropped) = (0, first);
            for (at, next) in cuts {
                blocks.push(Block {
                    text: key[start..at].into(),
                    dropped,
                });
                (start, dropped) = (at, next);
            }
            blocks.push(Block {
                text: format!("{}\n{AFTER}", &key[start..]),
                dropped,
            });
            Case {
                text: format!("{KEPT}\n{key}\n{AFTER}"),
                blocks,
                argv: vec![],
                words: vec![],
                secret,
            }
        })
}

#[test]
fn a_private_key_across_shown_and_discarded_blocks() {
    check(key_across_blocks());
}

/// A value of several parts, and the separator between them.
fn value(quotes: Quotes) -> impl Strategy<Value = (Vec<String>, String)> {
    (vec(part(), 2..4), select(quotes.separators()))
        .prop_map(|(parts, separator)| (parts.clone(), parts.join(separator)))
}

fn places() -> impl Strategy<Value = Place> {
    select(PLACES.to_vec())
}

fn written(forms: &'static [&'static str]) -> impl Strategy<Value = Case> {
    (select(forms), select(JOINED.to_vec()), places()).prop_flat_map(|(form, quotes, place)| {
        // After a colon there is no shell word, and a quote within a word of prose does not
        // go on to the next line.
        let prose = quotes == Quotes::Joined && form.contains(": {}");
        value(quotes)
            .prop_filter("no shell word", move |(_, value)| {
                !(prose && value.contains('\n'))
            })
            .prop_map(move |(parts, value)| {
                Case::new(place.put(&fill(form, quotes, &value)), parts)
            })
    })
}

#[test]
fn private_keys() {
    let forms = vec![
        "{}",
        "KEY={}",
        "echo {} > id",
        "PRIVATE_KEY={}",
        "password={}",
    ];
    let newlines = vec!["\n", "\r\n", "\\n"];
    let quotes = select(QUOTES.to_vec());
    check(
        (key(), select(newlines), select(forms), quotes, places()).prop_map(
            |((lines, secret), newline, form, quotes, place)| {
                Case::new(place.put(&fill(form, quotes, &lines.join(newline))), secret)
            },
        ),
    );
}

#[test]
fn passwords() {
    check(written(&PASSWORD_FORMS));
}

/// Tokens that only their name or a flag gives away.
#[test]
fn assigned_api_tokens() {
    check(
        (
            select(&TOKEN_FORMS[..]),
            select(JOINED.to_vec()),
            places(),
            vec(part(), 2..4),
        )
            .prop_map(|(form, quotes, place, parts)| {
                let text = fill(form, quotes, &parts.join("-"));
                Case::new(place.put(&text), parts)
            }),
    );
}

/// Tokens with a known prefix, at the start of a word or a line.
#[test]
fn api_tokens_with_a_prefix() {
    let before = vec!["", "a ", "a\n", "a\\n", "a="];
    check(
        (
            select(PREFIXES.to_vec()),
            vec(part(), 2..4),
            select(before),
            select(QUOTES.to_vec()),
            places(),
        )
            .prop_map(|(prefix, parts, before, quotes, place)| {
                let (token, secret) = prefixed(prefix, &parts);
                Case::new(place.put(&quotes.word(&format!("{before}{token}"))), secret)
            }),
    );
}

#[test]
fn bearer_tokens() {
    let heads = vec!["Authorization: Bearer ", "Authorization: Basic ", "Bearer "];
    check(
        (
            select(heads),
            part(),
            select(QUOTES[1..].to_vec()),
            places(),
        )
            .prop_map(|(head, token, quotes, place)| {
                let header = quotes.word(&format!("{head}{token}"));
                Case::new(place.put(&format!("curl -H {header} u")), vec![token])
            }),
    );
}

#[test]
fn cookies() {
    let strategy = (select(&COOKIE_FORMS[..]), select(QUOTES.to_vec()), places())
        // Known limit: a command inside JSON that other text precedes.
        .prop_filter("known limit", |(_, quotes, place)| {
            !(*quotes == Quotes::Double && place.embedded())
        })
        .prop_flat_map(|(form, quotes, place)| {
            value(quotes).prop_map(move |(parts, value)| {
                let text = fill(form, quotes, &format!("sid={value}"));
                Case::new(place.put(&text), parts)
            })
        });
    check(strategy);
}

#[test]
fn credentials_in_urls() {
    let urls = vec![
        (
            "postgres://bot:{}@db/main",
            vec!["-", "%20", "@", ":", "$", "/"],
        ),
        ("redis://:{}@cache/0", vec!["-", "%20", "@", ":", "$", "/"]),
        (
            "https://bot:{}@example.com/a",
            vec!["-", "%20", "@", ":", "$"],
        ),
        ("https://{}@example.com/a", vec!["-", "%20", "$"]),
        (
            "https://p.example/?u=https%3A%2F%2Fbot%3A{}%40h",
            vec!["-", "%20", "%3A", "$"],
        ),
    ];
    let urls = select(urls)
        .prop_flat_map(|(url, separators)| (Just(url), select(separators), vec(part(), 2..4)));
    check((urls, select(QUOTES.to_vec()), places()).prop_map(
        |((url, separator, parts), quotes, place)| {
            let text = quotes.word(&url.replace("{}", &parts.join(separator)));
            Case::new(place.put(&text), parts)
        },
    ));
}

#[test]
fn passwords_in_arguments() {
    check(written(&ARGUMENT_FORMS));
}

/// Codex records the words of a command that no shell ran, and the log reader joins them.
#[test]
fn passwords_in_the_words_of_a_command() {
    let forms: Vec<&[&str]> = vec![
        &["sshpass", "-p", "{}", "ssh", "host"],
        &["mysql", "-uroot", "-p{}", "db"],
        &["curl", "-u", "user:{}", "https://example.com"],
        &["env", "PGPASSWORD={}", "psql"],
        &["tool", "--token", "{}"],
        &["tool", "--password={}"],
    ];
    let separators = vec![
        "-", " ", "; ", "'", "\"", "\\", "$", ", ", "\n", "' \"", "&",
    ];
    check(
        (select(forms), vec(part(), 2..4), select(separators)).prop_map(
            |(form, parts, separator)| {
                let value = parts.join(separator);
                let mut case = Case::new(format!("{KEPT} {AFTER}"), parts);
                case.argv = form.iter().map(|word| word.replace("{}", &value)).collect();
                case
            },
        ),
    );
}

/// Additional argument forms, as text and as data.
#[test]
fn additional_argument_forms() {
    let forms: Vec<&[&str]> = vec![
        &["sshpass", "-p", "{}", "ssh", "host"],
        &["/usr/bin/sshpass", "-p{}", "ssh", "host"],
        &["docker", "exec", "db", "mysql", "-uroot", "-p{}", "db"],
        &["curl", "-s", "-u", "user:{}", "https://example.com"],
        &["curl", "-sbu", "user:{}", "https://example.com"],
        &["curl", "--user=user:{}", "https://example.com"],
        &["curl", "-b", "sid={}", "https://example.com"],
        &["curl", "-H", "Cookie: sid={}", "https://example.com"],
        &[
            "curl",
            "-H",
            "Authorization: token {}",
            "https://example.com",
        ],
        &["env", "PGPASSWORD={}", "psql"],
        &["docker", "run", "-e", "API_TOKEN={}", "image"],
        &["tool", "--token", "{}"],
        &["tool", "--password={}", "run"],
    ];
    let separators = vec![
        "-", " ", "; ", "'", "\"", "\\", "$", ", ", "\n", "' \"", "\", \"", "]",
    ];
    let notation = select(vec!["json", "spaced", "pretty", "single", "call"]);
    check(
        (
            select(forms),
            vec(part(), 2..4),
            select(separators),
            notation,
            places(),
        )
            .prop_map(|(form, parts, separator, notation, place)| {
                let value = parts.join(separator);
                let words: Vec<_> = form.iter().map(|word| word.replace("{}", &value)).collect();
                let quoted: Vec<_> = words.iter().map(|word| json!(word).to_string()).collect();
                let text = match notation {
                    "json" => format!("[{}]", quoted.join(",")),
                    "spaced" => format!("run([{}])", quoted.join(", ")),
                    "pretty" => format!("[\n  {}\n]", quoted.join(",\n  ")),
                    "call" => format!("spawn({}, [{}])", quoted[0], quoted[1..].join(", ")),
                    _ => {
                        let quote = |word: &String| {
                            let word = word.replace('\\', r"\\").replace('\'', r"\'");
                            format!("'{}'", word.replace('\n', r"\n"))
                        };
                        let words: Vec<_> = words.iter().map(quote).collect();
                        format!("[{}]", words.join(", "))
                    }
                };
                let mut case = Case::new(place.put(&text), parts);
                case.argv = words.clone();
                case.words = words;
                case
            }),
    );
}

/// More of the additional argument forms.
#[test]
fn more_additional_argument_forms() {
    let forms = vec![
        "env {} psql",
        "env -i A=b {} psql",
        "docker run -e {} image",
        "docker run --env={} image",
        "export {}",
        "make {} all",
    ];
    let names = vec![
        "PASSWORD=",
        "DB_PASSWORD=",
        "API_KEY=",
        "GITHUB_TOKEN=",
        "app.password=",
    ];
    let strategy = (
        select(forms),
        select(names),
        select(QUOTES[1..].to_vec()),
        places(),
    )
        .prop_flat_map(|(form, name, quotes, place)| {
            value(quotes)
                .prop_filter("known limit", move |(_, value)| {
                    !(form.starts_with("make") && value.contains('\n'))
                })
                .prop_map(move |(parts, value)| {
                    let text = form.replace("{}", &quotes.word(&format!("{name}{value}")));
                    Case::new(place.put(&text), parts)
                })
        });
    check(strategy);
}

/// Assigned values with an apostrophe or a quote inside.
#[test]
fn assigned_values_with_a_quote_inside() {
    let forms = vec![
        "TOKEN={}",
        "export DB_PASSWORD={}",
        "A=b GITHUB_TOKEN={} run",
    ];
    let letters = vec!["s", "t", "d", "m", "", "x"];
    check(
        (select(forms), select(letters), vec(part(), 3)).prop_map(|(form, letter, parts)| {
            let value = format!("{}'{letter}\n{}\n'{}", parts[0], parts[1], parts[2]);
            Case::new(Place::Line.put(&form.replace("{}", &value)), parts)
        }),
    );
}

/// What the masking is known to miss. Each test passes while the secret still leaks. If
/// one fails, the limit is gone: move its text into a property above.
mod known_limits {
    use super::*;

    const SECRET: &str = "q7w3e9r1t5y8";

    #[track_caller]
    fn expect_leak(case: Case) {
        let places = leaks(&case).unwrap();
        assert!(places.is_empty(), "known limit, leaks into {places:?}");
    }

    fn line(text: &str) -> Case {
        Case::new(Place::Line.put(text), vec![SECRET.into()])
    }

    /// https://github.com/masayanai/stratum/issues/10
    #[test]
    #[should_panic(expected = "known limit")]
    fn a_cookie_flag_of_curl_that_is_bundled_with_others() {
        expect_leak(line(&format!(
            "curl -sb 'sid={SECRET}' https://example.com"
        )));
    }

    /// https://github.com/masayanai/stratum/issues/11
    #[test]
    #[should_panic(expected = "known limit")]
    fn a_cookie_flag_of_curl_in_capitals() {
        expect_leak(line(&format!("CURL -b 'sid={SECRET}' https://example.com")));
    }

    #[test]
    #[should_panic(expected = "known limit")]
    fn a_cookie_longer_than_16_kib() {
        let long = "a".repeat(17 * 1024);
        expect_leak(line(&format!(
            "curl -b 'sid={long}\n{SECRET}' https://example.com"
        )));
    }

    #[test]
    #[should_panic(expected = "known limit")]
    fn a_cookie_of_curl_in_double_quotes_in_json_after_other_text() {
        let text = format!("curl -b \"sid=a {SECRET}\" https://example.com");
        expect_leak(Case::new(Place::JsonInText.put(&text), vec![SECRET.into()]));
    }

    fn blocks(blocks: Vec<Block>) -> Case {
        let mut case = Case::new(format!("{KEPT} {AFTER}"), vec![SECRET.into()]);
        case.blocks = blocks;
        case
    }

    #[test]
    #[should_panic(expected = "known limit")]
    fn a_private_key_whose_first_line_is_split_between_blocks() {
        expect_leak(blocks(vec![
            Block::shown("-----BEGIN PRIV"),
            Block::shown(&format!(
                "ATE KEY-----\n{SECRET}\n-----END PRIVATE KEY-----"
            )),
        ]));
    }

    /// Each of these blocks is a log of its own event.
    #[test]
    #[should_panic(expected = "known limit")]
    fn a_private_key_that_is_split_between_events() {
        let dir = tempfile::tempdir().unwrap();
        let row = |text: &str| {
            json!({"type": "user", "sessionId": "claude", "timestamp": "2026-01-02T00:00:00Z",
                "message": {"content": text}})
        };
        let end = format!("{SECRET}\n-----END PRIVATE KEY-----");
        let rows = [row("-----BEGIN PRIVATE KEY-----"), row(&end)];
        let log = write_log(dir.path().join("projects/app/claude.jsonl"), &rows).unwrap();
        let mut store = Store::open(dir.path().join("index.sqlite3")).unwrap();
        let adapter = ClaudeCode(dir.path().into());
        store.sync_file(&adapter, &log, false).unwrap();
        let session = store.session_for_export("claude:claude").unwrap();
        assert!(!format!("{session:?}").contains(SECRET), "known limit");
    }

    /// Only blocks with a `text` are followed, except in Grok logs.
    #[test]
    #[should_panic(expected = "known limit")]
    fn a_private_key_that_begins_in_a_claude_block_without_text() {
        let dir = tempfile::tempdir().unwrap();
        let content = json!([{"type": "tool_result", "tool_use_id": "a", "content": [
            {"type": "image", "data": "-----BEGIN PRIVATE KEY-----"},
            {"type": "text", "text": format!("{SECRET}\n-----END PRIVATE KEY-----")}]}]);
        let rows = [json!({"type": "user", "sessionId": "claude",
            "timestamp": "2026-01-02T00:00:00Z", "message": {"content": content}})];
        let log = write_log(dir.path().join("projects/app/claude.jsonl"), &rows).unwrap();
        let mut store = Store::open(dir.path().join("index.sqlite3")).unwrap();
        let adapter = ClaudeCode(dir.path().into());
        store.sync_file(&adapter, &log, false).unwrap();
        let session = store.session_for_export("claude:claude").unwrap();
        assert!(!format!("{session:?}").contains(SECRET), "known limit");
    }
}
