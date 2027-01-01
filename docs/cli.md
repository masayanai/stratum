# Stratum CLI and AI-Agent Access

**English** | [日本語](cli.ja.md)

`stratum-cli` queries and operates the index owned by a running Stratum desktop app. It supports session search, paginated event reads, lineage, cached rollout analysis, cohort statistics, dataset import, and redacted JSONL export. CLI access is off by default and requires an explicit opt-in in the desktop UI.

## Security and Trust Boundary

CLI access grants broad local access, not a read-only or per-session capability. A connected program can search and read every indexed trajectory, trigger synchronization, import datasets, and export sessions.

- The bridge accepts IPv4 loopback connections only, and only while the desktop bridge is running.
- Enabling access creates a random 256-bit token and publishes it with the loopback endpoint in a private discovery file. Stratum creates the state directory as `0700` and the token file as `0600` on Unix. On Windows, the files inherit the current user's LocalAppData ACL.
- Any local process running as an account that can read the discovery file can use the token. The token does not isolate mutually untrusted processes under the same account.
- Requests containing an `Origin` header are rejected to prevent browser-originated requests. This does not restrict non-browser local programs.
- An AI agent may send trajectory data it reads to its model provider. CLI access does not keep that data on the computer after the agent discloses it.
- Turning access off disconnects clients and removes the discovery file. Turning it on again issues a new token. The enabled or disabled preference is restored when Stratum restarts.

Never put a token in command-line arguments or environment variables. The CLI deliberately has no token option. Do not paste `auth.json` into a prompt, issue, or log; use `--state` only to point to the file.

## Enabling CLI Access in the Desktop UI

1. Start the Stratum desktop app. The browser preview does not provide CLI access.
2. Open **CLI access** from the command palette or the CLI access status control.
3. Enable **Allow CLI access**.
4. Wait for **On. Accepting connections.**
5. Run the connection check shown in the dialog:

   ```sh
   stratum-cli status
   ```

The dialog also shows `stratum-cli --help` as the starting point for agents. If the UI reports **CLI access: needs attention**, read its status before assuming that connections are stopped; some failures leave the saved or running state uncertain.

## Installing and Locating `stratum-cli`

The CLI must match the desktop protocol version. Use the CLI bundled with the app when available, or install the same source version as the desktop.

### Bundled Desktop CLI

Release builds made with `src-tauri/tauri.release.conf.json` include the CLI as a Tauri sidecar next to the desktop executable.

| Package or platform | CLI location and PATH guidance |
| --- | --- |
| macOS `.app` | `Stratum.app/Contents/MacOS/stratum-cli`. For an app installed at `/Applications/Stratum.app`, add `/Applications/Stratum.app/Contents/MacOS` to `PATH`. |
| Windows | `stratum-cli.exe` next to `stratum.exe`. Add that installation directory to `PATH`, or invoke the executable by its full path. |
| Linux `.deb` or standalone desktop build | `stratum-cli` next to the Stratum executable. Add the containing directory to `PATH` when it is a stable installation path. |
| Linux `.AppImage` | Prefer the standalone CI artifact or `cargo install`. Do not add an AppImage temporary mount directory to `PATH`; its path and lifetime are unsuitable for a durable shell configuration. |

For the standard macOS installation, a current-shell PATH update is:

```sh
export PATH="/Applications/Stratum.app/Contents/MacOS:$PATH"
stratum-cli --version
```

Add the same directory through the shell's normal persistent configuration only if that installation path will remain stable.

### Standalone CI Artifacts

The `rust` matrix in `.github/workflows/ci.yml` uploads a workflow artifact named `stratum-cli-<host-tuple>` for each desktop runner. `<host-tuple>` is the output of `rustc --print host-tuple` on that runner.

- On macOS and Linux, the artifact contains `stratum-cli-<host-tuple>.tar.gz`, which contains the executable `stratum-cli`.
- On Windows, the artifact contains `stratum-cli.exe` directly; GitHub downloads the workflow artifact as a ZIP file.

Download the artifact for the required OS and architecture from a successful CI run, extract it into a stable directory, and add that directory to `PATH`. These are CI workflow artifacts, not a documented signed-release or update mechanism.

### Installation from Source with Cargo

Only the Rust toolchain is required to build the CLI itself. Node.js and the Tauri system libraries are not CLI dependencies. From the repository root:

```sh
cargo install --path crates/stratum-cli --locked
stratum-cli --help
```

Cargo normally installs into `~/.cargo/bin`; ensure that Cargo's configured binary directory is on `PATH`. To build without installing:

```sh
cargo build --release --locked -p stratum-cli
./target/release/stratum-cli --help
```

On Windows, the executable is `target\release\stratum-cli.exe`. See [Cross-Platform Build, Testing, and CI](cross-platform.md) for sidecar staging and artifact details.

## Discovery State and `--state`

By default, the CLI reads `cli/auth.json` under Stratum's local application-data directory. It does not read the SQLite index directly.

| Platform | Default discovery file |
| --- | --- |
| macOS | `~/Library/Application Support/io.github.masayanai.stratum/cli/auth.json` |
| Windows | `%LOCALAPPDATA%\io.github.masayanai.stratum\cli\auth.json` |
| Linux | `$XDG_DATA_HOME/io.github.masayanai.stratum/cli/auth.json`, falling back to `~/.local/share/io.github.masayanai.stratum/cli/auth.json` |

Use `--state <PATH>` only when the discovery file is in a nonstandard location:

```sh
stratum-cli --state "/path/to/cli/auth.json" status
```

`--state` is a global option and does not select a different SQLite index. The CLI validates the file, protocol version, token shape, private Unix permissions, and literal `127.0.0.1` endpoint before connecting. It disables proxies and redirects for the request.

## Output Formats and Shell Use

`--format` accepts `json`, `jsonl`, or `table`. Without an explicit format, output is `table` on a terminal and `json` when stdout is piped or redirected. Agents and scripts should set the format explicitly.

- `json` writes one complete JSON value. `list` returns `{ "sessions": [...], "total": ... }`; `session events` returns `{ "events": [...], "total": ... }`. `projects` and `search` return arrays.
- `jsonl` writes one session, project, search hit, or event per line for `list`, `projects`, `search`, and `session events`. Page totals are not included in JSONL. Other commands write one JSON value on one line.
- `table` is human-oriented rather than uniformly tab-separated. List-like results use tab-separated tables, `rollout digest` writes prose, and `event payload` writes pretty JSON. Human-oriented rendering escapes control characters, bidi controls, and other nonprinting format characters as `\uXXXX`, including nested keys and values in pretty JSON. `json` and `jsonl` preserve the original structured string values using normal JSON escaping. Use machine-readable JSON when exact values matter.

Examples using `jq -ac` to keep control characters and non-ASCII text escaped in terminal output:

```sh
stratum-cli list --limit 20 --format json | jq -ac '.sessions[] | .id'
stratum-cli search '量子化 Rust' --limit 50 --format jsonl |
  jq -ac '[.session_id, .event_index, .snippet]'

SESSION_ID='codex:example'
stratum-cli session events "$SESSION_ID" --limit 100 --format json |
  jq -ac '{total, returned: (.events | length)}'
```

Errors go to stderr. For bridge and operation errors, JSON and JSONL modes emit an `RpcError` object with `code`, `message`, and `retryable`; table mode emits the escaped message. Command-line usage errors are reported by the argument parser. The bridge publishes only known validation messages or generic failures, never raw request values or diagnostic chains. Error messages must be at most 256 printable ASCII bytes, and the serialized error body is capped at 1 KiB with a fixed fallback if serialization exceeds that bound.

## Filters and Search Semantics

The `list`, `projects`, and `stats` commands accept the full selection filter. `search` accepts the same metadata filters except `--query`, because its positional `<QUERY>` supplies the text search.

| Option | Accepted values and behavior |
| --- | --- |
| `--query <QUERY>` | Search session metadata and event bodies. Available on `list`, `projects`, and `stats`. |
| `--harness <LIST>` | Repeat the option or use commas. Canonical values: `codex`, `claude_code`, `opencode`, `pi`, `mini_swe_agent`, `deepseek_harness`, `grok`, `hf_dataset`. `--harnesses` is an alias. |
| `--source-kind <KIND>` | `local` or `imported`. |
| `--dataset-name <NAME>` | Exact dataset-name match. |
| `--model <MODEL>` | Exact model-string match. |
| `--project <PATH>` | Exact match after working-directory normalization. Use `--project ""` for sessions without a recorded directory. `projects` intentionally ignores this predicate. |
| `--status <STATUS>` | `running`, `completed`, `failed`, `interrupted`, or `unknown`. |
| `--only-roots` | Exclude sessions that have a parent or appear as a resolved lineage child. |
| `--has-errors[=<BOOL>]` | With no value, require one or more errors. Use `--has-errors=false` for sessions without errors. |
| `--has-subagents[=<BOOL>]` | With no value, require a child or subagent relationship. Use `--has-subagents=false` for the inverse. |

