//! Codex replaces logs that it no longer writes to by `rollout-*.jsonl.zst`.
use anyhow::Result;
use rusqlite::Connection;
use serde_json::{json, Value};
use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
    sync::{mpsc, Arc, Mutex},
    time::{Duration, SystemTime},
};
use stratum_adapters::{claude_code::ClaudeCode, codex::Codex};
use stratum_core::Store;
use stratum_types::{HarnessAdapter, HarnessKind, ParseBatch, SessionSummary, SyncReport};

const PARENT: &str = "00000000-0000-4000-8000-00000000000a";
const CHILD: &str = "00000000-0000-4000-8000-00000000000b";

/// A home directory with an index next to it.
struct Home {
    dir: tempfile::TempDir,
    store: Store,
}

impl Home {
    fn new() -> Result<Self> {
        let dir = tempfile::tempdir()?;
        for part in ["codex/sessions/2026", "claude/projects/app"] {
            fs::create_dir_all(dir.path().join(part))?;
        }
        let store = Store::open(dir.path().join("index.sqlite"))?;
        Ok(Self { dir, store })
    }

    fn codex(&self) -> PathBuf {
        self.dir.path().join("codex")
    }

    fn log(&self, name: &str) -> PathBuf {
        let name = format!("rollout-{name}.jsonl");
        self.codex().join("sessions").join("2026").join(name)
    }

    fn sync(&mut self) -> SyncReport {
        let adapters: [Box<dyn HarnessAdapter>; 2] = [
            Box::new(Codex(self.codex())),
            Box::new(ClaudeCode(self.dir.path().join("claude"))),
        ];
        self.store.discover_and_sync(&adapters, false, |_| {})
    }

    fn clean_sync(&mut self) {
        let report = self.sync();
        assert!(report.errors.is_empty(), "{:?}", report.errors);
        assert_eq!(report.too_large, 0);
    }

