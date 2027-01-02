# Harnesses, Datasets, and Privacy

**English** | [日本語](harnesses-and-datasets.ja.md)

Stratum discovers local session logs across seven AI coding-agent harnesses on macOS, Windows, and Linux, and imports or exports Hugging Face-compatible trajectory datasets. Every adapter filters out symlinks and credential files during discovery and redacts secrets before data enters the SQLite index or an exported file.

## Home Directory and Data Root Resolution

All adapters resolve user directories through `stratum_types::home_dir()` and `stratum_adapters::data_roots(name)`:

- **Home directory (`~`)**:
  - **macOS / Linux**: `$HOME` (if set and absolute), falling back to `%USERPROFILE%`, `%HOMEDRIVE%%HOMEPATH%`, and `std::env::home_dir()`.
  - **Windows**: `%USERPROFILE%` (if set and absolute), falling back to `%HOMEDRIVE%%HOMEPATH%`, `$HOME`, and `std::env::home_dir()`.
- **Shared data roots (`<data_dir>`)** used by OpenCode and mini-swe-agent:
  - **macOS / Linux**: `$XDG_DATA_HOME/<name>` (when `$XDG_DATA_HOME` is absolute) and `~/.local/share/<name>`.
  - **Windows**: `$XDG_DATA_HOME/<name>`, `%LOCALAPPDATA%\<name>`, `%APPDATA%\<name>` (each when absolute), and `%USERPROFILE%\.local\share\<name>`.
