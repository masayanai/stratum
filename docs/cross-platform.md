# Cross-Platform Build, Testing, and CI

**English** | [日本語](cross-platform.ja.md)

Stratum builds and runs natively on macOS, Windows 10/11 (MSVC + WebView2), and Linux (GTK 3 + WebKit2GTK 4.1). The Rust crates that access SQLite use bundled SQLite 3.55.0 (`rusqlite` with `bundled` feature), eliminating external SQLite library dependencies across platforms. The migration test asserts that the runtime library matches the bundled headers and is at least SQLite 3.54.0; CI prints the verified version.

## Platform Prerequisites

### Shared Toolchain

- **Rust**: Stable toolchain (Edition 2021) with `cargo`, `rustfmt`, and `clippy`.
- **Node.js and pnpm**: Current LTS Node.js and `pnpm` (lockfile in `ui/pnpm-lock.yaml`).

### macOS

- **Xcode Command Line Tools**:

  ```sh
  xcode-select --install
  ```

- Supports Apple Silicon (`aarch64-apple-darwin`) and Intel (`x86_64-apple-darwin`) targets.

### Windows 10 / 11 (MSVC)

- **Rust MSVC target**: `x86_64-pc-windows-msvc` (or `aarch64-pc-windows-msvc`).
- **Visual Studio Build Tools**: Install the *Desktop development with C++* workload and a current Windows 10/11 SDK.
- **WebView2 Runtime**: Preinstalled on Windows 11; install the Microsoft Edge WebView2 Evergreen Runtime on Windows 10 if absent.

### Linux (Ubuntu 24.04)

Install the native GTK and WebKit2GTK 4.1 development libraries:

```sh
sudo apt update
sudo apt install build-essential pkg-config \
  libwebkit2gtk-4.1-dev libgtk-3-dev \
  libayatana-appindicator3-dev librsvg2-dev \
  libssl-dev libxdo-dev
```

## Development Workflow

`src-tauri/tauri.conf.json` configures Vite on `http://localhost:1420` (`beforeDevCommand: "pnpm dev"`, `beforeBuildCommand: "pnpm build"`, `frontendDist: "../ui/dist"`).

1. Install frontend dependencies from the repository root:

   ```sh
   pnpm --dir ui install --frozen-lockfile
   ```

2. Start the frontend dev server:

   ```sh
   pnpm --dir ui dev
   ```

   Opening `http://localhost:1420` in a regular browser runs Stratum against deterministic mock trajectories (`ui/src/api/mock/`).
3. In a second terminal, launch the Tauri desktop shell connected to your local logs:

   ```sh
   cargo run --manifest-path src-tauri/Cargo.toml
   ```

## Release Builds and Platform Bundles

Standalone release binaries embed the built `ui/dist` assets via the `custom-protocol` Cargo feature (`src-tauri/Cargo.toml`) and embed the 10-trace sample dataset directly into the binary. A compile-time guard rejects every release build that omits `custom-protocol`, preventing a release binary from trusting the development server for desktop IPC. Debug development builds intentionally remain supported with `cargo run --manifest-path src-tauri/Cargo.toml` and the Vite server.

### macOS (`.app` and `.dmg`)

```sh
pnpm --dir ui install --frozen-lockfile
pnpm dlx @tauri-apps/cli@2 build --features custom-protocol --config src-tauri/tauri.release.conf.json --bundles app
```

- Output bundle: `target/release/bundle/macos/Stratum.app` (application identifier `io.github.masayanai.stratum`, icon `src-tauri/icons/icon.icns`).
- To build a `.dmg` installer as well, run `pnpm dlx @tauri-apps/cli@2 build --features custom-protocol --config src-tauri/tauri.release.conf.json` (or `--bundles dmg`).
- To run an unsigned local build without Gatekeeper prompts on your own machine, apply an ad-hoc signature and copy it to `/Applications`:

  ```sh
  codesign --force --deep --sign - target/release/bundle/macos/Stratum.app
  codesign --verify --deep --strict --verbose=2 target/release/bundle/macos/Stratum.app
  ditto target/release/bundle/macos/Stratum.app /Applications/Stratum.app
  ```

