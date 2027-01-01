//! Launches through scripts and dispatch functions, using synthetic sessions.
use anyhow::Result;
use serde_json::json;
use std::fs;
use stratum_adapters::{claude_code::ClaudeCode, codex::Codex, redact};
use stratum_core::Store;
use stratum_types::*;

const HOUR: i64 = 3_600_000;
const LAUNCHER: &str = "cat > ~/jobs/one/run-review.sh <<'EOF'\n(unset -v TOKEN && dispatch reviewer codex codex exec --sandbox read-only - < brief.md)\nEOF";
const RUN: &str = "bash ~/jobs/one/run-review.sh c1";

fn home(path: &str) -> String {
    normalize_cwd(None, &format!("~/{path}")).unwrap()
}

fn parent(id: &str) -> ParsedSession {
    let mut session = ParsedSession::new(SessionSummary::new(
        HarnessKind::ClaudeCode,
        id,
        format!("/logs/{id}.jsonl"),
    ));
    session.summary.cwd = Some(home("projects/coordinator"));
    session
}

fn call(session: &mut ParsedSession, at: i64, command: &str) {
    let index = session.events.len() as u32;
    let kind = EventKind::ToolCall {
        call_id: format!("call-{index}"),
        tool_name: "Bash".into(),
        category: ToolCategory::Shell,
        arguments_preview: "{}".into(),
        command: Some(command.into()),
        target_path: None,
        spawn_hint: None,
    };
    push(session, at, kind);
}

fn write(session: &mut ParsedSession, at: i64, path: &str, content: &str) {
    let index = session.events.len();
    let kind = EventKind::ToolCall {
        call_id: format!("call-{index}"),
        tool_name: "Write".into(),
        category: ToolCategory::FileEdit,
        arguments_preview: json!({"file_path":path,"content":content}).to_string(),
        command: None,
        target_path: Some(path.into()),
        spawn_hint: None,
    };
    push(session, at, kind);
}

fn printed(session: &mut ParsedSession, at: i64, output: &str) {
    let index = session.events.len() - 1;
    let kind = EventKind::ToolResult {
        call_id: format!("call-{index}"),
        tool_name: "Bash".into(),
        is_error: false,
        exit_code: Some(0),
        output_byte_len: output.len(),
        has_more: false,
        output_preview: output.into(),
        diff_preview: None,
    };
    push(session, at, kind);
}

fn push(session: &mut ParsedSession, at: i64, kind: EventKind) {
    let index = session.events.len() as u32;
    session.events.push(TrajectoryEvent {
        id: format!("{}:{index}", session.summary.id),
        index,
        turn_index: 0,
        timestamp_ms: Some(at),
        duration_ms: None,
        kind,
    });
    session.summary.step_count += 1;
}

fn child(id: &str, at: i64, cwd: &str) -> ParsedSession {
    let mut session = ParsedSession::new(SessionSummary::new(
        HarnessKind::Codex,
        id,
        format!("/logs/rollout-{id}.jsonl"),
    ));
    session.summary.started_at_ms = at;
    session.summary.cwd = Some(home(cwd));
    session.summary.model = Some("tiny".into());
    session
}

/// Index the sessions one at a time in every order and return the shared result
/// as (parent, event, child) triples.
fn links(sessions: &[ParsedSession]) -> Result<Vec<(String, u32, String)>> {
    let mut orders = vec![vec![]];
    for i in 0..sessions.len() {
        orders = orders
            .into_iter()
            .flat_map(|order| {
                (0..=order.len()).map(move |at| {
                    let mut order = order.clone();
                    order.insert(at, i);
                    order
                })
            })
            .collect();
    }
    let mut result = None;
    for order in orders {
        let mut store = Store::open(":memory:")?;
        for &i in &order {
            store.upsert_sessions(&sessions[i..=i])?;
        }
        // Reindexing any session must not change anything either.
        for reread in [None, Some(order[0]), order.last().copied()] {
            if let Some(i) = reread {
                store.upsert_sessions(&sessions[i..=i])?;
            }
            let mut found = vec![];
            for session in sessions {
                for edge in store.get_lineage_tree(&session.summary.id)?.edges {
                    assert_eq!(edge.relation, Relation::CrossHarnessHeadless);
                    let link = (
                        edge.parent_session_id,
                        edge.parent_event_index,
                        edge.child_session_id,
                    );
                    if !found.contains(&link) {
                        found.push(link);
                    }
                }
            }
            found.sort();
            assert_eq!(
                result.get_or_insert_with(|| found.clone()),
                &found,
                "{order:?}"
            );
        }
    }
    Ok(result.unwrap())
}