    fn rows(&self, sql: &str) -> Result<Vec<String>> {
        let db = Connection::open(self.dir.path().join("index.sqlite"))?;
        let mut stmt = db.prepare(sql)?;
        let rows = stmt.query_map([], |r| r.get(0))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    fn links(&self) -> Result<Vec<String>> {
        self.rows(
            "SELECT parent_id || ' ' || (edge ->> 'parent_event_index') || ' ' || child_id || ' '
                || (edge ->> 'confidence') || ' ' || (edge ->> 'evidence_reason')
             FROM lineage ORDER BY 1",
        )
    }
}

fn compressed(path: &Path) -> PathBuf {
    path.with_extension("jsonl.zst")
}

/// What Codex does with an old log.
fn compress(path: &Path) -> Result<()> {
    fs::write(compressed(path), zstd::encode_all(&fs::read(path)?[..], 3)?)?;
    Ok(fs::remove_file(path)?)
}

fn row(second: u32, kind: &str, payload: Value) -> String {
    let time = format!("2026-12-20T00:00:{second:02}Z");
    json!({"timestamp": time, "type": kind, "payload": payload}).to_string() + "\n"
}

fn meta(id: &str) -> String {
    row(0, "session_meta", json!({"id": id, "cwd": "/work/app"}))
}

fn user(text: &str) -> String {
    let content = json!([{"type": "input_text", "text": text}]);
    row(
        1,
        "response_item",
        json!({"type": "message", "role": "user", "content": content}),
    )
}

/// Every file below a directory, with its content and time.
fn files(root: &Path) -> Result<BTreeMap<PathBuf, (Vec<u8>, SystemTime)>> {
    let mut found = BTreeMap::new();
    let mut dirs = vec![root.to_path_buf()];
    while let Some(dir) = dirs.pop() {
        found.insert(dir.clone(), (vec![], fs::metadata(&dir)?.modified()?));
        for entry in fs::read_dir(dir)? {
            let path = entry?.path();
            if path.is_dir() {
                dirs.push(path);
            } else {
                let time = fs::metadata(&path)?.modified()?;
                found.insert(path.clone(), (fs::read(&path)?, time));
            }
        }
    }
    Ok(found)
}

#[test]
fn a_compressed_log_is_masked_and_indexed_exactly_like_the_log_it_replaces() -> Result<()> {
    let log = [
        meta(CHILD),
        user("log in with password=hunter-hidden and sk-hidden1234567890"),
        row(2, "response_item", json!({
            "type": "function_call", "call_id": "a", "name": "exec_command",
            "arguments": json!({"cmd": "curl -H 'Cookie: sid=hidden' https://me:hidden@example.com"}).to_string()})),
        row(3, "response_item", json!({
            "type": "function_call_output", "call_id": "a",
            "output": "-----BEGIN RSA PRIVATE KEY-----\nhidden\n-----END RSA PRIVATE KEY-----"})),
        row(4, "event_msg", json!({"type": "item_completed", "item": {
            "type": "CommandExecution", "id": "b", "status": "failed", "exit_code": 1,
            "command": ["bash", "-lc", "deploy --token hidden"], "aggregated_output": "api_key: hidden"}})),
        row(5, "response_item", json!({
            "type": "reasoning", "summary": [], "encrypted_content": "hidden",
            "content": [{"text": "Bearer hidden.hidden"}]})),
    ]
    .concat();
    let dump = |home: &Home| -> Result<Vec<String>> {
        let mut all = home.rows("SELECT preview FROM events ORDER BY event_index")?;
        all.extend(home.rows("SELECT payload FROM payloads ORDER BY event_pk")?);
        all.extend(home.rows("SELECT body FROM search ORDER BY event_index,rowid")?);
        all.extend(home.rows("SELECT json_remove(summary,'$.source_path') FROM sessions")?);
        Ok(all)
    };
    let mut plain = Home::new()?;
    fs::write(plain.log("x"), &log)?;
    plain.clean_sync();
    let mut packed = Home::new()?;
    fs::write(packed.log("x"), &log)?;
    compress(&packed.log("x"))?;
    packed.clean_sync();
    let stored = dump(&packed)?;
    assert_eq!(stored, dump(&plain)?);
    let text = stored.join("\n");
    assert!(!text.contains("hidden"), "{text}");
    assert!(text.contains("log in with password=[REDACTED]"), "{text}");
    assert!(text.contains("deploy --token [REDACTED]"), "{text}");
    Ok(())
}

#[test]
fn logs_over_the_limit_are_counted_and_skipped_while_the_sync_goes_on() -> Result<()> {
    let mut home = Home::new()?;
    fs::write(home.log("a"), meta(PARENT) + &user("kept"))?;
    fs::write(home.log("b"), meta(CHILD) + &user("other"))?;
    home.clean_sync();
    // It grows to 8 MiB, more than 100 times its compressed size.
    let bomb = meta(PARENT) + &user("kept") + &" ".repeat(8 << 20) + "\n";
    fs::write(home.log("a"), bomb)?;
    compress(&home.log("a"))?;
    assert!(fs::metadata(compressed(&home.log("a")))?.len() < 80_000);
    fs::write(home.log("c"), meta("c") + &user("new"))?;
    compress(&home.log("c"))?;
    // It is counted in every sync, not only in the first.
    for updated in [1, 0] {
        let report = home.sync();
        assert_eq!((report.too_large, report.updated), (1, updated));
        assert_eq!(report.errors.len(), 1);
        assert!(report.errors[0].contains("rollout-a.jsonl.zst: skipped, as it decodes to more"));
    }
    let titles = home.rows("SELECT title FROM sessions ORDER BY 1")?;
    assert_eq!(titles, ["kept", "new", "other"]);
    Ok(())
}

#[test]
fn a_record_that_the_index_holds_is_never_dropped_by_compression() -> Result<()> {
    let mut home = Home::new()?;
    let compress = |log: &Path| -> Result<()> {
        let mut packed = zstd::encode_all(&fs::read(log)?[..], 3)?;
        // A frame that decoders skip keeps the log below the ratio.
        packed.extend(0x184D_2A50_u32.to_le_bytes());
        packed.extend(300_000_u32.to_le_bytes());
        packed.extend([0; 300_000]);
        fs::write(compressed(log), packed)?;
        Ok(fs::remove_file(log)?)
    };
    // Long text is fine.
    let text = "x".repeat(17 << 20) + " end";
    let output = json!({"type": "function_call_output", "call_id": "a", "output": text});
    let long = row(2, "response_item", output);
    fs::write(home.log("a"), meta(PARENT) + &user("kept") + &long)?;
    home.clean_sync();
    let events = "SELECT event_index || preview FROM events ORDER BY event_index";
    let before = home.rows(events)?;
    assert_eq!(before.len(), 2);
    compress(&home.log("a"))?;
    home.clean_sync();
    assert_eq!(home.rows(events)?, before);

    // A record with too many values would need gigabytes. The whole log is skipped.
    let many = format!("{{\"a\":[{}0]}}\n", "0,".repeat(3_000_000));
    fs::write(home.log("a"), meta(PARENT) + &user("kept") + &many)?;
    compress(&home.log("a"))?;
    assert_eq!(home.sync().too_large, 1);
    assert_eq!(home.rows(events)?, before);
    Ok(())
}

#[test]
fn a_scan_of_the_compressed_log_never_replaces_the_restored_one() -> Result<()> {
    /// Restores the log between reading and storing the compressed form.
    struct Slow(Codex, PathBuf, String);
    impl HarnessAdapter for Slow {
        fn harness(&self) -> HarnessKind {
            HarnessKind::Codex
        }
        fn discover(&self) -> Result<Vec<PathBuf>> {
            self.0.discover()
        }
        fn parse(
            &self,
            path: &Path,
            offset: u64,
            previous: &[SessionSummary],
        ) -> Result<ParseBatch> {
            let batch = self.0.parse(path, offset, previous)?;
            fs::write(&self.1, &self.2)?;
            Ok(batch)
        }
    }
    let mut home = Home::new()?;
    let log = home.log("a");
    fs::write(&log, meta(PARENT) + &user("old"))?;
    compress(&log)?;
    let slow = Slow(
        Codex(home.codex()),
        log.clone(),
        meta(PARENT) + &user("new"),
    );
    let result = home.store.sync_file(&slow, &compressed(&log), false);
    assert!(result
        .unwrap_err()
        .to_string()
        .contains("retry on next sync"));
    assert!(home.rows("SELECT title FROM sessions")?.is_empty());
    home.clean_sync();
    assert_eq!(home.rows("SELECT title FROM sessions")?, ["new"]);
    Ok(())
}

#[test]
fn a_damaged_compressed_log_is_an_error_and_keeps_what_is_indexed() -> Result<()> {
    let mut home = Home::new()?;
    fs::write(home.log("a"), meta(PARENT) + &user("kept"))?;
    home.clean_sync();
    let whole = zstd::encode_all(&fs::read(home.log("a"))?[..], 3)?;
    fs::remove_file(home.log("a"))?;
    for bytes in [&whole[..whole.len() / 2], b"no zstd", b""] {
        fs::write(compressed(&home.log("a")), bytes)?;
        let report = home.sync();
        assert_eq!(report.too_large, 0);
        assert_eq!(report.errors.len(), 1);
        assert_eq!(home.rows("SELECT title FROM sessions")?, ["kept"]);
    }
    Ok(())
}

#[test]
fn reading_writes_nothing_below_the_codex_directory() -> Result<()> {
    let mut home = Home::new()?;
    fs::write(home.log("a"), meta(PARENT) + &user(&"long ".repeat(50_000)))?;
    compress(&home.log("a"))?;
    fs::write(home.log("b"), meta(CHILD))?;
    fs::write(
        compressed(&home.log("bomb")),
        zstd::encode_all(&[b' '; 4 << 20][..], 3)?,
    )?;
    fs::write(compressed(&home.log("bad")), b"no zstd")?;
    let before = files(&home.codex())?;
    #[cfg(unix)]
    let dir = home.codex().join("sessions/2026");
    #[cfg(unix)]
    {
        // Any attempt to write here would fail, and be reported.
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o500))?;
    }
    let report = home.sync();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o700))?;
    }
    assert_eq!(
        (report.updated, report.too_large, report.errors.len()),
        (2, 1, 2)
    );
    assert!(
        files(&home.codex())? == before,
        "a file or directory changed"
    );
    Ok(())
}

