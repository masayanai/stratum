#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use std::{
    path::PathBuf,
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

struct AppState {
    path: PathBuf,
    writer: Arc<Mutex<Store>>,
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

    async fn write<T: Send + 'static>(
        &self,
        f: impl FnOnce(&mut Store) -> anyhow::Result<T> + Send + 'static,
    ) -> IpcResult<T> {
        let writer = self.writer.clone();
        tauri::async_runtime::spawn_blocking(move || {
            let mut store = writer
                .lock()
                .map_err(|_| anyhow::anyhow!("index lock poisoned"))?;
            f(&mut store)
        })
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| e.to_string())
    }
}

#[tauri::command]
async fn discover_and_sync(
    app: AppHandle,
    state: State<'_, AppState>,
    force_full: Option<bool>,
) -> IpcResult<SyncReport> {
    let writer = state.writer.clone();
    tauri::async_runtime::spawn_blocking(move || {
        stratum_core::discover_and_sync(
            &writer,
            &stratum_adapters::registry(),
            force_full.unwrap_or(false),
            |session_id| {
                let _ = app.emit(SESSION_UPDATED, SessionUpdated { session_id });
            },
        )
    })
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
    state
        .write(move |store| {
            let (report, sessions) =
                stratum_adapters::import_dataset(&paths, dataset_name.as_deref())?;
            store.upsert_sessions(&sessions)?;
            Ok(report)
        })
        .await
}

#[tauri::command]
async fn export_dataset(
    state: State<'_, AppState>,
    session_ids: Vec<String>,
    output_path: String,
    redact_secrets: bool,
) -> IpcResult<ExportReport> {
    state
        .read(move |store| {
            let sessions = session_ids
                .iter()
                .map(|id| store.session_for_export(id))
                .collect::<anyhow::Result<Vec<_>>>()?;
            stratum_adapters::export_dataset(&sessions, output_path.as_ref(), redact_secrets)
        })
        .await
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

fn main() {
    tauri::Builder::default()
        .setup(|app| {
            let directory = app.path().app_local_data_dir()?;
            std::fs::create_dir_all(&directory)?;
            let path = directory.join("stratum.sqlite3");
            let writer = Arc::new(Mutex::new(Store::open(&path)?));
            if let Err(err) = watch(app.handle().clone(), writer.clone()) {
                eprintln!("Live session updates unavailable: {err}");
            }
            app.manage(AppState { path, writer });
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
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
        .run(tauri::generate_context!())
        .expect("failed to run Stratum");
}

#[test]
fn uses_a_separate_index_from_the_upstream_app() {
    // The identifier selects the data directory. Upstream builds reject an
    // index that this fork has migrated.
    let config = include_str!("../tauri.conf.json");
    assert!(config.contains(r#""identifier": "io.github.masayanai.stratum""#));
}
