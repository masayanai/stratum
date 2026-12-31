//! Grok 2 session databases from file to index, using synthetic databases.
use anyhow::Result;
use rusqlite::{params, Connection};
use serde_json::{json, Value};
use std::{
    fs,
    path::{Path, PathBuf},
};
use stratum_adapters::{claude_code::ClaudeCode, grok::Grok};
use stratum_core::Store;
use stratum_types::*;

const START: i64 = 1_767_323_000_000;
const ID: &str = "00000000-0000-4000-8000-000000000001";
const OTHER: &str = "00000000-0000-4000-8000-000000000002";

fn varint(mut value: u64, out: &mut Vec<u8>) {
    while value > 0x7f {
        out.push((value as u8) | 0x80);
        value >>= 7;
    }
    out.push(value as u8);
}

/// Encodes one protobuf message.
#[derive(Clone, Default)]
struct Record(Vec<u8>);

impl Record {
    fn number(mut self, field: u64, value: i64) -> Self {
        varint(field << 3, &mut self.0);
        varint(value as u64, &mut self.0);
        self
    }
    fn bytes(mut self, field: u64, value: impl AsRef<[u8]>) -> Self {
        varint((field << 3) | 2, &mut self.0);
        varint(value.as_ref().len() as u64, &mut self.0);
        self.0.extend(value.as_ref());
        self
    }
    fn all(self, field: u64, values: &[[u8; 32]]) -> Self {
        values.iter().fold(self, |r, id| r.bytes(field, id))
    }
}

/// A Grok home with one session, written the way Grok does.
struct Host {
    path: PathBuf,
    db: Connection,
    blobs: u8,
    live: Vec<[u8; 32]>,
    steps: Vec<[u8; 32]>,
    turns: Vec<[u8; 32]>,
    archives: Vec<[u8; 32]>,
}

impl Host {
    fn new(home: &Path, id: &str) -> Result<Self> {
        let path = home
            .join("agent-host/sessions")
            .join(id)
            .join("session.sqlite");
        fs::create_dir_all(path.parent().unwrap())?;
        let db = Connection::open(&path)?;
        db.execute_batch(
            "PRAGMA journal_mode=WAL;
             CREATE TABLE ItemTable(key TEXT UNIQUE ON CONFLICT REPLACE, value BLOB);
             CREATE TABLE cursorDiskKV(key TEXT UNIQUE ON CONFLICT REPLACE, value BLOB);",
        )?;
        let mut host = Self {
            path,
            db,
            blobs: 0,
            live: vec![],
            steps: vec![],
            turns: vec![],
            archives: vec![],
        };
        host.message(json!({"role": "system", "content": "hidden instructions"}))?;
        host.message(json!({"role": "user", "content": "<user_info>hidden</user_info>"}))?;
        Ok(host)
    }

    fn blob(&mut self, value: &[u8]) -> Result<[u8; 32]> {
        self.blobs += 1;
        let id = [self.blobs; 32];
        let hex: String = id.iter().map(|b| format!("{b:02x}")).collect();
        self.db.execute(
            "INSERT INTO cursorDiskKV VALUES(?,?)",
            params![format!("agentKv:blob:{hex}"), value],
        )?;
        Ok(id)
    }

    fn message(&mut self, value: Value) -> Result<()> {
        let id = self.blob(value.to_string().as_bytes())?;
        self.live.push(id);
        Ok(())
    }

    fn item(&self, key: &str, value: Value) -> Result<()> {
        self.db.execute(
            "INSERT INTO ItemTable VALUES(?,?)",
            params![format!("agentHost:{key}"), value.to_string()],
        )?;
        Ok(())
    }

    fn text(&mut self, second: i64, text: &str) -> Result<()> {
        let at = START + second * 1000;
        let text = Record::default().bytes(1, text).number(2, at).number(3, at);
        let id = self.blob(&Record::default().bytes(1, text.0).0)?;
        self.steps.push(id);
        Ok(())
    }

    fn thought(&mut self, second: i64, text: &str) -> Result<()> {
        let at = START + second * 1000;
        let thought = Record::default().bytes(1, text).number(3, at).number(4, at);
        let id = self.blob(&Record::default().bytes(3, thought.0).0)?;
        self.steps.push(id);
        self.message(json!({"role": "assistant", "id": "1", "content": [
            {"type": "reasoning", "text": text, "signature": "hidden"}]}))
    }