fn link(parent: &str, event: u32, child: &str) -> (String, u32, String) {
    (format!("claude:{parent}"), event, format!("codex:{child}"))
}

#[test]
fn links_a_script_launch_in_another_worktree_with_stated_evidence() -> Result<()> {
    let mut lead = parent("lead");
    call(&mut lead, HOUR, LAUNCHER);
    call(&mut lead, 2 * HOUR, RUN);
    let review = child("review", 2 * HOUR + 4000, "jobs/one/wt-review");
    assert_eq!(
        links(&[lead.clone(), review.clone()])?,
        [link("lead", 1, "review")]
    );
    let mut store = Store::open(":memory:")?;
    store.upsert_sessions(&[lead, review])?;
    let edges = store.get_lineage_tree("codex:review")?.edges;
    assert_eq!(edges[0].confidence, 0.6);
    for part in ["run-review.sh", "codex", "jobs/one", "+4000 ms"] {
        assert!(edges[0].evidence_reason.contains(part), "{part}");
    }
    Ok(())
}

#[test]
fn links_dispatch_functions_written_scripts_and_one_nested_script() -> Result<()> {
    let review = child("review", 2 * HOUR + 4000, "jobs/one/wt");
    // The command itself passes the launch on.
    let mut lead = parent("lead");
    call(
        &mut lead,
        2 * HOUR,
        "cd ~/jobs/one/wt && dispatch reviewer codex codex exec --sandbox read-only -",
    );
    assert_eq!(links(&[lead, review.clone()])?, [link("lead", 0, "review")]);
    // The Write tool created the script in another session.
    let mut author = parent("author");
    write(
        &mut author,
        HOUR,
        "/x/run-review.sh",
        "#!/bin/bash\ncodex exec -\n",
    );
    let mut lead = parent("lead");
    call(&mut lead, 2 * HOUR, RUN);
    assert_eq!(
        links(&[author.clone(), lead, review.clone()])?,
        [link("lead", 0, "review")]
    );
    // A script that runs it counts, but not a script that runs that one.
    write(&mut author, HOUR, "/x/all.sh", "bash /x/run-review.sh c1\n");
    write(&mut author, HOUR, "/x/outer.sh", "bash /x/all.sh\n");
    for (script, linked) in [("all.sh", true), ("outer.sh", false)] {
        let mut lead = parent("lead");
        call(&mut lead, 2 * HOUR, &format!("nohup ~/jobs/one/{script} &"));
        let found = links(&[author.clone(), lead, review.clone()])?;
        assert_eq!(found.len(), usize::from(linked), "{script}");
    }
    Ok(())
}

#[test]
fn leaves_unrelated_or_unclear_launches_unlinked() -> Result<()> {
    let at = 2 * HOUR;
    let mut lead = parent("lead");
    call(&mut lead, HOUR, LAUNCHER);
    call(&mut lead, at, RUN);
    for (reason, review) in [
        ("other project", child("review", at + 4000, "jobs/two/wt")),
        ("started before", child("review", at - 5001, "jobs/one/wt")),
        (
            "started too late",
            child("review", at + 30_001, "jobs/one/wt"),
        ),
        ("shared parent only", child("review", at + 4000, "jobs")),
    ] {
        assert_eq!(links(&[lead.clone(), review])?, [], "{reason}");
    }
    // Another harness, and a script that no transcript shows launching one.
    let mut claude = child("review", at + 4000, "jobs/one/wt");
    claude.summary.harness = HarnessKind::ClaudeCode;
    claude.summary.id = "claude:review".into();
    assert_eq!(links(&[lead.clone(), claude])?, []);
    let mut other = parent("lead");
    call(
        &mut other,
        at,
        "bash ~/jobs/one/build.sh; cat ~/jobs/one/run-review.sh",
    );
    let review = child("review", at + 4000, "jobs/one/wt");
    let mut author = parent("author");
    call(&mut author, HOUR, LAUNCHER);
    assert_eq!(links(&[author, other, review.clone()])?, []);
    // A second session that could have launched it makes the parent unclear.
    let mut second = parent("second");
    call(&mut second, at + 1000, RUN);
    assert_eq!(links(&[lead, second, review])?, []);
    Ok(())
}

