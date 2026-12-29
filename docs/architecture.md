# Stratum Architecture

**English** | [日本語](architecture.ja.md)

Stratum separates trajectory data contracts, format adapters, behavioral analytics, SQLite indexing, and the desktop shell into five Rust crates plus a React/TypeScript frontend (`ui/`). All parsing, indexing, and SQLite queries execute off the UI thread via Tauri blocking workers, with read requests running against isolated read-only WAL snapshots.

## Workspace Layout

```text
stratum/
├── crates/
│   ├── stratum-types/      # Shared trajectory model, IPC/analytics/ingest traits, path normalization, shell spawn parser
│   ├── stratum-adapters/   # 6 local harness adapters, Hugging Face dataset import/export, secret redaction
│   ├── stratum-analytics/  # Pure-Rust phases, anomalies, MinHash/TF-IDF similarity, PAM clustering, narrative digests
│   └── stratum-core/       # SQLite WAL v6 store, FTS5 search, bounded parallel sync, live watcher, lineage resolver
├── src-tauri/              # Tauri v2 desktop binary (10 async IPC commands, window & event wiring)
├── ui/                     # React 19 + TypeScript + Vite frontend with @tanstack/react-virtual
└── fixtures/               # Deterministic test fixtures and bundled 10-trace SWE sample
```

### Crate Responsibilities

| Crate | Dependencies | Responsibility |
| --- | --- | --- |
| `stratum-types` | `serde`, `serde_json`, `anyhow`, `shell-words` | Canonical wire structs (`SessionSummary`, `TrajectoryEvent`, `LineageEdge`, `SessionFilter`, `SessionProfile`), `HarnessAdapter` and `Analytics` traits, cross-platform `home_dir`/`project_key`/`normalize_cwd`, and non-executing `SpawnHint::from_shell`. |
| `stratum-adapters` | `stratum-types`, `rusqlite`, `parquet`, `zstd`, `flate2`, `regex`, `time` | Auto-discovery and parsing for 6 local harnesses, HF dataset import/export, bundled SWE sample (`include_bytes!`), and pre-index/pre-export secret redaction. |
| `stratum-analytics` | `stratum-types` (pure `std`) | 7-phase cognitive classifier, 5 behavioral anomaly detectors, 64-permutation MinHash + sparse TF-IDF cosine engine, medoid clustering, and English digest/TTS generator. |
| `stratum-core` | `stratum-types`, `stratum-analytics`, `rusqlite` (bundled), `notify`, `regex`, `winapi-util` (Windows) | Schema v6 migrations, FTS5 indexing, bounded-memory parallel ingestion, OpenCode incremental DB sync, live filesystem watcher, lineage resolution, precomputed profile backfill, and query execution. |
| `src-tauri` (`stratum`) | All 4 library crates, `tauri` v2 | Desktop lifecycle, `AppState` (one serialized writer `Arc<Mutex<Store>>` + per-request `Store::open_reader`), 10 IPC handlers, and live `stratum://session-updated` emission. |

## SQLite WAL Schema (v6) and Query Engine

`stratum-core` stores the index in a single bundled SQLite file configured with:

- `PRAGMA foreign_keys = ON`
- `PRAGMA journal_mode = WAL`
- `PRAGMA synchronous = NORMAL`
- `PRAGMA temp_store = MEMORY`
- `busy_timeout = 5000 ms`

Connection memory is explicitly bounded so concurrent UI reads do not accumulate multi-hundred-megabyte page caches:

- **Writer connection** (`Store::open`): `cache_size = -16384` (16 MiB), `mmap_size = 16777216` (16 MiB).
- **Per-request reader connections** (`Store::open_reader`): `SQLITE_OPEN_READ_ONLY`, `BEGIN DEFERRED`, `cache_size = -4096` (4 MiB), `mmap_size = 4194304` (4 MiB). Each IPC read observes one consistent WAL snapshot and releases its mapping on drop.

### Tables and Views

