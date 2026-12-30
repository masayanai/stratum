use super::*;
use crate::{open_index, run_desktop};
use rusqlite::Connection;
use std::{env, process::Command};
use stratum_types::{
    EventFullPayload, EventKind, HarnessKind, ParsedSession, SessionSummary, TrajectoryEvent,
};

fn desktop(directory: &Path) -> Result<(File, Bridge)> {
    let (lock, path, writer) = open_index(directory)?;
    let app = AppState {
        path,
        writer: Arc::new(Mutex::new(writer)),
        updated: Arc::new(|_| {}),
    };
    Ok((lock, Bridge::restore(directory.to_owned(), app)))
}

fn isolated_test() -> Result<Command> {
    let mut child = Command::new(env::current_exe()?);
    child
        .arg("--exact")
        .arg(std::thread::current().name().unwrap())
        .arg("--nocapture");
    Ok(child)
}

#[test]
fn instance_lock_precedes_store_and_survives_cli_changes_until_exit() -> Result<()> {
    const PROBE: &str = "STRATUM_INSTANCE_PROBE";
    if let Some(directory) = env::var_os(PROBE) {
        let data = Path::new(&directory);
        if env::var_os("STRATUM_TEST_CRASH").is_some() {
            let (_lock, bridge) = desktop(&data.join("io.github.masayanai.stratum"))?;
            assert!(bridge.status().running);
            // Simulate abrupt owner exit without shutdown or file destructors.
            std::process::exit(73);
        }
        let error = run_desktop(data, |_| {
            panic!("second instance reached the window builder")
        })
        .expect_err("second desktop started");
        assert!(error.to_string().contains("Close other Stratum instances"));
        return Ok(());
    }

    // The owner must also be isolated. Unrelated parallel tests spawn child
    // processes that can briefly inherit a locked descriptor before exec.
    if env::var_os("STRATUM_INSTANCE_OWNER").is_none() {
        assert!(isolated_test()?
            .env("STRATUM_INSTANCE_OWNER", "1")
            .status()?
            .success());
        return Ok(());
    }
    let temp = tempfile::tempdir()?;
    let dir = temp.path().join("io.github.masayanai.stratum");
    let path = dir.join("stratum.sqlite3");
    let mut probe = isolated_test()?;
    probe.env(PROBE, temp.path());
    let lock = stratum_core::lock_index(&path)?;
    assert!(probe.status()?.success());
    assert!(!path.exists());
    drop(lock);

    // A first launch reaches the real build boundary with ownership already
    // held. A failed build must release the lock for the next launch.
    let error = run_desktop(temp.path(), |context| {
        assert!(context.config().app.app_directories_override.is_none());
        assert!(context
            .config()
            .app
            .windows
            .iter()
            .any(|window| window.create));
        assert!(path.is_file());
        assert!(probe.status()?.success());
        Err(io::Error::other("simulated builder failure").into())
    })
    .unwrap_err();
    assert!(
        error.to_string().contains("simulated builder failure"),
        "{error:#}"
    );
    let (owner, mut bridge) = desktop(&dir)?;
    for requested in [None, Some(true), Some(false), Some(true)] {
        bridge.configure(requested)?;
        assert_eq!(bridge.status().running, requested.unwrap_or(false));
        assert!(probe.status()?.success());
        if bridge.status().running {
            assert_eq!(
                rpc(&discover(&bridge)?, json!({"method":"status"}))?["running"],
                true
            );
        }
    }
    drop(bridge);
    assert!(probe.status()?.success());
    drop(owner);

    assert_eq!(
        probe.env("STRATUM_TEST_CRASH", "1").status()?.code(),
        Some(73)
    );
    let stale: RuntimeState = serde_json::from_reader(File::open(dir.join(STATE_PATH))?)?;
    let (_owner, bridge) = desktop(&dir)?;
    assert!(bridge.status().running);
    assert!(discover(&bridge)?.token != stale.token);
    Ok(())
}

#[test]
fn lock_failure_stops_before_store_or_discovery() -> Result<()> {
    let dir = tempfile::tempdir()?;
    fs::create_dir(dir.path().join("stratum.sqlite3.lock"))?;
    let error = open_index(dir.path()).err().expect("invalid lock accepted");
    assert!(error.to_string().contains("instance lock"));
    assert!(!dir.path().join("stratum.sqlite3").exists());
    assert!(!dir.path().join("cli").exists());
    Ok(())
}

