//! Grok 2 sessions, stored as `agent-host/sessions/<session ID>/session.sqlite`.
//!
//! The database is a content-addressed store. A root record lists the turns, a
//! turn lists its steps in order with their times, and JSON messages hold the
//! arguments and output of the tools. The records have no field names, so only
//! the numbers in `field` are read. The system prompt, project instructions,
//! encrypted reasoning, file checkpoints and replay events are never kept.
use super::*;
use rusqlite::{Connection, OpenFlags, OptionalExtension};
use std::{
    cell::RefCell,
    collections::{HashMap, HashSet},
};

pub(super) const DATABASE: &str = "session.sqlite";

/// Field numbers, checked against every session of Grok 2.0.25 seen so far.
mod field {
    pub mod root {
        pub const MESSAGES: u64 = 1;
        pub const TURNS: u64 = 8;
        pub const DIRECTORY: u64 = 9;
        /// Messages that a compaction removed from the list above.
        pub const ARCHIVES: u64 = 13;
    }
    pub const ARCHIVED_MESSAGES: u64 = 1;
    /// The only kind of turn seen. Its fields follow.
    pub const TURN: u64 = 1;
    pub mod turn {
        pub const PROMPT: u64 = 1;
        pub const STEPS: u64 = 2;
        pub const END: u64 = 17;
        pub const DETAILS: u64 = 1000;
    }
    pub mod prompt {
        pub const TEXT: u64 = 1;
        pub const TIME: u64 = 25;
    }
    pub mod step {
        pub const TEXT: u64 = 1;
        pub const TOOL: u64 = 2;
        pub const REASONING: u64 = 3;
    }
    pub mod text {
        pub const CONTENT: u64 = 1;
        pub const START: u64 = 2;
    }
    pub mod reasoning {
        pub const CONTENT: u64 = 1;
        pub const START: u64 = 3;
    }
    pub mod tool {
        pub const CALL_ID: u64 = 57;
        pub const START: u64 = 59;
        pub const END: u64 = 60;
    }
    pub mod end {
        pub const STATE: u64 = 2;
        pub const TIME: u64 = 4;
        pub const COMPLETED: u64 = 2;
    }
    pub const USAGE: u64 = 3;
    pub mod usage {
        pub const INPUT: u64 = 1;
        pub const OUTPUT: u64 = 2;
        pub const CACHED: u64 = 3;
        pub const REASONING: u64 = 5;
    }
}

/// The databases that can be read without their companion files.
pub(super) fn discover(root: &Path) -> Result<Vec<PathBuf>> {
    let host = root.join("agent-host");
    if root.is_symlink() || host.is_symlink() {
        return Ok(vec![]);
    }
    let mut found = vec![];
    for session in directories(&host.join("sessions"))? {
        let path = session.join(DATABASE);
        if !redact::is_sensitive(&path)
            && fs::symlink_metadata(&path).is_ok_and(|meta| meta.is_file())
            && settled(&path)
        {
            found.push(path);
        }
    }
    Ok(found)
}

/// Whether the database file alone holds everything. While Grok has unmerged
/// changes in the log next to it, reading would need Grok's shared lock file.
fn settled(path: &Path) -> bool {
    ["-wal", "-journal"].iter().all(|suffix| {
        let mut log = path.as_os_str().to_owned();
        log.push(suffix);
        match fs::symlink_metadata(&log) {
            Ok(meta) => meta.is_file() && meta.len() == 0,
            Err(err) => err.kind() == std::io::ErrorKind::NotFound,
        }
    })
}

/// Opens the database without locking it or touching any file next to it. The
/// caller must check that the file did not change while it was read.
fn open(path: &Path) -> Result<Connection> {
    let mut uri = String::from("file:");
    #[cfg(windows)]
    uri.push('/');
    for byte in path.to_str().context("non-UTF8 session path")?.bytes() {
        match byte {
            b'\\' if cfg!(windows) => uri.push('/'),
            b'%' | b'?' | b'#' => uri.push_str(&format!("%{byte:02X}")),
            _ if byte.is_ascii() => uri.push(byte as char),
            _ => uri.push_str(&format!("%{byte:02X}")),
        }
    }
    uri.push_str("?mode=ro&immutable=1");
    let db = Connection::open_with_flags(
        uri,
        OpenFlags::SQLITE_OPEN_READ_ONLY
            | OpenFlags::SQLITE_OPEN_NO_MUTEX
            | OpenFlags::SQLITE_OPEN_URI,
    )
    .context("opening the Grok session read-only")?;
    db.execute_batch("PRAGMA query_only=ON; PRAGMA mmap_size=0; PRAGMA trusted_schema=OFF;")?;
    Ok(db)
}

