use anyhow::Result;
use parquet::{
    data_type::{ByteArray, ByteArrayType},
    file::writer::SerializedFileWriter,
    schema::parser::parse_message_type,
};
use std::{env, fs, path::Path, process::Command};
use stratum_adapters::{export_dataset, import_dataset, registry};
use stratum_analytics::Engine;
use stratum_core::Store;
use stratum_types::{Relation, SessionFilter, SourceKind};

fn parquet_row(path: &Path) -> Result<()> {
    let schema = parse_message_type("message trace { REQUIRED BINARY messages (UTF8); }")?;
    let mut writer =
        SerializedFileWriter::new(fs::File::create(path)?, schema.into(), Default::default())?;
    let mut group = writer.next_row_group()?;
    let mut column = group.next_column()?.unwrap();
    let messages = r#"[{"role":"user","content":"Inspect /Users/fixture/demo with API_KEY=opaquevalue for sample-model"},{"role":"assistant","reasoning_content":"Check tests first","content":"Done"}]"#;
    column
        .typed::<ByteArrayType>()
        .write_batch(&[ByteArray::from(messages)], None, None)?;
    column.close()?;
    group.close()?;
    writer.close()?;
    Ok(())
}

#[test]
fn end_to_end() -> Result<()> {
    // Keep discovery and the working directory isolated from the developer's machine.
    if env::var_os("STRATUM_FIXTURE_HOME").is_none() {
        let tmp = tempfile::tempdir()?;
        let status = Command::new(env::current_exe()?)
            .env("STRATUM_FIXTURE_HOME", tmp.path())
            .env("HOME", tmp.path())
            .env("USERPROFILE", tmp.path())
            .env("XDG_DATA_HOME", tmp.path().join("data"))
            .env("LOCALAPPDATA", tmp.path().join("local"))
            .env("APPDATA", tmp.path().join("roaming"))
            .current_dir(tmp.path())
            .status()?;
        assert!(status.success());
        return Ok(());
    }
    let home = env::current_dir()?;
    assert_eq!(
        stratum_types::home_dir().unwrap().canonicalize()?,
        home.canonicalize()?
    );
    assert_eq!(
        Path::new(&env::var_os("STRATUM_FIXTURE_HOME").unwrap()).canonicalize()?,
        home.canonicalize()?
    );
    let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures");
    for (source, dest) in [
        (
            "codex/rollout-main.jsonl",
            ".codex/sessions/2026/01/rollout-main.jsonl",
        ),
        (
            "claude_code/review.jsonl",
            ".claude/projects/demo/review.jsonl",
        ),
        (
            "claude_code/agent-reader.jsonl",
            ".claude/projects/demo/review/subagents/agent-reader.jsonl",
        ),
        (
            "opencode/session-export.json",
            ".local/share/opencode/exports/session.json",
        ),
        (
            "pi/pi-session.jsonl",
            ".pi/agent/sessions/demo/pi-session.jsonl",
        ),
        ("mini_swe/v2.traj.json", ".mini-swe-agent/v2.traj.json"),
        ("grok/updates.jsonl", ".grok/sessions/%2FUsers%2Ffixture%2Fdemo/00000000-0000-4000-8000-0000000000aa/updates.jsonl"),
        ("grok/summary.json", ".grok/sessions/%2FUsers%2Ffixture%2Fdemo/00000000-0000-4000-8000-0000000000aa/summary.json"),
    ] {
        let path = Path::new(dest);
        fs::create_dir_all(path.parent().unwrap())?;
        fs::copy(fixtures.join(source), path)?;
    }
    let roots = stratum_adapters::watch_roots();
    for dir in ["data", "local", "roaming"] {
        if !cfg!(windows) && dir != "data" {
            continue;
        }
        let dir = stratum_types::home_dir()
            .unwrap()
            .join(dir)
            .join("opencode");
        fs::create_dir_all(&dir)?;
        let file = dir.join("opencode.db");
        fs::write(&file, [])?;
        assert!(roots.contains(&(stratum_types::HarnessKind::OpenCode, dir)));
        assert!(stratum_types::HarnessAdapter::discover(
            &stratum_adapters::opencode::OpenCodeAdapter
        )?
        .contains(&file));
        fs::remove_file(file)?;
    }
    let dsh = Path::new(".dsh/sessions/session-fixture");
    fs::create_dir_all(dsh)?;
    fs::write(
        dsh.join("session.v3.jsonl.zstd"),
        zstd::encode_all(fs::File::open(fixtures.join("dsh/session.v3.jsonl"))?, 1)?,
    )?;

    let mut store = Store::open("index.db")?;
    let adapters = registry();
    let sync = store.discover_and_sync(&adapters, false, |_| {});
    assert!(sync.errors.is_empty(), "{:?}", sync.errors);
    assert_eq!(sync.updated, 8);
    assert_eq!(store.discover_and_sync(&adapters, false, |_| {}).skipped, 8);
    let local = store.list_sessions(&SessionFilter::default())?;
    for adapter in &adapters {
        assert!(local
            .sessions
            .iter()
            .any(|s| s.harness == adapter.harness() && s.step_count > 0));
    }
    let detail = store.get_session_detail("codex:main", &Engine)?;
    assert!(!detail.insights.phases.is_empty());
    assert!(!detail.insights.digest.is_empty());
    assert!(detail.lineage.edges.iter().any(|link| link.relation
        == Relation::CrossHarnessHeadless
        && link.parent_session_id == "codex:main"
        && link.child_session_id == "claude:review"
        && link.confidence == 1.0));
    assert!(detail
        .lineage
        .edges
        .iter()
        .any(|link| link.relation == Relation::NativeSubagent
            && link.child_session_id == "claude:reader"));

    parquet_row(Path::new("extra.parquet"))?;
    let sample = "fixtures/hf/sample_swe_traces.jsonl";
    assert!(!Path::new(sample).exists());
    let (report, sessions) =
        import_dataset(&[sample.into(), "extra.parquet".into()], Some("mixed"))?;
    assert!(report.errors.is_empty(), "{:?}", report.errors);
    assert_eq!(report.imported, 11);
    store.upsert_sessions(&sessions)?;
    let reader = Store::open_reader("index.db")?;
    let cohort = reader.cohort(
        &SessionFilter {
            source_kind: Some(SourceKind::Imported),
            ..Default::default()
        },
        &Engine,
    )?;
    assert_eq!(cohort.session_count, 11);
    assert_eq!(cohort.pass_rate, Some(0.6));
    assert!(!cohort.phase_counts.is_empty());
    let model = SessionFilter {
        model: Some("sample-model".into()),
        ..Default::default()
    };
    let exact = reader.list_sessions(&model)?;
    assert_eq!(exact.total, 1);
    assert_eq!(exact.sessions[0].id, "codex:main");
    assert!(reader
        .search_global("opaquevalue", &model, None)?
        .is_empty());

    let all = reader
        .list_sessions(&SessionFilter::default())?
        .sessions
        .into_iter()
        .map(|s| reader.session_for_export(&s.id))
        .collect::<Result<Vec<_>>>()?;
    let output = Path::new("sanitized.jsonl");
    assert_eq!(export_dataset(&all, output, true)?.exported, 19);
    let encoded = fs::read_to_string(output)?;
    for secret in [
        "opaquevalue",
        "/Users/fixture",
        "credential-fixture-id",
        "sk-fixture123456",
    ] {
        assert!(!encoded.contains(secret));
    }
    assert!(encoded.contains("~/demo"));
    let (again, rows) = import_dataset(&["sanitized.jsonl".into()], Some("roundtrip"))?;
    assert!(again.errors.is_empty(), "{:?}", again.errors);
    assert_eq!(again.imported, 19);
    assert!(rows
        .iter()
        .any(|s| s.summary.model.as_deref() == Some("sample-model")
            && s.summary.reasoning_step_count > 0
            && s.summary.tool_call_count > 0));
    Ok(())
}