#[test]
fn while_both_forms_exist_only_the_uncompressed_one_counts() -> Result<()> {
    let mut home = Home::new()?;
    let (log, adapter) = (home.log("a"), Codex(home.codex()));
    fs::write(&log, meta(PARENT))?;
    compress(&log)?;
    assert_eq!(adapter.discover()?, [compressed(&log)]);
    home.clean_sync();
    // Codex restores the log to continue the session.
    fs::write(&log, meta(PARENT) + &user("continued"))?;
    assert_eq!(adapter.discover()?, std::slice::from_ref(&log));
    home.clean_sync();
    assert_eq!(home.rows("SELECT title FROM sessions")?, ["continued"]);
    let name = |path: &Path| path.to_string_lossy().into_owned();
    assert_eq!(home.rows("SELECT path FROM sources")?, [name(&log)]);
    // The old compressed file is still the same, but the session has to move back.
    fs::remove_file(&log)?;
    home.clean_sync();
    assert_eq!(
        home.rows("SELECT path FROM sources")?,
        [name(&compressed(&log))]
    );
    assert_eq!(
        home.rows("SELECT source_path FROM sessions")?,
        [name(&compressed(&log))]
    );
    // Only a file can take its place.
    fs::create_dir(&log)?;
    fs::write(
        compressed(&log),
        zstd::encode_all((meta(PARENT) + &user("again")).as_bytes(), 3)?,
    )?;
    home.clean_sync();
    assert_eq!(home.rows("SELECT title FROM sessions")?, ["again"]);
    // Files with other endings are never read.
    for name in ["a.jsonl.zst.tmp", "a.zst", "a.jsonl.gz"] {
        fs::write(log.with_file_name(format!("rollout-{name}")), b"x")?;
    }
    assert_eq!(adapter.discover()?, [compressed(&log)]);
    Ok(())
}