    fn tool(
        &mut self,
        second: i64,
        name: &str,
        args: Value,
        out: impl serde::Serialize,
        state: Value,
    ) -> Result<()> {
        let call = format!("call-{}", self.blobs);
        let at = START + second * 1000;
        let tool = Record::default()
            .bytes(1, Record::default().bytes(1, "hidden").0)
            .bytes(57, &call)
            .number(59, at)
            .number(60, at + 500);
        let id = self.blob(&Record::default().bytes(2, tool.0).0)?;
        self.steps.push(id);
        self.message(json!({"role": "assistant", "id": "1", "content": [
            {"type": "tool-call", "toolCallId": call, "toolName": name, "args": args}]}))?;
        self.message(json!({"role": "tool", "id": call, "content": [
            {"type": "tool-result", "toolCallId": call, "toolName": name, "result": out,
                "experimental_content": [{"type": "text", "text": out}]}],
            "providerOptions": {"cursor": {"highLevelToolCallResult": state}}}))
    }

    /// Closes a turn. `state` is absent while the turn runs.
    fn turn(&mut self, second: i64, prompt: &str, state: Option<i64>) -> Result<()> {
        let at = START + second * 1000;
        let context = Record::default().bytes(1, "hidden context");
        let prompt = Record::default()
            .bytes(1, prompt)
            .bytes(10, self.blob(&context.0)?)
            .number(25, at);
        let prompt = self.blob(&prompt.0)?;
        let usage = Record::default()
            .number(1, 10)
            .number(2, 3)
            .number(3, 4)
            .number(5, 2);
        let mut turn = Record::default()
            .bytes(1, prompt)
            .all(2, &std::mem::take(&mut self.steps))
            .bytes(1000, Record::default().bytes(3, usage.0).0)
            .bytes(1001, "hidden hook output");
        if let Some(state) = state {
            let end = Record::default()
                .number(2, state)
                .number(3, at)
                .number(4, at + 60_000);
            turn = turn.bytes(17, end.0);
        }
        let turn = self.blob(&Record::default().bytes(1, turn.0).0)?;
        self.turns.push(turn);
        Ok(())
    }

    /// Moves all messages so far out of the live list.
    fn compact(&mut self) -> Result<()> {
        let archive = Record::default()
            .all(1, &std::mem::take(&mut self.live))
            .bytes(2, "hidden summary");
        let archive = self.blob(&archive.0)?;
        self.archives.push(archive);
        Ok(())
    }

    fn save(&mut self, id: &str, cwd: &str) -> Result<()> {
        let root = Record::default()
            .all(1, &self.live)
            .all(8, &self.turns)
            .bytes(9, format!("file://{cwd}"))
            .all(13, &self.archives)
            .bytes(18, "/hidden/file");
        let root = self.blob(&root.0)?;
        let root: String = root.iter().map(|b| format!("{b:02x}")).collect();
        self.item(
            "sessionManifest",
            json!({"sessionId": id, "latestRootBlobIdHex": root, "createdAtMs": START - 1000}),
        )?;
        self.item(
            "turnModel",
            json!({"modelId": "tiny", "parameters": [{"id": "hidden"}]}),
        )?;
        self.item("listingProjection", json!({"title": "Review the change"}))?;
        self.item(
            "checkpoints:1:ab",
            json!({"before": "hidden", "path": "/hidden"}),
        )?;
        self.db.execute(
            "INSERT INTO cursorDiskKV VALUES('backgroundReplay:event:1','hidden')",
            [],
        )?;
        Ok(())
    }

    /// Ends the writer, which merges and removes the log next to the database.
    fn close(self) -> Result<PathBuf> {
        self.db.close().map_err(|(_, err)| err)?;
        Ok(self.path)
    }
}

fn done(kind: &str) -> Value {
    json!({"isError": false, kind: {"success": {"stdout": "hidden copy"}}})
}

fn complete(home: &Path) -> Result<Host> {
    let mut host = Host::new(home, ID)?;
    host.thought(1, "Look first")?;
    let read = json!({"path": "/work/a.rs"});
    host.tool(2, "Read", read, "fn a", done("output"))?;
    host.text(3, "Now test")?;
    host.compact()?;
    let failure = json!({"isError": false, "outputDigest": {"failure": {"exitCode": 2}}});
    let args = json!({"command": "make test", "description": "Test"});
    host.tool(4, "Shell", args, "1 failed", failure)?;
    let edit = json!({"path": "/work/a.rs", "old_string": "a", "new_string": "b"});
    host.tool(5, "StrReplace", edit, "", json!({"isError": true}))?;
    host.text(6, "Done")?;
    host.turn(
        0,
        "<system-reminder>hidden</system-reminder>\nCheck it",
        Some(2),
    )?;
    host.save(ID, "/work/my%20app")?;
    Ok(host)
}