#[test]
fn forgetting_a_script_removes_the_links_that_relied_on_it() -> Result<()> {
    let mut author = parent("author");
    write(&mut author, HOUR, "/x/run-review.sh", "codex exec -\n");
    write(&mut author, HOUR, "/x/all.sh", "bash /x/run-review.sh\n");
    for script in ["run-review.sh", "all.sh"] {
        let mut lead = parent("lead");
        call(&mut lead, 2 * HOUR, &format!("bash ~/jobs/one/{script}"));
        let review = child("review", 2 * HOUR + 4000, "jobs/one/wt");
        let mut store = Store::open(":memory:")?;
        store.upsert_sessions(&[author.clone(), lead, review])?;
        assert_eq!(store.get_lineage_tree("codex:review")?.edges.len(), 1);
        // The author's log is replaced by one that writes no script.
        store.upsert_sessions(&[parent("author")])?;
        assert!(store.get_lineage_tree("codex:review")?.edges.is_empty());
        store.upsert_sessions(&[author.clone()])?;
        assert_eq!(store.get_lineage_tree("codex:review")?.edges.len(), 1);
    }
    Ok(())
}

#[test]
fn picks_the_nearest_earlier_call_and_one_child_per_call() -> Result<()> {
    let mut lead = parent("lead");
    call(&mut lead, HOUR, LAUNCHER);
    call(&mut lead, 2 * HOUR, RUN);
    call(&mut lead, 2 * HOUR + 10_000, RUN);
    call(&mut lead, 2 * HOUR + 20_000, RUN);
    let first = child("first", 2 * HOUR + 4000, "jobs/one/wt");
    let second = child("second", 2 * HOUR + 18_000, "jobs/one/wt");
    // A later start in the same window stays unlinked instead of moving calls.
    let extra = child("extra", 2 * HOUR + 19_000, "jobs/one/wt");
    assert_eq!(
        links(&[lead, first, second, extra])?,
        [link("lead", 1, "first"), link("lead", 2, "second")]
    );
    Ok(())
}

#[test]
fn stronger_evidence_wins_over_a_wrapped_guess() -> Result<()> {
    let at = 2 * HOUR;
    let review = child("review", at + 4000, "jobs/one/wt");
    let mut lead = parent("lead");
    call(&mut lead, HOUR, LAUNCHER);
    call(&mut lead, at, RUN);
    // A direct launch in the child's directory.
    let mut direct = parent("direct");
    call(&mut direct, at + 2000, "cd ~/jobs/one/wt && codex exec -");
    assert_eq!(
        links(&[lead.clone(), direct, review.clone()])?,
        [link("direct", 0, "review")]
    );
    // A wrapper that prints the ID, although another session also qualifies.
    let mut exact = parent("exact");
    call(&mut exact, at, RUN);
    printed(&mut exact, at + 60_000, "done\nsession id: review");
    let sessions = [lead.clone(), exact, review.clone()];
    assert_eq!(links(&sessions)?, [link("exact", 0, "review")]);
    let mut store = Store::open(":memory:")?;
    store.upsert_sessions(&sessions)?;
    assert_eq!(
        store.get_lineage_tree("codex:review")?.edges[0].confidence,
        1.
    );
    // An older ID proves nothing, and another ID contradicts the guess.
    printed(&mut lead, at + 60_000, "session id: older");
    let older = child("older", HOUR, "jobs/one/wt");
    assert_eq!(links(&[lead, older, review])?, []);
    Ok(())
}

