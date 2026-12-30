//! Desktop-owned, opt-in HTTP/1.1 RPC. The only bearer credential lives in
//! private discovery state. Enabling, disabling and rotation are IPC-only.
use crate::{AppState, IpcResult};
use anyhow::{ensure, Context, Result};
use http_body_util::{BodyExt, Full, Limited};
use hyper::{
    body::{Bytes, Incoming},
    header,
    server::conn::http1,
    service::service_fn,
    Method, Request, Response, StatusCode,
};
use hyper_util::rt::{TokioIo, TokioTimer};
use serde::Serialize;
use std::{
    convert::Infallible,
    fs::{self, File, OpenOptions},
    io::{self, Read, Seek, Write},
    net::{Ipv4Addr, SocketAddr, SocketAddrV4},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Duration,
};
use stratum_analytics::Engine;
use stratum_core::Store;
use stratum_types::bridge::*;
use subtle::ConstantTimeEq;
use tauri::{async_runtime, State};
use tempfile::NamedTempFile;
use tokio::{net::TcpListener, sync::Semaphore, task::JoinSet, time::timeout};

pub type SharedBridge = Arc<Mutex<Bridge>>;

pub struct Bridge {
    app: AppState,
    state_path: PathBuf,
    enabled: bool,
    running: Option<Running>,
    error: Option<String>,
}

struct Running {
    // Keep the preference file locked for the lifetime of this endpoint. Another
    // desktop instance must never replace or unlink live discovery state.
    preference: File,
    auth: Arc<Mutex<RuntimeState>>,
    server: async_runtime::JoinHandle<()>,
}

fn check_directory(directory: &Path) -> Result<()> {
    let metadata = directory.symlink_metadata()?;
    ensure!(
        metadata.is_dir(),
        "CLI state directory must not be a symlink"
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        ensure!(
            metadata.mode() & 0o777 == 0o700,
            "CLI state directory must have permissions 0700"
        );
    }
    Ok(())
}

fn preference(directory: &Path) -> Result<File> {
    let mut options = OpenOptions::new();
    options.read(true).write(true).create(true).truncate(false);
    #[cfg(unix)]
    let created = {
        use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
        options.mode(0o600).custom_flags(libc::O_NOFOLLOW);
        fs::DirBuilder::new().mode(0o700).create(directory)
    };
    // On Windows the directory and files inherit the current user's LocalAppData
    // ACL. As with the index, the profile directory must be private to that user.
    #[cfg(not(unix))]
    let created = fs::create_dir(directory);
    match created {
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => (),
        other => other?,
    }
    check_directory(directory)?;
    let path = directory.join("enabled.json");
    if let Ok(metadata) = path.symlink_metadata() {
        ensure!(metadata.is_file(), "Invalid CLI preference file");
    }
    let file = options.open(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let meta = file.metadata()?;
        ensure!(
            meta.nlink() == 1 && meta.mode() & 0o777 == 0o600,
            "CLI preference must be a private 0600 file without hard links"
        );
    }
    file.try_lock()
        .context("Cannot lock CLI state. Close other Stratum instances and retry")?;
    Ok(file)
}

fn save_preference(file: &mut File, enabled: bool) -> Result<()> {
    file.rewind()?;
    file.set_len(0)?;
    serde_json::to_writer(&mut *file, &enabled)?;
    file.sync_all()?;
    Ok(())
}

fn remove_state(path: &Path) -> Result<()> {
    check_directory(path.parent().context("Invalid CLI state path")?)?;
    match fs::remove_file(path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => (),
        other => other?,
    }
    Ok(())
}

fn publish(path: &Path, endpoint: SocketAddrV4) -> Result<RuntimeState> {
    let mut bytes = [0u8; 32];
    getrandom::fill(&mut bytes).map_err(|_| anyhow::anyhow!("OS randomness unavailable"))?;
    let token = bytes.iter().map(|b| format!("{b:02x}")).collect();
    let state = RuntimeState {
        protocol_version: PROTOCOL_VERSION,
        endpoint,
        token,
    };
    // Exclusive creation (0600 on Unix) and atomic replacement in the private
    // directory. Readers see one complete version, even during rotation.
    let directory = path.parent().context("Invalid CLI state path")?;
    check_directory(directory)?;
    let mut tmp = NamedTempFile::new_in(directory)?;
    serde_json::to_writer(&mut tmp, &state)?;
    tmp.persist(path)?;
    Ok(state)
}

