# Stratum

**English** | [日本語](README.ja.md)

Stratum is a local desktop application built with Rust and Tauri v2 for reasoning-first inspection, live monitoring, cross-harness lineage tracking, and cohort analysis of AI coding-agent trajectories. It indexes session logs into a local SQLite WAL database with FTS5 full-text search, watches active runs for incremental updates, and imports or exports Hugging Face-compatible trajectory datasets.

![Stratum overview: logs from six coding-agent harnesses and Hugging Face datasets flow into cross-harness lineage resolution and a Rust + SQLite FTS5 engine, shown beside the trajectory and lineage views.](docs/assets/stratum-overview.png)

## Supported Harnesses and Datasets

Stratum automatically discovers and watches local logs from seven coding-agent harnesses, alongside local Hugging Face-compatible datasets.

| Source | Auto-Discovered Locations | Format & Ingestion Mode |
| --- | --- | --- |
| **Codex** | `~/.codex/sessions/**/rollout-*.jsonl`, `~/.codex/archived_sessions/**/rollout-*.jsonl`, and both as `.jsonl.zst` | Append-only JSONL, or Zstandard once Codex compressed it |
| **Claude Code** | `~/.claude/projects/<project>/*.jsonl`, `.../subagents/agent-*.jsonl` | Append-only JSONL |
| **OpenCode** | `<data_dir>/opencode/opencode.db`, `<data_dir>/opencode/exports/**/*.json` | Read-only incremental SQLite WAL snapshot (`session_v2` & legacy) and JSON exports |
| **Pi Coding Agent** | `~/.pi/agent/sessions/**/*.jsonl` | Append-only v3 JSONL |
| **mini-swe-agent** | `<data_dir>/mini-swe-agent/**/*.traj.json`, `~/.mini-swe-agent/**/*.traj.json` | v1 & v2 snapshot JSON |
| **DeepSeek Harness** | `~/.dsh/sessions/**/session.v3.jsonl.zstd` | Streaming Zstandard v3 JSONL |
| **Grok Build** | `~/.grok/sessions/<project>/<session>/updates.jsonl` | Append-only JSONL |
| **Grok Build 2** | `~/.grok/agent-host/sessions/<session>/session.sqlite` | One SQLite database per session |
| **Hugging Face Datasets** | Drag-and-drop or manual import (plus bundled 10-trace SWE sample) | `.jsonl`, `.json`, `.jsonl.gz`, `.json.gz`, `.jsonl.zst`, `.json.zst`, `.parquet` |

`<data_dir>` resolves to `$XDG_DATA_HOME` (when absolute) and `~/.local/share` on macOS and Linux, and adds `%LOCALAPPDATA%` and `%APPDATA%` on Windows. Home directory resolution uses `$HOME` on Unix and `%USERPROFILE%` (or `%HOMEDRIVE%%HOMEPATH%`) on Windows. See [docs/harnesses-and-datasets.md](docs/harnesses-and-datasets.md) for full path rules, supported dataset schemas, and secret redaction details.

## Key Features

- **Reasoning-First Trace View**: Groups turns into virtualized episodes with a timeline scrubber, anomaly markers, step filters (`All steps`, `Reasoning`, `Edits`, `Shell`, `Subagents`, `Errors`), collapsible read/search runs, live auto-follow for active sessions, and an on-demand Inspector (`Output`, `Diff`, `Arguments`, `JSON` tabs) that loads full unclipped payloads lazily.
- **Native and Cross-Harness Lineage Waterfall**: Connects native subagent spawns, OpenCode/Pi forks, and headless CLI invocations (`codex exec`, `claude -p`, `opencode run`, `pi -p`/`--mode json`, `dsh --profile headless`, `grok -p`/`--prompt-file`, directly or through a shell script or wrapper command) across harnesses, with inline child-trajectory peeking and match confidence evidence.
- **Project Filter**: Groups sessions by normalized working directory across Unix, Windows drive, and UNC paths, showing session counts, error counts, and a `No folder` bucket.
- **Cohort Analytics and Clustering**: Computes full-cohort model distributions, evaluation rewards, and pass rates over all matching sessions, and runs precomputed 64-permutation MinHash + sparse TF-IDF cosine similarity (top 96 terms) with PAM medoid clustering, cognitive phase breakdowns (7 phases), tool error rates, and behavioral anomaly detection (5 warning kinds) over the 1,000 most recent matches.
- **Localization and Theme**: Full English (`EN`) and Japanese (`日本語`) interface with automatic system locale detection, plus `Light`, `Dark`, and `System` appearance modes synchronized with the native desktop window frame.
- **Web Speech TTS Briefing**: Generates concise trajectory summaries (English and Japanese) and reads them aloud in the Inspector using the platform Web Speech API (`speechSynthesis`).
- **Dataset Import and Redacted Export**: Imports chat, ShareGPT/Hermes, and SWE action/observation layouts from regular, single-link JSON, JSONL, gzip/Zstd, and Parquet files with bounded parser resource use (including a bundled 10-trace sample accessible via **Import** -> **Use sample dataset**). Exports the open session or filtered list to Hugging Face-compatible JSONL with secret and home-path redaction enabled by default. Export stages into a private temporary file, publishes atomically without replacing an existing file by default, and requires explicit overwrite consent for replacement.
- **Local CLI and AI-Agent Access**: An opt-in loopback bridge exposes session queries, synchronization, paginated event reads, rollout analysis, cohort statistics, dataset import, and redacted export through `stratum-cli`. Access is off by default and uses a random token in a private discovery file.
- **Multilingual Substring Search**: The trigram FTS5 index introduced in schema v5 finds substrings in continuous Japanese, English, code, and tool output. Terms with fewer than three tokenizer-significant characters intentionally fall back to stored-body substring scans, which can cost more on large indexes. Search rejects embedded NUL in queries, handles NUL in stored bodies, and bounds snippets to 512 characters.