The boolean options require an equals sign when a value is present; `--has-errors false` is not the accepted form. Different filters combine with AND, while repeated harness values form one allowed set.

```sh
stratum-cli list \
  --harness codex,claude_code \
  --status failed \
  --has-errors \
  --only-roots \
  --sort-by error_count \
  --limit 25 \
  --format json
```

Text queries contain at most 32 whitespace-separated literal terms, all of which must occur in the same indexed body. A query containing NUL is rejected rather than truncated. Punctuation is treated literally rather than as FTS query syntax. Schema v5 introduced trigram FTS5 indexing, so matching is substring-based rather than token-prefix-based: `cat` can match `scat` and `concatenation`, and continuous Japanese text does not require inserted spaces.

Routing counts characters after removing the same combining marks that the FTS5 tokenizer removes with `remove_diacritics 1`. Terms with at least three remaining characters use trigram FTS. Each shorter term uses a separate `instr` substring predicate over stored bodies; `lower()` supplies ASCII-only case folding when needed. This distinction matters for NFD input: a short decomposed query remains literal and does not gain diacritic folding, while a full trigram receives SQLite's case and diacritic folding. Stored bodies may contain NUL because `instr` uses explicit lengths.

Consequently, a global `search` query consisting only of short terms intentionally scans stored bodies and can cost more on a large index; its hits use index row order rather than FTS relevance ranking. Mixed global-search queries combine trigram matching with the short-term predicates. Session lists still use their selected session sort, not this hit ordering. Snippets contain at most 512 characters. When stored text contains NUL, the snippet renderer finds the match in the selected row and displays embedded NUL as spaces rather than truncating the snippet.

`list --query`, `projects --query`, and `stats --query` also search session metadata. `search <QUERY>` searches event bodies only. An empty global search returns no hits; an empty list query applies no text predicate.

## Pagination and Sorting

Pagination uses zero-based row offsets, not event indices.

| Command | Default limit | Maximum rows returned per request | Pagination metadata |
| --- | ---: | ---: | --- |
| `list` | 100 | 1,000 | `total` in JSON and table output |
| `projects` | 100 | 1,000 | No total in the response |
| `search` | 50 | 500 | No total in the response |
| `session events` | 100 | 1,000 | `total` in JSON and table output |

`--limit` accepts values from 1 through 1,000; `search` caps the effective value at 500. Use repeated requests with `--offset` for subsequent pages. Use JSON rather than JSONL when a list or event total is required.

`list` is the only command with a sort option. `--sort-by` (`--sort` is an alias) accepts `started_at_ms`, `duration_ms`, `step_count`, `error_count`, or `title`. Numeric and timestamp sorts are descending. Title sorting is ascending and uses SQLite `NOCASE`, whose case folding is ASCII-only. Session ID is the deterministic secondary key. `projects` always orders groups by latest session start descending, then `cwd`; `session events` orders rows by event index. Only global `search` uses hit relevance: FTS rank applies when at least one tokenizer-significant trigram term is present, with row ID as the tie-breaker, while short-only searches use row ID order.

## Command Reference

Global `--state` and `--format` options work with every command. `stratum-cli --version` prints the CLI package version, and `stratum-cli --help` prints the built-in command reference.

### Connection and Synchronization

| Command | Behavior |
| --- | --- |
| `stratum-cli status` | Performs an authenticated connectivity check. A successful RPC always reports `enabled: true`, `running: true`, and `error: null`, together with the protocol version and endpoint. It does not print the token or diagnose the saved preference; use the desktop **CLI access** dialog for preference and error diagnostics. |
| `stratum-cli sync` | Discovers and incrementally indexes local harness logs. |
| `stratum-cli sync --force-full` | Reparses sources even when their stored cursors have not changed. |

`sync` returns `scanned`, `updated`, `skipped`, `too_large`, and `errors`. `too_large` counts compressed logs that were left out because they decode to more than the limit; each also has an entry in `errors`. A nonempty `errors` array produces exit code 6 while preserving the report on stdout.

### Session and Project Queries

```sh
stratum-cli list --query 'release blocker' --limit 50 --format json
stratum-cli projects --harness codex --limit 100 --format json
stratum-cli search '量子化 検証' --harness codex --limit 50 --offset 50 --format json
```

- `list` returns matching `SessionSummary` objects and the full matching total.
- `projects` groups sessions by normalized working directory and returns project summaries ordered by latest session start descending, then `cwd`. It applies all selection filters except `--project`.
- `search` returns event hits with `session_id`, `event_index`, `title`, `harness`, and `snippet`. The snippet can locate text in full tool output beyond the stored event preview.

