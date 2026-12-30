# `stratum-types` Contracts

The Rust definitions in [lib.rs](src/lib.rs), [ipc.rs](src/ipc.rs), [analytics.rs](src/analytics.rs), [ingest.rs](src/ingest.rs), [paths.rs](src/paths.rs), and [spawn.rs](src/spawn.rs) define Stratum's shared trajectory model, wire format, cross-platform path normalization, and ingestion/analytics trait boundaries. The Tauri command handlers live in [src-tauri/src/main.rs](../../src-tauri/src/main.rs), and the TypeScript bindings live in [ui/src/api/tauri.ts](../../ui/src/api/tauri.ts) and [ui/src/api/types.ts](../../ui/src/api/types.ts).

## Tauri IPC Contract

Top-level `invoke` arguments use `camelCase` (Tauri default). All nested structs, object keys, and enum strings use `snake_case`. Optional response fields serialize as `null`. Each `TrajectoryEvent` flattens `EventKind` with a `kind` tag alongside variant fields. The `ToolCall` field is `spawn_hint` (deserialization also accepts the legacy alias `spawned_Eval_hint`).

| Command | Arguments | Result |
| --- | --- | --- |
| `discover_and_sync` | `forceFull?` | `SyncReport { scanned, updated, skipped, errors }` |
| `list_sessions` | `filter` | `SessionListResponse { sessions, total }` |
| `list_projects` | `filter?` | `ProjectSummary[]` |
| `get_session_detail` | `sessionId` | `SessionDetail { summary, events, lineage, insights }` |
| `get_event_full_payload` | `sessionId`, `eventIndex` | `EventFullPayload { session_id, event_index, output, diff, arguments, raw }` |
| `get_lineage_tree` | `sessionId` | `LineageTree { root_session_id, sessions, edges }` |
| `search_global` | `query`, `filter?`, `limit?` | `SearchHit[]` |
| `import_dataset` | `paths`, `datasetName?` | `ImportReport { imported, dataset_name, errors }` |
| `export_dataset` | `sessionIds`, `outputPath`, `redactSecrets?`, `force?` | `ExportReport { exported, output_path }` |
| `get_cohort_analytics` | `filter` | `CohortAnalytics` |

### Filtering, Pagination, and Sampling Semantics

- **`SessionFilter`** (`src/ipc.rs`): `{ query?, harnesses, source_kind?, dataset_name?, model?, project?, status?, only_roots, has_errors?, has_subagents?, limit?, offset?, sort_by }`. An empty filter selects all sessions.
  - `model` filters by trimmed model name.
  - `project` accepts a directory path normalized via `project_key` (matching `ProjectSummary.cwd`); an empty string `""` matches sessions without a working directory.
  - `list_projects` applies all active filter predicates except `project` and returns `ProjectSummary { cwd, name, parent_hint, session_count, error_session_count, latest_started_at_ms }`.
- **Pagination and sorting**: `list_sessions` defaults `limit` to `100` (max `1000`). Sort order (`SessionSort`) is descending for numeric fields (`started_at_ms`, `duration_ms`, `step_count`, `error_count`) and case-insensitive ascending for `title`.
- **Global search**: `search_global` uses the explicit `query` argument (not `filter.query`) and defaults `limit` to `50` (max `500`). It accepts at most 32 whitespace-separated literal terms, rejects a query containing NUL, and requires every term to match the same indexed body. Terms with at least three tokenizer-significant characters use trigram FTS5; shorter terms use stored-body substring scans. Search snippets are capped at 512 characters, with embedded NUL displayed as spaces.
- **Cohort and similarity bounds**: `get_cohort_analytics` ignores pagination and sort order. `session_count`, `model_counts`, `rewards`, and `pass_rate` cover all matching sessions. Event metrics, anomalies, token counts, and clusters sample up to `COHORT_SAMPLE_LIMIT` (`1_000`) most recent matches. `get_session_detail` compares against up to `150` recent peers and returns up to `5` `SimilarSession` entries.
- **Export safety**: `redactSecrets` and `force` are optional IPC arguments and default to `true` and `false`. The loopback `RpcRequest::ExportDataset` uses the equivalent snake-case fields `redact_secrets` and `force`, with the same defaults. Without `force`, export atomically publishes a private staged file with no-clobber semantics. With `force`, it may replace only the approved regular, single-link destination after rechecking its identity; protected index and CLI-state paths remain forbidden. Desktop overwrite consent applies to one export attempt. Forced replacement assumes a non-adversarial destination directory because portable filesystems cannot atomically condition rename on inode identity.
- **Live event**: `SESSION_UPDATED` (`"stratum://session-updated"`) carries `SessionUpdated { session_id }` after a source transaction commits.

