use crate::{EventFullPayload, HarnessKind, LineageEdge, SessionSummary, TrajectoryEvent};
use anyhow::Result;
use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
};

/// Maximum UTF-8 byte length of a text preview in the index.
pub const PREVIEW_BYTES: usize = 4096;

/// Copy at most one preview, including a UTF-8 ellipsis for truncated text.
pub fn preview(text: &str) -> String {
    if text.len() <= PREVIEW_BYTES {
        return text.to_owned();
    }
    let end = text.floor_char_boundary(PREVIEW_BYTES - '…'.len_utf8());
    let mut preview = String::with_capacity(PREVIEW_BYTES);
    preview.push_str(&text[..end]);
    preview.push('…');
    preview
}

/// Keep the full text in the payload and release the preview's excess capacity.
pub fn clip(value: &mut String) {
    if value.len() > PREVIEW_BYTES {
        *value = preview(value);
    }
}

/// Adapters must redact secrets before returning data, including raw payloads.
/// On append, return the cumulative summary and new events with absolute indices.
#[derive(Clone, Debug)]
pub struct ParsedSession {
    pub summary: SessionSummary,
    pub events: Vec<TrajectoryEvent>,
    pub payloads: Vec<EventFullPayload>,
    pub edges: Vec<LineageEdge>,
}

impl ParsedSession {
    pub fn new(summary: SessionSummary) -> Self {
        Self {
            summary,
            events: vec![],
            payloads: vec![],
            edges: vec![],
        }
    }
}

#[derive(Debug, Default)]
pub struct ParseBatch {
    pub sessions: Vec<ParsedSession>,
    /// Absolute byte after the last complete record, excluding a partial tail.
    pub next_offset: u64,
}

/// A compressed log that decodes to more than an adapter accepts. The index skips and
/// counts it, and keeps what it already holds of that session.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TooLarge {
    pub limit: u64,
}

impl std::fmt::Display for TooLarge {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "skipped, as it decodes to more than {} bytes",
            self.limit
        )
    }
}

impl std::error::Error for TooLarge {}

/// Per-session SQLite high-water mark and a key for tied or deleted rows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DatabaseCursor {
    pub updated_ms: i64,
    pub fingerprint: i64,
}

/// Read one consistent snapshot. Emit each changed session before decoding the
/// next one and return all live canonical IDs for deletion reconciliation.
pub type DatabaseReader = fn(
    &Path,
    &HashMap<String, DatabaseCursor>,
    &mut dyn FnMut(ParsedSession, DatabaseCursor) -> Result<()>,
) -> Result<HashSet<String>>;

pub trait HarnessAdapter: Send + Sync {
    fn harness(&self) -> HarnessKind;
    /// Only return known session data files. Never follow links to credentials.
    fn discover(&self) -> Result<Vec<PathBuf>>;
    /// Opt in for append-only logs. Non-seekable and snapshot formats restart at zero.
    fn supports_append(&self) -> bool {
        false
    }
    /// Databases have per-session cursors. Other files use the byte parser below.
    fn database_reader(&self, _path: &Path) -> Option<DatabaseReader> {
        None
    }
    fn parse(&self, path: &Path, offset: u64, previous: &[SessionSummary]) -> Result<ParseBatch>;
}