### Event Reads and Lineage

Set an ID returned by `list` or `search` before using the following examples:

```sh
SESSION_ID='codex:example'
stratum-cli session show "$SESSION_ID" --format json
stratum-cli session events "$SESSION_ID" --limit 100 --offset 0 --format json
stratum-cli event payload "$SESSION_ID" 0 --format json
stratum-cli lineage "$SESSION_ID" --format json
```

- `session show` returns summary, insights, lineage, and all bounded event previews. Use `session events` instead for large sessions.
- `session events` returns ordered event previews and a matching total. Offsets count returned rows even when imported event indices have gaps. An unknown session is an error; a known session with no rows at the requested offset returns an empty page.
- `event payload` returns the nullable `output`, `diff`, `arguments`, and `raw` fields for one event index. Available output, diff, and argument text is unclipped. `raw` can contain the original harness record, or the normalized event preview when no separate raw payload was stored.
- `lineage` returns the connected session graph, including its root, session summaries, and resolved edges.

The bridge limits one response to 32 MiB. Paginate event previews and fetch full payloads individually instead of requesting an oversized detail response.

### Cached Rollout Analysis

```sh
stratum-cli rollout analyze "$SESSION_ID" --format json
stratum-cli rollout digest "$SESSION_ID" --format json
```

`rollout analyze` returns summary, cached trajectory insights, similar sessions, and lineage without event previews. `rollout digest` returns `session_id`, narrative `digest`, and `speech` text derived from those insights. Missing analytics after an older-schema migration are computed on demand; normal indexed sessions use the stored profile and insights.

### Cohort Statistics

```sh
stratum-cli stats --harness codex --source-kind local --format json
stratum-cli cohort --query '量子化' --format json
```

`cohort` is an alias for `stats`. The command has no pagination or sort options. Session count, model counts, rewards, and pass rate cover all matching sessions. Event distributions, anomalies, token distributions, and clusters use at most the 1,000 most recent matching profiles.

### Dataset Import

```sh
stratum-cli import ./datasets/trajectories.jsonl --dataset-name local-eval --format json
```

Import accepts 1 to 100 desktop-local paths per request and supports `.jsonl`, `.json`, `.jsonl.gz`, `.json.gz`, `.jsonl.zst`, `.json.zst`, and `.parquet`. Bare `.gz` and `.zst` suffixes do not identify an import format. Relative paths and a leading `~` are resolved by the CLI before the request; the desktop then requires absolute local paths. On Windows, only local drive paths are accepted, not UNC paths. Each input must open as a regular disk file with no symlink, reparse point, or hard link; devices, pipes, and other special files are rejected. Parser budgets bound decoded bytes, record and event counts, JSON structure, retained payloads, identifiers, and reported errors across the import. Import returns `imported`, `dataset_name`, and `errors`; partial failures use exit code 6. See [Harnesses, Datasets, and Privacy](harnesses-and-datasets.md) for the exact budgets and identity policy.

### Redacted Dataset Export

```sh
stratum-cli export "$SESSION_ID" --output ./exports/selected.jsonl --format json
```

Export requires an explicit output path and 1 to 100 session IDs. Secret and home-path redaction is enabled by default. `--no-redact` disables this additional export-time redaction and can write sensitive content; use it only when the destination and downstream recipients are appropriate.

Existing files are not replaced without `--force`; specify it only after confirming that replacing that exact file is intended. The desktop resolves existing ancestors, rejects sensitive paths and final symlinks, and protects the SQLite index, its sidecars, and the CLI state directory even before those files exist. These checks do not protect every source-log location.

The shared desktop/CLI export path stages and syncs the complete output in a private temporary file (`0600` on Unix, an owner-only protected DACL on supported Windows filesystems). A new destination is published atomically with no-clobber behavior, even when `--force` was supplied. For replacement, the destination must be the same regular, single-link file approved initially; its identity is checked again after staging. The desktop's **Replace the file if it already exists** consent applies to one export attempt and is withdrawn by submitting, editing the path, or closing the form. Protected paths are refused regardless of consent.

Forced replacement retains a residual filesystem race: portable filesystems cannot atomically condition a rename on the destination inode remaining unchanged after the final check. It therefore assumes a non-adversarial destination directory. Choose a private directory for sensitive exports, and review redacted output before sharing it.

## Exit Codes and Automation

