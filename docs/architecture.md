# Stratum Architecture

**English** | [日本語](architecture.ja.md)

Stratum separates trajectory data contracts, format adapters, behavioral analytics, SQLite indexing, a command-line client, and the desktop shell into six Rust crates plus a React/TypeScript frontend (`ui/`). All parsing, indexing, and SQLite queries execute off the UI thread via Tauri blocking workers, with read requests running against isolated read-only WAL snapshots.

## Workspace Layout

```text
stratum/
├── crates/
│   ├── stratum-types/      # Shared trajectory model, IPC/analytics/ingest traits, path normalization, shell spawn parser
│   ├── stratum-adapters/   # 7 local harness adapters, Hugging Face dataset import/export, secret redaction
│   ├── stratum-analytics/  # Pure-Rust phases, anomalies, MinHash/TF-IDF similarity, PAM clustering, narrative digests
│   ├── stratum-core/       # SQLite WAL v14 store, trigram FTS5 search, bounded parallel sync, live watcher, lineage resolver
│   └── stratum-cli/        # Authenticated loopback RPC client with JSON/JSONL/table output
├── src-tauri/              # Tauri v2 desktop binary (13 async IPC commands, CLI bridge, window & event wiring)
├── ui/                     # React 19 + TypeScript + Vite frontend with @tanstack/react-virtual
└── fixtures/               # Deterministic test fixtures and bundled 10-trace SWE sample
```

### Crate Responsibilities

| Crate | Dependencies | Responsibility |
| --- | --- | --- |
| `stratum-types` | `serde`, `serde_json`, `anyhow`, `shell-words` | Canonical wire structs (`SessionSummary`, `TrajectoryEvent`, `LineageEdge`, `SessionFilter`, `SessionProfile`), `HarnessAdapter` and `Analytics` traits, cross-platform `home_dir`/`project_key`/`normalize_cwd`, and non-executing `SpawnHint::from_shell`. |
| `stratum-adapters` | `stratum-types`, `rusqlite`, `parquet`, `parquet-format-safe`, `zstd`, `flate2`, `regex`, `time`, `sha2`, `tempfile`, `libc` (Unix), `windows-sys` (Windows) | Auto-discovery and parsing for 7 local harnesses, bounded HF dataset import, private atomic export, bundled SWE sample (`include_bytes!`), v2 import identities, and pre-index/pre-export secret redaction. |
| `stratum-analytics` | `stratum-types` (pure `std`) | 7-phase cognitive classifier, 5 behavioral anomaly detectors, 64-permutation MinHash + sparse TF-IDF cosine engine, medoid clustering, and English digest/TTS generator. |
| `stratum-core` | `stratum-types`, `stratum-adapters`, `stratum-analytics`, `rusqlite` (bundled), `notify`, `regex`, `libc` (Unix), `winapi-util`/`windows-sys` (Windows) | Schema v14 migrations and legacy HF cleanup, private index files and instance locking, trigram FTS5 indexing with short-term fallback, bounded-memory parallel ingestion, OpenCode incremental DB sync, live filesystem watcher, lineage resolution, precomputed profile backfill, and query execution. |
| `stratum-cli` | `stratum-types`, `clap`, `serde`, `serde_json`, `dirs`, `ureq` | Argument validation, private discovery-state checks, authenticated loopback RPC, absolute desktop-local path conversion, JSON/JSONL/table rendering, and stable exit codes. |
| `src-tauri` (`stratum`) | All 4 library crates, `tauri` v2, `hyper`, `tokio`, `getrandom`, `subtle` | Desktop lifecycle, `AppState` (one serialized writer `Arc<Mutex<Store>>` + per-request `Store::open_reader`), 13 IPC handlers, the opt-in CLI bridge, and live `stratum://session-updated` emission. |

## SQLite WAL Schema (v14) and Query Engine