#[cfg(unix)]
#[test]
fn private_index_under_permissive_umask_on_fresh_install_and_upgrade() -> Result<()> {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    const CHILD: &str = "STRATUM_PRIVATE_INDEX_TEST";
    if env::var_os(CHILD).is_none() {
        assert!(isolated_test()?.env(CHILD, "1").status()?.success());
        return Ok(());
    }
    // SAFETY: this child runs only this test. No shared test-process umask.
    unsafe {
        libc::umask(0);
    }
    let parent = tempfile::tempdir()?;
    fs::set_permissions(parent.path(), fs::Permissions::from_mode(0o755))?;
    let mode = |path: &Path| -> Result<u32> { Ok(path.symlink_metadata()?.mode() & 0o7777) };
    for existing in [false, true] {
        let dir = parent.path().join(if existing { "old" } else { "fresh" });
        let files = [
            "stratum.sqlite3",
            "stratum.sqlite3-wal",
            "stratum.sqlite3-shm",
            "stratum.sqlite3.lock",
        ]
        .map(|name| dir.join(name));
        let _legacy = if existing {
            fs::create_dir(&dir)?;
            let db = Connection::open(&files[0])?;
            db.execute_batch("PRAGMA journal_mode=WAL; CREATE TABLE sentinel(x);")?;
            fs::write(&files[3], [])?;
            for file in &files {
                fs::set_permissions(file, fs::Permissions::from_mode(0o666))?;
            }
            Some(db) // keep the legacy WAL and SHM live
        } else {
            None
        };
        let (_lock, path, mut writer) = open_index(&dir)?;
        let verify = || -> Result<()> {
            assert_eq!(mode(parent.path())?, 0o755);
            assert_eq!(mode(&dir)?, 0o700);
            for file in &files {
                assert_eq!(mode(file)?, 0o600, "{file:?}");
            }
            Ok(())
        };
        verify()?;
        writer.upsert_sessions(&[ParsedSession::new(SessionSummary::new(
            HarnessKind::Codex,
            "local",
            "fixture",
        ))])?;
        assert_eq!(
            Store::open_reader(&path)?
                .list_sessions(&Default::default())?
                .total,
            1
        );
        verify()?;
    }
    Ok(())
}

#[cfg(unix)]
#[test]
fn directory_index_sidecars_and_lock_reject_links_and_special_files() -> Result<()> {
    use std::os::unix::fs::{symlink, MetadataExt, PermissionsExt};
    let root = tempfile::tempdir()?;
    let dir = root.path().join("app");
    let other = root.path().join("other");
    fs::create_dir(&other)?;
    fs::set_permissions(&other, fs::Permissions::from_mode(0o755))?;
    symlink(&other, &dir)?;
    assert!(open_index(&dir).is_err());
    assert_eq!(other.metadata()?.mode() & 0o777, 0o755);
    assert_eq!(fs::read_dir(&other)?.count(), 0);
    fs::remove_file(&dir)?;
    fs::create_dir(&dir)?;
    let target = other.join("target");
    fs::write(&target, b"untouched")?;
    fs::set_permissions(&target, fs::Permissions::from_mode(0o644))?;
    for suffix in [".lock", "", "-wal", "-shm", "-journal"] {
        let file = dir.join(format!("stratum.sqlite3{suffix}"));
        for kind in ["symlink", "hardlink", "fifo"] {
            match kind {
                "symlink" => symlink(&target, &file)?,
                "hardlink" => fs::hard_link(&target, &file)?,
                _ => assert!(Command::new("mkfifo").arg(&file).status()?.success()),
            }
            assert!(open_index(&dir).is_err(), "{file:?} {kind}");
            assert_eq!(target.metadata()?.mode() & 0o777, 0o644);
            assert_eq!(fs::read(&target)?, b"untouched");
            fs::remove_file(&file)?;
        }
    }
    Ok(())
}

#[test]
fn restored_rpc_and_unredacted_export_only_see_cleaned_legacy_hf() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let dir = temp.path();
    let (owner, path, mut writer) = open_index(dir)?;
    save_preference(&mut preference(&dir.join("cli"))?, true)?;
    let mut summary = SessionSummary::new(
        HarnessKind::HfDataset,
        "data:sk-rpcsecretvalue",
        "data.jsonl",
    );
    summary.dataset_name = Some("data".into());
    summary.model = Some("sk-rpcsecretvalue".into());
    let mut session = ParsedSession::new(summary);
    session.events.push(TrajectoryEvent {
        id: "old".into(),
        index: 0,
        turn_index: 0,
        timestamp_ms: None,
        duration_ms: None,
        kind: EventKind::UserPrompt {
            content: "visible sk-rpcsecretvalue".into(),
        },
    });
    session.payloads.push(EventFullPayload {
        session_id: session.summary.id.clone(),
        raw: Some(json!({"secret_access_key":"rpcsecretvalue"})),
        ..Default::default()
    });
    writer.upsert_sessions(&[session])?;
    drop(writer);
    drop(owner);
    Connection::open(path)?.execute_batch("DROP TABLE hf_redactions; PRAGMA user_version=5;")?;

    let (_owner, bridge) = desktop(dir)?;
    let state = discover(&bridge)?;
    let list = rpc(&state, json!({"method":"list_sessions"}))?;
    assert_eq!(list["total"], 1);
    assert!(!list.to_string().contains("rpcsecretvalue"));
    let id = &list["sessions"][0]["id"];
    assert!(id.as_str().unwrap().starts_with("hf:v2."));
    for request in [
        json!({"method":"get_session_detail","session_id":id}),
        json!({"method":"get_event_full_payload","session_id":id,"event_index":0}),
        json!({"method":"get_cohort_analytics"}),
        json!({"method":"search_global","query":"visible"}),
    ] {
        assert!(!rpc(&state, request)?.to_string().contains("rpcsecretvalue"));
    }
    assert_eq!(
        rpc(
            &state,
            json!({"method":"search_global","query":"rpcsecretvalue"})
        )?,
        json!([])
    );
    let dest = dir.join("out.jsonl");
    rpc(
        &state,
        json!({"method":"export_dataset","session_ids":[id],"output_path":dest,"redact_secrets":false}),
    )?;
    let text = fs::read_to_string(dest)?;
    assert!(text.contains("visible") && !text.contains("rpcsecretvalue"));
    Ok(())
}