## Local CLI and AI-Agent Access

Start the desktop app, open **CLI access**, and enable **Allow CLI access**. Use the bundled CLI, a standalone CI artifact, or install from the repository root:

```sh
cargo install --path crates/stratum-cli --locked
stratum-cli status --format json
stratum-cli list --harness codex --limit 20 --format json
stratum-cli search '量子化 Rust' --limit 20 --format jsonl
```

CLI access is available only while the desktop bridge is running. Local processes that can read the private token file can use the same broad access, and agents may disclose data they read to model providers. Never pass tokens through arguments or environment variables. See the [CLI guide](docs/cli.md) for installation, all commands, output formats, pagination, exit codes, security, and an AI-agent quickstart.

## Cross-Platform Support

Stratum runs natively on **macOS** (`.app` / `.dmg`), **Windows 10/11** (`.exe` / MSVC + WebView2), and **Linux** (WebKit2GTK 4.1 `.deb` / `.AppImage`).

| Platform | Local SQLite Index Location |
| --- | --- |
| **macOS** | `~/Library/Application Support/io.github.masayanai.stratum/stratum.sqlite3` |
| **Windows** | `%LOCALAPPDATA%\io.github.masayanai.stratum\stratum.sqlite3` |
| **Linux** | `$XDG_DATA_HOME/io.github.masayanai.stratum/stratum.sqlite3` (fallback `~/.local/share/io.github.masayanai.stratum/stratum.sqlite3`) |

Stratum upgrades the SQLite index in place up to schema `user_version = 15` on launch. Schema v5 introduced trigram search. Schema v6 adds a one-time, resumable cleanup that redacts legacy Hugging Face imports and rewrites unsafe identities to stable v2 pseudonyms before readers or CLI RPC can access them. Schemas v7 to v9 store how agents launch each other, and reread local logs once. Schema v10 rereads Claude Code logs once to correct their token counts. Schema v11 rereads Codex logs once to record failed commands and aborted turns. Schema v13 rereads them once more for the commands that scripts of the `exec` tool run. Schema v14 rereads the logs that mention the shared launcher of agent-harness once. Schema v15 keeps older builds from writing to the index with weaker masking.

The desktop secures the application directory and index before opening SQLite. On Unix, it requires a `0700` directory and regular, single-link `0600` index, lock, journal, and WAL sidecar files; on Windows, it validates the current user's LocalAppData ACL. A single-instance lock is held for the desktop lifetime. The local index stores session prompts, tool outputs, and imported datasets; treat it as sensitive local data.

## Keyboard Shortcuts

| Keys | Action |
| --- | --- |
| `Cmd/Ctrl + K` | Open or close command palette and global search |
| `Cmd/Ctrl + B` | Toggle trajectory list sidebar |
| `/` | Focus trajectory search input |
| `1` / `2` / `3` | Switch to Trajectory / Lineage / Cohort view |
| `j` / `k` or `↓` / `↑` | Select next or previous step |
| `Shift + J` / `Shift + K` | Open next or previous trajectory |
| `[` / `]` | Jump to parent or child trajectory |
| `Enter` | Open Inspector for the selected step |
| `Space` | Expand or collapse the selected step or exploration group |
| `e` | Jump to the next error step |
| `i` | Toggle Inspector panel |
| `Esc` | Close Inspector, or clear step selection |

