use clap::{Args, Parser, Subcommand, ValueEnum};
use serde::de::{value::StrDeserializer, DeserializeOwned};
use std::path::{absolute, PathBuf};
use stratum_types::{
    bridge::*, HarnessKind, SessionFilter, SessionSort, SessionStatus, SourceKind,
};

#[derive(Clone, Copy, Debug, PartialEq, ValueEnum)]
pub enum Format {
    Json,
    Jsonl,
    Table,
}

#[derive(Parser)]
#[command(
    version,
    about = "Query the running Stratum desktop with CLI mode enabled",
    after_help = "Exit codes: 2 usage, 3 bridge unavailable, 4 authorization, 5 operation failed, 6 partial sync/import.\nJSON is the default for pipes. JSONL prints one row per list, search, project or event result."
)]
pub struct Cli {
    /// Private desktop discovery file
    #[arg(long, global = true, value_name = "PATH")]
    pub state: Option<PathBuf>,
    /// Output format (default table on a terminal, JSON otherwise)
    #[arg(long, global = true)]
    pub format: Option<Format>,
    #[command(subcommand)]
    pub command: Command,
}

#[derive(Subcommand)]
pub enum Command {
    /// Check the authenticated desktop connection
    Status,
    /// Discover and index local harness logs
    Sync {
        /// Reparse sources even if their cursors have not changed
        #[arg(long)]
        force_full: bool,
    },
    /// List sessions with a matching total
    List {
        #[command(flatten)]
        selection: Selection,
        #[command(flatten)]
        page: Page,
        /// started_at_ms, duration_ms, step_count, error_count, or title
        #[arg(long, visible_alias = "sort", value_parser = wire::<SessionSort>, default_value = "started_at_ms")]
        sort_by: SessionSort,
    },
    /// Group sessions by project (ignores the project predicate)
    Projects {
        #[command(flatten)]
        selection: Selection,
        #[command(flatten)]
        page: Page,
    },
    /// Search event text in relevance order (50 hits by default, max 500)
    Search {
        query: String,
        #[command(flatten)]
        filters: Filters,
        #[command(flatten)]
        page: Page,
    },
    /// Read a session or a page of event previews
    #[command(subcommand)]
    Session(Session),
    /// Read the full payload for a single event
    #[command(subcommand)]
    Event(Event),
    /// Show the connected session graph
    Lineage { session_id: String },
    /// Analyze a rollout using indexed insights
    #[command(subcommand)]
    Rollout(Rollout),
    /// Analyze a cohort across all matches (samples up to 1,000 profiles)
    #[command(visible_alias = "cohort")]
    Stats(Selection),
    /// Import desktop-local dataset files
    Import {
        #[arg(required = true)]
        paths: Vec<PathBuf>,
        #[arg(long)]
        dataset_name: Option<String>,
    },
    /// Export up to 100 sessions as redacted JSONL
    Export {
        #[arg(required = true)]
        session_ids: Vec<String>,
        #[arg(long, value_name = "PATH")]
        output: PathBuf,
        /// Disable additional export-time redaction
        #[arg(long)]
        no_redact: bool,
        /// Replace an existing output file
        #[arg(long)]
        force: bool,
    },
}

#[derive(Subcommand)]
pub enum Session {
    /// Full detail, including all event previews
    Show { session_id: String },
    /// Read ordered event previews and a matching total
    Events {
        session_id: String,
        #[command(flatten)]
        page: Page,
    },
}

#[derive(Subcommand)]
pub enum Event {
    Payload {
        session_id: String,
        event_index: u32,
    },
}

#[derive(Subcommand)]
pub enum Rollout {
    /// Summary, insights, peers and lineage without event previews
    Analyze { session_id: String },
    /// Narrative digest and speech text
    Digest { session_id: String },
}

#[derive(Args)]
pub struct Page {
    /// Rows per page (default 100, max 1,000 except search)
    #[arg(long, value_parser = clap::value_parser!(u32).range(1..=1000))]
    limit: Option<u32>,
    /// Skip this many rows
    #[arg(long)]
    offset: Option<u32>,
}

#[derive(Args)]
pub struct Selection {
    /// Filter by session metadata or event text
    #[arg(long)]
    query: Option<String>,
    #[command(flatten)]
    filters: Filters,
}

// Use the canonical serde names, including exceptions like "opencode".
fn wire<T: DeserializeOwned>(value: &str) -> Result<T, String> {
    T::deserialize(StrDeserializer::<serde::de::value::Error>::new(
        &value.replace('-', "_"),
    ))
    .map_err(|e| e.to_string())
}