#[test]
fn stores_masked_script_names_and_no_script_text() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let secret = "sk-hidden123456789";
    let script = format!("API_KEY={secret} codex exec --unusual-text -\n");
    let rows = [
        json!({"type":"tool_use","id":"a","name":"Write","input":{
            "file_path":format!("/x/run-{secret}.sh"),"content":script}}),
        json!({"type":"tool_use","id":"b","name":"Bash","input":{
            "command":format!("TOKEN={secret} bash /home/me/{secret}/one/run-{secret}.sh")}}),
    ];
    let log: String = rows
        .iter()
        .map(|block| {
            let row = json!({"type":"assistant","sessionId":"lead","cwd":"/demo/app",
                "timestamp":"2026-01-01T00:00:00Z","message":{"content":[block]}});
            format!("{row}\n")
        })
        .collect();
    let path = dir.path().join("lead.jsonl");
    fs::write(&path, log)?;
    let index = dir.path().join("index.sqlite");
    let mut store = Store::open(&index)?;
    store.sync_file(&ClaudeCode(dir.path().into()), &path, false)?;
    drop(store);
    let db = rusqlite::Connection::open(&index)?;
    let mut stored = String::new();
    for sql in [
        "SELECT json_group_array(json_array(name,target,runs)) FROM launchers",
        "SELECT json_group_array(json_array(target,cwd,captured,projects)) FROM invocations",
    ] {
        stored += &db.query_row(sql, [], |r| r.get::<_, String>(0))?;
    }
    assert!(
        stored.contains("codex") && stored.contains("REDACTED"),
        "{stored}"
    );
    assert!(
        !stored.contains("hidden") && !stored.contains("unusual"),
        "{stored}"
    );
    assert_eq!(redact::text(&stored), stored);
    Ok(())
}

#[test]
fn links_codex_subagents_by_task_name_and_ignores_copied_history() -> Result<()> {
    let meta = |id: &str, extra: serde_json::Value| {
        let mut payload = json!({"id":id,"cwd":"/demo","timestamp":"2026-01-01T00:00:10Z"});
        payload
            .as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        format!(
            "{}\n",
            json!({"ordinal":0,"type":"session_meta","payload":payload})
        )
    };
    let spawn = |ordinal: u32, call: &str, task: &str, second: u32| {
        let arguments = json!({"task_name":task,"message":"x".repeat(5000)}).to_string();
        format!(
            "{}\n",
            json!({"ordinal":ordinal,"type":"response_item",
            "timestamp":format!("2026-01-01T00:00:{second:02}Z"),
            "payload":{"type":"function_call","name":"spawn_agent","call_id":call,"arguments":arguments}})
        )
    };
    let kid = |task: &str| {
        json!({"parent_thread_id":"main","agent_path":format!("/root/{task}"),
            "subagent_history_start_ordinal":3})
    };
    let copied_shell = json!({"ordinal":2,"type":"response_item",
        "timestamp":"2026-01-01T00:00:10Z","payload":{"type":"function_call",
        "name":"shell","call_id":"s","arguments":"{\"command\":\"codex exec -\"}"}});
    let copied_shell = format!("{copied_shell}\n");
    let logs = [
        (
            "main",
            meta("main", json!({}))
                + &spawn(1, "a", "check_ui", 9)
                + &spawn(2, "b", "ui", 9)
                + &spawn(3, "c", "retry", 8)
                + &spawn(4, "d", "retry", 9)
                + &spawn(5, "e", "missing", 9)
                // Retried just after the first child started, without a new child.
                + &spawn(6, "f", "ui", 12),
        ),
        // The copy of the parent's calls precedes ordinal 3. A later call is its own.
        (
            "one",
            meta("one", kid("check_ui"))
                + &spawn(1, "a", "check_ui", 10)
                + &spawn(2, "b", "ui", 10)
                + &copied_shell,
        ),
        (
            "two",
            meta("two", kid("ui"))
                // A copied row can keep the time of the parent's call.
                + &spawn(1, "a", "check_ui", 1)
                + &spawn(3, "own", "deeper", 11),
        ),
        ("three", meta("three", kid("retry"))),
    ];
    let dir = tempfile::tempdir()?;
    let adapter = Codex(dir.path().into());
    for (order, split) in [
        ([0, 1, 2, 3], true),
        ([3, 2, 1, 0], true),
        ([1, 0, 3, 2], true),
        ([1, 0, 3, 2], false),
    ] {
        let mut store = Store::open(":memory:")?;
        for i in order {
            let (id, log) = &logs[i];
            let path = dir.path().join(format!("rollout-{id}.jsonl"));
            // Every split must give the same result as one read.
            let ends = log.match_indices('\n').map(|(at, _)| at + 1);
            for end in ends.skip(if split { 0 } else { log.lines().count() - 1 }) {
                fs::write(&path, &log[..end])?;
                store.sync_file(&adapter, &path, false)?;
            }
            fs::remove_file(&path)?;
        }
        let mut edges: Vec<_> = store
            .get_lineage_tree("codex:main")?
            .edges
            .into_iter()
            .map(|e| {
                assert_eq!((e.relation, e.confidence), (Relation::NativeSubagent, 1.));
                (e.parent_event_index, e.child_session_id)
            })
            .collect();
        edges.sort();
        let expected = [(0, "codex:one"), (1, "codex:two"), (3, "codex:three")];
        assert_eq!(
            edges,
            expected.map(|(i, id)| (i, id.to_string())),
            "{order:?}"
        );
        for (id, count) in [("one", 0), ("two", 1), ("three", 0)] {
            let summary = store.session_for_export(&format!("codex:{id}"))?.summary;
            assert_eq!(summary.subagent_count, count, "{id}");
        }
    }
    Ok(())
}

