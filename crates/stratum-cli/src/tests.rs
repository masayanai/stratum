use super::*;
use clap::CommandFactory;
use serde_json::{json, Value};
use std::fs;
use tempfile::NamedTempFile;

fn request(args: &[&str]) -> RpcRequest {
    Cli::try_parse_from(std::iter::once("stratum-cli").chain(args.iter().copied()))
        .unwrap()
        .command
        .request()
        .unwrap()
}

#[test]
fn parses_filters_and_nested_commands_with_global_options() {
    Cli::command().debug_assert();
    let list = request(&[
        "list",
        "--harness",
        "codex,claude-code",
        "--harness",
        "opencode",
        "--query",
        "tea",
        "--model",
        "m",
        "--project",
        "",
        "--source-kind",
        "imported",
        "--dataset-name",
        "bench",
        "--status",
        "failed",
        "--only-roots",
        "--has-errors",
        "--has-subagents=false",
        "--sort",
        "error-count",
        "--limit",
        "4",
        "--offset",
        "5",
    ]);
    assert_eq!(
        serde_json::to_value(list).unwrap(),
        json!({
            "method":"list_sessions",
            "filter":{"query":"tea","model":"m","project":"","source_kind":"imported",
                "dataset_name":"bench","status":"failed","only_roots":true,"has_errors":true,
                "has_subagents":false,"harnesses":["codex","claude_code","opencode"],
                "sort_by":"error_count","limit":4,"offset":5}
        })
    );
    let cli = Cli::try_parse_from([
        "s", "--state", "private", "session", "events", "codex:a", "--offset", "9", "--format",
        "jsonl",
    ])
    .unwrap();
    assert_eq!(cli.state, Some("private".into()));
    assert_eq!(cli.format, Some(Format::Jsonl));
    assert_eq!(
        serde_json::to_value(cli.command.request().unwrap()).unwrap(),
        json!({"method":"get_session_events","session_id":"codex:a","limit":100,"offset":9})
    );
    assert!(matches!(
        request(&["event", "payload", "codex:a", "3"]),
        RpcRequest::GetEventFullPayload { event_index: 3, .. }
    ));
    assert!(matches!(
        request(&["rollout", "analyze", "a"]),
        RpcRequest::GetRolloutAnalysis { .. }
    ));
    assert!(matches!(
        request(&["rollout", "digest", "a"]),
        RpcRequest::GetRolloutDigest { .. }
    ));
    assert!(matches!(
        request(&["cohort", "--only-roots"]),
        RpcRequest::GetCohortAnalytics { .. }
    ));
    assert!(matches!(
        request(&["sync", "--force-full"]),
        RpcRequest::Sync { force_full: true }
    ));
    assert!(Cli::try_parse_from(["s", "session", "events", "id", "--limit", "1001"]).is_err());
    assert!(Cli::try_parse_from(["s", "status", "--token", "x"]).is_err());
}

#[test]
fn exports_are_explicit_private_by_default_and_paths_are_absolute() {
    assert!(Cli::try_parse_from(["s", "export", "id"]).is_err());
    let RpcRequest::ExportDataset {
        output_path,
        force,
        redact_secrets,
        ..
    } = request(&["export", "a", "b", "--output", "new.jsonl"])
    else {
        panic!()
    };
    assert!(redact_secrets && !force && Path::new(&output_path).is_absolute());
    assert!(matches!(
        request(&["export", "a", "--output", "out", "--no-redact", "--force"]),
        RpcRequest::ExportDataset {
            force: true,
            redact_secrets: false,
            ..
        }
    ));
    let RpcRequest::ImportDataset { paths, .. } = request(&["import", "relative.jsonl"]) else {
        panic!()
    };
    assert!(Path::new(&paths[0]).is_absolute());
}

fn render(format: Format, args: &[&str], response: &Value) -> (u8, String) {
    let mut out = Vec::new();
    let code = output::render(
        &mut out,
        format,
        &request(args),
        &serde_json::to_vec(response).unwrap(),
    )
    .unwrap();
    (code, String::from_utf8(out).unwrap())
}