- **Working directory normalization (`project_key` / `normalize_cwd`)**: Recorded `cwd` values may originate on a different OS than the viewing host. Stratum converts backslashes to `/`, strips Win32 verbatim prefixes (`\\?\` and case-insensitive `\\?\UNC\`), preserves root slashes (`/` and `C:/`) and UNC server/share roots (`//server/share`), and trims trailing slashes.

## Local Harness Discovery and Parsing

| Harness | Canonical ID Prefix | macOS / Linux Paths | Windows Paths | Ingestion Mode |
| --- | --- | --- | --- | --- |
| **Codex** | `codex:` | `~/.codex/sessions/**/rollout-*.jsonl`<br>`~/.codex/archived_sessions/**/rollout-*.jsonl`<br>and both as `.jsonl.zst` | `%USERPROFILE%\.codex\sessions\**\rollout-*.jsonl`<br>`%USERPROFILE%\.codex\archived_sessions\**\rollout-*.jsonl`<br>and both as `.jsonl.zst` | Append-only JSONL, or a Zstd snapshot of it |
| **Claude Code** | `claude:` | `~/.claude/projects/<project>/*.jsonl`<br>`~/.claude/projects/<project>/<session>/subagents/agent-*.jsonl` | `%USERPROFILE%\.claude\projects\<project>\*.jsonl`<br>`%USERPROFILE%\.claude\projects\<project>\<session>\subagents\agent-*.jsonl` | Append-only JSONL |
| **OpenCode** | `opencode:` | `$XDG_DATA_HOME/opencode/opencode.db`<br>`~/.local/share/opencode/opencode.db`<br>`.../opencode/exports/**/*.json` | `%LOCALAPPDATA%\opencode\opencode.db`<br>`%APPDATA%\opencode\opencode.db`<br>`%USERPROFILE%\.local\share\opencode\opencode.db`<br>`...\opencode\exports\**\*.json` | Incremental SQLite WAL snapshot (`opencode.db`) + snapshot JSON (`exports`) |
| **Pi Coding Agent** | `pi:` | `~/.pi/agent/sessions/**/*.jsonl` | `%USERPROFILE%\.pi\agent\sessions\**\*.jsonl` | Append-only v3 JSONL |
| **mini-swe-agent** | `mini_swe_agent:` | `$XDG_DATA_HOME/mini-swe-agent/**/*.traj.json`<br>`~/.local/share/mini-swe-agent/**/*.traj.json`<br>`~/.mini-swe-agent/**/*.traj.json` | `%LOCALAPPDATA%\mini-swe-agent\**\*.traj.json`<br>`%APPDATA%\mini-swe-agent\**\*.traj.json`<br>`%USERPROFILE%\.local\share\mini-swe-agent\**\*.traj.json`<br>`%USERPROFILE%\.mini-swe-agent\**\*.traj.json` | Snapshot JSON |
| **DeepSeek Harness** | `dsh:` | `~/.dsh/sessions/**/session.v3.jsonl.zstd` | `%USERPROFILE%\.dsh\sessions\**\session.v3.jsonl.zstd` | Snapshot Zstd v3 JSONL |
| **Grok Build** | `grok:` | `~/.grok/sessions/<project>/<session>/updates.jsonl` | `%USERPROFILE%\.grok\sessions\<project>\<session>\updates.jsonl` | Append-only JSONL |
| **Grok Build 2** | `grok:` | `~/.grok/agent-host/sessions/<session>/session.sqlite` | `%USERPROFILE%\.grok\agent-host\sessions\<session>\session.sqlite` | One SQLite database per session |

Both initial discovery (`discover_and_sync`) and the live watcher (`watch_roots`) monitor the exact same directories.

### Adapter-Specific Details

1. **Codex (`crates/stratum-adapters/src/codex.rs`)**
   - Parses `session_meta`, `turn_context`, `response_item` (`message`, `reasoning`, `function_call`, `custom_tool_call`, `function_call_output`, `custom_tool_call_output`, `compaction`), `event_msg`, and `token_usage_record`.
   - Extracts `parent_session_id` from `source.subagent.thread_spawn.parent_thread_id`, `forked_from_id`, or `parent_thread_id`.
   - Removes `encrypted_content` and emits a compact `SystemOrState` marker for `compaction` items without indexing opaque blobs.
   - Extracts shell exit codes from structured `output.exit_code` or leading `Process exited with code` / `Exit code:` lines.
   - Reads commands from `item_completed` records. A command that is itself a call marks the result of that call as failed if it failed. A script run by the `exec` tool can start several commands, so each one becomes a `ToolCall` and a `ToolResult` of its own, named `exec_command`, with its command line, directory, start time and duration. The call of the script itself has the category `other`. The script normally returns the output too, so the result repeats it only if the command failed, may have started an agent, or printed a session ID. A declined command is no launch. Codex before 0.148 did not write these records.
   - Reads logs that Codex compressed to `rollout-*.jsonl.zst`. They are decoded as a stream in memory, and nothing is written below `~/.codex`. Masking is the same as for uncompressed logs. A log may decode to 100 times its compressed size, at least 1 MiB and at most 128 MiB. A larger one is skipped, counted as `too_large` in the sync report, and what the index already holds of that session stays. So does a session whose compressed log is damaged. A compressed log with a record over the JSON structure limit below is skipped and counted in the same way.
   - Codex replaces a log by its compressed form, and back when the session continues. The session keeps its ID and its links, and is indexed once. While both files exist, only the uncompressed one counts.
   - Emits a `SystemOrState` event with label `turn-aborted` for each `turn_aborted` record, except in history copied from a parent.

2. **Claude Code (`crates/stratum-adapters/src/claude_code.rs`)**
   - Restricts discovery strictly to two-level project transcripts (`<project>/*.jsonl`) and four-level subagent transcripts (`<project>/<session>/subagents/agent-*.jsonl`).
   - Allowlists only `user`, `assistant`, `fork-context-ref`, and `custom-title` rows; request blobs, routing credentials, session-owner rows, and attachments are never indexed.
   - For UUID-named transcripts, skips copied-history lines whose `sessionId` does not match the filename so resumed or forked logs never overwrite the original session.
   - Links subagents via `agentId`, `parentSessionId`, `toolUseResult.agentId`, and `fork-context-ref` (`parentLastUuid` matched to the spawning `Agent`/`Task` message UUID).
   - Counts input, output and cached tokens once per message ID. Claude logs one row per content block, and each repeats the usage of the whole message. Copied rows that carry another session's ID are skipped. A message that is in the logs of several sessions counts once in each.

3. **OpenCode (`crates/stratum-adapters/src/opencode.rs`)**
   - Opens `opencode.db` read-only with `PRAGMA query_only = ON`, a 4 MiB page cache, and `mmap_size = 0`, pinning one WAL snapshot per sync.
   - Supports both `session_v2`/`session_message`/`session_part` and legacy `session`/`message`/`part` tables. When a session ID appears in both schemas, `session_v2` takes precedence and legacy rows are ignored.
   - Uses per-session `DatabaseCursor` rows (`updated_ms` + fingerprint of session metadata, schema version, native child count, and ordered message/part row IDs and update timestamps) so only modified sessions are decoded and rewritten.
   - Emits `NativeSubagent` edges for `parent_id` and `Fork` edges (with `fork_boundary` event index) for `fork_session_id`. Also parses JSON session exports in the sibling `exports/` directory.

4. **Pi Coding Agent (`crates/stratum-adapters/src/pi.rs`)**
   - Parses version 3 session JSONL (`type: "session"`, `version: 3`), deriving native IDs from the header (`sessionId` / `id`) or filename stem after `_`.
   - Maps `message` (`user`, `system`, `assistant` blocks `thinking`/`text`/`toolCall`, `toolResult`), `model_change`, `thinking_level_change`, `compaction`, `branch_summary`, `context_edit` (recorded as `SystemOrState` with label `context_edit`), `session_info` (title), and `parentSession` lineage.

5. **mini-swe-agent (`crates/stratum-adapters/src/mini_swe.rs`)**
   - Supports legacy v1 trajectories (extracts `THOUGHT:` text and ```` ```bash ```` fenced commands from assistant messages and pairs subsequent `user` observation turns as `ToolResult` events) as well as v2 / `mini-swe-agent-1.1` trajectories (native `tool_calls`, `reasoning_content`/`thinking`, token usage, `instance_cost`, `resolved`, `reward`, and `exit_status`).
   - Validates `trajectory_format` when present (`mini-swe-agent-*`).

6. **DeepSeek Harness (`crates/stratum-adapters/src/dsh.rs`)**
   - Streams Zstandard-compressed v3 JSONL (`session.v3.jsonl.zstd`), tolerating multiline JSON objects, concatenated zstd frames without intervening newlines, and incomplete trailing frames from active writers.
   - Maps `user/message`, `system/message`, `assistant/message` (including `reasoning-chunks`, `text-chunks`, and `tool-call-chunks`), `tool/call`, `tool/result`, `session/title`, `model/selection`, `session/end`, `session/error`, and approval/retry/inbox state events.
   - Emits exact `SubagentSpawn` edges when a delegation call or its result contains an explicit `childSessionId` (without misclassifying foreign shell calls such as `claude -p` or `codex exec` as DSH children).

7. **Grok Build (`crates/stratum-adapters/src/grok.rs`)**
   - Opens only three kinds of files: `updates.jsonl`, `summary.json` and `subagents/<child>/meta.json`. The system prompt, prompt context, chat history and event log in the same directory are never opened, and neither is anything outside `sessions/`, except the databases described below.
   - Keeps only user, thought and message chunks, tool calls and their final results, the end of a turn and a marker for compaction. Hook records and unknown record types are dropped, and so are `<system-reminder>` blocks in front of a prompt.
   - Takes the working directory, model, title, session kind, branch and creation time from `summary.json`, and only the parent and child session IDs from `meta.json`.
   - Skips records longer than 16 MiB, and refuses a path if any directory below `~/.grok` is a symbolic link.
   - Grok 2 (`grok/agent_host.rs`) writes to `agent-host/` instead. Only `agent-host/sessions/<session>/session.sqlite` is opened there: no sockets, locks, settings, model caches, daemon logs, transcripts, terminal output or other files, and no shared database.
   - Opens the database as an immutable file, without locks and without touching its `-wal` and `-shm` files. While the `-wal` file holds unmerged changes, the session is skipped and keeps its previous rows, so a running session can appear late. A session with unreadable records is reported as an error and also keeps its previous rows.
   - Keeps prompts, answers, thoughts, tool calls and their results, the end of a turn and its token usage. The system prompt, project instructions, encrypted reasoning, file checkpoints and replay events are dropped. These databases do not name a parent session.

## Hugging Face Dataset Import and Export

### Supported Import Formats

`import_dataset` (`crates/stratum-adapters/src/hf_dataset.rs`) accepts local files via drag-and-drop or newline-separated paths in the Import dialog:

- **Extensions**: `.jsonl`, `.json`, `.jsonl.gz`, `.json.gz`, `.jsonl.zst`, `.json.zst`, and `.parquet` (Snappy and Zstd compression supported).
- **Bundled sample**: Clicking **Use sample dataset** in the Import dialog loads `fixtures/hf/sample_swe_traces.jsonl` (10 SWE traces: 6 resolved, 4 unresolved, with diffs, tool errors, and subagent calls), embedded directly into the desktop binary via `include_bytes!` so it works without a repository checkout.
- **Leading `~` expansion**: A leading `~/` expands using `stratum_types::home_dir()`. Symlinks and sensitive paths are rejected.

### Accepted Row Schemas

Each row (JSONL line, JSON array element, single JSON object, or Parquet row) must contain one of the following sequence fields (either as a JSON array or a JSON-encoded string containing an array):

- `messages` (OpenAI / Anthropic chat format)
- `conversations` (ShareGPT / Hermes format)
- `history` (SWE-agent history format)
- `trajectory` (SWE / RL trajectory format)

Role and content normalization covers:
- **Roles** (`role`, `from`, or `type`): `human` -> `user`; `gpt`/`bot`/`model` -> `assistant`; `thought`/`thinking` -> `reasoning`; `function`/`function_call`/`tool_use`/`toolCall`/`action` -> `ToolCall`; `observation`/`tool_result`/`toolResult` -> `ToolResult`.
- **Reasoning fields**: `reasoning_content`, `thinking`, `thought`, or content blocks with `type: "thinking" | "reasoning"`.
- **Tool calls**: `tool_calls[]`, `function_call`, content blocks with `type: "tool_call" | "tool_use" | "toolCall" | "function_call"`, JSON-encoded ShareGPT `value`, and SWE `action` strings (normalized as `Bash` with `{"command": ...}`).
- **Session metadata**: `instance_id` / `session_id` / `id`, `model`, `reward` or `score`, `resolved` or `/info/resolved`, `repo` and `split` tags, `started_at_ms`/`timestamp_ms`/`timestamp`, and `token_usage`/`usage` (including `output_tokens_details.reasoning_tokens`, `prompt_tokens_details.cached_tokens`, `cost.total`, and `/info/model_stats/instance_cost`). Identity derivation follows the v2 policy below rather than always concatenating raw fields.

### Import Identity and Legacy Cleanup

Stratum sanitizes each row before deriving display fields. A readable native ID such as `bench:42` is retained only when the dataset and source are nonempty, contain neither `:` nor `%`, require no redaction individually or after concatenation, and contain no literal `[REDACTED]`. Its canonical session ID is then `hf:bench:42`.

All other inputs use `v2.<dataset-owner>.<record-identity>` native IDs, producing canonical IDs such as `hf:v2.<64 hex>.<64 hex>`. Length-framed SHA-256 inputs distinguish dataset/source/attempt/row domains without placing sensitive source text in the ID. Rows with both an instance and attempt hash both fields; rows without either use the file stem and row number. Repeated identities receive `.duplicate-N`. An arbitrary string beginning with `hf:` is not treated as an instruction to rekey a row.

Reimporting Stratum's own v2 export preserves a pseudonym only when the row still has the matching exported `session_id`, `instance_id`, `harness`, and `dataset_name` fields, and the import recreates the same dataset owner. Normally, this requires the dataset name used for the original import. If the filename-derived default differs, specify that name explicitly, for example `stratum-cli import ./exports/trajectories.jsonl --dataset-name bench`. A different dataset name creates a different owner and therefore a new pseudonym. When the original name was itself redacted for display, recreating its owner requires the original unredacted name; the displayed masked label is not necessarily sufficient.

Schema v6 applies the same redaction and identity policy to previously indexed HF imports. Migration preflights and reserves every destination atomically. Cleanup then processes up to 16 sessions per transaction and resumes after interruption, rebuilding summaries, clipped previews, lazy payloads, raw JSON, FTS entries, analytics, and lineage references. Readers and CLI RPC remain blocked until the queue is empty. Safe readable IDs are preserved; sensitive or ambiguous legacy IDs become stable v2 pseudonyms.

### Parser Budgets and Regular-File Rules

This table is the authoritative list of parser resource limits. Shared limits apply across one HF import (all files), or to one Pi/DSH parse, except where the scope column says otherwise.

| Resource | Scope | Limit |
| --- | --- | ---: |
| Decoded input | Per HF import or Pi/DSH parse | 128 MiB |
| Decoded record | Per checked HF, Pi, or DSH record | 16 MiB |
| Records | Per HF import or Pi/DSH parse | 250,000 |
| Events | Per HF import or Pi/DSH parse; Pi append parsing includes previously accumulated steps | 150,000 |
| Checked names and IDs | HF dataset names, native IDs, tool-call IDs and tool names; Pi/DSH session IDs; DSH tool and model names | 1,024 bytes per checked value |
| HF input `instance_id` | Per HF input value | 1,024 bytes |
| HF input `session_id` / `id` | Per HF input value | 1,027 bytes |
| Estimated retained lazy payloads | Per HF import or Pi/DSH parse | 384 MiB |
| JSON structure | Per checked HF document/record, Pi/DSH record, or nested JSON string | 2,000,000 weighted structural units before value-tree allocation |
| Nested JSON-string decoding depth | Per string sanitized during redaction | 128 |
| Sessions | Per HF import | 50,000 |
| Files | Per HF import through the adapter API | 1,024 (CLI bridge: 100) |
| Reported errors | Per HF import | 100, each redacted and preview-bounded |
| Values | Per Parquet column | 2,000,000 |

The 1,024-byte limit applies only to the checked fields listed above, not to every identifier or string. For each checked JSON input, structural accounting charges 12 units for `{` and 1 unit for `[` or `,`; quoted content does not consume this budget. Parquet also charges declared uncompressed column sizes and materialized JSON row bytes against the decoded budget. Resource exhaustion aborts the import before the desktop upserts a partial batch. A document-level syntax error discards that file's parsed prefix while preserving other valid imports in the report.

Before materializing complete rows, Parquet import preflights page headers, dictionary references, delta lengths, decimal JSON sizes, and nested JSON costs against the existing 16 MiB per-record and 128 MiB decoded-input budgets. Decimal sizing is exact through 512 significant bytes; larger values use a conservative upper bound that may overcount one digit near powers of ten. Raw Snappy page buffers remain bounded by the decoded-input budget.

Import opens the dataset's final component without following a symlink or reparse point and verifies from the opened handle that it is a regular disk file with exactly one link. Final-component symlinks, hard links, directories, devices, pipes, and other special files are refused. Ancestor symlinks are not categorically rejected. Windows also requires local drive paths and rejects reserved device names, device namespaces, alternate data streams, and trailing spaces or dots in path components.

### Timestamp Handling

HF, Pi, and DSH metadata accepts timestamps in the inclusive range `-8_640_000_000_000_000..=8_640_000_000_000_000` milliseconds. For HF input, `timestamp` values with absolute magnitude below `100_000_000_000` are interpreted as seconds and converted with checked multiplication; explicit `started_at_ms` and `timestamp_ms` values remain milliseconds. Out-of-range event timestamps become absent. An invalid session start uses the earliest valid event timestamp or `0`; an invalid end produces no derived duration.

Raw payloads remove only out-of-range numeric values at known adapter timestamp keys. Valid ISO strings remain in raw form, and similarly named fields inside user content or tool arguments are not scrubbed. The UI separately validates all `Date` and `Intl` inputs and displays an em dash for an invalid or out-of-range timestamp instead of throwing.

### Export Format

`export_dataset` writes one JSON object per selected session as Hugging Face-compatible JSONL (default destination in UI: `~/Downloads/trajectories.jsonl`). Before writing, Stratum loads lazy `EventFullPayload` rows from SQLite and reconstructs full unclipped text for prompts, reasoning, assistant outputs, tool arguments, tool outputs, and diffs.

Each exported line has the following top-level shape:

```json
{
  "session_id": "codex:example-id",
  "instance_id": "example-id",
  "harness": "codex",
  "dataset_name": null,
  "model": "example-model",
  "token_usage": {
    "input_tokens": 1200,
    "output_tokens": 450,
    "reasoning_tokens": 200,
    "cached_tokens": 800,
    "cost_usd": null
  },
  "reward": null,
  "resolved": null,
  "messages": [
    { "role": "user", "content": "..." },
    {
      "role": "assistant",
      "content": "...",
      "reasoning_content": "...",
      "tool_calls": [
        { "id": "call-1", "type": "function", "function": { "name": "Bash", "arguments": "{\"command\":\"cargo test\"}" } }
      ]
    },
    { "role": "tool", "tool_call_id": "call-1", "name": "Bash", "content": "...", "exit_code": 0 }
  ]
}
```

When present in session tags, `repo` and `split` are written back as top-level string fields.

### Private Atomic Export and Overwrite Consent

Tauri IPC and the CLI bridge share one exporter. It canonicalizes existing destination ancestors rather than requiring them to be symlink-free, then applies sensitive-path and application-owned-path checks and refuses the index, its sidecars, and CLI state even before those files exist. A final-component symlink or other non-regular destination is rejected; an existing destination must also have exactly one link. Protected paths remain forbidden when replacement is allowed. The exporter rechecks the canonical parent path, not the parent directory's inode identity.

The exporter writes and syncs a complete private temporary file in the destination filesystem (`0600` on Unix, an owner-only protected DACL on Windows with persistent ACL support). Failure before publication removes the staged file. An initially absent destination is published atomically with no-clobber behavior, even if force was requested. Replacement requires `force: true` or CLI `--force`; after staging, Stratum verifies that the destination is still the initially approved regular single-link file before renaming.

The desktop checkbox **Replace the file if it already exists** grants consent for one export attempt to the displayed path. Submitting, editing that path, or closing the form withdraws consent. The CLI must supply `--force` on each replacement invocation.

A forced rename retains a residual time-of-check/time-of-use race: portable filesystems cannot atomically require that the destination inode is still the one checked immediately before rename. Forced replacement therefore assumes a non-adversarial destination directory. Use a private directory for sensitive exports. Automated redaction still requires a manual review before external sharing.

## Privacy and Secret Redaction Rules

All redaction logic lives in `crates/stratum-adapters/src/redact.rs` and runs before deriving summaries, previews, FTS5 search text, lazy payloads, or parser error messages.

### File and Symlink Safeguards

- **Discovery symlink rejection**: Harness discovery (`collect_inner`), line readers (`read_complete_lines`), and `Store::sync_file` (`Stamp::read`) inspect `symlink_metadata` and reject symlinks at the paths they traverse. Dataset import and export do not extend this guarantee to every ancestor.
- **Final-component and opened-handle checks**: Dataset import rejects a final-component symlink and verifies the opened handle's regular-file type and single-link count. Export likewise rejects a final symlink or non-regular destination and rechecks an existing leaf destination's identity for forced replacement. Existing ancestors are canonicalized; the canonical parent path is rechecked, but the parent directory's inode is not compared before and after staging. Platform no-follow, nonblocking, reparse-point, and device checks do not turn those path checks into an inode-atomic rename guarantee.
- **Refused credential filenames (`is_sensitive`)**: Any path whose component matches (case-insensitively) `auth.json`, `.credentials.yaml`, `.credentials.json`, `service.json`, or `.env`, including dot- or hyphen-suffixed variants such as `.env.local` or `auth.json.bak-1`, or any path matching the secret regex is refused outright.

### Structured JSON Sanitization (`redact::value`)

- **Dropped records and fields**:
  - Objects with `"type": "session-owner"` are cleared completely.
  - Objects with `"type": "api-request-blob"` have `"message"` removed.
  - Keys starting with `session_owner.` or matching `api_request_route.credential`, `api_request_blob.message`, `credential`, `credentialid`/`credential_id`, `authorization`, `signature`, or the secret regex are removed.
- **Masked values (`[REDACTED]`)**:
  - Keys matching `apikey`, `api_key`, `token`, `authtoken`, `accesstoken`, `refreshtoken`, `secret`, `secret_key`, `secretkey`, `clientsecret`, `sshpass`, `mysql_pwd`, `private_key`, or ending with `_api_key`, `_token`, `_secret`, `_secret_access_key`, `_mysql_pwd`, `cookie`, `cookies`, `password`, `passwd` are replaced with `"[REDACTED]"`.
- **Nested JSON strings**: String values beginning with `{`, `[`, or `"` (such as stringified tool arguments) are parsed, sanitized recursively, and re-serialized so escaped secrets inside JSON strings are masked cleanly without breaking JSON syntax. Nested decoding obeys the depth and per-string structural budgets in the limits table; a string that exceeds either boundary becomes `[REDACTED]` rather than being decoded without a bound.

### Inline Text Redaction (`redact::text`)

Regular expressions and a reader for shell words (`redact/shell.rs`) mask the following patterns while preserving assignment key names and CLI flags:

- Environment/config assignments and CLI flags: `<prefix>_api_key`, `token` (`access_`/`refresh_`/`auth_`/`private_`), names ending in `password`/`passwd` (such as `PGPASSWORD`), `SSHPASS`, `MYSQL_PWD`, `secret`/`secret_key`/`secret_access_key`, `credential`/`credential_id`, `authorization` followed by `:` or `=`, and `--api-key`, `--password`, `--token`, `--secret`. The value is masked through the end of its shell word, across escaped spaces, joined quotes, `$'..'` strings and the escaped quotes of JSON inside other text.
- Password arguments: `sshpass -p`, `-pVALUE` of `mysql`, `mariadb` and their tools, and `-u`/`-U`/`--user`/`--proxy-user` of `curl` when the value has a colon.
- Additional argument forms of the names, flags and programs above.
- `Bearer <token>` headers.
- Cookies: every pair of a `Cookie` or `Set-Cookie` header, values assigned to names ending in `cookie`, the values of `--cookie` and of curl's `-b name=value`, and recorded headers with `"name": "Cookie"`. In curl commands, the value is masked through the end of its shell word, across escaped spaces, line breaks, joined quotes and `$'..'` strings.
- Credentials in URLs: `user:password@` for any scheme, and `token@` for `http` and `https`. The scheme and host are kept.
- Common token prefixes: `xai-`, `sk-`, `rk-`, `key-`, `glpat-`, `hf_`, `ghp_`/`gho_`/`ghu_`/`ghs_`/`ghr_`, `github_pat_`, `xox[baprs]-`, `AKIA[A-Z0-9]{16}`, `AIza...`, and three-segment JWTs (`eyJ...`), also directly after an escape such as `\n` or `%3D`.
- Multi-line PEM blocks (`-----BEGIN ... PRIVATE KEY-----` through `-----END ... PRIVATE KEY-----`). If a key continues in the next content blocks of the same output, everything there is masked through its end. A JSON block that holds part of such a key is masked completely.

### Export Home-Path Scrubbing (`redact::export`)

When **Redact secrets and home paths** is checked during export (on by default), `redact::export` runs all rules above and additionally replaces user home directory prefixes with `~`:

- Unix: `/Users/<name>` and `/home/<name>` -> `~`
- Windows and Win32 verbatim paths: `C:\Users\<name>\`, `c:/users/<name>/`, `\\?\C:\Users\<name Name>\` -> `~\` or `~/`

Automated redaction reduces accidental leakage but cannot guarantee detection of arbitrary custom secret formats. Always review exported JSONL files before sharing them externally.