#[test]
fn a_wrapped_resume_does_not_claim_a_new_session() -> Result<()> {
    let review = child("review", 2 * HOUR + 4000, "jobs/one/wt");
    for resume in [
        "resume --last",
        "resume 00000000-0000-4000-8000-000000000001",
    ] {
        let mut lead = parent("lead");
        let command = format!("cd ~/jobs/one && dispatch codex exec {resume} -");
        call(&mut lead, 2 * HOUR, &command);
        write(
            &mut lead,
            HOUR,
            "/x/again.sh",
            &format!("codex exec {resume} -\n"),
        );
        call(&mut lead, 2 * HOUR, "bash ~/jobs/one/again.sh");
        assert_eq!(links(&[lead, review.clone()])?, [], "{resume}");
    }
    Ok(())
}

#[test]
fn removing_a_competing_call_restores_the_wrapped_link() -> Result<()> {
    let at = 2 * HOUR;
    let mut lead = parent("lead");
    call(&mut lead, HOUR, LAUNCHER);
    call(&mut lead, at, RUN);
    let review = child("review", at + 4000, "jobs/one/wt");
    for (command, during) in [
        ("cd ~/jobs/one/wt && codex exec -", "claude:other"),
        (RUN, ""),
    ] {
        let mut other = parent("other");
        call(&mut other, at + 1000, command);
        let mut store = Store::open(":memory:")?;
        store.upsert_sessions(&[lead.clone(), other, review.clone()])?;
        let parents = |store: &Store| -> Result<Vec<String>> {
            let edges = store.get_lineage_tree("codex:review")?.edges;
            Ok(edges.into_iter().map(|e| e.parent_session_id).collect())
        };
        assert_eq!(parents(&store)?.concat(), during);
        store.upsert_sessions(&[parent("other")])?;
        assert_eq!(parents(&store)?, ["claude:lead"], "{command}");
    }
    Ok(())
}

#[test]
fn deleting_the_linked_child_frees_the_call_for_another() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let adapter = Codex(dir.path().into());
    let mut lead = parent("lead");
    call(&mut lead, HOUR, LAUNCHER);
    call(&mut lead, 2 * HOUR, RUN);
    let path = dir.path().join("rollout-first.jsonl");
    let mut first = child("first", 2 * HOUR + 1000, "jobs/one/wt");
    first.summary.source_path = path.display().to_string();
    let second = child("second", 2 * HOUR + 4000, "jobs/one/wt");
    let mut store = Store::open(":memory:")?;
    store.upsert_sessions(&[lead, first, second])?;
    assert_eq!(store.get_lineage_tree("codex:first")?.edges.len(), 1);
    assert!(store.get_lineage_tree("codex:second")?.edges.is_empty());
    fs::write(&path, "")?;
    store.sync_file(&adapter, &path, true)?;
    // The next indexed session, related or not, completes the change.
    store.upsert_sessions(&[parent("unrelated")])?;
    assert_eq!(store.get_lineage_tree("codex:second")?.edges.len(), 1);
    Ok(())
}

/// A script as agent-harness users write it, and what its launcher prints at the end.
const SHARED: &str = "J=~/jobs/one; cd $J/wt-review2 || exit 1\nMODE=--launch; [ -n \"${DRY:-}\" ] && MODE=--dry-run\nGROK_CLAUDE_HOOKS_ENABLED=0 python3 scripts/harness_launcher.py run record_dispatch_grant.py -- --policy p.toml \\\n  --actor worker-reviewer --cli codex --binary codex --model tiny $MODE --argv-json \"$ARGV\" < /dev/null\n";

fn id(n: u8) -> String {
    format!("00000000-0000-4000-8000-0000000000{n:02x}")
}

