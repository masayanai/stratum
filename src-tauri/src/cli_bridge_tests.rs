use super::*;
use serde_json::{json, Value};
use tempfile::TempDir;

#[path = "lifecycle_tests.rs"]
mod lifecycle;

fn fixture() -> Result<(TempDir, Bridge)> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("stratum.sqlite3");
    let state = AppState {
        writer: Arc::new(Mutex::new(Store::open(&path)?)),
        path,
        updated: Arc::new(|_| {}),
    };
    let bridge = Bridge::restore(dir.path().to_owned(), state);
    Ok((dir, bridge))
}

fn discover(bridge: &Bridge) -> Result<RuntimeState> {
    Ok(serde_json::from_reader(File::open(&bridge.state_path)?)?)
}

fn send(
    state: &RuntimeState,
    token: Option<&str>,
    origin: bool,
    body: &[u8],
) -> Result<(u16, Value)> {
    let agent = ureq::Agent::config_builder()
        .proxy(None)
        .max_redirects(0)
        .http_status_as_error(false)
        .timeout_global(Some(Duration::from_secs(5)))
        .build()
        .new_agent();
    let mut req = agent
        .post(format!("http://{}{RPC_PATH}", state.endpoint))
        .header("Content-Type", "application/json");
    if let Some(token) = token {
        req = req.header("Authorization", format!("Bearer {token}"));
    }
    if origin {
        req = req.header("Origin", "https://example.invalid");
    }
    let mut response = req.send(body)?;
    assert!(!response
        .headers()
        .contains_key("access-control-allow-origin"));
    let bytes = response.body_mut().read_to_vec()?;
    assert!(!String::from_utf8_lossy(&bytes).contains(&state.token));
    Ok((response.status().as_u16(), serde_json::from_slice(&bytes)?))
}

fn rpc(state: &RuntimeState, body: Value) -> Result<Value> {
    let (status, value) = send(
        state,
        Some(&state.token),
        false,
        &serde_json::to_vec(&body)?,
    )?;
    assert_eq!(status, 200, "{value}");
    Ok(value)
}

#[test]
fn default_off_private_discovery_rotation_restart_and_cleanup() -> Result<()> {
    let (dir, mut bridge) = fixture()?;
    assert!(!bridge.status().enabled && !bridge.status().running);
    assert!(!bridge.state_path.exists());
    assert!(bridge.rotate().is_err());
    bridge.configure(Some(true))?;
    let state = discover(&bridge)?;
    assert_eq!(*state.endpoint.ip(), Ipv4Addr::LOCALHOST);
    assert_ne!(state.endpoint.port(), 0);
    assert_eq!(state.protocol_version, PROTOCOL_VERSION);
    assert_eq!(state.token.len(), 64);
    assert!(!serde_json::to_string(&bridge.status())?.contains(&state.token));
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let directory = bridge.state_path.parent().unwrap();
        assert_eq!(directory.metadata()?.mode() & 0o777, 0o700);
        for path in [directory.join("enabled.json"), bridge.state_path.clone()] {
            assert_eq!(path.metadata()?.mode() & 0o777, 0o600);
        }
    }

    let other = Bridge::restore(dir.path().to_owned(), bridge.app.clone());
    assert!(!other.status().running && other.status().error.is_some());
    drop(other);
    assert!(discover(&bridge)?.token == state.token);

    bridge.rotate()?;
    let rotated = discover(&bridge)?;
    assert!(rotated.token != state.token);
    assert_eq!(
        send(&state, Some(&state.token), false, br#"{"method":"status"}"#)?.0,
        401
    );
    assert_eq!(rpc(&rotated, json!({"method":"status"}))?["running"], true);
    bridge.shutdown();
    assert!(!bridge.state_path.exists());

    let mut restored = Bridge::restore(dir.path().to_owned(), bridge.app.clone());
    assert!(restored.status().running);
    assert!(discover(&restored)?.token != rotated.token);
    restored.configure(Some(false))?;
    assert!(!restored.status().running && !restored.status().enabled);
    assert!(!restored.state_path.exists());
    let disabled = Bridge::restore(dir.path().to_owned(), bridge.app.clone());
    assert!(!disabled.status().enabled && !disabled.status().running);
    Ok(())
}