pub(super) fn read(path: &Path, id: &str) -> Result<ParseBatch> {
    ensure!(
        settled(path),
        "Grok is still writing this session, retry on next sync"
    );
    let store = Blobs::new(open(path)?)?;
    let [root, owner, created] = store.item(
        "agentHost:sessionManifest",
        ["latestRootBlobIdHex", "sessionId", "createdAtMs"],
    )?;
    ensure!(owner == id, "the Grok session has another ID");
    let root = root.as_str().context("the Grok session has no content")?;
    let root = store.list(root)?;

    let mut session = util::new_session(HarnessKind::Grok, id, path);
    let mut calls = store.calls(&root)?;
    for turn in store.unread(root.refs(field::root::TURNS)?) {
        let turn = store.list(&turn)?;
        if let Some(turn) = turn.message(field::TURN)? {
            read_turn(&mut session, &store, &turn, &mut calls)?;
        }
    }
    ensure!(
        settled(path),
        "Grok is still writing this session, retry on next sync"
    );
    if session.events.is_empty() {
        // An empty result would remove what the index already has.
        ensure!(
            root.refs(field::root::TURNS)?.is_empty(),
            "nothing in the Grok session could be read"
        );
        return Ok(ParseBatch {
            sessions: vec![],
            next_offset: 0,
        });
    }
    let s = &mut session.summary;
    touch(s, timestamp(&created));
    s.provider = Some("xai".into());
    s.cwd = root
        .text(field::root::DIRECTORY)?
        .and_then(|uri| directory(&uri));
    let [model] = store.item("agentHost:turnModel", ["modelId"])?;
    s.model = util::string(Some(&model));
    let [title] = store.item("agentHost:listingProjection", ["title"])?;
    if let Some(title) = util::string(Some(&title)) {
        s.title = title;
    }
    util::finish(&mut session);
    Ok(ParseBatch {
        sessions: vec![session],
        // Grok rewrites the file, so every change is read from the start.
        next_offset: 0,
    })
}

fn read_turn(
    session: &mut ParsedSession,
    store: &Blobs,
    turn: &Record,
    calls: &mut HashMap<String, Call>,
) -> Result<()> {
    for prompt in store.unread(turn.refs(field::turn::PROMPT)?.into_iter().take(1)) {
        let prompt = store.record(&prompt)?;
        let content = prompt.text(field::prompt::TEXT)?.unwrap_or_default();
        let content = without_reminders(&content).to_owned();
        if !content.trim().is_empty() {
            let time = prompt.time(field::prompt::TIME);
            push(session, time, EventKind::UserPrompt { content });
        }
    }
    session.summary.status = SessionStatus::Running;
    for step in store.unread(turn.refs(field::turn::STEPS)?) {
        let step = store.record(&step)?;
        if let Some(text) = step.message(field::step::TEXT)? {
            let content = text.text(field::text::CONTENT)?.unwrap_or_default();
            if !content.trim().is_empty() {
                let time = text.time(field::text::START);
                push(session, time, EventKind::AssistantOutput { content });
            }
        } else if let Some(thought) = step.message(field::step::REASONING)? {
            let content = thought.text(field::reasoning::CONTENT)?.unwrap_or_default();
            if !content.trim().is_empty() {
                let time = thought.time(field::reasoning::START);
                let event = EventKind::Reasoning {
                    content,
                    summary: None,
                    phase: None,
                    token_count: None,
                };
                push(session, time, event);
            }
        } else if let Some(tool) = step.message(field::step::TOOL)? {
            let id = tool.text(field::tool::CALL_ID)?.unwrap_or_default();
            // Each call has one step, so its output is stored once.
            let Some(call) = calls.remove(&id) else {
                continue;
            };
            push(session, tool.time(field::tool::START), started(&id, &call));
            if let Some(result) = &call.result {
                let event = util::tool_result(
                    id,
                    call.name.clone(),
                    joined(&[&result.output]),
                    result.failed,
                    result.exit_code,
                    None,
                );
                push(session, tool.time(field::tool::END), event);
            }
        }
        // Anything else, such as a new kind of step for hooks, ends here.
    }
    let s = &mut session.summary;
    if let Some(end) = turn.message(field::turn::END)? {
        touch(s, end.time(field::end::TIME));
        // Only this value was seen with a final answer. The others are not known.
        s.status = match end.number(field::end::STATE) {
            Some(field::end::COMPLETED) => SessionStatus::Completed,
            _ => SessionStatus::Unknown,
        };
    }
    let usage = match turn.message(field::turn::DETAILS)? {
        Some(details) => details.message(field::USAGE)?,
        None => None,
    };
    if let Some(usage) = usage {
        // Usage covers one turn. Input includes cached tokens.
        let u = &mut s.token_usage;
        for (total, number) in [
            (&mut u.input_tokens, field::usage::INPUT),
            (&mut u.output_tokens, field::usage::OUTPUT),
            (&mut u.cached_tokens, field::usage::CACHED),
            (&mut u.reasoning_tokens, field::usage::REASONING),
        ] {
            *total = total.saturating_add(usage.number(number).unwrap_or_default());
        }
    }
    Ok(())
}