/// A Claude session starts a Codex one, which starts another one and a subagent.
#[test]
fn sessions_keep_their_links_and_stay_single_when_their_logs_are_compressed() -> Result<()> {
    let command = |id: &str, at: i64, script: &str, output: &str| {
        row(
            9,
            "event_msg",
            json!({
            "type": "item_completed", "started_at_ms": 1_797_724_800_000 + at * 1000,
            "item": {"type": "CommandExecution", "id": id, "status": "completed", "exit_code": 0,
                "command": ["bash", "-lc", script], "cwd": "/work/app", "aggregated_output": output}}),
        )
    };
    for by_path in [false, true] {
        let mut home = Home::new()?;
        let (parent, child, agent) = (home.log("parent"), home.log("child"), home.log("agent"));
        let evidence = match by_path {
            true => format!("log: {}", child.display()),
            false => format!("session id: {CHILD}"),
        };
        fs::write(
            &parent,
            [
                meta(PARENT),
                command("run", 2, "codex exec --sandbox read-only -", &evidence),
            ]
            .concat(),
        )?;
        let late = row(3, "session_meta", json!({"id": CHILD, "cwd": "/elsewhere"}));
        fs::write(&child, late)?;
        let source = json!({"subagent": {"thread_spawn": {"parent_thread_id": PARENT}}});
        fs::write(
            &agent,
            row(4, "session_meta", json!({"id": "agent", "source": source})),
        )?;
        let claude = home.dir.path().join("claude/projects/app/boss.jsonl");
        let call = json!({"type": "tool_use", "id": "t", "name": "Bash",
            "input": {"command": "codex exec -"}});
        let result = json!({"type": "tool_result", "tool_use_id": "t",
            "content": format!("session id: {PARENT}")});
        let message = |kind: &str, block: Value| {
            json!({"type": kind, "sessionId": "boss", "cwd": "/work/app", "uuid": kind,
                "timestamp": "2026-12-20T00:00:00Z", "message": {"role": kind, "content": [block]}})
            .to_string()
                + "\n"
        };
        fs::write(
            &claude,
            message("assistant", call) + &message("user", result),
        )?;

        home.clean_sync();
        let links = home.links()?;
        let tree = |home: &Home| {
            home.rows(
            "SELECT id || ' ' || coalesce(parent_id,'') || ' ' || step_count FROM sessions ORDER BY 1",
        )
        };
        let sessions = tree(&home)?;
        assert_eq!(sessions.len(), 4);
        assert_eq!(links.len(), 2, "{links:?}");
        assert!(links.iter().all(|link| link.contains(" 1.0 ")), "{links:?}");
        // The child, both at once, and the log of a subagent, in turn.
        for logs in [&[&child][..], &[&parent, &agent]] {
            for log in logs {
                compress(log)?;
            }
            home.clean_sync();
            assert_eq!(home.links()?, links);
            assert_eq!(tree(&home)?, sessions);
            assert_eq!(home.rows("SELECT path FROM sources")?.len(), 4);
            // Nothing is left to do.
            assert_eq!(home.sync().updated, 0);
        }
        let family = |home: &Home| home.store.get_lineage_tree(&format!("codex:{PARENT}"));
        let before = family(&home)?;
        // A new index finds the same in the compressed logs alone.
        let fresh = home.dir.path().join("fresh");
        fs::create_dir(&fresh)?;
        home.store = Store::open(fresh.join("index.sqlite"))?;
        home.clean_sync();
        assert_eq!(home.store.list_sessions(&Default::default())?.total, 4);
        let after = family(&home)?;
        assert_eq!(format!("{:?}", after.edges), format!("{:?}", before.edges));
    }
    Ok(())
}