#[test]
fn bad_state_directory_is_a_status_error_not_an_app_failure() -> Result<()> {
    let (dir, bridge) = fixture()?;
    fs::write(dir.path().join("cli"), "conflict")?;
    let restored = Bridge::restore(dir.path().to_owned(), bridge.app.clone());
    assert!(restored.status().error.is_some());
    assert!(!restored.status().running);
    Ok(())
}

#[cfg(unix)]
#[test]
fn never_follows_state_directory_or_preference_symlinks() -> Result<()> {
    use std::os::unix::fs::{symlink, PermissionsExt};
    let (dir, mut bridge) = fixture()?;
    let target = tempfile::tempdir()?;
    let cli = dir.path().join("cli");
    symlink(target.path(), &cli)?;
    assert!(bridge.configure(Some(true)).is_err());
    assert_eq!(fs::read_dir(target.path())?.count(), 0);
    fs::remove_file(&cli)?;
    fs::create_dir(&cli)?;
    fs::set_permissions(&cli, fs::Permissions::from_mode(0o700))?;
    let untouched = target.path().join("untouched");
    fs::write(&untouched, "safe")?;
    symlink(&untouched, cli.join("enabled.json"))?;
    assert!(bridge.configure(Some(true)).is_err());
    assert_eq!(fs::read_to_string(untouched)?, "safe");
    Ok(())
}

#[test]
fn authentication_origin_and_bounded_protocol_errors() -> Result<()> {
    let (_dir, mut bridge) = fixture()?;
    bridge.configure(Some(true))?;
    let state = discover(&bridge)?;
    let token = Some(state.token.as_str());
    let body = br#"{"method":"status","future_field":42}"#;
    for auth in [None, Some("bad")] {
        let (code, value) = send(&state, auth, false, body)?;
        assert_eq!(code, 401);
        assert_eq!(value["code"], "unauthorized");
        assert!(value["message"].is_string() && value["retryable"].is_boolean());
    }
    assert_eq!(send(&state, token, true, body)?.0, 403);
    assert_eq!(send(&state, token, false, body)?.0, 200);
    for invalid in [
        "{",
        "null",
        "{}",
        r#"{"method":"unknown"}"#,
        r#"{"method":"get_session_events"}"#,
        r#"{"method":"get_session_events","session_id":"a","offset":-1}"#,
    ] {
        let (status, value) = send(&state, token, false, invalid.as_bytes())?;
        assert_eq!(status, 400);
        assert_eq!(value["code"], "invalid_request");
    }
    let large = vec![b' '; MAX_REQUEST_BYTES + 1];
    assert_eq!(send(&state, token, false, &large)?.0, 413);
    let large_export = json!({"method":"export_dataset","output_path":"out", "session_ids":vec!["x"; MAX_EXPORT_IDS+1]});
    let (code, value) = send(&state, token, false, &serde_json::to_vec(&large_export)?)?;
    assert_eq!(code, 422);
    assert!(value["message"].as_str().unwrap().contains("export IDs"));
    Ok(())
}