struct Call {
    name: String,
    args: Value,
    result: Option<Output>,
}

struct Output {
    output: String,
    failed: bool,
    exit_code: Option<i32>,
}

fn started(id: &str, call: &Call) -> EventKind {
    let mut event = util::tool_call(id.into(), call.name.clone(), Some(&call.args));
    if let EventKind::ToolCall {
        tool_name,
        category,
        target_path,
        ..
    } = &mut event
    {
        if tool_name == "StrReplace" {
            *category = ToolCategory::FileEdit;
        }
        if target_path.is_none() {
            *target_path = util::string(util::field(&call.args, &["target_directory"]));
        }
    }
    event
}

/// `file:///work/my%20app` as a path.
fn directory(uri: &str) -> Option<String> {
    let path = uri.strip_prefix("file://")?.as_bytes();
    let mut bytes = Vec::with_capacity(path.len());
    let mut at = 0;
    while at < path.len() {
        let code = path
            .get(at + 1..at + 3)
            .filter(|_| path[at] == b'%')
            .and_then(|hex| u8::from_str_radix(std::str::from_utf8(hex).ok()?, 16).ok());
        bytes.push(code.unwrap_or(path[at]));
        at += if code.is_some() { 3 } else { 1 };
    }
    let path = String::from_utf8(bytes).ok()?;
    // Windows drives follow a slash, as in `file:///C:/work`.
    let drive = path.strip_prefix('/').filter(|rest| {
        rest.as_bytes().get(1) == Some(&b':') && rest.as_bytes()[0].is_ascii_alphabetic()
    });
    Some(drive.unwrap_or(&path).to_owned()).filter(|path| !path.is_empty())
}

struct Blobs {
    db: Connection,
    read: RefCell<HashSet<String>>,
}

impl Blobs {
    fn new(db: Connection) -> Result<Self> {
        // A view could compute rows without end.
        let tables: u32 = db.query_row(
            "SELECT count(*) FROM sqlite_schema WHERE type='table'
             AND name IN ('ItemTable','cursorDiskKV') AND sql LIKE 'CREATE TABLE%'",
            [],
            |row| row.get(0),
        )?;
        ensure!(tables == 2, "not a Grok session database");
        Ok(Self {
            db,
            read: RefCell::default(),
        })
    }