| Object | Purpose |
| --- | --- |
| `sources` | File cursor table (`path`, `modified_ns`, `size`, `file_id`, `next_offset`). Uses Unix inode or Windows file index (`winapi-util`) to detect rotations and replacements. For `.db` sources, tracks `max(mtime(.db), mtime(.db-wal))`. |
| `sessions` | Stores canonical JSON `summary` plus virtual generated columns (`source_path`, `started_at_ms`, `harness`, `status`, `parent_id`, `source_kind`, `dataset_name`, `model`, `directory`, `project_path`, `cwd`, `duration_ms`, `step_count`, `error_count`, `subagent_count`, `title`, `source_slashes`, `rollout_path`) and covering indexes (`by_time`, `by_project`, `by_cohort`, `by_rollout`, etc.). |
| `events` | Ordered bounded previews (`PREVIEW_BYTES = 4096` UTF-8 bytes per text field) keyed by `(session_id, event_index)`. |
| `payloads` | Lazy full `EventFullPayload` rows (`output`, `diff`, `arguments`, `raw`) referenced via `events(pk) ON DELETE CASCADE`, fetched on demand by `get_event_full_payload`. |
| `edges` | Explicit native/fork lineage edges keyed by `(owner, parent_id, child_id)` so child logs can record links before their parent arrives. |
| `invocations` | Candidate subagent and headless shell calls (`parent_id`, `event_index`, `call_id`, `target`, `native`, `cwd`, `model`, `start_ms`, `end_ms`, `captured`, resolved `edge`). An `AFTER DELETE` trigger clears resolved edges when a child session is deleted. |
| `launchers` | Which harness or other script a shell script starts, learned from transcripts that write the script (`name`, `target`, `runs`), and which scripts a shell call runs (`event_index`, `runs`). Only masked file names are stored, never script text. |
| `lineage` (VIEW) | `UNION ALL` of `edges` and resolved `invocations`. |
| `search` (FTS5) | `unicode61` full-text index. Positive `rowid` values correspond to `events.pk`; negative `rowid` values (`-sessions.pk`) index session metadata (`id`, `title`, `cwd`, `model`, `dataset_name`). `AFTER DELETE` triggers clean up entries automatically. |
| `session_analytics` | Precomputed `profile` (`SessionProfile`) and `insights` (`TrajectoryInsights`) keyed by `sessions(pk)`, with partial index `pending_profiles` (`WHERE profile IS NULL`) for incremental migration backfill. |
| `database_cursors` | Per-session `(updated_ms, fingerprint)` revision cursors keyed by `sessions(pk)` for incremental SQLite sources (`opencode.db`). |

### In-Place Migrations (v0 to v6)

`Store::open` upgrades existing databases inside an `IMMEDIATE` transaction without re-scanning unaffected logs:

1. **v0 -> v1**: Adds virtual generated columns and covering indexes (`by_project`, `by_time`, `by_model`, `by_capture`, etc.) without rewriting `sessions` rowids or FTS entries.
2. **v1 -> v2**: Creates `session_analytics`, marks existing sessions pending, creates covering index `by_cohort`, and backfills the first bounded batch.
3. **v2 -> v3**: Normalizes Win32 verbatim prefixes (`\\?\`, `\\?\UNC\`) in `cwd` and adds `rollout_path` with `by_rollout`.
4. **v3 -> v4**: Fixes case-insensitive `//?/unc/` normalization in `rollout_path`, re-resolves pending UNC captures, creates `database_cursors`, and invalidates cached `opencode.db` source stamps (`modified_ns = -1`) so per-session cursors populate on the next sync.
5. **v4 -> v5**: Adds `invocations.continues` and `invocations.uncounted`, and rereads all local logs once on the next sync, because the rules for what counts as a spawn changed. Sessions whose log files no longer exist keep their old rows.
6. **v5 -> v6**: Adds the `launchers` table and `invocations.wrapped`, `projects`, `task` and `pending`, and rereads all local logs once more. An index that skips v5 is still reread only once.

## Bounded-Memory Parallel Ingestion and Live Watching

### File Sync Pipeline (`stratum-core/src/sync.rs`)

`discover_and_sync` coordinates adapters with strict concurrency and memory bounds:

- **Planning chunks**: Up to `MAX_FILES = 64` paths per chunk; file stamps are read outside the SQLite lock, then compared against `sources` under a brief lock to build self-contained `Plan` items.
- **Parallel parsing**: Up to `MAX_WORKERS = 8` scoped worker threads (bounded by `available_parallelism`) parse groups of up to `MAX_INPUT_BYTES = 16 MiB` of unread bytes outside the database lock.
- **Isolated heavy waves**: Compressed logs (`.zstd`, `.zst`, `.gz`) and files exceeding 16 MiB run in single-file waves and commit before the next file is parsed, preventing decompressed multi-megabyte payloads from piling up in memory.
- **Short write transactions**: Commits batch up to `MAX_EVENTS = 5000` events or `WRITE_BUDGET = 30 ms` per transaction so UI readers and the live watcher are never starved. Each file and its cursor commit atomically; if a source file changes between parse and commit, the transaction rolls back, discards the stale file for the next sync, and retries surviving files cleanly.
- **Append-only JSONL cursors**: `Codex`, `ClaudeCode`, and `Pi` opt into `supports_append()`. `read_complete_lines` advances `next_offset` only past complete newline-terminated lines, preserving torn UTF-8 tails for the next pass. On append, `restore_context` recovers `turn_index` and pending tool names from SQLite without rereading the file.

### Incremental OpenCode Database Sync

For `opencode.db`, `OpenCodeAdapter` supplies a `DatabaseReader` instead of a byte-offset parser:

1. Opens `opencode.db` with `SQLITE_OPEN_READ_ONLY | SQLITE_OPEN_NO_MUTEX`, sets `PRAGMA query_only = ON`, `cache_size = -4096`, `mmap_size = 0`, and pins one WAL snapshot with `BEGIN DEFERRED`.
2. Reads session headers from `session_v2` first and legacy `session` second (`session_v2` owns any overlapping session ID).
3. Computes a per-session `DatabaseCursor` (`updated_ms` plus a 64-bit hash fingerprint covering session metadata, schema version, native child count, and ordered message/part `(rowid, time_updated)` pairs) without decoding message JSON.
4. Skips unchanged sessions whose stored cursor in `database_cursors` matches.
5. For each changed session, decodes only that session's rows and commits the session, events, FTS entries, precomputed analytics, lineage resolution, and `database_cursors` row in one transaction before moving to the next session.
6. After a complete snapshot read, reconciles deleted sessions and writes the starting file stamp to `sources` (so concurrent WAL commits during sync are picked up by the next scan). A forced full sync (`forceFull: true`) ignores stored cursors.

### Live Watcher (`stratum-core/src/watch.rs`)

`watch_sessions` runs a `notify` v8 recursive watcher on a dedicated `stratum-watch` thread covering all adapter roots:

- Maps `.db-wal` change events to their companion `.db` path.
- Batches bursts with a 150 ms window without waiting for an active writer to go idle.
- Every 2 seconds, probes root directory identity (`(dev, ino)` on Unix, `(volume_serial, file_index)` on Windows) to attach late-created or replaced directories, and checks the 64 most recently modified `sources` for file size or `.db-wal` mtime changes (catching deferred macOS FSEvents notifications).
- Validates every changed path back through `adapter.discover()` before syncing, then emits `stratum://session-updated` for each updated session ID.

## Cross-Harness Lineage Resolution

Stratum tracks three `Relation` types (`native_subagent`, `cross_harness_headless`, `fork`) without ever executing shell commands or reading referenced files.

1. **Native & Explicit Edges**: Adapters emit `parent_session_id` and explicit `LineageEdge` records (e.g., Codex `thread_spawn`/`forked_from_id`, Claude Code subagent transcripts, OpenCode `parent_id`/`fork_session_id`, Pi `parentSession`, DSH explicit `childSessionId`).
2. **Shell Headless Spawn Detection (`stratum-types/src/spawn.rs`)**: Splits shell segments outside quotes, strips comments, here-documents, assignments and programs such as `env`, `timeout`, `nohup` and `nice`, unwraps `sh`/`bash`/`zsh -c`, tracks `cd` and `-C`/`--cd`/`--cwd`/`--dir`, normalizes Windows paths and `.exe` suffixes, and recognizes:
   - `codex exec`
   - `claude -p` / `claude --print`
   - `opencode run`
   - `pi -p` / `pi --print` / `pi --mode json`
   - `dsh --profile headless`

   Commands that only print help or a version are ignored. Session flags follow each CLI: `-s` names a session for `opencode run` but selects a sandbox for `codex exec`.

   A launch can also be **wrapped**: passed as arguments to another command (`dispatch reviewer codex exec ...`), or made by a shell script that a transcript wrote with a here-document or a file-writing tool. A script may call one other script. Script files are never opened.
3. **Output Capture & Resolution (`stratum-core/src/lineage.rs`)**: Tool results for recorded invocations are scanned for `agent_id`, `session_id`/`thread_id`, and `rollout-*.jsonl` paths. Resolution runs bidirectionally on every commit batch in strict priority order:
   - **Exact match (`confidence = 1.0`)**: Captured ID or normalized path matches `native_id`, `source_path`, or `rollout_path` of a local session in the target harness. An ID that the command only printed cannot link a session that started more than 5 seconds before the call. A command that resumes a session (`codex exec resume`, `claude --resume`) can link an older one.
   - **Claude `fork-context-ref` (`confidence = 1.0`)**: Unique child session matching `parent_id` and the spawning `Agent`/`Task` message UUID.
   - **Heuristic match (`0.95` with matching model, `0.75` without)**: Local root session (`parent_id IS NULL`) of the target harness with identical normalized `cwd` and `started_at_ms` within `[start - 5s, end + 30s]`. Tied top scores are treated as ambiguous and left unresolved.
   - **Codex task name (`confidence = 1.0`)**: The last part of a child's `agent_path` matches the `task_name` of its parent's latest earlier `spawn_agent` call.
   - **Wrapped launch (`confidence = 0.6`)** (`stratum-core/src/wrappers.rs`): For children without a stronger link. The time window is the same, but instead of an identical `cwd`, the child must share a project directory (two levels below a home or mount directory) with the call's `cwd` or a path in its command. If calls from more than one session qualify, no link is made. Otherwise the nearest earlier call is used. Each call links at most one child, and these links do not change `subagent_count`. A printed session ID raises the confidence to `1.0`.

`get_lineage_tree` traverses connected sessions via a recursive CTE (`UNION` deduplicates cycles) and selects the highest-confidence edge per `(parent_id, child_id)` pair.

## Precomputed Analytics and Cohort Engine

`stratum-analytics` is a pure-Rust engine (`std` + `stratum-types`) whose outputs are precomputed inside the indexing transaction and stored in `session_analytics`:

- **Cognitive Phases (`phases.rs`)**: Classifies each `Reasoning` event into `orient`, `hypothesize`, `plan`, `act`, `verify`, `backtrack`, or `conclude` using preceding/succeeding tool categories and error states, structured list detection, English and Japanese lexical cues (capped at weight 6.0), and sequential phase-transition coherence bonuses.
- **Behavioral Anomalies (`anomalies.rs`)**: Detects five deterministic warning kinds:
  - `repeated_shell_failure`: 3+ retries of the same failing shell command without intervening edits, or 3+ consecutive failing shell commands.
  - `edit_test_loop`: 3+ consecutive edit-then-failing-verification cycles without a passing check.
  - `exploration_stall`: 6+ consecutive read/search steps repeating the same target 3+ times, 10+ consecutive exploration steps, or 7+ exploration steps ending a finished session without action or final output.
  - `unverified_edit`: File edits in a finished session (or after final assistant output) with no subsequent test/build/check command.
  - `error_burst`: 3+ consecutive failures across distinct tools/categories, or 4+ failures inside a 6-action sliding window.
- **Similarity and Clustering (`clustering.rs`)**: Extracts a compact `SimilaritySignature` from titles, first 3 prompts (including English bigrams, ASCII 4-grams, and CJK 3-grams), tools, normalized command heads, touched filenames, behavioral step 2-grams/3-grams, phases, and anomalies.
  - Computes a **64-permutation MinHash** (`[[u64; 32]; 2]`) over all extracted features, and retains the top **96 log-scaled term weights** for sparse TF-IDF cosine similarity.
  - Combined similarity score: `0.85 * cosine + 0.15 * minhash_jaccard` (with a MinHash pre-gate `< 0.03` when clustering `> 250` sessions).
  - **Similar sessions**: Top 5 peers from the 150 most recent sessions with score `>= 0.10`.
  - **Cohort clustering**: Deterministic greedy centrality-seeded medoid selection (`CLUSTER_SIM_THRESHOLD = 0.20`, exact fixed-point integer centrality accounting) followed by 2-pass PAM medoid refinement, outlier detachment below `0.15`, truncation to `MAX_CLUSTERS = 12`, and human-readable unique cluster labeling.
- **Cohort Sampling Semantics (`query.rs`)**: `get_cohort_analytics` ignores pagination and sort order. When more than `COHORT_SAMPLE_LIMIT = 1_000` sessions match a filter, event distributions, anomalies, token distributions, and clusters use the 1,000 most recent profiles, while `session_count`, `model_counts`, `rewards`, and `pass_rate` stream across all matching sessions via the `by_cohort` covering index.
- **Backfill**: After upgrading an older index, `profiles::backfill` drains pending rows in restartable transactions of up to 64 sessions capped by the 30 ms write budget. Readers arriving before backfill completes compute missing profiles on the fly inside their WAL snapshot.

## Tauri IPC Layer

`src-tauri/src/main.rs` exposes 10 async commands backed by `tauri::async_runtime::spawn_blocking`. Top-level invoke parameters use `camelCase`; nested payloads and enum variants use `snake_case`.

| Command | Mode | Description |
| --- | --- | --- |
| `discover_and_sync` | Write | Scans all 6 local adapters (`forceFull?`), resolves lineage, backfills pending analytics, emits `stratum://session-updated`. |
| `list_sessions` | Read | Paginated session list (`limit` default 100, max 1000) with FTS5, harness, source, dataset, model, project, status, root, error, and subagent filters. |
| `list_projects` | Read | Aggregates normalized `cwd` groups (`ProjectSummary[]`) applying all active filters except `project`. |
| `get_session_detail` | Read | Returns `summary`, bounded `events`, `lineage`, and `insights` (including top 5 similar sessions from 150 recent peers). |
| `get_event_full_payload` | Read | Lazy-loads full `output`, `diff`, `arguments`, and `raw` JSON for a single `(sessionId, eventIndex)`. |
| `get_lineage_tree` | Read | Returns connected `LineageTree` (`root_session_id`, `sessions`, `edges`). |
| `search_global` | Read | FTS5 literal token-prefix search across event bodies (`limit` default 50, max 500) returning ranked `SearchHit[]`. |
| `import_dataset` | Write | Parses local HF files (`.jsonl`, `.json`, `.gz`, `.zst`, `.parquet`) and upserts sessions atomically. |
| `export_dataset` | Read | Reconstructs full unclipped messages from lazy payloads and writes HF-compatible JSONL (with optional secret and home-path redaction). |
| `get_cohort_analytics` | Read | Computes `CohortAnalytics` from precomputed `SessionProfile` rows and full-selection denominators. |

Events emitted or consumed:
- `stratum://session-updated` (`{ session_id: string }`): Emitted after source commits; the frontend throttles list/project reloads to 1,000 ms and active detail reloads to 250 ms.
- `tauri://drag-drop` (`{ paths: string[] }`): Opens the Import dialog pre-filled with dropped dataset paths.

See [crates/stratum-types/README.md](../crates/stratum-types/README.md) for the exact wire contract.

## Reference Performance Measurements

The following figures come from release-mode synthetic benchmarks (`crates/stratum-core/tests/perf_loop.rs` and `scale.rs`) measured on macOS (`aarch64-apple-darwin`, Apple M5, 10 logical CPUs, 32 GiB RAM). Each `perf_loop` cell ran in a fresh child process (median of 3 runs) measuring total CPU time (including worker threads) and peak RSS via `getrusage`. These are synthetic host-specific reference figures, not hard runtime guarantees.

| Benchmark Workload | Measured Time | Peak RSS |
| --- | ---: | ---: |
| 10 session detail queries (10,000-session / 105,000-event index, 150 peers each) | 17.9 ms CPU | 9.5 MiB |
| 1 cohort analytics query (10,000 total sessions, 1,000 clustered) | 19.7 ms CPU | 17.9 MiB |
| Sync 8 compressed DSH snapshots (64 MiB decoded output) | 418.4 ms CPU | 76.6 MiB |
| Sync 64 compressed DSH snapshots stress run (512 MiB decoded output) | 3,157.4 ms CPU | 76.8 MiB |
| 8 concurrent read-only WAL readers (96 MiB payload sweep each) | 166.0 ms CPU | 14.8 MiB |
| Index 14,336 synthetic sessions from 2,048 files (`scale.rs`, 32 commits) | 818.5 ms wall | — |
| Filtered `list_sessions` page / `list_projects` on 14,336-session index (`scale.rs`) | 0.18 ms / 0.77 ms median | — |