#[test]
fn operation_errors_do_not_echo_requests_or_diagnostics() -> Result<()> {
    let (_dir, mut bridge) = fixture()?;
    bridge.configure(Some(true))?;
    let state = discover(&bridge)?;
    let private = format!(
        "private-value-{}\x1b\u{9b}\u{202e}\n{}",
        state.token,
        "界".repeat(40_000)
    );
    let body = json!({"method":"get_lineage_tree","session_id":private});
    let (status, response) = send(
        &state,
        Some(&state.token),
        false,
        &serde_json::to_vec(&body)?,
    )?;
    assert_eq!(status, 422);
    assert_eq!(response["code"], "operation_failed");
    assert_eq!(response["retryable"], false);
    let message = response["message"].as_str().unwrap();
    assert!(message.len() <= 256 && message.bytes().all(|b| matches!(b, b' '..=b'~')));
    assert!(!message.contains("private-value"));

    // Exercise a large converter diagnostic both directly and inside a chain.
    let invalid = serde_json::from_value::<stratum_types::HarnessKind>(json!(private)).unwrap_err();
    assert!(invalid.to_string().len() > MAX_ERROR_BYTES);
    let mut cause = anyhow::Error::new(invalid);
    for _ in 0..2 {
        let reply = operation_error(&cause);
        let bytes = async_runtime::block_on(reply.into_body().collect())?.to_bytes();
        assert!(bytes.len() <= MAX_ERROR_BYTES);
        assert_eq!(serde_json::from_slice::<Value>(&bytes)?, response);
        cause = cause.context(private.clone());
    }
    Ok(())
}

#[test]
fn bounded_error_wire_format_and_response_limit() -> Result<()> {
    let read = |reply: HttpReply, expected: StatusCode| -> Result<RpcError> {
        assert_eq!(reply.status(), expected);
        let bytes = async_runtime::block_on(reply.into_body().collect())?.to_bytes();
        assert!(bytes.len() <= MAX_ERROR_BYTES);
        Ok(serde_json::from_slice(&bytes)?)
    };
    let busy = StatusCode::SERVICE_UNAVAILABLE;
    for invalid in ["private\n\x1b\u{202e}", &"x".repeat(MAX_ERROR_BYTES)] {
        let result = read(error(busy, "busy", invalid, true), busy)?;
        assert_eq!(result.code, "busy");
        assert!(result.retryable);
        assert_eq!(result.message, "CLI operation failed.");
    }
    // Overflow during serialization must discard the partial document.
    let oversized = RpcError::new("busy", "\"".repeat(MAX_ERROR_BYTES), true);
    let result = read(
        error_reply(busy, &oversized),
        StatusCode::INTERNAL_SERVER_ERROR,
    )?;
    assert_eq!(result.code, "internal_error");
    assert!(!result.retryable);
    assert_eq!(serde_json::to_vec(&result)?, ERROR_FALLBACK);

    let mut value = "x".repeat(MAX_RESPONSE_BYTES - 2); // two JSON quotes
    assert_eq!(json(&value).status(), StatusCode::OK);
    value.push('x');
    let result = read(json(&value), StatusCode::UNPROCESSABLE_ENTITY)?;
    assert_eq!(result.code, "response_too_large");
    assert!(!result.retryable);
    Ok(())
}