    /// Leaves out the records that were read before. Every turn and step has its own,
    /// so repeated references could only make a small file fill the memory.
    fn unread<'a>(
        &'a self,
        ids: impl IntoIterator<Item = String> + 'a,
    ) -> impl Iterator<Item = String> + 'a {
        ids.into_iter()
            .filter(|id| self.read.borrow_mut().insert(id.clone()))
    }

    /// The named top-level fields of one JSON setting.
    fn item<const N: usize>(&self, key: &str, names: [&str; N]) -> Result<[Value; N]> {
        let found = self
            .db
            .query_row(
                "SELECT CAST(value AS BLOB) FROM ItemTable WHERE key=?1 AND octet_length(value)<=?2",
                rusqlite::params![key, MAX_DETAILS as i64],
                |row| row.get::<_, Vec<u8>>(0),
            )
            .optional()?;
        let mut found = found
            .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
            .unwrap_or_default();
        Ok(names.map(|name| found.get_mut(name).map(Value::take).unwrap_or_default()))
    }

    /// `None` when the record is too large. `length` would stop at a NUL in a text.
    fn blob(&self, id: &str) -> Result<Option<Vec<u8>>> {
        self.db
            .prepare_cached(
                "SELECT CASE WHEN octet_length(value)<=?2 THEN CAST(value AS BLOB) END
                 FROM cursorDiskKV WHERE key='agentKv:blob:'||?1",
            )?
            .query_row(rusqlite::params![id, MAX_RECORD as i64], |row| row.get(0))
            .optional()?
            .context("incomplete Grok session")
    }

    /// One record. The session is still useful without one that is too large.
    fn record(&self, id: &str) -> Result<Record> {
        Record::new(&self.blob(id)?.unwrap_or_default())
    }

    /// A record that names others. Without it, a part of the session would vanish.
    /// It is empty in a new session.
    fn list(&self, id: &str) -> Result<Record> {
        let bytes = self
            .blob(id)?
            .context("a list in the Grok session is too large")?;
        Record::new(&bytes)
    }

    /// The tool calls of all messages, including those before a compaction. No
    /// other content is kept: the messages also hold the system prompt.
    fn calls(&self, root: &Record) -> Result<HashMap<String, Call>> {
        let mut lists = vec![];
        for archive in self.unread(root.refs(field::root::ARCHIVES)?) {
            let archive = self.list(&archive)?;
            lists.extend(archive.refs(field::ARCHIVED_MESSAGES)?);
        }
        lists.extend(root.refs(field::root::MESSAGES)?);
        let mut seen = HashSet::new();
        let mut calls = HashMap::new();
        let mut results = Vec::new();
        for id in lists {
            if !seen.insert(id.clone()) {
                continue;
            }
            let Some(bytes) = self.blob(&id)? else {
                continue;
            };
            if !hf_dataset::fits_json_budget(&bytes) {
                continue;
            }
            // Without it, a call that the index already has could vanish.
            let message = serde_json::from_slice::<Value>(&bytes).ok();
            let mut message = message.context(UNREADABLE)?;
            let kind = match message["role"].as_str() {
                Some("assistant") => "tool-call",
                Some("tool") => "tool-result",
                _ => continue,
            };
            let state = message
                .pointer_mut("/providerOptions/cursor/highLevelToolCallResult")
                .map(Value::take)
                .unwrap_or_default();
            for block in message["content"].as_array_mut().into_iter().flatten() {
                if block["type"] != kind {
                    continue;
                }
                let Some(id) = string(&block["toolCallId"]) else {
                    continue;
                };
                if kind == "tool-result" {
                    results.push((id, output(block, &state)));
                    continue;
                }
                let call = Call {
                    name: string(&block["toolName"]).unwrap_or_else(|| "tool".into()),
                    args: block["args"].take(),
                    result: None,
                };
                calls.entry(id).or_insert(call);
            }
        }
        for (id, output) in results {
            if let Some(call) = calls.get_mut(&id) {
                call.result.get_or_insert(output);
            }
        }
        Ok(calls)
    }
}