fn load(home: &Path, path: &Path) -> Result<ParsedSession> {
    let mut batch = Grok(home.into()).parse(path, 0, &[])?;
    assert_eq!((batch.sessions.len(), batch.next_offset), (1, 0));
    Ok(batch.sessions.remove(0))
}

#[test]
fn reads_steps_in_order_with_times_results_and_usage() -> Result<()> {
    let home = tempfile::tempdir()?;
    let path = complete(home.path())?.close()?;
    let found = Grok(home.path().into()).discover()?;
    assert_eq!(found, std::slice::from_ref(&path));
    let session = load(home.path(), &path)?;
    let s = &session.summary;
    assert_eq!(s.id, format!("grok:{ID}"));
    assert_eq!(s.title, "Review the change");
    assert_eq!(s.cwd.as_deref(), Some("/work/my app"));
    assert_eq!(
        (s.model.as_deref(), s.provider.as_deref()),
        (Some("tiny"), Some("xai"))
    );
    assert_eq!(
        (s.started_at_ms, s.ended_at_ms),
        (START - 1000, Some(START + 60_000))
    );
    assert_eq!(
        (s.status, s.tool_call_count, s.error_count),
        (SessionStatus::Completed, 3, 2)
    );
    let u = &s.token_usage;
    assert_eq!((u.input_tokens, u.output_tokens), (10, 3));
    assert_eq!((u.cached_tokens, u.reasoning_tokens), (4, 2));
    let shown: Vec<_> = session
        .events
        .iter()
        .map(|event| {
            let text = match &event.kind {
                EventKind::UserPrompt { content } => format!("user {content}"),
                EventKind::Reasoning { content, .. } => format!("think {content}"),
                EventKind::AssistantOutput { content } => format!("say {content}"),
                EventKind::ToolCall {
                    tool_name,
                    category,
                    ..
                } => format!("{tool_name} {category:?}"),
                EventKind::ToolResult {
                    output_preview,
                    is_error,
                    exit_code,
                    ..
                } => format!("{output_preview} {is_error} {exit_code:?}"),
                other => format!("{other:?}"),
            };
            (event.timestamp_ms.unwrap() - START, text)
        })
        .collect();
    let expected = [
        (0, "user Check it"),
        (1000, "think Look first"),
        (2000, "Read FileRead"),
        (2500, "fn a false None"),
        (3000, "say Now test"),
        (4000, "Shell Shell"),
        (4500, "1 failed true Some(2)"),
        (5000, "StrReplace FileEdit"),
        (5500, " true None"),
        (6000, "say Done"),
    ]
    .map(|(at, text)| (at, text.to_owned()));
    assert_eq!(shown, expected);
    Ok(())
}

#[test]
fn only_a_known_end_completes_a_session() -> Result<()> {
    for (state, expected) in [
        (Some(2), SessionStatus::Completed),
        (Some(4), SessionStatus::Unknown),
        (None, SessionStatus::Running),
    ] {
        let home = tempfile::tempdir()?;
        let mut host = Host::new(home.path(), ID)?;
        host.text(1, "one")?;
        host.turn(0, "go", state)?;
        host.save(ID, "/work")?;
        let path = host.close()?;
        assert_eq!(load(home.path(), &path)?.summary.status, expected);
    }
    Ok(())
}

/// Every name in the folder with its size and time of change.
fn listing(path: &Path) -> Result<Vec<(PathBuf, u64, std::time::SystemTime)>> {
    let mut found = vec![];
    for entry in fs::read_dir(path.parent().unwrap())? {
        let entry = entry?;
        let meta = entry.metadata()?;
        found.push((entry.path(), meta.len(), meta.modified()?));
    }
    found.sort();
    Ok(found)
}

#[test]
fn waits_for_the_writer_and_leaves_no_trace_next_to_the_database() -> Result<()> {
    let home = tempfile::tempdir()?;
    let adapter = Grok(home.path().into());
    let mut store = Store::open(":memory:")?;
    let host = complete(home.path())?;
    let path = host.path.clone();
    // Unmerged changes: neither discovery nor a direct read may use the file.
    let before = listing(&path)?;
    let unmerged = path.with_extension("sqlite-wal");
    assert!(before
        .iter()
        .any(|(name, size, _)| *name == unmerged && *size > 0));
    assert!(adapter.discover()?.is_empty());
    assert!(store.sync_file(&adapter, &path, false).is_err());
    assert_eq!(listing(&path)?, before);

    let path = host.close()?;
    let before = listing(&path)?;
    assert_eq!(before.len(), 1);
    assert!(store.sync_file(&adapter, &path, false)?.is_some());
    assert_eq!(listing(&path)?, before);

    // A session that continues keeps its old rows until the writer is done.
    let db = Connection::open(&path)?;
    db.execute(
        "INSERT INTO ItemTable VALUES('agentHost:listingProjection',?)",
        [json!({"title": "New"}).to_string()],
    )?;
    assert!(adapter.discover()?.is_empty());
    let title = |store: &Store| -> Result<String> {
        Ok(store.list_sessions(&SessionFilter::default())?.sessions[0]
            .title
            .clone())
    };
    assert_eq!(title(&store)?, "Review the change");
    db.close().map_err(|(_, err)| err)?;
    store.sync_file(&adapter, &path, false)?;
    assert_eq!(title(&store)?, "New");
    Ok(())
}