#[test]
fn loopback_import_snapshot_reads_analytics_and_safe_export() -> Result<()> {
    let (dir, mut bridge) = fixture()?;
    bridge.configure(Some(true))?;
    let state = discover(&bridge)?;
    let path = dir.path().join("sample.jsonl");
    fs::write(
        &path,
        r#"{"instance_id":"test","messages":[{"role":"user","content":"investigate parser in /Users/fixture/project"},{"role":"assistant","content":"done"}]}"#,
    )?;
    let report = rpc(
        &state,
        json!({"method":"import_dataset","paths":[path],"dataset_name":"example"}),
    )?;
    assert_eq!(report["imported"], 1, "{report}");
    // A blocked writer must not stall CLI reads.
    let _writer = bridge.app.writer.lock().unwrap();
    let list = rpc(
        &state,
        json!({"method":"list_sessions","filter":{"source_kind":"imported","more":0}}),
    )?;
    assert_eq!(list["total"], 1);
    let id = &list["sessions"][0]["id"];
    assert_eq!(
        rpc(&state, json!({"method":"list_projects"}))?[0]["session_count"],
        1
    );
    assert_eq!(
        rpc(&state, json!({"method":"search_global","query":"parser"}))?[0]["session_id"],
        *id
    );
    let page = rpc(
        &state,
        json!({"method":"get_session_events","session_id":id,"limit":1,"offset":1}),
    )?;
    assert_eq!(page["events"].as_array().unwrap().len(), 1);
    assert_eq!(page["total"], 2);
    assert_eq!(page["events"][0]["index"], 1);
    let payload = rpc(
        &state,
        json!({"method":"get_event_full_payload","session_id":id,"event_index":1}),
    )?;
    assert_eq!(payload["session_id"], *id);
    let detail = rpc(
        &state,
        json!({"method":"get_session_detail","session_id":id}),
    )?;
    let rollout = rpc(
        &state,
        json!({"method":"get_rollout_analysis","session_id":id}),
    )?;
    assert!(rollout.get("events").is_none());
    assert_eq!(rollout["insights"], detail["insights"]);
    assert_eq!(
        rpc(
            &state,
            json!({"method":"get_rollout_digest","session_id":id})
        )?["digest"],
        rollout["insights"]["digest"]
    );
    assert_eq!(
        rpc(&state, json!({"method":"get_lineage_tree","session_id":id}))?,
        detail["lineage"]
    );
    assert_eq!(
        rpc(&state, json!({"method":"get_cohort_analytics"}))?["session_count"],
        1
    );
    let dest = dir.path().join("out.jsonl");
    let mut export = json!({"method":"export_dataset","session_ids":[id],"output_path":dest});
    assert_eq!(rpc(&state, export.clone())?["exported"], 1);
    assert!(fs::read_to_string(&dest)?.contains("~/project"));
    fs::write(&dest, "existing")?;
    let (status, _) = send(
        &state,
        Some(&state.token),
        false,
        &serde_json::to_vec(&export)?,
    )?;
    assert_eq!(status, 422);
    assert_eq!(fs::read_to_string(&dest)?, "existing");
    export["force"] = json!(true);
    export["redact_secrets"] = json!(false);
    export["session_ids"] = json!([id, id]);
    assert_eq!(rpc(&state, export.clone())?["output_path"], json!(dest));
    let content = fs::read_to_string(&dest)?;
    assert_eq!(content.lines().count(), 2);
    assert!(content.contains("investigate parser in /Users/fixture/project"));
    export["session_ids"] = json!([id, "missing"]);
    assert_eq!(
        send(
            &state,
            Some(&state.token),
            false,
            &serde_json::to_vec(&export)?
        )?
        .0,
        422
    );
    assert_eq!(fs::read_to_string(&dest)?, content);
    export["session_ids"] = json!([id]);
    for path in [bridge.app.path.clone(), dir.path().join("cli/enabled.json")] {
        export["output_path"] = json!(path);
        assert_eq!(
            send(
                &state,
                Some(&state.token),
                false,
                &serde_json::to_vec(&export)?
            )?
            .0,
            422
        );
    }
    Ok(())
}