fn output(block: &mut Value, state: &Value) -> Output {
    let output = match block["result"].take() {
        Value::String(text) => text,
        // Only text blocks. Other fields could hold what must not be kept.
        Value::Array(blocks) => {
            let mut parts = vec![];
            for block in &blocks {
                match block["text"].as_str().filter(|_| block["type"] == "text") {
                    Some(text) => parts.push((true, text)),
                    None => dropped(block, &mut parts),
                }
            }
            joined_shown(parts.into_iter())
        }
        _ => String::new(),
    };
    // Grok keeps the details of a result under one of two names.
    let exit_code = ["output", "outputDigest"]
        .iter()
        .find_map(|name| state[name]["failure"]["exitCode"].as_i64());
    Output {
        output,
        failed: state["isError"] == true || exit_code.is_some(),
        exit_code: exit_code.and_then(|code| code.try_into().ok()),
    }
}

/// Every text in a block that is not shown, only to follow private keys.
fn dropped<'a>(value: &'a Value, parts: &mut Vec<(bool, &'a str)>) {
    match value {
        Value::String(text) => parts.push((false, text)),
        Value::Array(items) => items.iter().for_each(|item| dropped(item, parts)),
        Value::Object(fields) => fields.values().for_each(|item| dropped(item, parts)),
        _ => {}
    }
}

const UNREADABLE: &str = "unreadable record in the Grok session";

/// One decoded level of a protobuf message. A known field with an unexpected value
/// is an error: without it, the index would lose what an earlier read had found.
struct Record(Vec<(u64, Part)>);

enum Part {
    Number(u64),
    Bytes(Vec<u8>),
    /// A fixed-size number. No known field uses one.
    Other,
}

impl Record {
    fn new(bytes: &[u8]) -> Result<Self> {
        parts(bytes).map(Self).context(UNREADABLE)
    }

    fn bytes(&self, field: u64) -> impl Iterator<Item = Result<&[u8]>> {
        let parts = self.0.iter().filter(move |(number, _)| *number == field);
        parts.map(|(_, part)| match part {
            Part::Bytes(bytes) => Ok(bytes.as_slice()),
            _ => anyhow::bail!(UNREADABLE),
        })
    }

    /// The hexadecimal IDs of other records.
    fn refs(&self, field: u64) -> Result<Vec<String>> {
        self.bytes(field)
            .map(|bytes| {
                let bytes = bytes?;
                ensure!(bytes.len() == 32, UNREADABLE);
                Ok(bytes.iter().map(|byte| format!("{byte:02x}")).collect())
            })
            .collect()
    }

    fn message(&self, field: u64) -> Result<Option<Record>> {
        let bytes = self.bytes(field).next().transpose()?;
        bytes.map(Record::new).transpose()
    }

    fn text(&self, field: u64) -> Result<Option<String>> {
        let bytes = self.bytes(field).next().transpose()?;
        Ok(bytes.map(|bytes| String::from_utf8_lossy(bytes).into_owned()))
    }

    fn number(&self, field: u64) -> Option<u64> {
        self.0.iter().find_map(|(number, part)| match part {
            Part::Number(value) if *number == field => Some(*value),
            _ => None,
        })
    }

    fn time(&self, field: u64) -> Option<i64> {
        let time = self.number(field)?.try_into().ok()?;
        (time > 0).then_some(time)
    }
}

fn parts(mut rest: &[u8]) -> Option<Vec<(u64, Part)>> {
    let mut found = vec![];
    while !rest.is_empty() {
        let tag = varint(&mut rest)?;
        let part = match tag & 7 {
            0 => Part::Number(varint(&mut rest)?),
            2 => {
                let length = varint(&mut rest)?.try_into().ok()?;
                Part::Bytes(take(&mut rest, length)?.to_vec())
            }
            1 => {
                take(&mut rest, 8)?;
                Part::Other
            }
            5 => {
                take(&mut rest, 4)?;
                Part::Other
            }
            _ => return None,
        };
        found.push((tag >> 3, part));
    }
    Some(found)
}

fn take<'a>(rest: &mut &'a [u8], length: usize) -> Option<&'a [u8]> {
    let (head, tail) = rest.split_at_checked(length)?;
    *rest = tail;
    Some(head)
}

fn varint(rest: &mut &[u8]) -> Option<u64> {
    let mut value = 0;
    for shift in (0..64).step_by(7) {
        let byte = take(rest, 1)?[0];
        value |= u64::from(byte & 0x7f) << shift;
        if byte < 0x80 {
            return Some(value);
        }
    }
    None
}
