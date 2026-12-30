#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

// Without custom-protocol, Tauri trusts the development server with desktop IPC.
#[cfg(all(not(debug_assertions), not(feature = "custom-protocol")))]
compile_error!(
    "Stratum release builds require the embedded UI. Run `pnpm --dir ui build` and build with `--features custom-protocol`."
);

mod cli_bridge;

use anyhow::{ensure, Context};
use cli_bridge::{get_cli_status, rotate_cli_token, set_cli_enabled, Bridge, SharedBridge};
use std::{
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};
use stratum_analytics::Engine;
use stratum_core::Store;
use stratum_types::*;
use tauri::{AppHandle, Emitter, Manager, State};

type IpcResult<T> = Result<T, String>;

fn watch(app: AppHandle, writer: Arc<Mutex<Store>>) -> anyhow::Result<()> {
    let events = app.clone();
    let watcher = stratum_core::watch_sessions(
        writer,
        stratum_adapters::registry(),
        stratum_adapters::watch_roots(),
        move |session_id| {
            let _ = events.emit(SESSION_UPDATED, SessionUpdated { session_id });
        },
    )?;
    app.manage(Mutex::new(watcher));
    Ok(())
}

#[derive(Clone)]
struct AppState {
    path: PathBuf,
    writer: Arc<Mutex<Store>>,
    updated: Arc<dyn Fn(String) + Send + Sync>,
}

// Keep parsing and SQLite off the UI thread. Readers use separate WAL snapshots.
impl AppState {
    async fn read<T: Send + 'static>(
        &self,
        f: impl FnOnce(&Store) -> anyhow::Result<T> + Send + 'static,
    ) -> IpcResult<T> {
        let path = self.path.clone();
        tauri::async_runtime::spawn_blocking(move || {
            let reader = Store::open_reader(path)?;
            f(&reader)
        })
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| e.to_string())
    }

    fn sync(&self, force_full: bool) -> SyncReport {
        stratum_core::discover_and_sync(
            &self.writer,
            &stratum_adapters::registry(),
            force_full,
            |id| (self.updated)(id),
        )
    }

    fn import(&self, paths: &[String], dataset_name: Option<&str>) -> anyhow::Result<ImportReport> {
        let (report, sessions) = stratum_adapters::import_dataset(paths, dataset_name)?;
        self.writer
            .lock()
            .map_err(|_| anyhow::anyhow!("index lock poisoned"))?
            .upsert_sessions(&sessions)?;
        Ok(report)
    }

    fn export(
        &self,
        ids: &[String],
        output: &Path,
        redact: bool,
        force: bool,
    ) -> anyhow::Result<ExportReport> {
        let data = self
            .path
            .parent()
            .context("Missing app data directory")?
            .canonicalize()?;
        let index = self.path.canonicalize()?;
        let index_dir = index.parent().context("Missing index directory")?;
        let index_name = index
            .file_name()
            .context("Missing index name")?
            .to_string_lossy()
            .to_ascii_lowercase();
        let store = Store::open_reader(&self.path)?;
        stratum_adapters::export_dataset_stream(
            ids.iter().map(|id| store.session_for_export(id)),
            output,
            redact,
            force,
            |target| {
                // Protect the index and its sidecars, plus all CLI state, even
                // before the WAL, preference or discovery file has been created.
                let child =
                    |base: &Path| target.strip_prefix(base).ok().and_then(|p| p.iter().next());
                let cli = child(&data).is_some_and(|name| name.eq_ignore_ascii_case("cli"));
                let database = child(index_dir).is_some_and(|name| {
                    name.to_string_lossy()
                        .to_ascii_lowercase()
                        .starts_with(&index_name)
                });
                ensure!(
                    !cli && !database,
                    "Cannot export over the desktop index or CLI state"
                );
                Ok(())
            },
        )
    }
}

#[tauri::command]
async fn discover_and_sync(
    state: State<'_, AppState>,
    force_full: Option<bool>,
) -> IpcResult<SyncReport> {
    let state = state.inner().clone();
    tauri::async_runtime::spawn_blocking(move || state.sync(force_full.unwrap_or(false)))
        .await
        .map_err(|e| e.to_string())
}

#[tauri::command]
async fn list_sessions(
    state: State<'_, AppState>,
    filter: SessionFilter,
) -> IpcResult<SessionListResponse> {
    state.read(move |store| store.list_sessions(&filter)).await
}

#[tauri::command]
async fn list_projects(
    state: State<'_, AppState>,
    filter: Option<SessionFilter>,
) -> IpcResult<Vec<ProjectSummary>> {
    state
        .read(move |store| store.list_projects(&filter.unwrap_or_default()))
        .await
}