## Quickstart and Build

### Prerequisites

Install stable **Rust** (Edition 2021), **Node.js**, **pnpm**, and the Tauri v2 native prerequisites for your OS:

- **macOS**: Xcode Command Line Tools (`xcode-select --install`).
- **Windows 10/11**: Visual Studio Build Tools with *Desktop development with C++*, Windows SDK, and Microsoft Edge WebView2 Runtime.
- **Linux (Ubuntu 24.04)**:

  ```sh
  sudo apt install build-essential pkg-config libwebkit2gtk-4.1-dev libgtk-3-dev \
    libayatana-appindicator3-dev librsvg2-dev libssl-dev libxdo-dev
  ```

### Development Mode

Run commands from the repository root:

```sh
pnpm --dir ui install --frozen-lockfile
pnpm --dir ui dev
```

- **Browser UI (mock data)**: open `http://localhost:1420`.
- **Desktop app (real local logs)**: keep `pnpm --dir ui dev` running and start the Tauri backend in a second terminal:

  ```sh
  cargo run --manifest-path src-tauri/Cargo.toml
  ```

### Release Builds and Bundles

Release compilation requires `--features custom-protocol`; a compile-time guard rejects release builds that would trust the development server. Debug builds can use the development workflow above.

#### macOS (`.app` / `.dmg`)

```sh
pnpm --dir ui install --frozen-lockfile
pnpm dlx @tauri-apps/cli@2 build --features custom-protocol --config src-tauri/tauri.release.conf.json --bundles app
# Optional local ad-hoc signature for running the unsigned bundle locally:
codesign --force --deep --sign - target/release/bundle/macos/Stratum.app
```

Use `--bundles dmg` (or omit `--bundles`) to produce a `.dmg` installer image.

#### Windows 10/11 (PowerShell)

```powershell
pnpm --dir ui install --frozen-lockfile
pnpm --dir ui build
cargo build --release --manifest-path src-tauri/Cargo.toml --features custom-protocol
.\target\release\stratum.exe
```

#### Linux

```sh
pnpm --dir ui install --frozen-lockfile
pnpm --dir ui build
cargo build --release --manifest-path src-tauri/Cargo.toml --features custom-protocol
./target/release/stratum
```

With the Tauri v2 CLI (`pnpm dlx @tauri-apps/cli@2 build --features custom-protocol --config src-tauri/tauri.release.conf.json`), platform installers (`.dmg`, `.msi`/NSIS `.exe`, `.deb`, `.AppImage`) are written under `target/release/bundle/`.

### Testing and Verification

```sh
pnpm --dir ui test
pnpm --dir ui build
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
cargo fmt --all --check
```

On a headless Linux host without WebKit2GTK, verify the four library crates and `stratum-cli` with:

```sh
cargo test --workspace --exclude stratum
cargo clippy --workspace --exclude stratum --all-targets -- -D warnings
```

Opt-in benchmarks and local-log smoke tests are ignored by default:

```sh
cargo test --release -p stratum-core --test scale -- --ignored --nocapture
cargo test --release -p stratum-core --test perf_loop -- --ignored --nocapture
cargo test --release -p stratum-core --test search_bench -- --ignored --nocapture
cargo test --release -p stratum-core --test smoke_local -- --ignored --nocapture
```

## Documentation

- [CLI and AI-Agent Access](docs/cli.md) ([日本語](docs/cli.ja.md))
- [Architecture Overview](docs/architecture.md) ([日本語](docs/architecture.ja.md))
- [Harnesses, Datasets, and Privacy](docs/harnesses-and-datasets.md) ([日本語](docs/harnesses-and-datasets.ja.md))
- [Cross-Platform Build, Testing, and CI](docs/cross-platform.md) ([日本語](docs/cross-platform.ja.md))
- [Shared Types and IPC Contracts](crates/stratum-types/README.md)

## License

Stratum is licensed under the **GNU Affero General Public License v3.0** (`AGPL-3.0-only`). See [LICENSE](LICENSE) for the full license text.

## Trademarks

Stratum is an independent open-source project and is not affiliated with, endorsed by, or sponsored by OpenAI, Anthropic, Anomaly/OpenCode, Earendil Works, Princeton/SWE-agent, DeepSeek, xAI, or Hugging Face. All product names, logos, and brands displayed in the interface are the property of their respective owners and are used solely to identify compatible trajectory formats and harnesses.
