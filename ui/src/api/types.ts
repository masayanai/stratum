// Mirrors crates/stratum-types. Values are snake_case; IPC argument names are camelCase.

export type HarnessKind =
  | "codex"
  | "claude_code"
  | "opencode"
  | "pi"
  | "mini_swe_agent"
  | "deepseek_harness"
  | "grok"
  | "hf_dataset";

export type SourceKind = "local" | "imported";
export type SessionStatus = "running" | "completed" | "failed" | "interrupted" | "unknown";
export type ToolCategory = "shell" | "file_read" | "file_edit" | "search" | "subagent" | "web" | "other";
export type CognitivePhase = "orient" | "hypothesize" | "plan" | "act" | "verify" | "backtrack" | "conclude";
export type Relation = "native_subagent" | "cross_harness_headless" | "fork";
export type SessionSort = "started_at_ms" | "duration_ms" | "step_count" | "error_count" | "title";

export interface TokenUsage {
  input_tokens: number;
  output_tokens: number;
  reasoning_tokens: number;
  cached_tokens: number;
  cost_usd: number | null;
}

export interface SessionSummary {
  id: string;
  native_id: string;
  harness: HarnessKind;
  source_kind: SourceKind;
  dataset_name: string | null;
  title: string;
  cwd: string | null;
  git_branch: string | null;
  model: string | null;
  provider: string | null;
  status: SessionStatus;
  started_at_ms: number;
  ended_at_ms: number | null;
  duration_ms: number | null;
  step_count: number;
  reasoning_step_count: number;
  tool_call_count: number;
  error_count: number;
  subagent_count: number;
  parent_session_id: string | null;
  token_usage: TokenUsage;
  reward: number | null;
  resolved: boolean | null;
  tags: string[];
  source_path: string;
}

export interface SpawnHint {
  harness: HarnessKind;
  native_id: string | null;
  cwd: string | null;
  model: string | null;
  prompt: string | null;
}

export interface LineageEdge {
  parent_session_id: string;
  parent_event_index: number;
  child_session_id: string;
  relation: Relation;
  confidence: number;
  evidence_reason: string;
}

export type EventKind =
  | { kind: "user_prompt"; content: string }
  | {
      kind: "reasoning";
      content: string;
      summary: string | null;
      phase: CognitivePhase | null;
      token_count: number | null;
    }
  | {
      kind: "tool_call";
      call_id: string;
      tool_name: string;
      category: ToolCategory;
      arguments_preview: string;
      command: string | null;
      target_path: string | null;
      spawn_hint: SpawnHint | null;
    }
  | {
      kind: "tool_result";
      call_id: string;
      tool_name: string;
      is_error: boolean;
      exit_code: number | null;
      output_preview: string;
      output_byte_len: number;
      has_more: boolean;
      diff_preview: string | null;
    }
  | { kind: "assistant_output"; content: string }
  | { kind: "subagent_spawn"; link: LineageEdge }
  | { kind: "system_or_state"; label: string; detail: string };

export type TrajectoryEvent = {
  id: string;
  index: number;
  turn_index: number;
  timestamp_ms: number | null;
  duration_ms: number | null;
} & EventKind;

export type EventOf<K extends EventKind["kind"]> = Extract<TrajectoryEvent, { kind: K }>;

export interface SessionFilter {
  query?: string;
  harnesses?: HarnessKind[];
  source_kind?: SourceKind;
  dataset_name?: string;
  model?: string;
  /** A `cwd` from `ProjectSummary`. Empty means sessions without a directory; null means all sessions. */
  project?: string | null;
  status?: SessionStatus;
  only_roots?: boolean;
  has_errors?: boolean;
  has_subagents?: boolean;
  limit?: number;
  offset?: number;
  sort_by?: SessionSort;
}

export interface SessionListResponse {
  sessions: SessionSummary[];
  total: number;
}