#[test]
fn the_watcher_follows_a_log_into_its_compressed_form() -> Result<()> {
    let home = Home::new()?;
    // Events name files without symbolic links.
    let root = home.codex().canonicalize()?;
    let log = root.join("sessions").join("2026").join("rollout-a.jsonl");
    fs::write(&log, meta(PARENT) + &user("first"))?;
    let Home { dir, mut store } = home;
    store.sync_file(&Codex(root.clone()), &log, false)?;
    let store = Arc::new(Mutex::new(store));
    let (send, updates) = mpsc::channel();
    let _watcher = stratum_core::watch_sessions(
        store.clone(),
        vec![Box::new(Codex(root.clone()))],
        vec![(HarnessKind::Codex, root.join("sessions"))],
        move |id| send.send(id).unwrap(),
    )?;
    let whole = zstd::encode_all(&fs::read(&log)?[..], 3)?;
    let part = log.with_extension("jsonl.zst.tmp");
    fs::write(&part, whole)?;
    fs::rename(&part, compressed(&log))?;
    // Until the first form is gone, there is nothing to update.
    assert!(updates.recv_timeout(Duration::from_millis(700)).is_err());
    fs::remove_file(&log)?;
    let id = updates.recv_timeout(Duration::from_secs(10))?;
    assert_eq!(id, format!("codex:{PARENT}"));
    let list = store.lock().unwrap().list_sessions(&Default::default())?;
    assert_eq!(list.total, 1);
    assert!(list.sessions[0].source_path.ends_with(".jsonl.zst"));
    drop(dir);
    Ok(())
}