#[test]
fn ipc_and_http_share_private_atomic_export_and_protected_paths() -> Result<()> {
    use tauri::{
        ipc::{CallbackFn, InvokeBody},
        test,
        webview::InvokeRequest,
    };
    let (dir, mut bridge) = fixture()?;
    let root = dir.path();
    let app = test::mock_builder()
        .manage(bridge.app.clone())
        .invoke_handler(tauri::generate_handler![
            crate::import_dataset,
            crate::export_dataset
        ])
        .build(test::mock_context(test::noop_assets()))?;
    let window = tauri::WebviewWindowBuilder::new(&app, "main", Default::default()).build()?;
    let ipc = move |cmd: &str, body| {
        test::get_ipc_response(
            &window,
            InvokeRequest {
                cmd: cmd.into(),
                callback: CallbackFn(0),
                error: CallbackFn(1),
                url: window.url().unwrap(),
                body: InvokeBody::Json(body),
                headers: Default::default(),
                invoke_key: test::INVOKE_KEY.to_string(),
            },
        )
        .map(|response| response.deserialize::<Value>().unwrap())
    };
    let input = root.join("input.jsonl");
    let content = format!(
        "{} tail /Users/fixture/project API_KEY=hiddenvalue",
        "語".repeat(3000)
    );
    fs::write(
        &input,
        json!({"instance_id":"one","messages":[{"role":"user","content":content}]}).to_string(),
    )?;
    let report = ipc(
        "import_dataset",
        json!({"paths":[input], "datasetName":"shared"}),
    )
    .unwrap();
    assert_eq!(report["imported"], 1);
    let id = "hf:shared:one";
    // Refusing a protected path must not initialize CLI state as a side effect.
    assert!(ipc(
        "export_dataset",
        json!({"sessionIds":[id],"outputPath":root.join("cli/new.json"),"force":true})
    )
    .is_err());
    assert!(!root.join("cli").exists());
    bridge.configure(Some(true))?;
    let state = discover(&bridge)?;
    let linked = root.join("linked.jsonl");
    fs::hard_link(&input, &linked)?;
    let mut blocked = Vec::new();
    blocked.extend([
        root.join("cli/../stratum.sqlite3"),
        bridge.app.path.clone(),
        root.join("stratum.sqlite3.lock"),
        root.join("stratum.sqlite3-wal"),
        root.join("stratum.sqlite3-shm"),
        root.join("stratum.sqlite3-journal"),
        root.join("stratum.sqlite3-journal/nested/out.jsonl"),
        bridge.state_path.clone(),
        root.join("cli/enabled.json"),
        root.join("CLI/nested/result.jsonl"),
        root.join(".env"),
        root.join("cli"),
        linked.clone(),
        root.to_owned(),
    ]);
    #[cfg(unix)]
    let _socket = {
        use std::os::unix::{fs::symlink, net::UnixListener};
        symlink(root, root.join("alias"))?;
        symlink(&input, root.join("link.jsonl"))?;
        symlink("absent", root.join("dangling.jsonl"))?;
        let socket = UnixListener::bind(root.join("socket"))?;
        assert!(std::process::Command::new("mkfifo")
            .arg(root.join("fifo.jsonl"))
            .status()?
            .success());
        blocked.extend([
            root.join("alias/stratum.sqlite3"),
            root.join("alias/cli/enabled.json"),
            root.join("link.jsonl"),
            root.join("dangling.jsonl"),
            root.join("fifo.jsonl"),
            root.join("socket"),
        ]);
        socket
    };
    let auth = fs::read(&bridge.state_path)?;
    let source = fs::read(&input)?;
    for desktop in [true, false] {
        let export = |path: &Path, ids: &[&str], force: Option<bool>, redact: Option<bool>| {
            let mut body = if desktop {
                json!({"sessionIds":ids, "outputPath":path})
            } else {
                json!({"method":"export_dataset","session_ids":ids,"output_path":path})
            };
            if let Some(force) = force {
                body["force"] = json!(force);
            }
            if let Some(redact) = redact {
                body[if desktop {
                    "redactSecrets"
                } else {
                    "redact_secrets"
                }] = json!(redact);
            }
            if desktop {
                return ipc("export_dataset", body);
            }
            let (status, response) = send(
                &state,
                Some(&state.token),
                false,
                &serde_json::to_vec(&body).unwrap(),
            )
            .unwrap();
            if status == 200 {
                Ok(response)
            } else {
                assert_eq!(status, 422);
                assert_eq!(response["code"], "operation_failed");
                assert!(serde_json::to_vec(&response).unwrap().len() <= MAX_ERROR_BYTES);
                Err(response["message"].clone())
            }
        };
        let path = root.join(format!("result-{desktop}.jsonl"));
        assert_eq!(export(&path, &[id], None, None).unwrap()["exported"], 1);
        let redacted = fs::read_to_string(&path)?;
        assert!(redacted.contains("tail ~/project") && !redacted.contains("hiddenvalue"));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(path.metadata()?.permissions().mode() & 0o777, 0o600);
            fs::set_permissions(&path, fs::Permissions::from_mode(0o644))?;
        }
        for force in [None, Some(false)] {
            assert!(export(&path, &[id], force, Some(false))
                .unwrap_err()
                .as_str()
                .unwrap()
                .contains("Output exists"));
            assert_eq!(fs::read_to_string(&path)?, redacted);
        }
        assert_eq!(
            export(&path, &[id, id], Some(true), Some(false)).unwrap()["exported"],
            2
        );
        let raw = fs::read_to_string(&path)?;
        assert_eq!(raw.lines().count(), 2);
        assert!(raw.contains("tail /Users/fixture/project") && !raw.contains("hiddenvalue"));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(path.metadata()?.permissions().mode() & 0o777, 0o600);
        }
        let before = fs::read_dir(root)?.count();
        let absent = root.join("absent.jsonl");
        for dest in [&path, &absent] {
            assert!(export(dest, &[id, "missing"], Some(true), None).is_err());
        }
        assert!(!absent.exists());
        assert_eq!(fs::read_to_string(&path)?, raw);
        for dest in &blocked {
            for force in [false, true] {
                assert!(
                    export(dest, &[id], Some(force), None).is_err(),
                    "{dest:?} force={force} desktop={desktop}"
                );
            }
        }
        assert_eq!(fs::read_dir(root)?.count(), before);
        assert!(!root.join("cli/nested").exists());
        assert!(fs::read(&bridge.state_path)? == auth);
        // Windows denies reads through a second handle while the bridge
        // holds the exclusive preference lock. Check the live file here.
        let preference = &mut bridge.running.as_mut().unwrap().preference;
        preference.rewind()?;
        assert_eq!(io::read_to_string(preference)?, "true");
        assert_eq!(fs::read(&linked)?, source);
        assert!(Store::open_reader(&bridge.app.path)?
            .session_for_export(id)
            .is_ok());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::FileTypeExt;
        assert!(root
            .join("fifo.jsonl")
            .symlink_metadata()?
            .file_type()
            .is_fifo());
        assert!(root
            .join("socket")
            .symlink_metadata()?
            .file_type()
            .is_socket());
        assert!(root.join("link.jsonl").is_symlink() && root.join("dangling.jsonl").is_symlink());
        let fifo = root.join("fifo.jsonl");
        let body = json!({"method":"import_dataset","paths":[fifo, linked]});
        let http = rpc(&state, body.clone())?;
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || tx.send(ipc("import_dataset", body)).unwrap());
        let desktop = rx.recv_timeout(Duration::from_secs(5))?.unwrap();
        for report in [http, desktop] {
            assert_eq!(report["imported"], 0);
            assert_eq!(report["errors"].as_array().unwrap().len(), 2);
        }
    }
    // Check the path too, in case an export replaced the locked file.
    bridge.stop()?;
    assert_eq!(fs::read_to_string(root.join("cli/enabled.json"))?, "true");
    Ok(())
}