### Windows 10 / 11 (`.exe` and `.msi` / NSIS)

Run in PowerShell from the repository root:

```powershell
pnpm --dir ui install --frozen-lockfile
pnpm --dir ui build
cargo build --release --manifest-path src-tauri/Cargo.toml --features custom-protocol
.\target\release\stratum.exe
```

- Release builds enable `#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]` so `stratum.exe` launches as a native GUI application without a console window, embedding the seven-size `src-tauri/icons/icon.ico` resource.
- To create Windows installers (`.msi` / NSIS `.exe`), run `pnpm dlx @tauri-apps/cli@2 build --features custom-protocol --config src-tauri/tauri.release.conf.json`.

### Linux (`.deb` and `.AppImage`)

```sh
pnpm --dir ui install --frozen-lockfile
pnpm --dir ui build
cargo build --release --manifest-path src-tauri/Cargo.toml --features custom-protocol
./target/release/stratum
```

- To produce `.deb` and `.AppImage` packages, run `pnpm dlx @tauri-apps/cli@2 build --features custom-protocol --config src-tauri/tauri.release.conf.json`.
- Launch the desktop binary inside an X11 or Wayland graphical session.

## CLI Build, Sidecar Bundling, and Artifacts

### Standalone CLI Build and Test

The CLI does not require Node.js, WebKit2GTK, or the running desktop at build time. It does require a running, CLI-enabled desktop at query time. From the repository root:

```sh
cargo test -p stratum-cli
cargo build --release --locked -p stratum-cli
./target/release/stratum-cli --help
./target/release/stratum-cli --version
```

The executable is `target/release/stratum-cli` on macOS and Linux, or `target\release\stratum-cli.exe` on Windows. To install into Cargo's binary directory instead:

```sh
cargo install --path crates/stratum-cli --locked
```

### Desktop Sidecar Staging

`node scripts/prepare-cli.mjs` performs the release CLI build used by the desktop release configuration. It selects `TAURI_ENV_TARGET_TRIPLE` when set, or `rustc --print host-tuple` otherwise, then runs:

```sh
target="${TAURI_ENV_TARGET_TRIPLE:-$(rustc --print host-tuple)}"
cargo build --locked --release -p stratum-cli \
  --target "$target" --target-dir target
```

The script writes the target-specific executable under `target/<target>/release/` and copies it to `target/sidecars/stratum-cli-<target>` (`.exe` on Windows), where `<target>` is the selected host or override triple. `src-tauri/tauri.release.conf.json` declares that sidecar through `bundle.externalBin`; Tauri strips the target suffix when it copies the CLI next to the desktop executable.

For a direct release desktop build matching CI, build `ui/dist` and stage the CLI before supplying the release configuration to Cargo:

```sh
pnpm --dir ui install --frozen-lockfile
pnpm --dir ui build
node scripts/prepare-cli.mjs
TAURI_CONFIG="$(cat src-tauri/tauri.release.conf.json)" \
  cargo build --release --locked --manifest-path src-tauri/Cargo.toml --features custom-protocol
```

The `custom-protocol` feature requires the generated `ui/dist` assets; a clean checkout does not have them. `TAURI_CONFIG` is used here for the direct Cargo build, not as a substitute for the Tauri CLI's `--config` option.

The release configuration also adds `node ../scripts/prepare-cli.mjs` to the Tauri `beforeBuildCommand`. Therefore, a Tauri CLI bundle build with that configuration builds the frontend and stages the sidecar automatically:

```sh
pnpm dlx @tauri-apps/cli@2 build --features custom-protocol --config src-tauri/tauri.release.conf.json
```

For a direct Cargo build in PowerShell, set the configuration with `$env:TAURI_CONFIG = Get-Content src-tauri/tauri.release.conf.json -Raw` after building `ui/dist` and staging the CLI. The bundled CLI is located next to `stratum` or `stratum.exe`; on macOS it is `Stratum.app/Contents/MacOS/stratum-cli`. For AppImage use, prefer the standalone CLI artifact or `cargo install` rather than adding a temporary AppImage mount to `PATH`.

