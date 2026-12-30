mod args;
mod output;

use args::{Cli, Format};
use clap::Parser;
use std::{
    fs::OpenOptions,
    io::{self, IsTerminal, Read, Write},
    net::Ipv4Addr,
    path::{Path, PathBuf},
    process::ExitCode,
    time::Duration,
};
use stratum_types::bridge::*;

const UNAVAILABLE: u8 = 3;
const UNAUTHORIZED: u8 = 4;
const OPERATION_FAILED: u8 = 5;
const PARTIAL: u8 = 6;

fn exit_code(error: &RpcError) -> u8 {
    match error.code.as_str() {
        "bridge_unavailable" | "invalid_state" | "protocol_mismatch" => UNAVAILABLE,
        "unauthorized" | "origin_forbidden" => UNAUTHORIZED,
        _ => OPERATION_FAILED,
    }
}

fn unavailable() -> RpcError {
    RpcError::new("bridge_unavailable", "Cannot reach Stratum. Open the desktop app, enable CLI mode and check --state if you use a custom path.", true)
}

fn invalid_state() -> RpcError {
    RpcError::new(
        "invalid_state",
        "Invalid or insecure CLI state. Check --state or restart CLI mode in Stratum.",
        false,
    )
}

/// Must match `identifier` in `src-tauri/tauri.conf.json`.
const APP_ID: &str = "io.github.masayanai.stratum";

fn state_path(custom: Option<PathBuf>) -> Result<PathBuf, RpcError> {
    custom
        .or_else(|| dirs::data_local_dir().map(|dir| dir.join(APP_ID).join(STATE_PATH)))
        .ok_or_else(unavailable)
}

fn read_state(path: &Path) -> Result<RuntimeState, RpcError> {
    let metadata = path.symlink_metadata().map_err(|_| unavailable())?;
    if !metadata.is_file() {
        return Err(invalid_state());
    }
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW);
    }
    let file = options.open(path).map_err(|_| unavailable())?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if file.metadata().map_err(|_| unavailable())?.mode() & 0o077 != 0 {
            return Err(invalid_state());
        }
    }
    let mut bytes = Vec::new();
    file.take(4097)
        .read_to_end(&mut bytes)
        .map_err(|_| unavailable())?;
    if bytes.len() > 4096 {
        return Err(invalid_state());
    }
    let state: RuntimeState = serde_json::from_slice(&bytes).map_err(|_| invalid_state())?;
    if state.protocol_version != PROTOCOL_VERSION {
        return Err(RpcError::new(
            "protocol_mismatch",
            "Install matching versions of Stratum and stratum-cli.",
            false,
        ));
    }
    // Check the literal address before constructing a URL. No DNS, credentials
    // in a URL, proxy environment variables or redirects can reroute a token.
    if *state.endpoint.ip() != Ipv4Addr::LOCALHOST
        || state.endpoint.port() == 0
        || state.token.len() != 64
        || !state.token.bytes().all(|b| b.is_ascii_hexdigit())
    {
        return Err(invalid_state());
    }
    Ok(state)
}

fn call(state: RuntimeState, request: &RpcRequest) -> Result<Vec<u8>, RpcError> {
    let body = serde_json::to_vec(request)
        .map_err(|_| RpcError::new("invalid_request", "Unable to encode request.", false))?;
    if body.len() > MAX_REQUEST_BYTES {
        return Err(RpcError::new(
            "request_too_large",
            "Request exceeds 256 KiB.",
            false,
        ));
    }
    let agent = ureq::Agent::config_builder()
        .proxy(None)
        .max_redirects(0)
        .http_status_as_error(false)
        .timeout_connect(Some(Duration::from_secs(3)))
        .timeout_global(Some(request.timeout() + Duration::from_secs(5)))
        .build()
        .new_agent();
    let mut response = agent
        .post(format!("http://{}{RPC_PATH}", state.endpoint))
        .header("Authorization", format!("Bearer {}", state.token))
        .header("Content-Type", "application/json")
        .send(&body)
        .map_err(|e| match e {
            ureq::Error::Timeout(_) => RpcError::new(
                "operation_timeout",
                "Desktop request timed out and may still complete.",
                false,
            ),
            _ => unavailable(),
        })?;
    let status = response.status();
    let bytes = response
        .body_mut()
        .with_config()
        .limit(MAX_RESPONSE_BYTES as u64)
        .read_to_vec()
        .map_err(|_| {
            RpcError::new(
                "invalid_response",
                "Incomplete or oversized desktop response.",
                false,
            )
        })?;
    if status.is_success() {
        Ok(bytes)
    } else if status == 401 || status == 403 {
        Err(RpcError::new(
            "unauthorized",
            "CLI authorization failed. Check --state or rotate the token in Stratum.",
            false,
        ))
    } else {
        Err(serde_json::from_slice(&bytes).unwrap_or_else(|_| {
            RpcError::new(
                "invalid_response",
                format!("Unexpected desktop response ({status})."),
                false,
            )
        }))
    }
}

fn run(cli: Cli, format: Format) -> Result<u8, RpcError> {
    let request = cli.command.request()?;
    let state = read_state(&state_path(cli.state)?)?;
    let bytes = call(state, &request)?;
    let mut out = io::BufWriter::new(io::stdout().lock());
    output::render(&mut out, format, &request, &bytes)
        .and_then(|code| {
            out.flush()?;
            Ok(code)
        })
        .or_else(|error| match error.kind() {
            io::ErrorKind::BrokenPipe => Ok(0),
            io::ErrorKind::InvalidData => Err(RpcError::new(
                "invalid_response",
                "Malformed desktop response. Check the CLI version.",
                false,
            )),
            _ => Err(RpcError::new(
                "output_failed",
                "Could not write CLI output.",
                false,
            )),
        })
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    let format = cli.format.unwrap_or_else(|| {
        if io::stdout().is_terminal() {
            Format::Table
        } else {
            Format::Json
        }
    });
    match run(cli, format) {
        Ok(code) => ExitCode::from(code),
        Err(error) => {
            if format == Format::Table {
                eprintln!("stratum-cli: {}", output::text(&error.message));
            } else {
                eprintln!(
                    "{}",
                    serde_json::to_string(&error).expect("serializing error strings")
                );
            }
            ExitCode::from(exit_code(&error))
        }
    }
}

#[cfg(test)]
mod tests;