fn report(id: &str) -> String {
    let id = json!(id);
    format!(r#"child-session: {{"harness": "codex", "session_id": {id}, "cwd": "/repo"}}"#)
}

fn edges(sessions: &[ParsedSession], child: &str) -> Result<Vec<(String, u32, f32)>> {
    let mut store = Store::open(":memory:")?;
    store.upsert_sessions(sessions)?;
    let tree = store.get_lineage_tree(&format!("codex:{child}"))?;
    let edges = tree
        .edges
        .into_iter()
        .filter(|e| e.child_session_id == format!("codex:{child}"));
    Ok(edges
        .map(|e| (e.parent_session_id, e.parent_event_index, e.confidence))
        .collect())
}

#[test]
fn scripts_that_use_the_shared_launcher_link_by_time_or_by_its_report() -> Result<()> {
    let review = child(&id(1), 2 * HOUR + 4000, "jobs/one/wt-review2");
    let start = || {
        let mut lead = parent("lead");
        write(&mut lead, HOUR, "/x/run-c2.sh", SHARED);
        call(
            &mut lead,
            2 * HOUR,
            "bash ~/jobs/one/run-c2.sh > run.log 2>&1",
        );
        lead
    };
    // Without an ID, only the time and the project speak for it.
    let quiet = start();
    links(&[quiet.clone(), review.clone()])?;
    assert_eq!(
        edges(&[quiet, review.clone()], &id(1))?,
        [("claude:lead".into(), 1, 0.6)]
    );

    let mut direct = start();
    printed(
        &mut direct,
        2 * HOUR + 9000,
        &format!("exit=0\n{}\n", report(&id(1))),
    );
    links(&[direct.clone(), review.clone()])?;
    assert_eq!(
        edges(&[direct, review.clone()], &id(1))?,
        [("claude:lead".into(), 1, 1.0)]
    );

    // In the background, a later call prints it. The child's answer can name others.
    let mut background = start();
    printed(&mut background, 2 * HOUR + 9000, "started");
    call(&mut background, 3 * HOUR, "cat run.log");
    let log = format!("session_id: {}\n{}\n", id(7), report(&id(1)));
    printed(&mut background, 3 * HOUR, &log);
    links(&[background.clone(), review.clone()])?;
    assert_eq!(
        edges(&[background, review], &id(1))?,
        [("claude:lead".into(), 1, 0.95)]
    );
    Ok(())
}

#[test]
fn a_report_shows_what_an_unknown_script_started_but_never_an_older_session() -> Result<()> {
    let run = |at: i64, output: &str| {
        let mut lead = parent("lead");
        call(&mut lead, at, "bash ~/elsewhere/tools/unknown.sh");
        printed(&mut lead, at + 9000, output);
        lead
    };
    let review = child(&id(1), 2 * HOUR + 4000, "jobs/one/wt");
    for output in [
        report(&id(1)),
        // A tool that returns JSON escapes the quotes.
        json!({ "stdout": report(&id(1)) }).to_string(),
    ] {
        let lead = run(2 * HOUR, &output);
        links(&[lead.clone(), review.clone()])?;
        let found = edges(&[lead, review.clone()], &id(1))?;
        assert_eq!(found, [("claude:lead".into(), 0, 1.0)], "{output}");
    }
    for (at, output) in [
        // An old log that a script prints, and the same ID without the report.
        (4 * HOUR, report(&id(1))),
        (2 * HOUR, format!("session_id: {}", id(1))),
        // A harness that this index does not link this way.
        (2 * HOUR, report(&id(1)).replace("codex", "cursor-agent")),
        (2 * HOUR, report("019b1c2d-…")),
    ] {
        let lead = run(at, &output);
        assert_eq!(edges(&[lead, review.clone()], &id(1))?, [], "{output}");
    }
    // Two sessions ran something and printed the report. Neither is certain.
    let one = run(2 * HOUR, &report(&id(1)));
    let mut two = one.clone();
    two.summary.id = "claude:two".into();
    two.summary.native_id = "two".into();
    two.summary.source_path = "/logs/two.jsonl".into();
    assert_eq!(links(&[one, two, review.clone()])?, []);
    // It shows the reports of two children, as when it reads old logs.
    let both = format!("{}\n{}", report(&id(1)), report(&id(7)));
    assert_eq!(links(&[run(2 * HOUR, &both), review])?, []);
    Ok(())
}

#[test]
fn a_report_that_does_not_fit_the_launch_is_no_evidence() -> Result<()> {
    let grok = |id: &str| report(id).replace("codex", "grok");
    let review = child(&id(1), 2 * HOUR + 4000, "jobs/one/wt");
    let mut other = child(&id(7), 2 * HOUR + 5000, "jobs/two/wt");
    other.summary.harness = HarnessKind::Grok;
    for command in [
        "codex exec - < brief.md",
        "dispatch_worker worker-reviewer codex codex exec - < brief.md",
    ] {
        let run = |output: &str| {
            let mut lead = parent("lead");
            call(&mut lead, 2 * HOUR, command);
            printed(&mut lead, 2 * HOUR + 9000, output);
            [lead, review.clone(), other.clone()]
        };
        // The label names the child, and the report belongs to something that it read.
        let both = run(&format!("session_id: {}\n{}", id(1), grok(&id(7))));
        assert_eq!(links(&both)?, [link("lead", 0, &id(1))], "{command}");
        assert_eq!(edges(&both, &id(1))?, [("claude:lead".into(), 0, 1.0)]);
        // A report that gives the child's own ID to another harness is no evidence
        // either, also when a later call prints it.
        assert_eq!(links(&run(&grok(&id(1))))?, [], "{command}");
        let mut later = run("started");
        call(&mut later[0], 2 * HOUR + 20_000, "cat run.log");
        printed(&mut later[0], 2 * HOUR + 21_000, &grok(&id(1)));
        assert_eq!(links(&later)?, [], "{command}");
        // Another label next to it still counts.
        let log = format!("session_id: {}\n{}", id(1), grok(&id(7)));
        printed(&mut later[0], 2 * HOUR + 22_000, &log);
        assert_eq!(edges(&later, &id(1))?, [("claude:lead".into(), 0, 0.95)]);
        // On its own, it says nothing. Neither do the reports of two children.
        for output in [
            grok(&id(7)),
            format!("{}\n{}", report(&id(1)), report(&id(7))),
        ] {
            assert_eq!(links(&run(&output))?, [], "{command}: {output}");
        }
    }
    Ok(())
}

#[test]
fn a_codex_script_command_with_the_launcher_links_its_child() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path().join("sessions");
    fs::create_dir(&root)?;
    let row = |second: u32, kind: &str, payload: serde_json::Value| {
        json!({"timestamp": format!("2026-12-20T00:00:{second:02}Z"), "type": kind, "payload": payload})
            .to_string()
            + "\n"
    };
    let launch =
        "dispatch_worker worker-reviewer codex codex exec --sandbox read-only - < brief.md";
    let lead = [
        row(
            0,
            "session_meta",
            json!({"id": id(1), "cwd": home("projects/app")}),
        ),
        row(
            1,
            "response_item",
            json!({"type": "custom_tool_call", "name": "exec",
            "call_id": "script", "input": "await eval(load(\"go\"))"}),
        ),
        row(
            30,
            "event_msg",
            json!({"type": "item_completed", "started_at_ms": 1_797_724_801_000_i64,
            "item": {"type": "CommandExecution", "id": "run", "status": "completed",
                "exit_code": 0, "command": ["/bin/bash", "-lc", launch], "cwd": home("projects/app"),
                "aggregated_output": report(&id(2))}}),
        ),
    ];
    // The coordinator is old enough to be compressed.
    let lead = zstd::encode_all(lead.concat().as_bytes(), 3)?;
    fs::write(root.join("rollout-lead.jsonl.zst"), lead)?;
    let meta = json!({"id": id(2), "cwd": "/elsewhere"});
    fs::write(
        root.join("rollout-child.jsonl"),
        row(3, "session_meta", meta),
    )?;
    let mut store = Store::open(":memory:")?;
    let adapters: [Box<dyn HarnessAdapter>; 1] = [Box::new(Codex(dir.path().into()))];
    let report = store.discover_and_sync(&adapters, false, |_| {});
    assert!(report.errors.is_empty(), "{:?}", report.errors);
    let tree = store.get_lineage_tree(&format!("codex:{}", id(2)))?;
    assert_eq!(tree.edges.len(), 1);
    assert_eq!(tree.edges[0].parent_session_id, format!("codex:{}", id(1)));
    assert_eq!(tree.edges[0].confidence, 1.0);
    Ok(())
}