### CI CLI Artifacts

For each `rust` matrix runner, CI builds and stages the CLI, builds the desktop with the release sidecar, and smoke-tests `stratum-cli --help` and `--version`. It then uploads a workflow artifact named `stratum-cli-<host-tuple>`:

| Runner OS | Packaged path inside the artifact | Contents |
| --- | --- | --- |
| macOS and Linux | `stratum-cli-<host-tuple>.tar.gz` | Executable `stratum-cli` with permissions preserved by the tar archive |
| Windows | `stratum-cli.exe` | Standalone Windows executable |

GitHub packages each workflow artifact download as a ZIP file. Extract the inner tar archive on macOS or Linux before use. CI checks the artifact upload with `if-no-files-found: error`; it does not define a signed-release or automatic-update channel.

See [CLI and AI-Agent Access](cli.md) for runtime setup and PATH examples.

## Platform-Specific Runtime Behavior

| Area | macOS | Windows | Linux |
| --- | --- | --- | --- |
| **SQLite index path** | `~/Library/Application Support/io.github.masayanai.stratum/stratum.sqlite3` | `%LOCALAPPDATA%\io.github.masayanai.stratum\stratum.sqlite3` | `$XDG_DATA_HOME/io.github.masayanai.stratum/stratum.sqlite3` (fallback `~/.local/share/...`) |
| **CLI discovery state** | `~/Library/Application Support/io.github.masayanai.stratum/cli/auth.json` | `%LOCALAPPDATA%\io.github.masayanai.stratum\cli\auth.json` | `$XDG_DATA_HOME/io.github.masayanai.stratum/cli/auth.json` (fallback `~/.local/share/...`) |
| **Home directory (`home_dir`)** | `$HOME` | `%USERPROFILE%`, then `%HOMEDRIVE%%HOMEPATH%` | `$HOME` |
| **File & root identity** | POSIX `(dev, ino)` | `winapi-util` `(volume_serial_number, file_index)` | POSIX `(dev, ino)` |
| **Path normalization** | Preserves `/` root, trims trailing `/` | Strips `\\?\` and `\\?\UNC\`, normalizes `\` to `/`, preserves `C:/` and `//server/share` | Preserves `/` root, trims trailing `/` |
| **Live watcher** | `notify` FSEvents + 2 s probe of 64 recent sources for deferred appends | `notify` ReadDirectoryChangesW + 2 s root/source probe | `notify` inotify + 2 s root/source probe |
| **Window theme sync** | `core:window:allow-set-theme` | `core:window:allow-set-theme` | `core:window:allow-set-theme` |
| **Private index and instance lock** | `0700` app directory; regular, owner-owned, single-link `0600` index, lock, and SQLite sidecars | Current-user LocalAppData owner/DACL checks, persistent ACLs, regular single-link files without reparse points | Same as macOS |

Before accessing or recovering the index, the desktop checks the main database and its `.lock`, `-wal`, `-shm`, and `-journal` paths, then holds the instance lock until process exit. It never unlinks the lock file. A second desktop using the same application-data directory stops before opening the store or restoring CLI discovery. Private export staging uses `0600` temporary files on Unix and an owner-only protected DACL on Windows filesystems with persistent ACL support.

## Testing, Linting, and Benchmarks

### Standard Workspace Verification

```sh
pnpm --dir ui test
pnpm --dir ui build
cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

All default Rust tests use deterministic fixtures under `fixtures/` and temporary directories; they never read your real home directory. Note that `crates/stratum-core/tests/end_to_end.rs` re-executes in an isolated temporary home directory, and Unix-only permission tests are automatically skipped on Windows.

CI also verifies the bundled SQLite runtime and migration behavior, printing the runtime version:

```sh
cargo test --locked --workspace --test migration -- --nocapture
```

### Headless Linux Verification (No WebKit2GTK)

On servers, containers, or WSL environments without `webkit2gtk-4.1`, exclude the desktop binary crate (`stratum`) to verify the four core library crates (`stratum-types`, `stratum-adapters`, `stratum-analytics`, `stratum-core`) and the `stratum-cli` binary crate:

```sh
cargo test --workspace --exclude stratum
cargo clippy --workspace --exclude stratum --all-targets -- -D warnings
```

### Opt-In Benchmarks and Local Smoke Test

Four `stratum-core` tests are marked `#[ignore]` by default. The desktop crate also has an opt-in `release_cli_safe_export` test, documented below:

1. **Scale indexing & query benchmark** (`crates/stratum-core/tests/scale.rs`):

   ```sh
   cargo test --release -p stratum-core --test scale -- --ignored --nocapture
   ```

2. **Isolated CPU & peak RSS benchmark** (`crates/stratum-core/tests/perf_loop.rs`, requires Python 3 on macOS/Linux; set `STRATUM_SYNC_FILES=64` to run the 512 MiB decoded compressed stress case):

   ```sh
   cargo test --release -p stratum-core --test perf_loop -- --ignored --nocapture
   ```

3. **Multilingual search benchmark** (`crates/stratum-core/tests/search_bench.rs`): builds a synthetic disk-backed index and reports its schema version, database sizes, and median search timings. Host-specific measurements are not a schema-version comparison or a performance guarantee:

   ```sh
   cargo test --release -p stratum-core --test search_bench -- --ignored --nocapture
   ```

4. **Local harness smoke test** (`crates/stratum-core/tests/smoke_local.rs`): reads your real local logs (copying `opencode.db` and its `-wal` into a temp directory), prints only aggregate counts and timings (never paths or payloads), and deletes the temporary index on exit:

   ```sh
   cargo test --release -p stratum-core --test smoke_local -- --ignored --nocapture
   ```

5. **Actual release CLI export test** (`src-tauri/src/cli_bridge_tests.rs`, test name `release_cli_safe_export`): build the release CLI and provide its absolute path through `STRATUM_RELEASE_CLI`. The test exercises an authenticated temporary bridge, redacted export, no-clobber, explicit force, protected paths, and private output permissions:

   ```sh
   cargo build --release --locked -p stratum-cli
   STRATUM_RELEASE_CLI="$PWD/target/release/stratum-cli" \
     cargo test --locked -p stratum release_cli_safe_export -- --ignored --nocapture
   ```

   On Windows, set `STRATUM_RELEASE_CLI` to the absolute `target\release\stratum-cli.exe` path in PowerShell before running the same Cargo test command. Without this environment variable, the test is skipped during a normal test run; explicitly selecting it with `--ignored` fails with `Set STRATUM_RELEASE_CLI`.

## CI Pipeline

GitHub Actions runs the cross-platform pipeline defined in [`.github/workflows/ci.yml`](../.github/workflows/ci.yml) on pushes and pull requests to `main`. The `ui` job builds the frontend once and uploads `ui/dist` as the `ui-dist` artifact; the `rust` matrix job (`needs: ui`) then downloads `ui-dist`, verifies all three desktop targets, and packages a host-specific standalone CLI artifact:

| Job | Runner | Steps |
| --- | --- | --- |
| **`ui`** | `ubuntu-24.04` | `pnpm install --frozen-lockfile` (in `ui/`), `pnpm --dir ui test`, `pnpm --dir ui build`, upload `ui/dist` as the `ui-dist` artifact |
| **`rust`** (`needs: ui`) | `ubuntu-24.04`, `macos-latest`, `windows-latest` | Download `ui-dist` to `ui/dist`, install GTK/WebKit2GTK 4.1 apt packages on Linux, run formatting, strict Clippy, and `cargo test --workspace`; verify and print the bundled SQLite version with the locked migration test; stage the release CLI with `node scripts/prepare-cli.mjs`; build the desktop using `TAURI_CONFIG` and `--locked --features custom-protocol`; smoke-test CLI help/version; package and upload `stratum-cli-<host-tuple>` |
