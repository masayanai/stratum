# Cross-Platform Build, Testing, and CI

**English** | [日本語](cross-platform.ja.md)

Stratum builds and runs natively on macOS, Windows 10/11 (MSVC + WebView2), and Linux (GTK 3 + WebKit2GTK 4.1). All Rust workspace crates use bundled SQLite (`rusqlite` with `bundled` feature), eliminating external SQLite library dependencies across platforms.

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

Standalone release binaries embed the built `ui/dist` assets via the `custom-protocol` Cargo feature (`src-tauri/Cargo.toml`) and embed the 10-trace sample dataset directly into the binary.

### macOS (`.app` and `.dmg`)

```sh
pnpm --dir ui install --frozen-lockfile
pnpm dlx @tauri-apps/cli@2 build --bundles app
```

- Output bundle: `target/release/bundle/macos/Stratum.app` (application identifier `io.github.masayanai.stratum`, icon `src-tauri/icons/icon.icns`).
- To build a `.dmg` installer as well, run `pnpm dlx @tauri-apps/cli@2 build` (or `--bundles dmg`).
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
- To create Windows installers (`.msi` / NSIS `.exe`), run `pnpm dlx @tauri-apps/cli@2 build`.

### Linux (`.deb` and `.AppImage`)

```sh
pnpm --dir ui install --frozen-lockfile
pnpm --dir ui build
cargo build --release --manifest-path src-tauri/Cargo.toml --features custom-protocol
./target/release/stratum
```

- To produce `.deb` and `.AppImage` packages, run `pnpm dlx @tauri-apps/cli@2 build`.
- Launch the desktop binary inside an X11 or Wayland graphical session.

## Platform-Specific Runtime Behavior

| Area | macOS | Windows | Linux |
| --- | --- | --- | --- |
| **SQLite index path** | `~/Library/Application Support/io.github.masayanai.stratum/stratum.sqlite3` | `%LOCALAPPDATA%\io.github.masayanai.stratum\stratum.sqlite3` | `$XDG_DATA_HOME/io.github.masayanai.stratum/stratum.sqlite3` (fallback `~/.local/share/...`) |
| **Home directory (`home_dir`)** | `$HOME` | `%USERPROFILE%`, then `%HOMEDRIVE%%HOMEPATH%` | `$HOME` |
| **File & root identity** | POSIX `(dev, ino)` | `winapi-util` `(volume_serial_number, file_index)` | POSIX `(dev, ino)` |
| **Path normalization** | Preserves `/` root, trims trailing `/` | Strips `\\?\` and `\\?\UNC\`, normalizes `\` to `/`, preserves `C:/` and `//server/share` | Preserves `/` root, trims trailing `/` |
| **Live watcher** | `notify` FSEvents + 2 s probe of 64 recent sources for deferred appends | `notify` ReadDirectoryChangesW + 2 s root/source probe | `notify` inotify + 2 s root/source probe |
| **Window theme sync** | `core:window:allow-set-theme` | `core:window:allow-set-theme` | `core:window:allow-set-theme` |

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

### Headless Linux Verification (No WebKit2GTK)

On servers, containers, or WSL environments without `webkit2gtk-4.1`, exclude the desktop binary crate (`stratum`) to verify all four core library crates (`stratum-types`, `stratum-adapters`, `stratum-analytics`, `stratum-core`):

```sh
cargo test --workspace --exclude stratum
cargo clippy --workspace --exclude stratum --all-targets -- -D warnings
```

### Opt-In Benchmarks and Local Smoke Test

Three tests are marked `#[ignore]` by default:

1. **Scale indexing & query benchmark** (`crates/stratum-core/tests/scale.rs`):
   ```sh
   cargo test --release -p stratum-core --test scale -- --ignored --nocapture
   ```
2. **Isolated CPU & peak RSS benchmark** (`crates/stratum-core/tests/perf_loop.rs`, requires Python 3 on macOS/Linux; set `STRATUM_SYNC_FILES=64` to run the 512 MiB decoded compressed stress case):
   ```sh
   cargo test --release -p stratum-core --test perf_loop -- --ignored --nocapture
   ```
3. **Local harness smoke test** (`crates/stratum-core/tests/smoke_local.rs`): reads your real local logs (copying `opencode.db` and its `-wal` into a temp directory), prints only aggregate counts and timings (never paths or payloads), and deletes the temporary index on exit:
   ```sh
   cargo test --release -p stratum-core --test smoke_local -- --ignored --nocapture
   ```

## CI Pipeline

GitHub Actions runs the cross-platform pipeline defined in [`.github/workflows/ci.yml`](../.github/workflows/ci.yml) on pushes and pull requests to `main`. The `ui` job builds the frontend once and uploads `ui/dist` as the `ui-dist` artifact; the `rust` matrix job (`needs: ui`) then downloads `ui-dist` and verifies all three desktop targets:

| Job | Runner | Steps |
| --- | --- | --- |
| **`ui`** | `ubuntu-24.04` | `pnpm install --frozen-lockfile` (in `ui/`), `pnpm --dir ui test`, `pnpm --dir ui build`, upload `ui/dist` as the `ui-dist` artifact |
| **`rust`** (`needs: ui`) | `ubuntu-24.04`, `macos-latest`, `windows-latest` | Download `ui-dist` to `ui/dist`, install GTK/WebKit2GTK 4.1 apt packages on Linux, `cargo fmt --all --check`, `cargo clippy --workspace --all-targets -- -D warnings`, `cargo test --workspace`, `cargo build --release --manifest-path src-tauri/Cargo.toml --features custom-protocol` |
