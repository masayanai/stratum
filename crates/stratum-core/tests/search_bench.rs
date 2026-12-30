//! cargo test --release -p stratum-core --test search_bench -- --ignored --nocapture
use anyhow::Result;
use rusqlite::Connection;
use std::{
    fmt::Write,
    fs,
    time::{Duration, Instant},
};
use stratum_core::Store;
use stratum_types::*;

const SESSIONS: u32 = 2_000;
const EVENTS: u32 = 8;

fn sample(i: u32) -> ParsedSession {
    let mut summary = SessionSummary::new(HarnessKind::Codex, i.to_string(), "bench.jsonl");
    summary.title = format!("実装レビュー #{i}");
    summary.step_count = EVENTS;
    summary.started_at_ms = i.into();
    let mut session = ParsedSession::new(summary);
    for index in 0..EVENTS {
        let turn = index / 4;
        let kind = match index % 4 {
            0 => {
                let task = if turn == 0 && i.is_multiple_of(10) { "量子化" } else { "並列処理" };
                let action = if i.is_multiple_of(4) { "検証" } else { "修正" };
                EventKind::UserPrompt {
                    content: format!("モデルの{task}を{action}してください。Check Rust module {i}"),
                }
            }
            1 => EventKind::AssistantOutput {
                content: format!("ケース{i}を処理します。\nfn process_case_{i}_{turn}(x: &[u8]) -> usize {{ x.len() }}"),
            },
            2 => EventKind::ToolCall {
                call_id: turn.to_string(),
                tool_name: "bash".into(),
                category: ToolCategory::Shell,
                arguments_preview: format!("cargo test --lib case_{i}_{turn}"),
                command: None,
                target_path: None,
                spawn_hint: None,
            },
            _ => {
                let mut output = String::new();
                for line in 0..96 {
                    writeln!(output, "test model_{i}::batch_{turn}::example_{line:03} ... ok (正常終了)").unwrap();
                }
                if turn == 1 && i.is_multiple_of(100) {
                    output.push_str("診断結果に差異あり");
                }
                let output_preview = preview(&output);
                let output_byte_len = output.len();
                session.payloads.push(EventFullPayload {
                    session_id: session.summary.id.clone(),
                    event_index: index,
                    output: Some(output),
                    ..Default::default()
                });
                EventKind::ToolResult {
                    call_id: turn.to_string(),
                    tool_name: "bash".into(),
                    is_error: false,
                    exit_code: Some(0),
                    output_preview,
                    output_byte_len,
                    has_more: true,
                    diff_preview: None,
                }
            }
        };
        session.events.push(TrajectoryEvent {
            id: format!("{i}-{index}"),
            index,
            turn_index: turn,
            timestamp_ms: None,
            duration_ms: None,
            kind,
        });
    }
    session
}

fn median(mut query: impl FnMut() -> Result<()>) -> Result<Duration> {
    query()?;
    let mut times = [Duration::ZERO; 9];
    for elapsed in &mut times {
        let start = Instant::now();
        query()?;
        *elapsed = start.elapsed();
    }
    times.sort();
    Ok(times[times.len() / 2])
}

#[test]
#[ignore = "disk-backed multilingual search benchmark, run in release mode"]
fn multilingual_search() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let path = tmp.path().join("bench.db");
    let mut store = Store::open(&path)?;
    let corpus: Vec<_> = (0..SESSIONS).map(sample).collect();
    let start = Instant::now();
    for batch in corpus.chunks(100) {
        store.upsert_sessions(batch)?;
    }
    let elapsed = start.elapsed();
    drop(corpus);
    drop(store); // checkpoint WAL before measuring the database
    let db = Connection::open(&path)?;
    let version: u32 = db.query_row("PRAGMA user_version", [], |row| row.get(0))?;
    let bodies: u64 = db.query_row(
        "SELECT sum(length(CAST(body AS blob))) FROM search",
        [],
        |r| r.get(0),
    )?;
    let fts: u64 = db.query_row(
        "SELECT sum(pgsize) FROM dbstat WHERE name GLOB 'search_*'",
        [],
        |r| r.get(0),
    )?;
    eprintln!(
        "v{version}, {SESSIONS} sessions, {} events, ingest {elapsed:?}",
        SESSIONS * EVENTS
    );
    eprintln!(
        "bytes: bodies {bodies}, FTS including content {fts}, whole DB {}",
        fs::metadata(&path)?.len()
    );

    let reader = Store::open_reader(&path)?;
    for (query, sessions) in [
        ("量子化", 200),
        ("量子", 200),
        ("量子化 検証", 100),
        ("量子化 Rust", 200),
        ("process_case", 2_000),
        ("診断結果", 20),
        ("診断", 20),
        ("診", 20),
    ] {
        let filter = SessionFilter {
            query: Some(query.into()),
            limit: Some(50),
            ..Default::default()
        };
        let global = median(|| {
            let hits = reader.search_global(query, &filter, None)?;
            assert_eq!(hits.len(), sessions.min(50) as usize);
            Ok(())
        })?;
        let list = median(|| {
            assert_eq!(reader.list_sessions(&filter)?.total, sessions);
            Ok(())
        })?;
        eprintln!("{query:?} ({sessions} sessions), median global {global:?}, list {list:?}");
    }
    Ok(())
}