#[derive(Args)]
pub struct Filters {
    /// Repeat or comma-separate codex, claude_code, opencode, pi, mini_swe_agent, deepseek_harness, grok, hf_dataset
    #[arg(long = "harness", visible_alias = "harnesses", value_delimiter = ',', value_parser = wire::<HarnessKind>)]
    harnesses: Vec<HarnessKind>,
    /// local or imported
    #[arg(long, value_parser = wire::<SourceKind>)]
    source_kind: Option<SourceKind>,
    #[arg(long)]
    dataset_name: Option<String>,
    #[arg(long)]
    model: Option<String>,
    /// Recorded working directory (empty for sessions without one)
    #[arg(long)]
    project: Option<String>,
    /// running, completed, failed, interrupted, or unknown
    #[arg(long, value_parser = wire::<SessionStatus>)]
    status: Option<SessionStatus>,
    #[arg(long)]
    only_roots: bool,
    #[arg(long, num_args = 0..=1, default_missing_value = "true", require_equals = true)]
    has_errors: Option<bool>,
    #[arg(long, num_args = 0..=1, default_missing_value = "true", require_equals = true)]
    has_subagents: Option<bool>,
}

impl Selection {
    fn filter(self, page: Option<Page>) -> SessionFilter {
        let f = self.filters;
        SessionFilter {
            query: self.query,
            harnesses: f.harnesses,
            source_kind: f.source_kind,
            dataset_name: f.dataset_name,
            model: f.model,
            project: f.project,
            status: f.status,
            only_roots: f.only_roots,
            has_errors: f.has_errors,
            has_subagents: f.has_subagents,
            limit: page.as_ref().and_then(|p| p.limit),
            offset: page.and_then(|p| p.offset),
            sort_by: SessionSort::default(),
        }
    }
}

// The desktop can have an entirely different working directory. Do not
// canonicalize the leaf, which would follow symlinks or require it to exist.
fn desktop_path(path: PathBuf) -> Result<String, RpcError> {
    let path = if let Ok(rest) = path.strip_prefix("~") {
        stratum_types::home_dir()
            .ok_or_else(|| RpcError::new("invalid_path", "Home directory unavailable.", false))?
            .join(rest)
    } else {
        path
    };
    absolute(path)
        .ok()
        .and_then(|p| p.into_os_string().into_string().ok())
        .ok_or_else(|| {
            RpcError::new(
                "invalid_path",
                "Expected a valid UTF-8 filesystem path.",
                false,
            )
        })
}

impl Command {
    pub fn request(self) -> Result<RpcRequest, RpcError> {
        Ok(match self {
            Self::Status => RpcRequest::Status,
            Self::Sync { force_full } => RpcRequest::Sync { force_full },
            Self::List {
                selection,
                page,
                sort_by,
            } => RpcRequest::ListSessions {
                filter: SessionFilter {
                    sort_by,
                    ..selection.filter(Some(page))
                },
            },
            Self::Projects { selection, page } => RpcRequest::ListProjects {
                filter: selection.filter(Some(page)),
            },
            Self::Search {
                query,
                filters,
                page,
            } => RpcRequest::SearchGlobal {
                query,
                filter: Selection {
                    query: None,
                    filters,
                }
                .filter(Some(page)),
            },
            Self::Session(Session::Show { session_id }) => {
                RpcRequest::GetSessionDetail { session_id }
            }
            Self::Session(Session::Events { session_id, page }) => RpcRequest::GetSessionEvents {
                session_id,
                limit: page.limit.unwrap_or(100),
                offset: page.offset.unwrap_or_default(),
            },
            Self::Event(Event::Payload {
                session_id,
                event_index,
            }) => RpcRequest::GetEventFullPayload {
                session_id,
                event_index,
            },
            Self::Lineage { session_id } => RpcRequest::GetLineageTree { session_id },
            Self::Rollout(Rollout::Analyze { session_id }) => {
                RpcRequest::GetRolloutAnalysis { session_id }
            }
            Self::Rollout(Rollout::Digest { session_id }) => {
                RpcRequest::GetRolloutDigest { session_id }
            }
            Self::Stats(selection) => RpcRequest::GetCohortAnalytics {
                filter: selection.filter(None),
            },
            Self::Import {
                paths,
                dataset_name,
            } => RpcRequest::ImportDataset {
                paths: paths
                    .into_iter()
                    .map(desktop_path)
                    .collect::<Result<_, _>>()?,
                dataset_name,
            },
            Self::Export {
                session_ids,
                output,
                no_redact,
                force,
            } => RpcRequest::ExportDataset {
                session_ids,
                output_path: desktop_path(output)?,
                redact_secrets: !no_redact,
                force,
            },
        })
    }
}