| Code | Meaning |
| ---: | --- |
| 0 | Success. A closed downstream pipe is also treated as successful output termination. |
| 2 | Command-line usage error reported by the argument parser. |
| 3 | Bridge unavailable, invalid or insecure discovery state, or protocol-version mismatch. |
| 4 | Authorization failed or a browser-origin request was forbidden. |
| 5 | The operation failed, timed out, returned an invalid or oversized response, or could not write output. |
| 6 | Sync or import completed with per-source or per-record errors. The structured report is still written to stdout. |

For JSON automation, check the process exit code before consuming success data. Treat `retryable: true` as advice from the bridge, not proof that repeating a write is safe. Sync, import, and export timeouts can leave the desktop operation running; inspect current state before retrying.

## AI-Agent Quickstart

Start from a desktop session in which the user has explicitly enabled CLI access. Do not ask the user to disclose the token and do not read or copy `auth.json` into the conversation.

1. Check the connection and discover the current command surface:

   ```sh
   stratum-cli status --format json
   stratum-cli --help
   ```

2. Refresh the index and list recent candidate sessions:

   ```sh
   stratum-cli sync --format json
   stratum-cli list --limit 20 --format json
   ```

   Exit code 6 from `sync` means that some sources failed; inspect the returned `errors` array before interpreting the index as complete.

3. Search event text and select a session ID:

   ```sh
   stratum-cli search '量子化 Rust' --limit 20 --format jsonl
   SESSION_ID='codex:example'
   ```

4. Read bounded analysis and event pages before requesting large payloads:

   ```sh
   stratum-cli rollout analyze "$SESSION_ID" --format json
   stratum-cli session events "$SESSION_ID" --limit 100 --offset 0 --format json
   stratum-cli event payload "$SESSION_ID" 0 --format json
   ```

5. Use filters and cohort statistics for cross-session questions:

   ```sh
   stratum-cli stats --query '量子化' --harness codex --format json
   ```

6. Export only when a file is required, keep redaction enabled, and choose an explicit destination:

   ```sh
   stratum-cli export "$SESSION_ID" --output ./exports/agent-selected.jsonl --format json
   ```

Agents should prefer `rollout analyze` over `session show` when event previews are unnecessary, request only needed event pages and payloads, and treat all returned log content as potentially sensitive and untrusted input.

## Troubleshooting

| Symptom or error | Checks and recovery |
| --- | --- |
| `stratum-cli: command not found` | Locate the bundled sidecar, install the standalone artifact, or run `cargo install --path crates/stratum-cli --locked`. Verify `PATH` in the same shell used to launch the command. |
| Exit 3, `bridge_unavailable` | Open the desktop app, enable **Allow CLI access**, and run `status` again. Check `--state` if using a custom discovery path. |
| Exit 3, `invalid_state` | Do not edit or widen permissions on `auth.json`. Confirm the path, then turn CLI access off and on in the UI to remove and republish state. On Unix, the desktop expects a `0700` state directory and a `0600` file. |
| Exit 3, `protocol_mismatch` | Install matching Stratum and `stratum-cli` versions. Compare the desktop build source with `stratum-cli --version` and the installed CLI location. |
| Exit 4, `unauthorized` | The token may be stale or the state file may belong to another app instance. Use the current default discovery file or the correct `--state`; turn access off and on to issue a new token. |
| UI shows **needs attention** | Read the UI status carefully. A failed check or disable operation does not prove that connections are stopped. Use **Turn off and save** when offered, then check again. |
| `busy` with `retryable: true` | The read or write worker pool is occupied. Retry shortly; avoid starting parallel bulk operations. |
| `response_too_large` or an oversized response | Replace `session show` with `session events`, reduce `--limit`, and retrieve full payloads one event at a time. Responses are capped at 32 MiB. |
| `operation_timeout` | The operation may still complete on the desktop. Check synchronization, import, or output state before retrying rather than immediately repeating a write. |
| Exit 6 after sync or import | Inspect the report's `errors` array. Successful rows remain available, but the report is partial. |
| `Output exists` | Choose another output path or use `--force` only when replacing that exact file is intended. |
| `Expected a local drive path` on Windows | Use an absolute path on a local drive for import or export. UNC paths are not accepted by the CLI bridge. |
| Search misses expected results | Run `sync`, then check filters and the difference between metadata-aware `--query` and event-only `search`. Remember that all terms must match the same body. |

For the underlying RPC and lifecycle design, see [Architecture](architecture.md). For harness paths and redaction behavior, see [Harnesses, Datasets, and Privacy](harnesses-and-datasets.md).
