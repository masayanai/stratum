//! Loopback HTTP protocol. POST one tagged request to /v1. Success bodies are
//! the corresponding IPC values, errors are RpcError with a non-2xx status.
//! New optional fields may be added without changing the protocol version.
use crate::SessionFilter;
use serde::{Deserialize, Serialize};
use std::{net::SocketAddrV4, time::Duration};

pub const PROTOCOL_VERSION: u32 = 1;
pub const RPC_PATH: &str = "/v1";
pub const STATE_PATH: &str = "cli/auth.json";
pub const MAX_REQUEST_BYTES: usize = 256 * 1024;
pub const MAX_RESPONSE_BYTES: usize = 32 * 1024 * 1024;
pub const MAX_EXPORT_IDS: usize = 100;

/// Private discovery only. Never serialize this through Tauri or print it.
#[derive(Serialize, Deserialize)]
pub struct RuntimeState {
    pub protocol_version: u32,
    pub endpoint: SocketAddrV4,
    pub token: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CliStatus {
    pub enabled: bool,
    pub running: bool,
    pub protocol_version: u32,
    pub endpoint: Option<SocketAddrV4>,
    pub error: Option<String>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "method", rename_all = "snake_case")]
pub enum RpcRequest {
    Status,
    Sync {
        #[serde(default)]
        force_full: bool,
    },
    ListSessions {
        #[serde(default)]
        filter: SessionFilter,
    },
    ListProjects {
        #[serde(default)]
        filter: SessionFilter,
    },
    SearchGlobal {
        query: String,
        #[serde(default)]
        filter: SessionFilter,
    },
    GetSessionDetail {
        session_id: String,
    },
    GetSessionEvents {
        session_id: String,
        #[serde(default = "default_limit")]
        limit: u32,
        #[serde(default)]
        offset: u32,
    },
    GetEventFullPayload {
        session_id: String,
        event_index: u32,
    },
    GetLineageTree {
        session_id: String,
    },
    GetRolloutAnalysis {
        session_id: String,
    },
    GetRolloutDigest {
        session_id: String,
    },
    GetCohortAnalytics {
        #[serde(default)]
        filter: SessionFilter,
    },
    ImportDataset {
        paths: Vec<String>,
        dataset_name: Option<String>,
    },
    ExportDataset {
        session_ids: Vec<String>,
        output_path: String,
        #[serde(default = "redact_by_default")]
        redact_secrets: bool,
        #[serde(default)]
        force: bool,
    },
}

fn default_limit() -> u32 {
    100
}
fn redact_by_default() -> bool {
    true
}

impl RpcRequest {
    pub fn timeout(&self) -> Duration {
        match self {
            Self::Sync { .. } | Self::ImportDataset { .. } | Self::ExportDataset { .. } => {
                Duration::from_secs(600)
            }
            _ => Duration::from_secs(60),
        }
    }
}

#[derive(Debug, Serialize, Deserialize)]
pub struct RolloutDigest {
    pub session_id: String,
    pub digest: String,
    pub speech: String,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct RpcError {
    pub code: String,
    pub message: String,
    pub retryable: bool,
}

impl RpcError {
    pub fn new(code: &str, message: impl Into<String>, retryable: bool) -> Self {
        Self {
            code: code.into(),
            message: message.into(),
            retryable,
        }
    }
}