#[test]
fn refuses_every_other_file_and_broken_databases() -> Result<()> {
    let home = tempfile::tempdir()?;
    let path = complete(home.path())?.close()?;
    let host = home.path().join("agent-host");
    let dir = path.parent().unwrap();
    let mut refused = vec![];
    for name in [
        "daemon-1.sock",
        "daemon-1.remote-settings.json",
        "data.sqlite",
        "models_cache.json",
        "statsig-bootstrap.json",
        "session-writers/a.lock",
        "projects/a/agent-transcripts/b/b.jsonl",
        "projects/a/terminals/1.txt",
        "sessions/session.sqlite",
    ] {
        refused.push(host.join(name));
    }
    for name in [
        "meta.json",
        "usage.json",
        "grok-system-prompt",
        "usage.json.lock",
    ] {
        refused.push(dir.join(name));
    }
    let adapter = Grok(home.path().into());
    for file in &refused {
        fs::create_dir_all(file.parent().unwrap())?;
        fs::write(file, "{\"hidden\":1}")?;
        assert!(adapter.parse(file, 0, &[]).is_err(), "{}", file.display());
    }
    assert_eq!(adapter.discover()?, std::slice::from_ref(&path));

    // The wrong ID, a missing record and a file that is no database.
    let db = Connection::open(&path)?;
    db.execute_batch("DELETE FROM cursorDiskKV WHERE key LIKE '%:0505%';")?;
    db.close().map_err(|(_, err)| err)?;
    assert!(adapter.parse(&path, 0, &[]).is_err());
    let moved = host.join("sessions").join(OTHER).join("session.sqlite");
    fs::create_dir_all(moved.parent().unwrap())?;
    let other = tempfile::tempdir()?;
    fs::copy(complete(other.path())?.close()?, &moved)?;
    let error = adapter.parse(&moved, 0, &[]).err().unwrap().to_string();
    assert!(error.contains("another ID"), "{error}");
    fs::write(&path, "hidden")?;
    let error = adapter.parse(&path, 0, &[]).err().unwrap();
    assert!(!format!("{error:#}").contains("hidden"));
    Ok(())
}