#[test]
fn json_pages_jsonl_rows_and_terminal_safe_tables() {
    let args = ["session", "events", "codex:one"];
    let event = json!({"index":0,"turn_index":0,"id":"a","kind":"user_prompt","content":"\u{1b}[0m\n検証","timestamp_ms":null,"duration_ms":null});
    let page = json!({"events":[event,event],"total":7});
    let (code, json) = render(Format::Json, &args, &page);
    assert_eq!(code, 0);
    assert_eq!(serde_json::from_str::<Value>(&json).unwrap(), page);
    let (_, lines) = render(Format::Jsonl, &args, &page);
    assert_eq!(
        lines
            .lines()
            .map(|s| serde_json::from_str::<Value>(s).unwrap())
            .collect::<Vec<_>>(),
        [event.clone(), event]
    );
    let (_, table) = render(Format::Table, &args, &page);
    assert!(table.contains("2 of 7 events") && table.contains("検証") && !table.contains('\u{1b}'));
    assert!(output::render(&mut Vec::new(), Format::Json, &RpcRequest::Status, b"{}").is_err());
}

#[test]
fn partial_reports_keep_their_machine_output_and_distinct_exit() {
    for (args, report) in [
        (
            vec!["sync"],
            json!({"scanned":2,"updated":1,"skipped":0,"too_large":1,"errors":["bad path"]}),
        ),
        (
            vec!["import", "input"],
            json!({"imported":1,"dataset_name":"d","errors":["bad row"]}),
        ),
    ] {
        let (code, output) = render(Format::Json, &args, &report);
        assert_eq!(code, 6);
        assert_eq!(serde_json::from_str::<Value>(&output).unwrap(), report);
    }
    // The report of an older app does not have this count.
    let old = json!({"scanned":2,"updated":1,"skipped":0,"errors":[]});
    let (_, table) = render(Format::Table, &["sync"], &old);
    assert!(!table.contains("Too large"));
    let new = json!({"scanned":2,"updated":1,"skipped":0,"too_large":1,"errors":["bad path"]});
    let (_, table) = render(Format::Table, &["sync"], &new);
    assert!(table.contains("Too large 1") && table.contains("bad path"));
    assert_eq!(exit_code(&unavailable()), 3);
    assert_eq!(exit_code(&RpcError::new("unauthorized", "", false)), 4);
    assert_eq!(exit_code(&RpcError::new("operation_failed", "", false)), 5);
}

#[test]
fn rejects_remapped_non_loopback_or_insecure_state() {
    let file = NamedTempFile::new().unwrap();
    let path = file.path();
    let mut state = json!({"endpoint":"127.0.0.1:1234","protocol_version":1,"token":"a".repeat(64),"extra":"ignored"});
    fs::write(path, state.to_string()).unwrap();
    assert!(read_state(path).is_ok());
    for invalid in [
        "127.0.0.2:1234",
        "127.0.0.1:0",
        "localhost:1234",
        "192.0.2.1:8080",
        "127.0.0.1:80@outside.example",
    ] {
        state["endpoint"] = json!(invalid);
        fs::write(path, state.to_string()).unwrap();
        assert!(read_state(path).is_err());
    }
    state["endpoint"] = json!("127.0.0.1:1234");
    state["protocol_version"] = json!(2);
    fs::write(path, state.to_string()).unwrap();
    assert_eq!(read_state(path).err().unwrap().code, "protocol_mismatch");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        state["protocol_version"] = json!(1);
        fs::write(path, state.to_string()).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o644)).unwrap();
        assert!(read_state(path).is_err());
    }
}

#[test]
fn default_state_path_belongs_to_this_desktop_app() {
    let config: serde_json::Value =
        serde_json::from_str(include_str!("../../../src-tauri/tauri.conf.json")).unwrap();
    assert_eq!(config["identifier"], APP_ID);
    let path = state_path(None).unwrap();
    assert!(path.ends_with(std::path::Path::new(APP_ID).join(STATE_PATH)));
}
