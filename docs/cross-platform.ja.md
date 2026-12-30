# クロスプラットフォームのビルド、テスト、CI

[English](cross-platform.md) | **日本語**

Stratum は macOS、Windows 10 と 11（MSVC と WebView2）、Linux（GTK 3 と WebKit2GTK 4.1）の各環境でネイティブにビルドおよび実行できる。Rust ワークスペースは同梱版 SQLite（`rusqlite` の `bundled` 機能）を使用するため、OS 側への SQLite ライブラリ導入は不要である。

## 各プラットフォームの前提環境

### 共通ツールチェーン

- **Rust**：安定版ツールチェーン（Edition 2021）および `cargo`、`rustfmt`、`clippy`。
- **Node.js と pnpm**：LTS 版の Node.js と `pnpm`（依存固定ファイルは `ui/pnpm-lock.yaml`）。

### macOS

- **Xcode Command Line Tools**：
  ```sh
  xcode-select --install
  ```
- Apple Silicon（`aarch64-apple-darwin`）と Intel（`x86_64-apple-darwin`）の両ターゲットに対応する。

### Windows 10 と 11（MSVC）

- **Rust MSVC ターゲット**：`x86_64-pc-windows-msvc`（または `aarch64-pc-windows-msvc`）。
- **Visual Studio Build Tools**：「C++ によるデスクトップ開発」ワークロードと Windows 10 または 11 SDK。
- **WebView2 Runtime**：Windows 11 には標準搭載されている。Windows 10 で未導入の場合は Microsoft Edge WebView2 Evergreen Runtime を導入する。

### Linux（Ubuntu 24.04）

GTK および WebKit2GTK 4.1 の開発パッケージを導入する。

```sh
sudo apt update
sudo apt install build-essential pkg-config \
  libwebkit2gtk-4.1-dev libgtk-3-dev \
  libayatana-appindicator3-dev librsvg2-dev \
  libssl-dev libxdo-dev
```

## 開発時の実行手順

`src-tauri/tauri.conf.json` は `http://localhost:1420` の Vite 開発サーバーを参照するよう構成されている（`beforeDevCommand: "pnpm dev"`、`beforeBuildCommand: "pnpm build"`、`frontendDist: "../ui/dist"`）。

1. リポジトリルートでフロントエンド依存関係を導入する。
   ```sh
   pnpm --dir ui install --frozen-lockfile
   ```
2. フロントエンド開発サーバーを起動する。
   ```sh
   pnpm --dir ui dev
   ```
   通常のブラウザで `http://localhost:1420` を開くと、`ui/src/api/mock/` の決定的なモック軌跡を用いて UI 単体の動作確認ができる。
3. 別の端末で Tauri デスクトップ本体を起動し、ローカルログへ接続する。
   ```sh
   cargo run --manifest-path src-tauri/Cargo.toml
   ```

## リリースビルドと配布パッケージの作成

Cargo の `custom-protocol` 機能（`src-tauri/Cargo.toml`）を有効にしてビルドすると、`ui/dist` と 10 件の SWE サンプルデータセットをバイナリ内へ埋め込んだ単体実行ファイルを生成できる。

### macOS（`.app` と `.dmg`）

```sh
pnpm --dir ui install --frozen-lockfile
pnpm dlx @tauri-apps/cli@2 build --bundles app
```

- 出力バンドルは `target/release/bundle/macos/Stratum.app` である（アプリ識別子 `io.github.masayanai.stratum`、アイコン `src-tauri/icons/icon.icns`）。
- `.dmg` インストーラを作成する場合は `pnpm dlx @tauri-apps/cli@2 build`（または `--bundles dmg`）を実行する。
- 未署名のローカルビルドを手元の端末で実行する場合は、アドホック署名を付与して `/Applications` へ配置する。
  ```sh
  codesign --force --deep --sign - target/release/bundle/macos/Stratum.app
  codesign --verify --deep --strict --verbose=2 target/release/bundle/macos/Stratum.app
  ditto target/release/bundle/macos/Stratum.app /Applications/Stratum.app
  ```

### Windows 10 と 11（`.exe`、`.msi`、NSIS）

リポジトリルートで PowerShell から次を実行する。

```powershell
pnpm --dir ui install --frozen-lockfile
pnpm --dir ui build
cargo build --release --manifest-path src-tauri/Cargo.toml --features custom-protocol
.\target\release\stratum.exe
```

- リリースビルドでは `#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]` が有効になり、`stratum.exe` はコンソールウィンドウを開かずにネイティブ GUI アプリとして起動する。7 サイズを収めた `src-tauri/icons/icon.ico` も実行ファイルに埋め込まれる。
- `.msi` や NSIS `.exe` インストーラを生成する場合は `pnpm dlx @tauri-apps/cli@2 build` を実行する。

### Linux（`.deb` と `.AppImage`）

```sh
pnpm --dir ui install --frozen-lockfile
pnpm --dir ui build
cargo build --release --manifest-path src-tauri/Cargo.toml --features custom-protocol
./target/release/stratum
```

- `.deb` および `.AppImage` パッケージを作成する場合は `pnpm dlx @tauri-apps/cli@2 build` を実行する。
- デスクトップバイナリは X11 または Wayland のグラフィカルセッション内で起動する。