impl Bridge {
    pub fn restore(directory: PathBuf, app: AppState) -> Self {
        let mut bridge = Self {
            app,
            state_path: directory.join(STATE_PATH),
            enabled: false,
            running: None,
            error: None,
        };
        if let Err(e) = bridge.configure(None) {
            bridge.error = Some(format!("Could not restore CLI mode: {e:#}"));
        }
        bridge
    }

    fn status(&self) -> CliStatus {
        let endpoint = self
            .running
            .as_ref()
            .map(|r| r.auth.lock().unwrap().endpoint);
        CliStatus {
            enabled: self.enabled,
            running: endpoint.is_some(),
            endpoint,
            protocol_version: PROTOCOL_VERSION,
            error: self.error.clone(),
        }
    }

    // None restores the saved preference. A pristine install creates no files.
    fn configure(&mut self, requested: Option<bool>) -> Result<()> {
        let directory = self.state_path.parent().context("Invalid CLI state path")?;
        if self.running.is_none() && requested != Some(true) && !directory.try_exists()? {
            self.enabled = false;
            return Ok(());
        }
        if let Some(running) = &mut self.running {
            if requested == Some(false) {
                let saved = save_preference(&mut running.preference, false);
                self.enabled = saved.is_err();
                let stopped = self.stop();
                saved?;
                stopped?;
            }
            return Ok(());
        }

        let mut file = preference(directory)?;
        // Recover from a previous unclean exit only once we own the lock.
        remove_state(&self.state_path)?;
        self.enabled = match requested {
            Some(enabled) => {
                save_preference(&mut file, enabled)?;
                enabled
            }
            None if file.metadata()?.len() == 0 => false,
            None => {
                ensure!(file.metadata()?.len() <= 16, "Invalid CLI preference file");
                serde_json::from_reader(Read::by_ref(&mut file).take(16))
                    .context("Invalid CLI preference")?
            }
        };
        if !self.enabled {
            return Ok(());
        }
        let socket = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
        socket.set_nonblocking(true)?;
        let SocketAddr::V4(endpoint) = socket.local_addr()? else {
            anyhow::bail!("Expected an IPv4 loopback listener")
        };
        let runtime = async_runtime::handle();
        let _guard = runtime.inner().enter();
        let listener = TcpListener::from_std(socket)?;
        let auth = Arc::new(Mutex::new(publish(&self.state_path, endpoint)?));
        let server = runtime.spawn(serve(listener, auth.clone(), self.app.clone()));
        self.running = Some(Running {
            preference: file,
            auth,
            server,
        });
        Ok(())
    }

    fn rotate(&mut self) -> Result<()> {
        let running = self
            .running
            .as_ref()
            .context("Enable CLI mode before rotating the token")?;
        let mut auth = running.auth.lock().unwrap();
        *auth = publish(&self.state_path, auth.endpoint)?;
        Ok(())
    }

    fn stop(&mut self) -> Result<()> {
        if let Some(running) = self.running.take() {
            running.auth.lock().unwrap().token.clear();
            running.server.abort();
            remove_state(&self.state_path)?;
        }
        Ok(())
    }

    pub fn shutdown(&mut self) {
        if let Err(e) = self.stop() {
            eprintln!("Could not remove CLI discovery state: {e}");
        }
    }
}

impl Drop for Bridge {
    fn drop(&mut self) {
        self.shutdown();
    }
}

#[tauri::command]
pub async fn get_cli_status(bridge: State<'_, SharedBridge>) -> IpcResult<CliStatus> {
    bridge
        .lock()
        .map(|b| b.status())
        .map_err(|_| "CLI state lock poisoned".into())
}