#[cfg(windows)]
fn grant_read(path: &Path, sid: &str) -> io::Result<()> {
    use std::os::windows::{fs::OpenOptionsExt, io::AsRawHandle};
    use std::ptr::null_mut;
    use windows_sys::Win32::{
        Foundation::LocalFree,
        Security::{
            Authorization::{
                BuildTrusteeWithSidW, ConvertStringSidToSidW, GetSecurityInfo, SetEntriesInAclW,
                SetSecurityInfo, EXPLICIT_ACCESS_W, GRANT_ACCESS, SE_FILE_OBJECT,
            },
            DACL_SECURITY_INFORMATION,
        },
        Storage::FileSystem::{FILE_GENERIC_READ, READ_CONTROL, WRITE_DAC},
    };

    fn check(status: u32) -> io::Result<()> {
        match status {
            0 => Ok(()),
            error => Err(io::Error::from_raw_os_error(error as i32)),
        }
    }

    let file = File::options()
        .access_mode(READ_CONTROL | WRITE_DAC)
        .open(path)?;
    let sid_text: Vec<_> = sid.encode_utf16().chain([0]).collect();
    let mut descriptor = null_mut();
    let mut acl = null_mut();
    let mut trustee = null_mut();
    let mut updated = null_mut();
    let mut grant = EXPLICIT_ACCESS_W {
        grfAccessPermissions: FILE_GENERIC_READ,
        grfAccessMode: GRANT_ACCESS,
        ..Default::default()
    };
    // SAFETY: file owns the handle and sid_text is NUL-terminated. The old
    // ACL borrows descriptor and the trustee borrows the converted SID until
    // SetEntriesInAclW constructs a separate ACL. Free each allocation once.
    unsafe {
        check(GetSecurityInfo(
            file.as_raw_handle(),
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION,
            null_mut(),
            null_mut(),
            &mut acl,
            null_mut(),
            &mut descriptor,
        ))?;
        if ConvertStringSidToSidW(sid_text.as_ptr(), &mut trustee) == 0 {
            let error = io::Error::last_os_error();
            LocalFree(descriptor);
            return Err(error);
        }
        BuildTrusteeWithSidW(&mut grant.Trustee, trustee);
        let status = SetEntriesInAclW(1, &grant, acl, &mut updated);
        LocalFree(trustee);
        LocalFree(descriptor);
        check(status)?;
        let status = SetSecurityInfo(
            file.as_raw_handle(),
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION,
            null_mut(),
            null_mut(),
            updated,
            null_mut(),
        );
        LocalFree(updated.cast());
        check(status)
    }
}

#[cfg(windows)]
#[test]
fn rejects_public_windows_acl_and_hard_links() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let (_, path, _) = open_index(dir.path())?;
    let alias = dir.path().join("alias");
    fs::hard_link(&path, &alias)?;
    assert!(open_index(dir.path()).is_err());
    fs::remove_file(alias)?;
    // Use SID trustees directly: the synthetic second user has no account name.
    // Each grant gets an independent file so a previous grant cannot mask it.
    for sid in ["S-1-1-0", "S-1-5-2", "S-1-5-21-11-22-33-1002"] {
        let data = dir.path().join(sid);
        let (_, path, _) = open_index(&data)?;
        grant_read(&path, sid).with_context(|| format!("granting read access to {sid}"))?;
        let error = open_index(&data)
            .err()
            .expect("foreign read grant accepted");
        assert!(
            error.to_string().contains("private LocalAppData ACL"),
            "{sid}: {error}"
        );
    }
    Ok(())
}