## プラットフォームごとの実行時差異

各 OS におけるパス解決、ファイル識別、監視方式の違いを次の表にまとめる。

| 項目 | macOS | Windows | Linux |
| --- | --- | --- | --- |
| **SQLite 索引の保存先** | `~/Library/Application Support/io.github.masayanai.stratum/stratum.sqlite3` | `%LOCALAPPDATA%\io.github.masayanai.stratum\stratum.sqlite3` | `$XDG_DATA_HOME/io.github.masayanai.stratum/stratum.sqlite3`（未設定時は `~/.local/share/...`） |
| **ホームディレクトリ（`home_dir`）** | `$HOME` | `%USERPROFILE%`、次に `%HOMEDRIVE%%HOMEPATH%` | `$HOME` |
| **ファイルとディレクトリの識別子** | POSIX `(dev, ino)` | `winapi-util` の `(volume_serial_number, file_index)` | POSIX `(dev, ino)` |
| **パス正規化** | `/` ルートを保持し末尾 `/` を除去 | `\\?\` と `\\?\UNC\` を除去して `\` を `/` へ変換し、`C:/` と `//server/share` を保持 | `/` ルートを保持し末尾 `/` を除去 |
| **ライブ監視** | `notify`（FSEvents）と直近 64 ソースの 2 秒定期プローブ | `notify`（ReadDirectoryChangesW）と 2 秒定期プローブ | `notify`（inotify）と 2 秒定期プローブ |
| **ウィンドウ枠テーマ連動** | `core:window:allow-set-theme` | `core:window:allow-set-theme` | `core:window:allow-set-theme` |

## テスト、静的解析、ベンチマーク

### ワークスペース全体の標準検証

```sh
pnpm --dir ui test
pnpm --dir ui build
cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

既定の Rust テストはすべて `fixtures/` 配下の決定的なデータと一時ディレクトリのみを使用し、利用者の実ホームディレクトリを読み取らない。`crates/stratum-core/tests/end_to_end.rs` は独立した一時ホーム環境で子プロセス実行を行い、Unix 固有の権限エラーテストは Windows では自動的に除外される。

### ヘッドレス Linux での検証（WebKit2GTK なし）

`webkit2gtk-4.1` を導入できないサーバー、コンテナ、WSL 環境では、デスクトップバイナリクレート（`stratum`）を除外して 4 つのライブラリクレート（`stratum-types`、`stratum-adapters`、`stratum-analytics`、`stratum-core`）を検証する。

```sh
cargo test --workspace --exclude stratum
cargo clippy --workspace --exclude stratum --all-targets -- -D warnings
```

### 明示実行のベンチマークとローカルスモークテスト

次の 3 種のテストは既定で `#[ignore]` が付いている。

1. **大量索引化とクエリのベンチマーク**（`crates/stratum-core/tests/scale.rs`）：
   ```sh
   cargo test --release -p stratum-core --test scale -- --ignored --nocapture
   ```
2. **プロセス分離型 CPU 時間とピーク RSS ベンチマーク**（`crates/stratum-core/tests/perf_loop.rs`、macOS と Linux で Python 3 が必要。`STRATUM_SYNC_FILES=64` を指定すると展開後 512 MiB の圧縮負荷試験を実行する）：
   ```sh
   cargo test --release -p stratum-core --test perf_loop -- --ignored --nocapture
   ```
3. **ローカル実ログのスモークテスト**（`crates/stratum-core/tests/smoke_local.rs`）：ローカルログを読み取り（`opencode.db` と `-wal` は一時ディレクトリへ複製）、集計件数と所要時間のみを出力したうえで一時索引を削除する。パスや本文は出力しない。
   ```sh
   cargo test --release -p stratum-core --test smoke_local -- --ignored --nocapture
   ```

## CI パイプライン

GitHub Actions は [`.github/workflows/ci.yml`](../.github/workflows/ci.yml) で定義されたクロスプラットフォーム CI パイプラインを `main` ブランチへの push および pull request 時に実行する。`ui` ジョブがフロントエンドを 1 回ビルドして `ui/dist` を `ui-dist` アーティファクトとしてアップロードし、後続の `rust` マトリクスジョブ（`needs: ui`）が `ui-dist` を展開して 3 つの OS ターゲットを検証する。

| ジョブ | ランナー | 主な実行手順 |
| --- | --- | --- |
| **`ui`** | `ubuntu-24.04` | `ui/` で `pnpm install --frozen-lockfile`、`pnpm --dir ui test`、`pnpm --dir ui build`、`ui/dist` を `ui-dist` アーティファクトとしてアップロード |
| **`rust`**（`needs: ui`） | `ubuntu-24.04`、`macos-latest`、`windows-latest` | `ui-dist` を `ui/dist` へダウンロード、Linux のみ GTK と WebKit2GTK 4.1 の apt パッケージを導入、`cargo fmt --all --check`、`cargo clippy --workspace --all-targets -- -D warnings`、`cargo test --workspace`、`cargo build --release --manifest-path src-tauri/Cargo.toml --features custom-protocol` |