export interface ProjectSummary {
  /** Identifies the project; pass it back as `SessionFilter.project`. Empty when sessions have no directory. */
  cwd: string;
  name: string;
  /** The directory that contains it. */
  parent_hint: string | null;
  session_count: number;
  error_session_count: number;
  latest_started_at_ms: number;
}

export interface LineageGraph {
  root_session_id: string;
  sessions: SessionSummary[];
  edges: LineageEdge[];
}

export interface Anomaly {
  kind: string;
  event_index: number;
  description: string;
}

export interface TrajectoryInsights {
  /** Phase per event index, for reasoning events whose own `phase` is null. */
  phases: Record<string, CognitivePhase>;
  anomalies: Anomaly[];
  similar_sessions: { session_id: string; score: number }[];
  reasoning_ratio: number | null;
  digest: string;
  speech: string;
}

export interface SessionDetail {
  summary: SessionSummary;
  events: TrajectoryEvent[];
  lineage: LineageGraph;
  insights: TrajectoryInsights;
}

export interface EventFullPayload {
  session_id: string;
  event_index: number;
  output: string | null;
  diff: string | null;
  arguments: string | null;
  raw: unknown;
}

export interface SearchHit {
  session_id: string;
  event_index: number;
  title: string;
  harness: HarnessKind;
  snippet: string;
}

export interface SyncReport {
  scanned: number;
  updated: number;
  skipped: number;
  /** Compressed logs over the size limit. Each also has an entry in `errors`. */
  too_large: number;
  errors: string[];
}

export interface ImportReport {
  imported: number;
  dataset_name: string;
  errors: string[];
}

export interface ExportReport {
  exported: number;
  output_path: string;
}

export interface CohortAnalytics {
  session_count: number;
  model_counts: Record<string, number>;
  token_counts: number[];
  reasoning_ratios: number[];
  phase_counts: Record<string, number>;
  tool_errors: Record<string, number>;
  anomaly_counts: Record<string, number>;
  rewards: number[];
  pass_rate: number | null;
  clusters: { label: string; session_ids: string[] }[];
}

export interface CliStatus {
  /** The saved choice. */
  enabled: boolean;
  /** Whether connections are accepted now. */
  running: boolean;
  protocol_version: number;
  /** For the CLI, never for this UI, which only speaks IPC. */
  endpoint: string | null;
  /** Why the last change, or restoring the choice at launch, went wrong. */
  error: string | null;
}

/** One method per Tauri command, plus the live event subscription. */
export interface StratumApi {
  discoverAndSync(forceFull?: boolean): Promise<SyncReport>;
  listSessions(filter: SessionFilter): Promise<SessionListResponse>;
  /** Newest first. Ignores the filter's project, limit, offset and sort. */
  listProjects(filter?: SessionFilter | null): Promise<ProjectSummary[]>;
  getSessionDetail(sessionId: string): Promise<SessionDetail>;
  getEventFullPayload(sessionId: string, eventIndex: number): Promise<EventFullPayload>;
  getLineageTree(sessionId: string): Promise<LineageGraph>;
  searchGlobal(query: string, filter?: SessionFilter, limit?: number): Promise<SearchHit[]>;
  importDataset(paths: string[], datasetName?: string): Promise<ImportReport>;
  /** `force` replaces an existing file. Pass true only for a choice the user made for this export. */
  exportDataset(sessionIds: string[], outputPath: string, redactSecrets: boolean, force: boolean): Promise<ExportReport>;
  getCohortAnalytics(filter: SessionFilter): Promise<CohortAnalytics>;
  getCliStatus(): Promise<CliStatus>;
  /** A change that fails still resolves, with `error` set. Turning it on issues a new token. */
  setCliEnabled(enabled: boolean): Promise<CliStatus>;
  /** Replaces the token without closing the endpoint. */
  rotateCliToken(): Promise<CliStatus>;
  onSessionUpdated(handler: (sessionId: string) => void): () => void;
  /** Absolute paths of files dropped on the window. */
  onFilesDropped(handler: (paths: string[]) => void): () => void;
}