#[test]
fn an_unreadable_record_keeps_what_the_index_has() -> Result<()> {
    // No valid message, one that is too large, and a turn of an unknown kind.
    let unknown = Record::default().bytes(9, "new kind");
    for (record, root) in [
        (vec![7], true),
        (vec![0; 17 << 20], true),
        (unknown.0, false),
    ] {
        let home = tempfile::tempdir()?;
        let adapter = Grok(home.path().into());
        let mut store = Store::open(":memory:")?;
        let host = complete(home.path())?;
        let turn = format!(
            "agentKv:blob:{}",
            format!("{:02x}", host.turns[0][0]).repeat(32)
        );
        let path = host.close()?;
        store.sync_file(&adapter, &path, false)?;
        let db = Connection::open(&path)?;
        let changed = db.execute(
            "UPDATE cursorDiskKV SET value=?1 WHERE key=CASE WHEN ?2 THEN 'agentKv:blob:'||
                (SELECT value ->> 'latestRootBlobIdHex' FROM ItemTable
                 WHERE key='agentHost:sessionManifest') ELSE ?3 END",
            params![record, root, turn],
        )?;
        assert_eq!(changed, 1);
        db.close().map_err(|(_, err)| err)?;
        assert!(store.sync_file(&adapter, &path, true).is_err());
        let sessions = store.list_sessions(&SessionFilter::default())?.sessions;
        assert_eq!(sessions[0].tool_call_count, 3, "root {root}");
    }
    // Damage inside a record that is still a valid message. The other turn is fine.
    let short = [1u8; 31];
    let damaged: [(&str, Record); 7] = [
        ("turn", Record::default().bytes(1, [7])),
        ("turn", Record::default().number(1, 7)),
        (
            "turn",
            Record::default().bytes(1, Record::default().bytes(2, short).0),
        ),
        ("step", Record::default().bytes(1, [7])),
        ("step", Record::default().bytes(2, [7])),
        ("root", Record::default().bytes(8, short)),
        ("message", Record(b"{".to_vec())),
    ];
    for (i, (name, record)) in damaged.into_iter().enumerate() {
        let home = tempfile::tempdir()?;
        let adapter = Grok(home.path().into());
        let mut store = Store::open(":memory:")?;
        let mut host = complete(home.path())?;
        let step = host.blobs + 1;
        host.text(61, "More")?;
        host.turn(60, "Go on", Some(2))?;
        host.save(ID, "/work/my%20app")?;
        let id = match name {
            "turn" => host.turns[1][0],
            "step" => step,
            "root" => host.blobs,
            _ => host.live[0][0],
        };
        let path = host.close()?;
        store.sync_file(&adapter, &path, false)?;
        let events = |store: &Store| -> Result<u32> {
            Ok(store.list_sessions(&SessionFilter::default())?.sessions[0].step_count)
        };
        let before = events(&store)?;
        let db = Connection::open(&path)?;
        let changed = db.execute(
            "UPDATE cursorDiskKV SET value=?1 WHERE key=?2",
            params![
                record.0,
                format!("agentKv:blob:{}", format!("{id:02x}").repeat(32))
            ],
        )?;
        assert_eq!(changed, 1);
        db.close().map_err(|(_, err)| err)?;
        assert!(
            store.sync_file(&adapter, &path, true).is_err(),
            "{name} {i}"
        );
        assert_eq!(events(&store)?, before, "{name} {i}");
    }
    // A new session has an empty list, which is no error.
    let home = tempfile::tempdir()?;
    let mut host = Host::new(home.path(), ID)?;
    let root = host.blob(b"")?;
    let root: String = root.iter().map(|b| format!("{b:02x}")).collect();
    host.item(
        "sessionManifest",
        json!({"sessionId": ID, "latestRootBlobIdHex": root}),
    )?;
    let path = host.close()?;
    let batch = Grok(home.path().into()).parse(&path, 0, &[])?;
    assert!(batch.sessions.is_empty());
    Ok(())
}

#[test]
fn hostile_databases_cannot_hang_the_reader_or_repeat_a_record() -> Result<()> {
    let home = tempfile::tempdir()?;
    let mut host = Host::new(home.path(), ID)?;
    host.text(1, "one")?;
    host.tool(2, "Shell", json!({"command": "ls"}), "two", json!({}))?;
    host.steps = host.steps.repeat(500);
    host.turn(0, "go", Some(2))?;
    host.turns = host.turns.repeat(500);
    host.save(ID, "/work")?;
    let path = host.close()?;
    // The prompt, the text, the call and its result.
    assert_eq!(load(home.path(), &path)?.events.len(), 4);

    // SQLite counts the characters of a text only up to the first NUL.
    let db = Connection::open(&path)?;
    let changed = db.execute(
        "UPDATE cursorDiskKV SET value=CAST(?1 AS TEXT) WHERE key='agentKv:blob:'||
            (SELECT value ->> 'latestRootBlobIdHex' FROM ItemTable
             WHERE key='agentHost:sessionManifest')",
        params![vec![0u8; 17 << 20]],
    )?;
    assert_eq!(changed, 1);
    db.close().map_err(|(_, err)| err)?;
    let error = Grok(home.path().into()).parse(&path, 0, &[]).err().unwrap();
    assert!(error.to_string().contains("too large"), "{error}");

    let db = Connection::open(&path)?;
    db.execute_batch(
        "ALTER TABLE ItemTable RENAME TO Items;
         CREATE VIEW ItemTable AS WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM n)
            SELECT 'other' AS key, i AS value FROM n;",
    )?;
    db.close().map_err(|(_, err)| err)?;
    let error = Grok(home.path().into()).parse(&path, 0, &[]).err().unwrap();
    assert!(error.to_string().contains("not a Grok session database"));
    Ok(())
}

#[test]
fn structured_results_keep_only_masked_text_blocks() -> Result<()> {
    let home = tempfile::tempdir()?;
    let mut host = Host::new(home.path(), ID)?;
    let encoded = Value::from(json!({"password": "hidden"}).to_string()).to_string();
    for out in [
        json!({"hookOutput": {"text": "hidden"}}),
        json!([
            {"type": "text", "text": "status"},
            {"type": "text", "text": encoded},
            {"type": "hook", "text": "hidden"},
            {"hookOutput": {"text": "hidden"}},
        ]),
    ] {
        host.tool(1, "Shell", json!({"command": "ls"}), out, json!({}))?;
    }
    host.turn(0, "go", Some(2))?;
    host.save(ID, "/work")?;
    let path = host.close()?;
    let session = load(home.path(), &path)?;
    let text = serde_json::to_string(&(&session.events, &session.payloads))?;
    assert!(
        text.contains("status") && text.contains("REDACTED"),
        "{text}"
    );
    assert!(!text.contains("hidden"), "{text}");
    Ok(())
}