#[test]
#[ignore = "set STRATUM_RELEASE_CLI to the absolute path of the release stratum-cli binary"]
fn release_cli_safe_export() -> Result<()> {
    let cli = std::env::var_os("STRATUM_RELEASE_CLI").context("Set STRATUM_RELEASE_CLI")?;
    let (dir, mut bridge) = fixture()?;
    bridge.configure(Some(true))?;
    let state = discover(&bridge)?;
    let run = |args: &[&str], code| -> Result<Value> {
        let output = std::process::Command::new(&cli)
            .current_dir(dir.path())
            .arg("--state")
            .arg(&bridge.state_path)
            .args(args)
            .output()?;
        for stream in [&output.stdout, &output.stderr] {
            assert!(!String::from_utf8_lossy(stream).contains(&state.token));
        }
        assert_eq!(output.status.code(), Some(code), "{args:?}");
        let bytes = if code == 0 {
            assert!(output.stderr.is_empty());
            output.stdout
        } else {
            assert!(output.stdout.is_empty());
            assert!(output.stderr.len() <= MAX_ERROR_BYTES + 1);
            output.stderr
        };
        Ok(serde_json::from_slice(&bytes)?)
    };
    fs::write(
        dir.path().join("row.jsonl"),
        r#"{"instance_id":"one","messages":[{"role":"user","content":"/Users/fixture/project API_KEY=hiddenvalue"}]}"#,
    )?;
    assert_eq!(run(&["import", "row.jsonl"], 0)?["imported"], 1);
    let path = dir.path().join("out.jsonl");
    let id = "hf:row:one";
    let args = ["export", id, "--output", "out.jsonl"];
    assert_eq!(run(&args, 0)?["exported"], 1);
    let text = fs::read_to_string(&path)?;
    assert!(text.contains("~/project") && !text.contains("hiddenvalue"));
    fs::write(&path, "original")?;
    assert_eq!(run(&args, 5)?["code"], "operation_failed");
    run(
        &["export", id, "missing", "--output", "out.jsonl", "--force"],
        5,
    )?;
    assert_eq!(fs::read_to_string(&path)?, "original");
    run(
        &[
            "export",
            id,
            "--output",
            "out.jsonl",
            "--force",
            "--no-redact",
        ],
        0,
    )?;
    let text = fs::read_to_string(&path)?;
    assert!(text.contains("/Users/fixture/project") && !text.contains("hiddenvalue"));
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        assert_eq!(path.metadata()?.mode() & 0o777, 0o600);
    }
    fs::hard_link(&path, dir.path().join("alias.jsonl"))?;
    for protected in [
        "alias.jsonl",
        "stratum.sqlite3",
        "stratum.sqlite3-wal",
        "stratum.sqlite3-shm",
        "cli/auth.json",
        "cli/enabled.json",
    ] {
        run(&["export", id, "--output", protected, "--force"], 5)?;
    }
    assert_eq!(run(&["status"], 0)?["running"], true);
    assert_eq!(fs::read_to_string(&path)?, text);
    Ok(())
}

