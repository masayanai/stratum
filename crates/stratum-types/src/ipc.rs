use crate::{
    HarnessKind, LineageEdge, SessionStatus, SessionSummary, SourceKind, TrajectoryEvent,
    TrajectoryInsights,
};
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionSort {
    #[default]
    StartedAtMs,
    DurationMs,
    StepCount,
    ErrorCount,
    Title,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct SessionFilter {
    pub query: Option<String>,
    pub harnesses: Vec<HarnessKind>,
    pub source_kind: Option<SourceKind>,
    pub dataset_name: Option<String>,
    pub model: Option<String>,
    /// Normalized directory key from list_projects. Empty means no directory.
    #[serde(default)]
    pub project: Option<String>,
    pub status: Option<SessionStatus>,
    pub only_roots: bool,
    pub has_errors: Option<bool>,
    pub has_subagents: Option<bool>,
    pub limit: Option<u32>,
    pub offset: Option<u32>,
    pub sort_by: SessionSort,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ProjectSummary {
    pub cwd: String,
    pub name: String,
    pub parent_hint: Option<String>,
    pub session_count: u32,
    pub error_session_count: u32,
    pub latest_started_at_ms: i64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SessionListResponse {
    pub sessions: Vec<SessionSummary>,
    pub total: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct LineageGraph {
    pub root_session_id: String,
    pub sessions: Vec<SessionSummary>,
    pub edges: Vec<LineageEdge>,
}
pub type LineageTree = LineageGraph;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SessionDetail {
    pub summary: SessionSummary,
    pub events: Vec<TrajectoryEvent>,
    pub lineage: LineageGraph,
    pub insights: TrajectoryInsights,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SessionEventPage {
    pub events: Vec<TrajectoryEvent>,
    pub total: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RolloutAnalysis {
    pub summary: SessionSummary,
    pub insights: TrajectoryInsights,
    pub lineage: LineageGraph,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct EventFullPayload {
    pub session_id: String,
    pub event_index: u32,
    pub output: Option<String>,
    pub diff: Option<String>,
    pub arguments: Option<String>,
    pub raw: Option<serde_json::Value>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SearchHit {
    pub session_id: String,
    pub event_index: u32,
    pub title: String,
    pub harness: HarnessKind,
    pub snippet: String,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct SyncReport {
    pub scanned: u32,
    pub updated: u32,
    pub skipped: u32,
    /// Compressed logs over the size limit. Each also has an entry in `errors`.
    #[serde(default)]
    pub too_large: u32,
    pub errors: Vec<String>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct ImportReport {
    pub imported: u32,
    pub dataset_name: String,
    pub errors: Vec<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ExportReport {
    pub exported: u32,
    pub output_path: String,
}

pub const SESSION_UPDATED: &str = "stratum://session-updated";
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SessionUpdated {
    pub session_id: String,
}