#[tauri::command]
async fn get_session_detail(
    state: State<'_, AppState>,
    session_id: String,
) -> IpcResult<SessionDetail> {
    state
        .read(move |store| store.get_session_detail(&session_id, &Engine))
        .await
}

#[tauri::command]
async fn get_event_full_payload(
    state: State<'_, AppState>,
    session_id: String,
    event_index: u32,
) -> IpcResult<EventFullPayload> {
    state
        .read(move |store| store.get_event_full_payload(&session_id, event_index))
        .await
}

#[tauri::command]
async fn get_lineage_tree(
    state: State<'_, AppState>,
    session_id: String,
) -> IpcResult<LineageTree> {
    state
        .read(move |store| store.get_lineage_tree(&session_id))
        .await
}

#[tauri::command]
async fn search_global(
    state: State<'_, AppState>,
    query: String,
    filter: Option<SessionFilter>,
    limit: Option<u32>,
) -> IpcResult<Vec<SearchHit>> {
    state
        .read(move |store| store.search_global(&query, &filter.unwrap_or_default(), limit))
        .await
}

#[tauri::command]
async fn import_dataset(
    state: State<'_, AppState>,
    paths: Vec<String>,
    dataset_name: Option<String>,
) -> IpcResult<ImportReport> {
    let state = state.inner().clone();
    tauri::async_runtime::spawn_blocking(move || state.import(&paths, dataset_name.as_deref()))
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| e.to_string())
}

#[tauri::command]
async fn export_dataset(
    state: State<'_, AppState>,
    session_ids: Vec<String>,
    output_path: String,
    redact_secrets: Option<bool>,
    force: Option<bool>,
) -> IpcResult<ExportReport> {
    let state = state.inner().clone();
    tauri::async_runtime::spawn_blocking(move || {
        state.export(
            &session_ids,
            output_path.as_ref(),
            redact_secrets.unwrap_or(true),
            force.unwrap_or(false),
        )
    })
    .await
    .map_err(|e| e.to_string())?
    .map_err(|e| e.to_string())
}

#[tauri::command]
async fn get_cohort_analytics(
    state: State<'_, AppState>,
    filter: SessionFilter,
) -> IpcResult<CohortAnalytics> {
    state
        .read(move |store| store.cohort(&filter, &Engine))
        .await
}

fn open_index(directory: &Path) -> anyhow::Result<(std::fs::File, PathBuf, Store)> {
    let path = directory.join("stratum.sqlite3");
    let instance = stratum_core::lock_index(&path)?;
    let writer = Store::open(&path)?;
    Ok((instance, path, writer))
}

fn main() -> anyhow::Result<()> {
    let data = dirs::data_local_dir().context("Missing local data directory")?;
    run_desktop(&data, |context| {
        tauri::Builder::default()
            .invoke_handler(tauri::generate_handler![
                get_cli_status,
                set_cli_enabled,
                rotate_cli_token,
                discover_and_sync,
                list_sessions,
                list_projects,
                get_session_detail,
                get_event_full_payload,
                get_lineage_tree,
                search_global,
                import_dataset,
                export_dataset,
                get_cohort_analytics,
            ])
            .build(context)
    })
}

fn run_desktop(
    data: &Path,
    build: impl FnOnce(tauri::Context<tauri::Wry>) -> tauri::Result<tauri::App>,
) -> anyhow::Result<()> {
    // Match Tauri's app_local_data_dir and the CLI without building a runtime
    // or any windows. The guard lives across app.run, independently of CLI mode.
    let context = tauri::generate_context!();
    let directory = data.join(&context.config().identifier);
    let (_instance, path, store) = open_index(&directory)?;
    let app = build(context)?;
    let writer = Arc::new(Mutex::new(store));
    if let Err(err) = watch(app.handle().clone(), writer.clone()) {
        eprintln!("Live session updates unavailable: {err}");
    }
    let events = app.handle().clone();
    let state = AppState {
        path,
        writer,
        updated: Arc::new(move |session_id| {
            let _ = events.emit(SESSION_UPDATED, SessionUpdated { session_id });
        }),
    };
    app.manage(Arc::new(Mutex::new(Bridge::restore(
        directory,
        state.clone(),
    ))));
    app.manage(state);
    app.run(|app, event| {
        // Tauri can terminate the process without running managed-state destructors.
        if matches!(event, tauri::RunEvent::Exit) {
            let bridge = app.state::<SharedBridge>();
            bridge.lock().unwrap_or_else(|e| e.into_inner()).shutdown();
        }
    });
    Ok(())
}

#[test]
fn uses_a_separate_index_from_the_upstream_app() {
    // The identifier selects the data directory. Upstream builds reject an
    // index that this fork has migrated.
    let config = include_str!("../tauri.conf.json");
    assert!(config.contains(r#""identifier": "io.github.masayanai.stratum""#));
}