#[test]
fn a_private_key_that_begins_in_a_dropped_block_stays_masked() -> Result<()> {
    let (begin, end) = ("-----BEGIN PRIVATE KEY-----", "-----END PRIVATE KEY-----");
    let rest = json!({"type": "text", "text": format!("hidden\n{end}\nvisible")});
    for dropped in [
        json!({"type": "hook", "text": begin}),
        json!({"type": "hook", "data": {"lines": ["a", begin]}}),
        json!(begin),
    ] {
        let home = tempfile::tempdir()?;
        let mut host = Host::new(home.path(), ID)?;
        let out = json!([dropped, rest]);
        host.tool(1, "Shell", json!({"command": "ls"}), out, json!({}))?;
        host.turn(0, "go", Some(2))?;
        host.save(ID, "/work")?;
        let path = host.close()?;
        let session = load(home.path(), &path)?;
        let text = serde_json::to_string(&(&session.events, &session.payloads))?;
        assert!(text.contains("visible"), "{text}");
        assert!(!text.contains("hidden"), "{dropped}: {text}");
        assert!(!text.contains("BEGIN"), "{dropped}: {text}");
    }
    Ok(())
}

#[cfg(unix)]
#[test]
fn refuses_symbolic_links() -> Result<()> {
    let (home, real) = (tempfile::tempdir()?, tempfile::tempdir()?);
    let path = complete(real.path())?.close()?;
    let sessions = home.path().join("agent-host/sessions");
    fs::create_dir_all(sessions.join(OTHER))?;
    std::os::unix::fs::symlink(path.parent().unwrap(), sessions.join(ID))?;
    std::os::unix::fs::symlink(&path, sessions.join(OTHER).join("session.sqlite"))?;
    let adapter = Grok(home.path().into());
    assert!(adapter.discover()?.is_empty());
    for id in [ID, OTHER] {
        let link = sessions.join(id).join("session.sqlite");
        let error = adapter.parse(&link, 0, &[]).err().unwrap().to_string();
        assert!(error.contains("symbolic link"), "{error}");
    }
    let linked = tempfile::tempdir()?;
    std::os::unix::fs::symlink(
        real.path().join("agent-host"),
        linked.path().join("agent-host"),
    )?;
    assert!(Grok(linked.path().into()).discover()?.is_empty());
    Ok(())
}