`stratum-core` stores the index in a single bundled SQLite 3.55.0 file. The migration test asserts that the SQLite runtime matches the bundled headers and is at least 3.54.0. Connections are configured with:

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
| `sessions` | Stores canonical JSON `summary` plus virtual generated columns (`source_path`, `started_at_ms`, `harness`, `status`, `parent_id`, `source_kind`, `dataset_name`, `model`, `directory`, `project_path`, `cwd`, `duration_ms`, `step_count`, `error_count`, `subagent_count`, `title`, `source_slashes`, `plain_source`, `rollout_path`) and covering indexes (`by_time`, `by_project`, `by_cohort`, `by_rollout`, etc.). |
| `events` | Ordered bounded previews (`PREVIEW_BYTES = 4096` UTF-8 bytes per text field) keyed by `(session_id, event_index)`. |
| `payloads` | Lazy full `EventFullPayload` rows (`output`, `diff`, `arguments`, `raw`) referenced via `events(pk) ON DELETE CASCADE`, fetched on demand by `get_event_full_payload`. |
| `edges` | Explicit native/fork lineage edges keyed by `(owner, parent_id, child_id)` so child logs can record links before their parent arrives. |
| `invocations` | Candidate subagent and headless shell calls (`parent_id`, `event_index`, `call_id`, `target`, `native`, `cwd`, `model`, `start_ms`, `end_ms`, `captured`, resolved `edge`). An `AFTER DELETE` trigger clears resolved edges when a child session is deleted. |
| `launchers` | Which harness or other script a shell script starts, learned from transcripts that write the script (`name`, `target`, `runs`), and which scripts a shell call runs (`event_index`, `runs`). `projects` lists the project directories that a script itself names. Only masked file names and directories are stored, never script text. |
| `printed` | Session IDs that a session with launches showed in a later result (`session_id`, `native_id`, `event_index`). Only the ID is kept. |
| `lineage` (VIEW) | `UNION ALL` of `edges` and resolved `invocations`. |
| `search` (FTS5) | `trigram remove_diacritics 1` full-text index over normalized bodies, including full stored text beyond event previews. Positive `rowid` values correspond to `events.pk`; negative `rowid` values (`-sessions.pk`) index session metadata (`id`, `title`, `cwd`, `model`, `dataset_name`). `AFTER DELETE` triggers clean up entries automatically. A run of NULs is stored as a space, because SQLite versions disagree about the text after one. Terms with fewer than three tokenizer-significant characters use `instr` substring predicates instead of FTS. |
| `session_analytics` | Precomputed `profile` (`SessionProfile`) and `insights` (`TrajectoryInsights`) keyed by `sessions(pk)`, with partial index `pending_profiles` (`WHERE profile IS NULL`) for incremental migration backfill. |
| `database_cursors` | Per-session `(updated_ms, fingerprint)` revision cursors keyed by `sessions(pk)` for incremental SQLite sources (`opencode.db`). |
| `masking` | Which revisions of the masking rules this index was opened with (`revision`). When the rules cover more, all local logs are reread once, whatever the schema version. Rows whose log no longer exists keep their old text. |
| `hf_redactions` | Schema v6 cleanup queue (`session_pk`, `old_id`, `new_id`). Every legacy destination is reserved during preflight. A nonempty queue blocks readers; each row disappears only after its cleaned session commits. |
| `search_repairs` | Which repairs of `search` this index has had (`revision`). See below. |

### In-Place Migrations (v0 to v14)

`Store::open` upgrades existing databases inside an `IMMEDIATE` transaction without re-scanning unaffected logs:

1. **v0 -> v1**: Adds virtual generated columns and covering indexes (`by_project`, `by_time`, `by_model`, `by_capture`, etc.) without rewriting `sessions` rowids or FTS entries.
2. **v1 -> v2**: Creates `session_analytics`, marks existing sessions pending, creates covering index `by_cohort`, and backfills the first bounded batch.
3. **v2 -> v3**: Normalizes Win32 verbatim prefixes (`\\?\`, `\\?\UNC\`) in `cwd` and adds `rollout_path` with `by_rollout`.
4. **v3 -> v4**: Fixes case-insensitive `//?/unc/` normalization in `rollout_path`, re-resolves pending UNC captures, creates `database_cursors`, and invalidates cached `opencode.db` source stamps (`modified_ns = -1`) so per-session cursors populate on the next sync.
5. **v4 -> v5**: Rebuilds `search` with the trigram tokenizer by copying the already-normalized bodies, including full text beyond stored previews. The migration preserves signed rowids and recreates both delete triggers after the table swap, inside the same transaction. It does not reparse source logs or run `VACUUM`.
6. **v5 -> v6**: Creates `hf_redactions` and preflights every imported legacy HF session before commit. `cleaned_native_id` derives each candidate destination from the original persisted key before any in-place scrubbing. Preflight then redacts the summary, reserves every old-to-new identity mapping, and rejects duplicate destinations and unrelated owners.
7. **v6 -> v7**: Adds `invocations.continues` and `invocations.uncounted`, and rereads all local logs once on the next sync, because the rules for what counts as a spawn changed. Sessions whose log files no longer exist keep their old rows.
8. **v7 -> v8**: Adds the `launchers` table and `invocations.wrapped`, `projects`, `task` and `pending`, and rereads all local logs once more. An index that skips v7 is still reread only once.
9. **v8 -> v9**: Adds `launchers.projects` and rereads all local logs once more to find the calls and scripts that start Grok. An index that skips v7 or v8 is still reread only once.
10. **v9 -> v10**: Rereads the Claude Code logs once, because token usage is now counted once per message. Sessions whose log files no longer exist keep their old totals.
11. **v10 -> v11**: Rereads the Codex logs once, to find failed commands and aborted turns that were not recorded before. Sessions whose log files no longer exist stay as they are.
12. **v11 -> v12**: Adds `printed`, the session IDs that a session with launches printed later, and rereads the logs of those sessions once. Sessions whose log files no longer exist stay as they are.
13. **v12 -> v13**: Lets `rollout_path` ignore the `.zst` ending of a compressed Codex log, so that a printed path still finds it, and rereads the Codex logs once for the commands that scripts run. Sessions whose log files no longer exist stay as they are.
14. **v13 -> v14**: Rereads the logs of sessions that mention the shared launcher of agent-harness once. The tables do not change.

Earlier builds of this fork used the numbers 5 and 6 for the changes that are now v7 and v8. From v5 on, each step therefore checks whether its result already exists in the index and not only the version number. An index from such a build gets trigram search and the Hugging Face cleanup, and keeps its launch data.

After the schema transaction commits, cleanup resumes in transactions of up to 16 sessions. Each rewrite loads the complete session, remaps old lineage keys, redacts summaries, events, lazy payloads and raw JSON, restores clipped text before scrubbing, then rebuilds bounded previews, FTS rows and cached analytics under the reserved v2 identity. Incoming and outgoing lineage references move with renamed IDs. Readers are refused until the queue is empty, so interrupted upgrades resume without exposing partially cleaned legacy data.

Whatever the schema version, the first launch also checks `search` once, before any log is reread. FTS5 deletes a row by tokenizing its stored body again. The bundled SQLite skips a NUL in a body, while older versions such as 3.46.1 stop at it, so an index with text after a NUL can be malformed to one of them, and a `rebuild` by the system `sqlite3` can break it for Stratum. The repair rebuilds a malformed index with the bundled SQLite and then replaces each run of stored NULs with a space. `search_repairs` records it, and readers are refused until then. Events and payloads keep their NULs.

### Private Index Files and Single-Instance Lifetime

The desktop calls `lock_index` before `Store::open` or CLI discovery restoration. On Unix, it creates or tightens the dedicated app directory to `0700`, requires current-user ownership, and requires the index, persistent `.lock`, and any `-wal`, `-shm`, or `-journal` sidecar to be a regular single-link `0600` file. It validates crash-remnant sidecars before SQLite recovery and opens SQLite with no-follow and no-create-fallback behavior. On Windows, it requires persistent ACLs, checks the current user's owner and DACL rules, and rejects reparse points and hard links.

The lock is acquired before any index access, remains held across `app.run` independently of CLI mode, and is never unlinked. A second desktop therefore fails before opening the store or changing CLI discovery state. Read-only connections use the same private-file checks; a writer performs any required legacy permission upgrade first.

### Multilingual Substring Search and Short-Term Fallback

`SearchTerms` rejects a query containing NUL and splits a query into at most 32 whitespace-separated literals. Every term must match the same indexed body. Terms with at least three characters after removing the combining marks ignored by the bundled tokenizer become quoted trigram FTS phrases; punctuation and FTS operators are escaped as literal text. Trigram matching is substring-based rather than token-prefix-based, so continuous Japanese and substrings inside English identifiers are searchable. Matching also benefits from SQLite trigram case folding and `remove_diacritics 1`.

Each shorter term adds an `instr` predicate, using `lower()` only when ASCII case folding is needed. The fallback performs literal matching without diacritic folding, so short NFD spellings remain distinct from precomposed text. Short-only global event searches therefore scan stored bodies and use `search.rowid` order rather than FTS relevance. Global event searches containing a trigram term retain FTS ranking and apply short-term predicates as additional filters.

Snippets use the first short term when present, or the FTS snippet otherwise, and can point into full stored tool output. They are capped at 512 characters. `search` holds no NUL, so SQLite text functions do not truncate them.

Session list, project, and cohort text filters search both event bodies and session metadata. Global event search restricts `search.rowid > 0`, so it does not return metadata-only matches.

## Bounded-Memory Parallel Ingestion and Live Watching

### File Sync Pipeline (`stratum-core/src/sync.rs`)

`discover_and_sync` coordinates adapters with strict concurrency and memory bounds:

- **Planning chunks**: Up to `MAX_FILES = 64` paths per chunk; file stamps are read outside the SQLite lock, then compared against `sources` under a brief lock to build self-contained `Plan` items.
- **Parallel parsing**: Up to `MAX_WORKERS = 8` scoped worker threads (bounded by `available_parallelism`) parse groups of up to `MAX_INPUT_BYTES = 16 MiB` of unread bytes outside the database lock.
- **Size limits**: A compressed Codex log that decodes to more than its limit is skipped, listed in `errors` and counted in `too_large`. The sync goes on with the other files. It has no cursor, so every full sync counts it again.
- **Isolated heavy waves**: Compressed logs (`.zstd`, `.zst`, `.gz`) and files exceeding 16 MiB run in single-file waves and commit before the next file is parsed, preventing decompressed multi-megabyte payloads from piling up in memory.
- **Short write transactions**: Commits batch up to `MAX_EVENTS = 5000` events or `WRITE_BUDGET = 30 ms` per transaction so UI readers and the live watcher are never starved. Each file and its cursor commit atomically; if a source file changes between parse and commit, the transaction rolls back, discards the stale file for the next sync, and retries surviving files cleanly.
- **Append-only JSONL cursors**: `Codex`, `ClaudeCode`, and `Pi` opt into `supports_append()`. `read_complete_lines` advances `next_offset` only past complete newline-terminated lines, preserving torn UTF-8 tails for the next pass. On append, `restore_context` recovers `turn_index` and pending tool names from SQLite. Only the Claude Code and Codex adapters read the earlier part of the file again, to find usage that was already counted and failed commands whose calls are still open.

### Parser Budgets, Regular-File Imports, and Timestamps

HF imports and Pi/DSH parsing bound decoded input, record and event counts, checked names and IDs, retained lazy payloads, and per-document/per-record JSON structure. HF import additionally bounds sessions, files, reported errors, and Parquet expansion; nested JSON-string redaction has its own depth and structural checks. The [Harnesses, Datasets, and Privacy](harnesses-and-datasets.md) limits table is the authoritative list of exact values and scopes. Resource exhaustion aborts the batch before the desktop upserts it. Ordinary per-record errors are reported without importing the invalid row; a document-level error discards that file's parsed prefix.

Dataset imports open the actual input with no-follow or reparse-point checks and verify a regular disk file with one link, rejecting symlinks, hard links, devices, pipes, and other special files. Windows imports additionally reject device namespaces, reserved device names, and alternate data streams.

HF, Pi, and DSH timestamp metadata accepts only the inclusive range `-8_640_000_000_000_000..=8_640_000_000_000_000` ms. Invalid event timestamps become absent; an invalid session start falls back to another valid timestamp or `0`, and invalid end timestamps produce no derived duration. Raw adapter metadata removes only out-of-range numeric fields at known timestamp keys, preserving valid ISO strings and similarly named user content. The UI also guards every `Date`/`Intl` conversion and displays an em dash for an invalid or out-of-range timestamp instead of throwing.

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

- Maps `.db-wal` change events to their companion `.db` path, and the removal of a `.jsonl` log to the `.jsonl.zst` file that replaces it.
- Batches bursts with a 150 ms window without waiting for an active writer to go idle.
- Every 2 seconds, probes root directory identity (`(dev, ino)` on Unix, `(volume_serial, file_index)` on Windows) to attach late-created or replaced directories, and checks the 64 most recently modified `sources` for file size or `.db-wal` mtime changes (catching deferred macOS FSEvents notifications).
- Validates every changed path back through `adapter.discover()` before syncing, then emits `stratum://session-updated` for each updated session ID.

## Cross-Harness Lineage Resolution

Stratum tracks three `Relation` types (`native_subagent`, `cross_harness_headless`, `fork`) without ever executing shell commands or reading referenced files.

1. **Native & Explicit Edges**: Adapters emit `parent_session_id` and explicit `LineageEdge` records (e.g., Codex `thread_spawn`/`forked_from_id`, Claude Code subagent transcripts, OpenCode `parent_id`/`fork_session_id`, Pi `parentSession`, DSH explicit `childSessionId`, Grok `subagents/*/meta.json` and the subagent ID in a spawn result).
2. **Shell Headless Spawn Detection (`stratum-types/src/spawn.rs`)**: Splits shell segments outside quotes, strips comments, here-documents, assignments and programs such as `env`, `timeout`, `nohup` and `nice`, unwraps `sh`/`bash`/`zsh -c`, tracks `cd` and `-C`/`--cd`/`--cwd`/`--dir`, normalizes Windows paths and `.exe` suffixes, and recognizes:
   - `codex exec`
   - `claude -p` / `claude --print`
   - `opencode run`
   - `pi -p` / `pi --print` / `pi --mode json`
   - `dsh --profile headless`
   - `grok -p` / `grok --single` / `grok --prompt-file` / `grok --prompt-json`

   Commands that only print help or a version are ignored. Session flags follow each CLI: `-s` names a session for `opencode run` but selects a sandbox for `codex exec`. For `grok`, `-s` names a new session.

   A launch can also be **wrapped**: passed as arguments to another command (`dispatch reviewer codex exec ...`), or made by a shell script that a transcript wrote with a here-document or a file-writing tool. A script may call one other script. Script files are never opened.

   The shared launcher of agent-harness counts as a wrapped launch too: `record_dispatch_grant.py` with `--cli codex` or `--cli grok` and `--launch`, in a command or a script, and its shell function `dispatch_worker ACTOR codex|grok BINARY ...`. A dry run, or a CLI that only a variable names, does not count. When a run ends, the launcher prints `child-session: {"harness": ..., "session_id": ..., "cwd": ...}`. This ID is used like any other printed ID, but takes precedence over other labels in the same output. In the output of a script call it also shows which harness that call starts, if nothing else does. Output with the reports of several children is not used this way, and a launch that names its harness ignores a report about another one. A later call that prints a report about a harness that the session did not launch is ignored too.
3. **Output Capture & Resolution (`stratum-core/src/lineage.rs`)**: Tool results for recorded invocations are scanned for `agent_id`, `session_id`/`thread_id`, and `rollout-*.jsonl` paths, which also match the log once it is compressed. Resolution runs bidirectionally on every commit batch in strict priority order:
   - **Exact match (`confidence = 1.0`)**: Captured ID or normalized path matches `native_id`, `source_path`, or `rollout_path` of a local session in the target harness. An ID that the command only printed cannot link a session that started more than 5 seconds before the call. A command that resumes a session (`codex exec resume`, `claude --resume`) can link an older one.
   - **Claude `fork-context-ref` (`confidence = 1.0`)**: Unique child session matching `parent_id` and the spawning `Agent`/`Task` message UUID.
   - **Heuristic match (`0.95` with matching model, `0.75` without)**: Local root session (`parent_id IS NULL`) of the target harness with identical normalized `cwd` and `started_at_ms` within `[start - 5s, end + 30s]`. Tied top scores are treated as ambiguous and left unresolved. If the result of the launch is an error, the child must have started while it ran, `[start, end]`. The same applies to the wrapped launches below.
   - **Codex task name (`confidence = 1.0`)**: The last part of a child's `agent_path` matches the `task_name` of its parent's latest earlier `spawn_agent` call.
   - **ID printed later (`confidence = 0.95`)**: A background launch returns before its child has an ID. If a later result of the same session shows exactly one labelled `session_id`, and that session started within `[start - 5s, end + 30s]` of the launch, the last launch before the start is linked. If a second session also launched and printed it, no link is made. A launch whose own result is an error does not count. Applies to direct and wrapped launches.
   - **Wrapped launch (`confidence = 0.6`)** (`stratum-core/src/wrappers.rs`): For children without a stronger link. The time window is the same, but instead of an identical `cwd`, the child must share a project directory (two levels below a home or mount directory) with the call's `cwd` or a path in its command. A project named inside a script counts too, if the same session wrote that script. If calls from more than one session qualify, no link is made. Otherwise the nearest earlier call is used. Each call links at most one child, and these links do not change `subagent_count`. A printed session ID raises the confidence to `1.0`.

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

`src-tauri/src/main.rs` exposes 13 async commands. Trajectory data commands use `tauri::async_runtime::spawn_blocking`; CLI status and control commands manage the bridge separately. Top-level invoke parameters use `camelCase`; nested payloads and enum variants use `snake_case`.

| Command | Mode | Description |
| --- | --- | --- |
| `get_cli_status` | Read | Reports the saved CLI preference, running endpoint, protocol version, and bridge error without exposing the token to the frontend. |
| `set_cli_enabled` | Write | Enables or disables the loopback bridge and persists the preference; enabling publishes fresh discovery state. |
| `rotate_cli_token` | Write | Atomically replaces the token and discovery state on the same running endpoint. |
| `discover_and_sync` | Write | Scans all 7 local adapters (`forceFull?`), resolves lineage, backfills pending analytics, emits `stratum://session-updated`. |
| `list_sessions` | Read | Paginated session list (`limit` default 100, max 1000) with FTS5, harness, source, dataset, model, project, status, root, error, and subagent filters. |
| `list_projects` | Read | Aggregates normalized `cwd` groups (`ProjectSummary[]`) applying all active filters except `project`. |
| `get_session_detail` | Read | Returns `summary`, bounded `events`, `lineage`, and `insights` (including top 5 similar sessions from 150 recent peers). |
| `get_event_full_payload` | Read | Lazy-loads nullable `output`, `diff`, `arguments`, and `raw` fields for a single `(sessionId, eventIndex)`. Missing full fields fall back to normalized preview values, and `raw` may contain the event preview. |
| `get_lineage_tree` | Read | Returns connected `LineageTree` (`root_session_id`, `sessions`, `edges`). |
| `search_global` | Read | Trigram FTS5 literal substring search across event bodies, with stored-body fallback for short terms (`limit` default 50, max 500), returning `SearchHit[]`. |
| `import_dataset` | Write | Parses local HF files (`.jsonl`, `.json`, `.jsonl.gz`, `.json.gz`, `.jsonl.zst`, `.json.zst`, `.parquet`) and upserts sessions atomically. |
| `export_dataset` | Read | Reconstructs full unclipped messages from lazy payloads and writes HF-compatible JSONL through the shared private atomic exporter. `redactSecrets` defaults to true and `force` to false; desktop replacement consent applies to one export attempt. |
| `get_cohort_analytics` | Read | Computes `CohortAnalytics` from precomputed `SessionProfile` rows and full-selection denominators. |

Events emitted or consumed:

- `stratum://session-updated` (`{ session_id: string }`): Emitted after source commits; the frontend throttles list/project reloads to 1,000 ms and active detail reloads to 250 ms.
- `tauri://drag-drop` (`{ paths: string[] }`): Opens the Import dialog pre-filled with dropped dataset paths.

## Local CLI RPC Bridge

`src-tauri/src/cli_bridge.rs` owns an opt-in HTTP/1.1 RPC service, while `crates/stratum-cli` is its only supported command-line client. The client and desktop share request and response types from [`stratum-types/src/bridge.rs`](../crates/stratum-types/src/bridge.rs). Only `RpcRequest` carries the `method` tag; response bodies use the corresponding IPC value or `RpcError`.

### Protocol, Authentication, and Limits

The service listens on an ephemeral port at literal `127.0.0.1`, never on a non-loopback interface. Clients send one JSON `RpcRequest` by `POST /v1` with no query string and an `Authorization: Bearer` header. Protocol version 1 is recorded in discovery state, and the CLI requires an exact version match. New optional fields can be added without changing the protocol version.

The desktop generates 32 operating-system random bytes and serializes the token as 64 hexadecimal characters. It compares bearer tokens in constant time and checks authorization again after reading the request body, before dispatch. Any `Origin` header is forbidden. Successful and error responses use JSON with `Cache-Control: no-store`; errors carry `code`, `message`, and `retryable`.

- Request bodies are limited to 256 KiB and responses to 32 MiB. HTTP headers use a 32 KiB buffer, and request header/body reads have a 10-second timeout. The overall connection deadline is 630 seconds.
- At most 32 connections are accepted into the connection set. Eight read workers and one synchronization/import worker are available; a saturated pool returns retryable `busy` instead of queueing unbounded work.
- Read operations have a 60-second deadline. Sync, import, and export have a 600-second deadline, and a timeout response warns that the blocking operation may still complete.
- The CLI disables proxies and redirects, validates a literal loopback address before constructing the URL, and never places the token in arguments, environment variables, or URLs.
- Operation errors expose only allowlisted validation messages or a generic failure, never raw request values or diagnostic chains. Messages longer than 256 bytes or containing non-printable/non-ASCII bytes become generic. Serialized error bodies are limited to 1 KiB, with a fixed fallback on overflow. Human CLI output escapes terminal and bidi controls, while JSON and JSONL preserve structured values.

### Discovery State and Lifecycle

The default discovery path is `io.github.masayanai.stratum/cli/auth.json` under the platform local-data directory. `RuntimeState` contains only `protocol_version`, `endpoint`, and `token`; it is never serialized through Tauri IPC or printed by the CLI. On Unix, the desktop requires a non-symlink `0700` directory and publishes state through a private temporary file and atomic replacement. The enabled preference is kept separately in `enabled.json`, protected as a single-link `0600` file and locked for the lifetime of the endpoint. Windows uses the current user's inherited LocalAppData ACL. A same-account process that can read these files can still use the token.

A pristine installation creates no CLI files. Enabling binds the listener and publishes a fresh token. If CLI access was saved as enabled, restarting binds a listener and publishes another fresh token. Rotation atomically replaces the state on the same endpoint. Disabling aborts the server and its connections, clears the in-memory token, and removes `auth.json`. Explicit exit handling and `Drop` both attempt this shutdown. Another desktop instance cannot replace or unlink live state while the preference lock is held.

### Event Pagination and Cached Rollout Analysis

The bridge adds `get_session_events` directly against `Store`, separately from the frontend's full `get_session_detail` response. It returns ordered bounded previews plus `total`, with default `limit = 100`, a maximum of 1,000, and a zero-based row offset. Offsets count rows rather than sparse event indices. Unknown sessions fail, while an empty page for a known session is valid. The CLI's `session events`, `list`, `projects`, and `search` commands expose their respective pagination behavior; JSONL emits rows without page totals.

`get_rollout_analysis` returns `RolloutAnalysis { summary, insights, lineage }` without event previews. `profile_insights` reads the transactionally cached `session_analytics` profile and insights when available, computes missing entries on demand during post-migration backfill, and derives similar-session peers from up to 150 recent profiles. `rollout digest` reuses those cached insights rather than reconstructing a trajectory.

Import accepts at most 100 absolute desktop-local paths, and export accepts at most 100 session IDs. Export redacts by default and shares the same private atomic implementation with Tauri IPC. An initially absent destination uses atomic no-clobber publication even when `force` is true. Replacement requires explicit force and a regular single-link destination whose identity still matches after staging; index and CLI-state paths remain protected. Forced rename has a residual destination-directory race because inode identity cannot be an atomic rename precondition on portable filesystems, so sensitive exports should use a private directory. See [CLI and AI-Agent Access](cli.md) for command and trust-boundary details.

See [`bridge.rs`](../crates/stratum-types/src/bridge.rs) for the loopback RPC contract and [`ipc.rs`](../crates/stratum-types/src/ipc.rs) for the corresponding IPC values.

## Schema v6 Multilingual Search Reference

The current reference figures come from a release-mode `search_bench` run at commit `524d19e` on Apple Silicon macOS. The synthetic index contains 2,000 sessions and 16,000 mixed Japanese, English, code, and tool-output events. Recorded ingestion was 908.2 ms. Indexed bodies occupied 23,707,720 bytes, FTS including content 50,704,384 bytes, and the complete database 108,478,464 bytes. Global search returned up to 50 hits; list queries included the full matching total and page.

| Query | Global median | List median |
| --- | ---: | ---: |
| `量子化` | 0.245 ms | 0.385 ms |
| `量子` | 4.839 ms | 38.553 ms |
| `量子化 検証` | 0.170 ms | 0.248 ms |
| `量子化 Rust` | 0.473 ms | 0.530 ms |
| `process_case` | 4.572 ms | 8.379 ms |
| `診断結果` | 1.186 ms | 0.113 ms |
| `診断` | 18.904 ms | 37.835 ms |
| `診` | 19.874 ms | 37.916 ms |

These are single-host synthetic schema-v6 measurements, not before/after comparisons or performance guarantees. They illustrate the intended trade-off: trigram queries use FTS, while short-only queries scan stored bodies. List queries also compute their full matching total.