#[test]
fn loopback_sync_emits_desktop_updates() -> Result<()> {
    use std::{env, process::Command};
    // Discovery uses the desktop process environment. Re-exec just this test
    // in an isolated home so it cannot scan a developer's real log directories.
    if env::var_os("STRATUM_BRIDGE_TEST_HOME").is_none() {
        let home = tempfile::tempdir()?;
        let status = Command::new(env::current_exe()?)
            .args([
                "--exact",
                "cli_bridge::tests::loopback_sync_emits_desktop_updates",
            ])
            .env("STRATUM_BRIDGE_TEST_HOME", home.path())
            .env("HOME", home.path())
            .env("USERPROFILE", home.path())
            .env("XDG_DATA_HOME", home.path().join("data"))
            .env("LOCALAPPDATA", home.path().join("local"))
            .env("APPDATA", home.path().join("roaming"))
            .current_dir(home.path())
            .status()?;
        assert!(status.success());
        return Ok(());
    }
    let home = env::current_dir()?.canonicalize()?;
    assert_eq!(
        Path::new(&env::var_os("STRATUM_BRIDGE_TEST_HOME").unwrap()).canonicalize()?,
        home
    );
    assert_eq!(stratum_types::home_dir().unwrap().canonicalize()?, home);
    let logs = home.join(".codex/sessions");
    fs::create_dir_all(&logs)?;
    fs::copy(
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../fixtures/codex/rollout-main.jsonl"),
        logs.join("rollout-main.jsonl"),
    )?;
    let (_dir, mut bridge) = fixture()?;
    let (updates, rx) = std::sync::mpsc::channel();
    bridge.app.updated = Arc::new(move |id| updates.send(id).unwrap());
    bridge.configure(Some(true))?;
    let state = discover(&bridge)?;
    for (full, expected) in [(false, 1), (false, 0), (true, 1)] {
        let result = rpc(&state, json!({"method":"sync","force_full":full}))?;
        assert_eq!(result["updated"], expected, "{result}");
        if expected == 1 {
            assert_eq!(rx.try_recv()?.as_str(), "codex:main");
        }
        assert!(rx.try_recv().is_err());
    }
    Ok(())
}