## Adapter and Analytics Boundaries

- **`HarnessAdapter` (`src/ingest.rs`)**: Implemented in `stratum-adapters` and registered via `stratum_adapters::registry()`. Discovery must restrict itself to known session files and never follow symlinks or read credential files. Adapters must redact secrets in every field, including raw payloads and error messages, before returning data. Pi context edits are represented as `EventKind::SystemOrState` with `label: "context_edit"`.
- **Canonical IDs (`SessionSummary::new`)**: Supplies stable prefixes (`codex:`, `claude:`, `opencode:`, `pi:`, `mini_swe_agent:`, `dsh:`, `grok:`, `hf:`). Imported Hugging Face rows retain a readable `hf:<dataset>:<source>` ID only when both components and their combination pass redaction and delimiter checks. Other rows use stable SHA-256-based v2 pseudonyms (`hf:v2.<owner>.<identity>`, with a duplicate suffix when needed), so sensitive source strings are not exposed through IDs. Schema v6 cleanup applies the same policy to legacy imports. Each `ParsedSession` owns its summary, ordered events, optional `EventFullPayload` entries keyed by `(session_id, event_index)`, and explicit `LineageEdge` entries.
- **Append vs. Snapshot vs. Database readers**:
  - Snapshot parsers start at byte `0` (`supports_append() == false`).
  - Append-only JSONL parsers (`supports_append() == true`) receive the last committed byte offset and prior summaries, returning cumulative summary counts, new events with absolute indices, and `next_offset` immediately after the final complete newline-terminated record.
  - Incremental SQLite database sources provide a `DatabaseReader` (`database_reader(path)`) that reads a single WAL snapshot, emits only sessions whose `DatabaseCursor { updated_ms, fingerprint }` changed, and returns all live canonical IDs for deletion reconciliation.
- **Parser and input bounds**: HF imports, Pi/DSH parsing, and nested JSON-string redaction enforce resource budgets. Structural checks apply to HF documents/records, Pi/DSH records, and nested strings sanitized by any adapter, not only HF import. Dataset input handles must be regular, single-link files; final-component symlinks or reparse points, hard links, and special files are rejected, while ancestor symlinks are not categorically forbidden. See [Harnesses, Datasets, and Privacy](../../docs/harnesses-and-datasets.md) for the authoritative limits table, exact checked-name/ID scopes, and timestamp policy.
- **Bounded previews (`PREVIEW_BYTES = 4096`)**: Text fields in `events` are capped at `4096` UTF-8 bytes per field via `preview()` / `clip()`. Full tool outputs, diffs, arguments, and raw JSON live in `payloads` and are loaded on demand via `get_event_full_payload` or reconstructed during `export_dataset`.
- **`Analytics` (`src/analytics.rs`)**: Implemented by `stratum_analytics::Engine` (`supports_profiles() == true`). Precomputes `TrajectoryInsights` (with decimal event-index keys in `phases`) and compact `SessionProfile` (64-permutation MinHash + top 96 weighted terms) from bounded event previews; custom implementations without profile support continue to use `analyze`, `analyze_in_cohort`, and `cohort`.
- **Paths and shell spawn detection (`src/paths.rs`, `src/spawn.rs`)**: `home_dir`, `project_key`, and `normalize_cwd` handle Unix, Windows drive, Win32 verbatim (`\\?\`, `\\?\UNC\`), and UNC paths consistently across hosts. `SpawnHint::from_shell` parses shell command strings and argv arrays without executing commands.