#[test]
fn hidden_records_and_secrets_never_reach_the_index() -> Result<()> {
    let home = tempfile::tempdir()?;
    let secrets = "xai-hidden0123456789 postgres://app:hidden@db/x Cookie: a=hidden; b=hidden";
    let mut host = complete(home.path())?;
    let args = json!({"command": format!("echo '{secrets}'"), "api_key": "hidden"});
    host.tool(7, "Shell", args, secrets, done("outputDigest"))?;
    let nested = json!({"api_key": "hidden", "note": secrets}).to_string();
    host.tool(
        8,
        "Read",
        json!({"path": "/work/b"}),
        &nested,
        done("output"),
    )?;
    host.thought(9, secrets)?;
    host.text(9, secrets)?;
    host.turn(7, &format!("visible {secrets}"), Some(2))?;
    host.save(ID, "/work")?;
    host.item("listingProjection", json!({"title": secrets}))?;
    let path = host.close()?;
    let index = home.path().join("index.db");
    let mut store = Store::open(&index)?;
    store.sync_file(&Grok(home.path().into()), &path, false)?;
    let filter = SessionFilter::default();
    assert!(store.search_global("hidden", &filter, None)?.is_empty());
    assert_eq!(store.search_global("visible", &filter, None)?.len(), 1);
    // Every text column of every table, not only what queries return.
    let db = Connection::open(&index)?;
    let tables: Vec<String> = db
        .prepare("SELECT name FROM sqlite_schema WHERE type='table' AND name NOT LIKE 'search_%'")?
        .query_map([], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    assert!(tables.len() > 5);
    for table in tables {
        let mut rows = db.prepare(&format!("SELECT * FROM \"{table}\""))?;
        let width = rows.column_count();
        let mut rows = rows.query([])?;
        while let Some(row) = rows.next()? {
            for i in 0..width {
                let value = format!("{:?}", row.get::<_, rusqlite::types::Value>(i)?);
                assert!(!value.contains("hidden"), "{table}");
            }
        }
    }
    Ok(())
}

/// Shell calls of one Claude session: second, command, result.
fn claude(home: &Path, name: &str, calls: &[(i64, &str, String)]) -> Result<PathBuf> {
    let mut log = String::new();
    for (i, (second, command, output)) in calls.iter().enumerate() {
        let time = START / 1000 + second;
        let (h, m, s) = (time / 3600 % 24, time / 60 % 60, time % 60);
        let id = format!("call-{i}");
        for (role, block) in [
            (
                "assistant",
                json!({"type": "tool_use", "id": id, "name": "Bash",
                "input": {"command": command, "run_in_background": true}}),
            ),
            (
                "user",
                json!({"type": "tool_result", "tool_use_id": id, "content": output,
                "is_error": output.starts_with("Exit code")}),
            ),
        ] {
            log += &json!({"type": role, "sessionId": name, "cwd": "/work/lead",
                "timestamp": format!("2026-01-02T{h:02}:{m:02}:{s:02}Z"),
                "message": {"content": [block]}})
            .to_string();
            log.push('\n');
        }
    }
    let path = home.join(format!("projects/app/{name}.jsonl"));
    fs::create_dir_all(path.parent().unwrap())?;
    fs::write(&path, log)?;
    Ok(path)
}

fn child(home: &Path) -> Result<PathBuf> {
    // A directory that no launch names.
    child_in(home, "/elsewhere/tree")
}

fn child_in(home: &Path, cwd: &str) -> Result<PathBuf> {
    let mut host = Host::new(home, ID)?;
    host.text(1, "one")?;
    host.turn(0, "go", Some(2))?;
    host.save(ID, cwd)?;
    host.close()
}

#[test]
fn links_a_background_launch_once_a_later_call_prints_the_id() -> Result<()> {
    let script = (
        -90,
        "cat > run.sh <<'EOF'\ngrok --prompt-file \"$1\"\nEOF",
        String::new(),
    );
    let started = "Command running in background with ID: b1".to_owned();
    let shown = format!("done\nsession_id: {ID}\n");
    let wrapped = (-3, "bash run.sh brief.md", started.clone());
    let direct = (-3, "grok --prompt-file brief.md", started.clone());
    let print = |text: &str| (300, "cat out.log", text.to_owned());
    let list = format!("session_id: {ID}\nsession_id: {OTHER}");
    for (calls, expected) in [
        (
            vec![script.clone(), wrapped.clone(), print(&shown)],
            Some((1, 0.95)),
        ),
        (vec![direct.clone(), print(&shown)], Some((0, 0.95))),
        // Without the ID, an unknown directory links nothing.
        (vec![script.clone(), wrapped.clone()], None),
        (vec![direct.clone(), print("done")], None),
        // No label, or a list of sessions, says nothing about the launch.
        (vec![direct.clone(), print(ID)], None),
        (vec![script.clone(), wrapped.clone(), print(&list)], None),
        // A failed launch may have started nothing.
        (
            vec![(-3, direct.1, "Exit code 1".into()), print(&shown)],
            None,
        ),
        (
            vec![
                script.clone(),
                (-3, wrapped.1, "Exit code 1".into()),
                print(&shown),
            ],
            None,
        ),
        // The ID alone is no evidence without a launch at that time.
        (
            vec![
                script.clone(),
                (-80, wrapped.1, started.clone()),
                print(&shown),
            ],
            None,
        ),
        (vec![(-80, direct.1, started.clone()), print(&shown)], None),
        (vec![(-3, "make", started.clone()), print(&shown)], None),
        // Of two launches, the last one before the child started counts.
        (
            vec![
                (-9, direct.1, started.clone()),
                direct.clone(),
                print(&shown),
            ],
            Some((1, 0.95)),
        ),
        (
            vec![
                script.clone(),
                (-9, wrapped.1, started.clone()),
                wrapped.clone(),
                print(&shown),
            ],
            Some((2, 0.95)),
        ),
        // The launching call's own output still counts for more.
        (vec![(-3, direct.1, shown.clone())], Some((0, 1.0))),
    ] {
        for child_first in [false, true] {
            let home = tempfile::tempdir()?;
            let (claude_code, grok) = (ClaudeCode(home.path().into()), Grok(home.path().into()));
            let run = child(home.path())?;
            let mut store = Store::open(":memory:")?;
            if child_first {
                store.sync_file(&grok, &run, false)?;
            }
            // The last call arrives as an append, as in a live session.
            for count in [calls.len() - 1, calls.len()] {
                let lead = claude(home.path(), "lead", &calls[..count])?;
                store.sync_file(&claude_code, &lead, false)?;
            }
            if !child_first {
                store.sync_file(&grok, &run, false)?;
            }
            let edges = store.get_lineage_tree(&format!("grok:{ID}"))?.edges;
            let found = edges.first().map(|edge| {
                assert_eq!(edge.parent_session_id, "claude:lead");
                assert_eq!(edge.relation, Relation::CrossHarnessHeadless);
                (edge.parent_event_index / 2, edge.confidence)
            });
            assert!(edges.len() < 2);
            assert_eq!(found, expected, "{calls:?} child_first={child_first}");
        }
    }
    Ok(())
}

#[test]
fn a_failed_launch_links_only_what_started_while_it_ran() -> Result<()> {
    let script = (-90, "cat > run.sh <<'EOF'\ngrok -p go\nEOF", String::new());
    let shown = format!("session_id: {ID}");
    let failed = || "Exit code 1".to_owned();
    // The child starts one second before START, in the directory of the launch.
    for (command, seconds, output, links) in [
        // It failed before the child started, so the child is someone else's.
        ("grok -p go", (-9, -5), failed(), 0),
        ("bash run.sh", (-9, -5), failed(), 0),
        // The child had started before the launch.
        ("grok -p go", (1, 2), failed(), 0),
        ("bash run.sh", (1, 2), failed(), 0),
        // It started a child and failed afterwards.
        ("grok -p go", (-9, 60), failed(), 1),
        ("bash run.sh", (-9, 60), failed(), 1),
        // Without an error, a launch in the background may return first.
        ("grok -p go", (-9, -5), "started".into(), 1),
        ("bash run.sh", (-9, -5), "started".into(), 1),
    ] {
        for child_first in [false, true] {
            let home = tempfile::tempdir()?;
            let (claude_code, grok) = (ClaudeCode(home.path().into()), Grok(home.path().into()));
            let run = child_in(home.path(), "/work/lead")?;
            let mut store = Store::open(":memory:")?;
            if child_first {
                store.sync_file(&grok, &run, false)?;
            }
            let calls = [
                script.clone(),
                (seconds.0, command, output.clone()),
                (300, "cat out.log", shown.clone()),
            ];
            let lead = claude(home.path(), "lead", &calls)?;
            let log = fs::read_to_string(&lead)?;
            // The result of the launch comes later than the call.
            let stamp = |second: i64| {
                let time = START / 1000 + second;
                let (h, m, s) = (time / 3600 % 24, time / 60 % 60, time % 60);
                format!("2026-01-02T{h:02}:{m:02}:{s:02}Z")
            };
            let mut lines: Vec<_> = log.lines().map(str::to_owned).collect();
            lines[3] = lines[3].replace(&stamp(seconds.0), &stamp(seconds.1));
            // First without the result, then with it, then with the printed ID.
            for count in [3, 4, 6] {
                fs::write(&lead, lines[..count].join("\n") + "\n")?;
                store.sync_file(&claude_code, &lead, false)?;
            }
            if !child_first {
                store.sync_file(&grok, &run, false)?;
            }
            let edges = store.get_lineage_tree(&format!("grok:{ID}"))?.edges;
            assert_eq!(
                edges.len(),
                links,
                "{command} {seconds:?} {output} {child_first}"
            );
        }
    }
    Ok(())
}

#[test]
fn two_sessions_that_launched_and_printed_the_same_id_link_nothing() -> Result<()> {
    let home = tempfile::tempdir()?;
    let shown = format!("session_id: {ID}");
    let script = "cat > run.sh <<'EOF'\ngrok -p go\nEOF";
    let run = child(home.path())?;
    let adapter = ClaudeCode(home.path().into());
    let (wrapped, direct) = ("bash run.sh", "grok -p go");
    for launches in [
        [wrapped, wrapped],
        [direct, direct],
        [direct, wrapped],
        [wrapped, direct],
    ] {
        let mut store = Store::open(":memory:")?;
        store.sync_file(&Grok(home.path().into()), &run, false)?;
        for (name, launch, links) in [("one", launches[0], 1), ("two", launches[1], 0)] {
            let calls = [
                (-90, script, String::new()),
                (-3, launch, "started".into()),
                (300, "cat out.log", shown.clone()),
            ];
            let path = claude(home.path(), name, &calls)?;
            store.sync_file(&adapter, &path, false)?;
            let edges = store.get_lineage_tree(&format!("grok:{ID}"))?.edges;
            assert_eq!(edges.len(), links, "{launches:?} {name}");
        }
    }
    Ok(())
}