async fn change(
    bridge: State<'_, SharedBridge>,
    action: impl FnOnce(&mut Bridge) -> Result<()> + Send + 'static,
) -> IpcResult<CliStatus> {
    let bridge = bridge.inner().clone();
    async_runtime::spawn_blocking(move || {
        let mut bridge = bridge
            .lock()
            .map_err(|_| "CLI state lock poisoned".to_owned())?;
        bridge.error = action(&mut bridge)
            .err()
            .map(|e| format!("CLI mode: {e:#}"));
        Ok(bridge.status())
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
pub async fn set_cli_enabled(
    bridge: State<'_, SharedBridge>,
    enabled: bool,
) -> IpcResult<CliStatus> {
    change(bridge, move |b| b.configure(Some(enabled))).await
}

#[tauri::command]
pub async fn rotate_cli_token(bridge: State<'_, SharedBridge>) -> IpcResult<CliStatus> {
    change(bridge, Bridge::rotate).await
}

type HttpReply = Response<Full<Bytes>>;
type Auth = Arc<Mutex<RuntimeState>>;

struct Service {
    app: AppState,
    auth: Auth,
    reads: Arc<Semaphore>,
    writes: Arc<Semaphore>,
}

const IO_TIMEOUT: Duration = Duration::from_secs(10);

async fn serve(listener: TcpListener, auth: Auth, app: AppState) {
    let service = Arc::new(Service {
        app,
        auth,
        reads: Arc::new(Semaphore::new(8)),
        writes: Arc::new(Semaphore::new(1)),
    });
    // Dropping this set on disable aborts all connections, including clients
    // that haven't finished sending their request yet.
    let mut connections = JoinSet::new();
    loop {
        let Ok((socket, _)) = listener.accept().await else {
            tokio::time::sleep(Duration::from_millis(100)).await;
            continue;
        };
        while connections.try_join_next().is_some() {}
        if connections.len() >= 32 {
            continue;
        }
        let service = service.clone();
        connections.spawn(async move {
            let mut http = http1::Builder::new();
            http.timer(TokioTimer::new())
                .keep_alive(false)
                .header_read_timeout(IO_TIMEOUT)
                .max_buf_size(32 * 1024);
            let connection = http.serve_connection(
                TokioIo::new(socket),
                service_fn(move |req| {
                    let service = service.clone();
                    async move { Ok::<_, Infallible>(service.handle(req).await) }
                }),
            );
            // Also bound slow response consumers. Never log a request or its headers.
            let _ = timeout(Duration::from_secs(630), connection).await;
        });
    }
}

fn reply(status: StatusCode, bytes: Vec<u8>) -> HttpReply {
    Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::CACHE_CONTROL, "no-store")
        .body(Full::new(bytes.into()))
        .expect("static HTTP response headers")
}

const MAX_ERROR_BYTES: usize = 1024;
const ERROR_FALLBACK: &[u8] =
    br#"{"code":"internal_error","message":"CLI error response failed.","retryable":false}"#;

fn error(status: StatusCode, code: &'static str, message: &str, retryable: bool) -> HttpReply {
    // Keep error fields small before copying them into RpcError. The wire
    // limit also accounts for any expansion from JSON escaping.
    let message = if message.len() <= 256 && message.bytes().all(|b| matches!(b, b' '..=b'~')) {
        message
    } else {
        "CLI operation failed."
    };
    error_reply(status, &RpcError::new(code, message, retryable))
}

fn error_reply(status: StatusCode, body: &RpcError) -> HttpReply {
    let mut buf = Buffer::<MAX_ERROR_BYTES>::default();
    if serde_json::to_writer(&mut buf, body).is_err() {
        return reply(StatusCode::INTERNAL_SERVER_ERROR, ERROR_FALLBACK.to_vec());
    }
    reply(status, buf.0)
}

fn operation_error(cause: &anyhow::Error) -> HttpReply {
    // Display (even for a single cause) can include an entire corrupt column,
    // path or session ID. Only publish known validation messages, never format
    // a diagnostic or forward its chain to the CLI.
    let export_limit = format!("Expected 1 to {MAX_EXPORT_IDS} export IDs");
    let public = [
        "search query cannot contain NUL",
        "search query supports at most 32 terms",
        "Expected 1 to 100 import paths",
        &export_limit,
        "Expected an absolute desktop-local path",
        "Expected a local drive path",
        "Unsafe export path",
        "Output exists. Use --force to replace it.",
        "Cannot export over the desktop index or CLI state",
    ];
    let message = if cause.chain().nth(1).is_none() {
        let literal = cause
            .downcast_ref::<&str>()
            .copied()
            .or_else(|| cause.downcast_ref::<String>().map(String::as_str));
        public.into_iter().find(|&msg| Some(msg) == literal)
    } else {
        None
    };
    error(
        StatusCode::UNPROCESSABLE_ENTITY,
        "operation_failed",
        message.unwrap_or("Desktop operation failed. Check the request and the local index."),
        false,
    )
}

// Do not allocate a second, arbitrarily large copy of a detail or full payload.
#[derive(Default)]
struct Buffer<const LIMIT: usize>(Vec<u8>);

impl<const LIMIT: usize> Write for Buffer<LIMIT> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if buf.len() > LIMIT - self.0.len() {
            return Err(io::Error::other("response limit exceeded"));
        }
        self.0.extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn json(value: impl Serialize) -> HttpReply {
    let mut buf = Buffer::<MAX_RESPONSE_BYTES>::default();
    match serde_json::to_writer(&mut buf, &value) {
        Ok(()) => reply(StatusCode::OK, buf.0),
        Err(_) => error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "response_too_large",
            "Response exceeds 32 MiB. Use session events or a smaller page.",
            false,
        ),
    }
}

fn unauthorized() -> HttpReply {
    error(
        StatusCode::UNAUTHORIZED,
        "unauthorized",
        "CLI authorization failed. Reload the desktop state file.",
        false,
    )
}

impl Service {
    fn authorized(&self, bearer: &[u8]) -> bool {
        let auth = self.auth.lock().unwrap();
        !auth.token.is_empty() && bool::from(auth.token.as_bytes().ct_eq(bearer))
    }

    async fn handle(self: Arc<Self>, req: Request<Incoming>) -> HttpReply {
        let (parts, body) = req.into_parts();
        if parts.headers.contains_key(header::ORIGIN) {
            return error(
                StatusCode::FORBIDDEN,
                "origin_forbidden",
                "Browser requests are not allowed.",
                false,
            );
        }
        let mut auth = parts.headers.get_all(header::AUTHORIZATION).iter();
        let Some(bearer) = auth
            .next()
            .and_then(|v| v.as_bytes().strip_prefix(b"Bearer "))
        else {
            return unauthorized();
        };
        if auth.next().is_some() || !self.authorized(bearer) {
            return unauthorized();
        }
        if parts.uri.path() != RPC_PATH || parts.uri.query().is_some() {
            return error(
                StatusCode::NOT_FOUND,
                "unknown_endpoint",
                "Expected /v1 without query parameters.",
                false,
            );
        }
        if parts.method != Method::POST {
            return error(
                StatusCode::METHOD_NOT_ALLOWED,
                "invalid_method",
                "Expected POST.",
                false,
            );
        }
        if !parts
            .headers
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| {
                v.split(';')
                    .next()
                    .unwrap_or("")
                    .trim()
                    .eq_ignore_ascii_case("application/json")
            })
        {
            return error(
                StatusCode::UNSUPPORTED_MEDIA_TYPE,
                "invalid_content_type",
                "Expected application/json.",
                false,
            );
        }
        let body = match timeout(IO_TIMEOUT, Limited::new(body, MAX_REQUEST_BYTES).collect()).await
        {
            Ok(Ok(bytes)) => bytes.to_bytes(),
            Ok(Err(_)) => {
                return error(
                    StatusCode::PAYLOAD_TOO_LARGE,
                    "request_too_large",
                    "Invalid or excessive request body (max 256 KiB).",
                    false,
                )
            }
            Err(_) => {
                return error(
                    StatusCode::REQUEST_TIMEOUT,
                    "request_timeout",
                    "Request timed out.",
                    true,
                )
            }
        };
        let Ok(request) = serde_json::from_slice::<RpcRequest>(&body) else {
            return error(
                StatusCode::BAD_REQUEST,
                "invalid_request",
                "Invalid JSON, method or arguments.",
                false,
            );
        };
        // A client cannot hold an authorized request open across a rotation.
        if !self.authorized(bearer) {
            return unauthorized();
        }
        let pool = match request {
            RpcRequest::Sync { .. } | RpcRequest::ImportDataset { .. } => &self.writes,
            _ => &self.reads,
        };
        let Ok(permit) = pool.clone().try_acquire_owned() else {
            return error(
                StatusCode::SERVICE_UNAVAILABLE,
                "busy",
                "CLI workers busy. Retry shortly.",
                true,
            );
        };
        let deadline = request.timeout();
        let work = tokio::task::spawn_blocking(move || {
            // A disconnected client cannot queue unlimited blocking work.
            let _permit = permit;
            self.dispatch(request)
        });
        match timeout(deadline, work).await {
            Ok(Ok(Ok(response))) => response,
            Ok(Ok(Err(e))) => operation_error(&e),
            Ok(Err(_)) => error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "internal_error",
                "CLI worker failed.",
                false,
            ),
            Err(_) => error(
                StatusCode::GATEWAY_TIMEOUT,
                "operation_timeout",
                "Operation timed out and may still complete.",
                false,
            ),
        }
    }

    fn dispatch(&self, request: RpcRequest) -> Result<HttpReply> {
        use RpcRequest::*;
        let reader = || Store::open_reader(&self.app.path);
        Ok(match request {
            Status => json(CliStatus {
                running: true,
                enabled: true,
                protocol_version: PROTOCOL_VERSION,
                endpoint: Some(self.auth.lock().unwrap().endpoint),
                error: None,
            }),
            Sync { force_full } => json(self.app.sync(force_full)),
            ListSessions { filter } => json(reader()?.list_sessions(&filter)?),
            ListProjects { filter } => {
                let projects = reader()?.list_projects(&filter)?;
                json(
                    projects
                        .into_iter()
                        .skip(filter.offset.unwrap_or(0) as usize)
                        .take(filter.limit.unwrap_or(100).min(1000) as usize)
                        .collect::<Vec<_>>(),
                )
            }
            SearchGlobal { query, filter } => json(reader()?.search_global(&query, &filter, None)?),
            GetSessionDetail { session_id } => {
                json(reader()?.get_session_detail(&session_id, &Engine)?)
            }
            GetSessionEvents {
                session_id,
                limit,
                offset,
            } => json(reader()?.get_session_events(&session_id, limit, offset)?),
            GetEventFullPayload {
                session_id,
                event_index,
            } => json(reader()?.get_event_full_payload(&session_id, event_index)?),
            GetLineageTree { session_id } => json(reader()?.get_lineage_tree(&session_id)?),
            GetRolloutAnalysis { session_id } => json(reader()?.get_rollout_analysis(&session_id)?),
            GetRolloutDigest { session_id } => {
                let insights = reader()?.get_rollout_analysis(&session_id)?.insights;
                json(RolloutDigest {
                    session_id,
                    digest: insights.digest,
                    speech: insights.speech,
                })
            }
            GetCohortAnalytics { filter } => json(reader()?.cohort(&filter, &Engine)?),
            ImportDataset {
                paths,
                dataset_name,
            } => {
                ensure!(
                    !paths.is_empty() && paths.len() <= 100,
                    "Expected 1 to 100 import paths"
                );
                for path in &paths {
                    local_path(path)?;
                }
                json(self.app.import(&paths, dataset_name.as_deref())?)
            }
            ExportDataset {
                session_ids,
                output_path,
                redact_secrets,
                force,
            } => {
                ensure!(
                    !session_ids.is_empty() && session_ids.len() <= MAX_EXPORT_IDS,
                    "Expected 1 to {MAX_EXPORT_IDS} export IDs"
                );
                let path = local_path(&output_path)?;
                json(self.app.export(&session_ids, path, redact_secrets, force)?)
            }
        })
    }
}

fn local_path(path: &str) -> Result<&Path> {
    let path = Path::new(path);
    ensure!(
        path.is_absolute(),
        "Expected an absolute desktop-local path"
    );
    #[cfg(windows)]
    {
        use std::path::{Component, Prefix};
        ensure!(
            matches!(path.components().next(), Some(Component::Prefix(p)) if matches!(p.kind(), Prefix::Disk(_) | Prefix::VerbatimDisk(_))),
            "Expected a local drive path"
        );
    }
    Ok(path)
}

#[cfg(test)]
#[path = "cli_bridge_tests.rs"]
mod tests;
