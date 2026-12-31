//! Shared trajectory model. IPC arguments use Tauri's camelCase, values use snake_case.
mod analytics;
pub mod bridge;
mod ingest;
mod ipc;
mod paths;
mod spawn;
pub use paths::{home_dir, normalize_cwd, project_key};
pub use spawn::{is_script, is_uuid, project_root, Continues, ShellCommand, ShellLaunch};

pub use analytics::*;
pub use ingest::*;
pub use ipc::*;
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HarnessKind {
    Codex,
    ClaudeCode,
    #[serde(rename = "opencode")]
    OpenCode,
    Pi,
    MiniSweAgent,
    DeepseekHarness,
    Grok,
    HfDataset,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SourceKind {
    Local,
    Imported,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionStatus {
    Running,
    Completed,
    Failed,
    Interrupted,
    #[default]
    Unknown,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct TokenUsage {
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub reasoning_tokens: u64,
    pub cached_tokens: u64,
    pub cost_usd: Option<f64>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SessionSummary {
    pub id: String,
    pub native_id: String,
    pub harness: HarnessKind,
    pub source_kind: SourceKind,
    pub dataset_name: Option<String>,
    pub title: String,
    pub cwd: Option<String>,
    pub git_branch: Option<String>,
    pub model: Option<String>,
    pub provider: Option<String>,
    pub status: SessionStatus,
    pub started_at_ms: i64,
    pub ended_at_ms: Option<i64>,
    pub duration_ms: Option<i64>,
    pub step_count: u32,
    pub reasoning_step_count: u32,
    pub tool_call_count: u32,
    pub error_count: u32,
    pub subagent_count: u32,
    pub parent_session_id: Option<String>,
    pub token_usage: TokenUsage,
    pub reward: Option<f64>,
    pub resolved: Option<bool>,
    pub tags: Vec<String>,
    pub source_path: String,
}

impl SessionSummary {
    pub fn new(
        harness: HarnessKind,
        native_id: impl Into<String>,
        source_path: impl Into<String>,
    ) -> Self {
        let native_id = native_id.into();
        let prefix = match harness {
            HarnessKind::Codex => "codex",
            HarnessKind::ClaudeCode => "claude",
            HarnessKind::OpenCode => "opencode",
            HarnessKind::Pi => "pi",
            HarnessKind::MiniSweAgent => "mini_swe_agent",
            HarnessKind::DeepseekHarness => "dsh",
            HarnessKind::Grok => "grok",
            HarnessKind::HfDataset => "hf",
        };
        Self {
            id: format!("{prefix}:{native_id}"),
            title: native_id.clone(),
            native_id,
            harness,
            source_path: source_path.into(),
            source_kind: if harness == HarnessKind::HfDataset {
                SourceKind::Imported
            } else {
                SourceKind::Local
            },
            dataset_name: None,
            cwd: None,
            git_branch: None,
            model: None,
            provider: None,
            status: SessionStatus::Unknown,
            started_at_ms: 0,
            ended_at_ms: None,
            duration_ms: None,
            step_count: 0,
            reasoning_step_count: 0,
            tool_call_count: 0,
            error_count: 0,
            subagent_count: 0,
            parent_session_id: None,
            token_usage: TokenUsage::default(),
            reward: None,
            resolved: None,
            tags: Vec::new(),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolCategory {
    Shell,
    FileRead,
    FileEdit,
    Search,
    Subagent,
    Web,
    Other,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CognitivePhase {
    Orient,
    Hypothesize,
    Plan,
    Act,
    Verify,
    Backtrack,
    Conclude,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SpawnHint {
    pub harness: HarnessKind,
    pub native_id: Option<String>,
    pub cwd: Option<String>,
    pub model: Option<String>,
    pub prompt: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TrajectoryEvent {
    pub id: String,
    pub index: u32,
    pub turn_index: u32,
    pub timestamp_ms: Option<i64>,
    pub duration_ms: Option<i64>,
    #[serde(flatten)]
    pub kind: EventKind,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum EventKind {
    UserPrompt {
        content: String,
    },
    Reasoning {
        content: String,
        summary: Option<String>,
        phase: Option<CognitivePhase>,
        token_count: Option<u32>,
    },
    ToolCall {
        call_id: String,
        tool_name: String,
        category: ToolCategory,
        arguments_preview: String,
        command: Option<String>,
        target_path: Option<String>,
        #[serde(alias = "spawned_Eval_hint")]
        spawn_hint: Option<SpawnHint>,
    },
    ToolResult {
        call_id: String,
        tool_name: String,
        is_error: bool,
        exit_code: Option<i32>,
        output_preview: String,
        output_byte_len: usize,
        has_more: bool,
        diff_preview: Option<String>,
    },
    AssistantOutput {
        content: String,
    },
    SubagentSpawn {
        link: LineageEdge,
    },
    SystemOrState {
        label: String,
        detail: String,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Relation {
    NativeSubagent,
    CrossHarnessHeadless,
    Fork,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct LineageEdge {
    pub parent_session_id: String,
    pub parent_event_index: u32,
    pub child_session_id: String,
    pub relation: Relation,
    pub confidence: f32,
    pub evidence_reason: String,
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn wire_names_match_frontend() {
        let harnesses = [
            HarnessKind::Codex,
            HarnessKind::ClaudeCode,
            HarnessKind::OpenCode,
            HarnessKind::Pi,
            HarnessKind::MiniSweAgent,
            HarnessKind::DeepseekHarness,
            HarnessKind::Grok,
            HarnessKind::HfDataset,
        ];
        assert_eq!(
            serde_json::to_value(harnesses).unwrap(),
            json!([
                "codex",
                "claude_code",
                "opencode",
                "pi",
                "mini_swe_agent",
                "deepseek_harness",
                "grok",
                "hf_dataset"
            ])
        );
        let mut wire = json!({
            "id":"event-1", "index":1, "turn_index":0, "timestamp_ms":null, "duration_ms":null,
            "kind":"tool_call", "category":"file_edit", "tool_name":"edit", "call_id":"call-1",
            "arguments_preview":"{}", "command":null, "target_path":"README.md", "spawn_hint":null
        });
        let event = serde_json::from_value::<TrajectoryEvent>(wire.clone()).unwrap();
        assert_eq!(serde_json::to_value(&event).unwrap(), wire);
        wire["spawned_Eval_hint"] = wire.as_object_mut().unwrap().remove("spawn_hint").unwrap();
        assert_eq!(
            serde_json::from_value::<TrajectoryEvent>(wire).unwrap(),
            event
        );
        let filter = serde_json::from_value::<SessionFilter>(json!({})).unwrap();
        assert!(matches!(filter.sort_by, SessionSort::StartedAtMs));
    }
}
