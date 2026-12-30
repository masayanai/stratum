# クロスプラットフォームのビルド、テスト、CI

[English](cross-platform.md) | **日本語**

Stratum は macOS、Windows 10 と 11（MSVC と WebView2）、Linux（GTK 3 と WebKit2GTK 4.1）の各環境でネイティブにビルドおよび実行できる。SQLite にアクセスする Rust クレートは同梱版 SQLite 3.55.0（`rusqlite` の `bundled` 機能）を使用するため、OS 側への SQLite ライブラリ導入は不要である。移行テストでは実行時ライブラリが同梱ヘッダと一致することと、SQLite 3.54.0 以降であることを検査する。CI は検証済みのバージョンを出力する。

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

Cargo の `custom-protocol` 機能（`src-tauri/Cargo.toml`）を有効にしてビルドすると、`ui/dist` と 10 件の SWE サンプルデータセットをバイナリ内へ埋め込んだ単体実行ファイルを生成できる。`custom-protocol` を指定しないリリースビルドはコンパイル時の検査で失敗するため、開発サーバーをデスクトップ IPC の信頼先とする実行ファイルをリリースモードで生成できない。デバッグ開発ビルドでは、Vite サーバーと `cargo run --manifest-path src-tauri/Cargo.toml` を引き続き使用できる。

### macOS（`.app` と `.dmg`）

```sh
pnpm --dir ui install --frozen-lockfile
pnpm dlx @tauri-apps/cli@2 build --features custom-protocol --config src-tauri/tauri.release.conf.json --bundles app
```

- 出力バンドルは `target/release/bundle/macos/Stratum.app` である（アプリ識別子 `io.github.masayanai.stratum`、アイコン `src-tauri/icons/icon.icns`）。
- `.dmg` インストーラを作成する場合は `pnpm dlx @tauri-apps/cli@2 build --features custom-protocol --config src-tauri/tauri.release.conf.json`（または `--bundles dmg`）を実行する。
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
- `.msi` や NSIS `.exe` インストーラを生成する場合は `pnpm dlx @tauri-apps/cli@2 build --features custom-protocol --config src-tauri/tauri.release.conf.json` を実行する。

### Linux（`.deb` と `.AppImage`）

```sh
pnpm --dir ui install --frozen-lockfile
pnpm --dir ui build
cargo build --release --manifest-path src-tauri/Cargo.toml --features custom-protocol
./target/release/stratum
```

- `.deb` および `.AppImage` パッケージを作成する場合は `pnpm dlx @tauri-apps/cli@2 build --features custom-protocol --config src-tauri/tauri.release.conf.json` を実行する。
- デスクトップバイナリは X11 または Wayland のグラフィカルセッション内で起動する。

## CLI のビルド、sidecar 同梱、アーティファクト

### 単体 CLI のビルドとテスト

CLI のビルドには Node.js と WebKit2GTK を必要とせず、ビルド時にデスクトップを起動する必要もない。クエリ実行時には、CLI アクセスを有効にしたデスクトップの起動が必要である。リポジトリルートで次を実行する。

```sh
cargo test -p stratum-cli
cargo build --release --locked -p stratum-cli
./target/release/stratum-cli --help
./target/release/stratum-cli --version
```

実行ファイルは macOS と Linux では `target/release/stratum-cli`、Windows では `target\release\stratum-cli.exe` である。Cargo のバイナリディレクトリにインストールする場合は次を実行する。

```sh
cargo install --path crates/stratum-cli --locked
```

### デスクトップ sidecar のステージング

`node scripts/prepare-cli.mjs` は、デスクトップのリリース設定で使う CLI をビルドする。`TAURI_ENV_TARGET_TRIPLE` が設定されていればそれを使い、未設定なら `rustc --print host-tuple` の値を使って次を実行する。

```sh
target="${TAURI_ENV_TARGET_TRIPLE:-$(rustc --print host-tuple)}"
cargo build --locked --release -p stratum-cli \
  --target "$target" --target-dir target
```

スクリプトはターゲット別実行ファイルを `target/<target>/release/` に出力し、`target/sidecars/stratum-cli-<target>`（Windows では `.exe` 付き）へコピーする。`<target>` は選択されたホストまたは指定したターゲットトリプルである。`src-tauri/tauri.release.conf.json` はこの sidecar を `bundle.externalBin` に宣言する。Tauri は CLI をデスクトップ実行ファイルの隣へコピーするときにターゲット接尾辞を取り除く。

CI と同じ直接リリースビルドでは、`ui/dist` を生成して CLI をステージングしたうえで、Cargo にリリース設定を指定する。

```sh
pnpm --dir ui install --frozen-lockfile
pnpm --dir ui build
node scripts/prepare-cli.mjs
TAURI_CONFIG="$(cat src-tauri/tauri.release.conf.json)" \
  cargo build --release --locked --manifest-path src-tauri/Cargo.toml --features custom-protocol
```

`custom-protocol` 機能には生成済みの `ui/dist` が必要であり、クリーンなチェックアウトには含まれていない。ここでの `TAURI_CONFIG` は直接 Cargo をビルドするための指定であり、Tauri CLI の `--config` オプションの代わりには使わない。

このリリース設定は Tauri の `beforeBuildCommand` に `node ../scripts/prepare-cli.mjs` も追加する。そのため、同じ設定で Tauri CLI のバンドルビルドを実行すると、フロントエンドのビルドと sidecar のステージングを自動的に行う。

```sh
pnpm dlx @tauri-apps/cli@2 build --features custom-protocol --config src-tauri/tauri.release.conf.json
```

PowerShell で直接 Cargo をビルドする場合は、`ui/dist` の生成と CLI のステージング後に `$env:TAURI_CONFIG = Get-Content src-tauri/tauri.release.conf.json -Raw` を実行して設定する。同梱 CLI は `stratum` または `stratum.exe` の隣に配置され、macOS では `Stratum.app/Contents/MacOS/stratum-cli` になる。AppImage で使う場合は、一時マウントを `PATH` に追加せず、単体 CLI アーティファクトまたは `cargo install` を使う。

### CI の CLI アーティファクト

CI は `rust` マトリクスのランナーごとに CLI をビルドしてステージングし、リリース sidecar を含むデスクトップをビルドする。その後、`stratum-cli --help` と `--version` のスモークテストを行い、`stratum-cli-<host-tuple>` という名前のワークフローアーティファクトをアップロードする。

| ランナー OS | アーティファクト内のパッケージ | 内容 |
| --- | --- | --- |
| macOS と Linux | `stratum-cli-<host-tuple>.tar.gz` | 実行ファイル `stratum-cli`。tar アーカイブが実行権限を保持する |
| Windows | `stratum-cli.exe` | 単体の Windows 実行ファイル |

GitHub は各ワークフローアーティファクトを ZIP ファイルとしてダウンロードする。macOS と Linux では、利用前に内側の tar アーカイブを展開する。CI は `if-no-files-found: error` でアップロードを検査するが、署名済みリリースや自動更新の経路は定義していない。

実行時の設定と PATH の例は [CLI と AI エージェントからのアクセス](cli.ja.md) を参照する。

## プラットフォームごとの実行時差異

各 OS におけるパス解決、ファイル識別、監視方式の違いを次の表にまとめる。

| 項目 | macOS | Windows | Linux |
| --- | --- | --- | --- |
| **SQLite 索引の保存先** | `~/Library/Application Support/io.github.masayanai.stratum/stratum.sqlite3` | `%LOCALAPPDATA%\io.github.masayanai.stratum\stratum.sqlite3` | `$XDG_DATA_HOME/io.github.masayanai.stratum/stratum.sqlite3`（未設定時は `~/.local/share/...`） |
| **CLI 検出状態** | `~/Library/Application Support/io.github.masayanai.stratum/cli/auth.json` | `%LOCALAPPDATA%\io.github.masayanai.stratum\cli\auth.json` | `$XDG_DATA_HOME/io.github.masayanai.stratum/cli/auth.json`（未設定時は `~/.local/share/...`） |
| **ホームディレクトリ（`home_dir`）** | `$HOME` | `%USERPROFILE%`、次に `%HOMEDRIVE%%HOMEPATH%` | `$HOME` |
| **ファイルとディレクトリの識別子** | POSIX `(dev, ino)` | `winapi-util` の `(volume_serial_number, file_index)` | POSIX `(dev, ino)` |
| **パス正規化** | `/` ルートを保持し末尾 `/` を除去 | `\\?\` と `\\?\UNC\` を除去して `\` を `/` へ変換し、`C:/` と `//server/share` を保持 | `/` ルートを保持し末尾 `/` を除去 |
| **ライブ監視** | `notify`（FSEvents）と直近 64 ソースの 2 秒定期プローブ | `notify`（ReadDirectoryChangesW）と 2 秒定期プローブ | `notify`（inotify）と 2 秒定期プローブ |
| **ウィンドウ枠テーマ連動** | `core:window:allow-set-theme` | `core:window:allow-set-theme` | `core:window:allow-set-theme` |
| **非公開索引と単一インスタンスロック** | `0700` のアプリケーションディレクトリ。所有者が現在のユーザーで、ハードリンクのない `0600` の通常ファイルとして索引、ロック、SQLite サイドカーを保護 | 現在のユーザーの LocalAppData 所有者と DACL を検査。永続 ACL を必須とし、リパースポイントとハードリンクのない通常ファイルを要求 | macOS と同じ |

デスクトップは索引の読み取りと回復の前に、本体と `.lock`、`-wal`、`-shm`、`-journal` の各パスを検査する。単一インスタンスロックはプロセス終了まで保持し、ロックファイルは削除しない。同じアプリケーションデータディレクトリを使う 2 つ目のデスクトップは、ストアを開く前と CLI 検出状態を復元する前に停止する。エクスポートの一時ファイルは Unix では `0600` とし、Windows では永続 ACL に対応したファイルシステム上で所有者だけに許可した保護 DACL を設定する。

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

CI は次のコマンドで同梱 SQLite の実行時バージョンと移行処理も検証し、バージョンを出力する。

```sh
cargo test --locked --workspace --test migration -- --nocapture
```

### ヘッドレス Linux での検証（WebKit2GTK なし）

`webkit2gtk-4.1` を導入できないサーバー、コンテナ、WSL 環境では、デスクトップバイナリクレート（`stratum`）を除外して 4 つのライブラリクレート（`stratum-types`、`stratum-adapters`、`stratum-analytics`、`stratum-core`）と `stratum-cli` のバイナリクレートを検証する。

```sh
cargo test --workspace --exclude stratum
cargo clippy --workspace --exclude stratum --all-targets -- -D warnings
```

### 明示実行のベンチマークとローカルスモークテスト

次の 4 種の `stratum-core` テストは既定で `#[ignore]` が付いている。デスクトップクレートにも、後述する `release_cli_safe_export` が明示実行用のテストとしてある。

1. **大量索引化とクエリのベンチマーク**（`crates/stratum-core/tests/scale.rs`）：

   ```sh
   cargo test --release -p stratum-core --test scale -- --ignored --nocapture
   ```

2. **プロセス分離型 CPU 時間とピーク RSS ベンチマーク**（`crates/stratum-core/tests/perf_loop.rs`、macOS と Linux で Python 3 が必要。`STRATUM_SYNC_FILES=64` を指定すると展開後 512 MiB の圧縮負荷試験を実行する）：

   ```sh
   cargo test --release -p stratum-core --test perf_loop -- --ignored --nocapture
   ```

3. **多言語検索ベンチマーク**（`crates/stratum-core/tests/search_bench.rs`）：合成データからディスク上の索引を構築し、スキーマバージョン、データベースサイズ、検索時間の中央値を報告する。環境固有の測定値であり、スキーマ間の比較や性能保証ではない。

   ```sh
   cargo test --release -p stratum-core --test search_bench -- --ignored --nocapture
   ```

4. **ローカル実ログのスモークテスト**（`crates/stratum-core/tests/smoke_local.rs`）：ローカルログを読み取り（`opencode.db` と `-wal` は一時ディレクトリへ複製）、集計件数と所要時間のみを出力したうえで一時索引を削除する。パスや本文は出力しない。

   ```sh
   cargo test --release -p stratum-core --test smoke_local -- --ignored --nocapture
   ```

5. **リリース CLI 本体を使うエクスポートテスト**（`src-tauri/src/cli_bridge_tests.rs`、テスト名 `release_cli_safe_export`）：リリース CLI をビルドし、その絶対パスを `STRATUM_RELEASE_CLI` に設定する。認証付きの一時ブリッジを使い、伏字付きエクスポート、既存ファイルの保護、明示的な force、保護パス、非公開の出力権限を検査する。

   ```sh
   cargo build --release --locked -p stratum-cli
   STRATUM_RELEASE_CLI="$PWD/target/release/stratum-cli" \
     cargo test --locked -p stratum release_cli_safe_export -- --ignored --nocapture
   ```

   Windows では、PowerShell で `STRATUM_RELEASE_CLI` に `target\release\stratum-cli.exe` の絶対パスを設定してから、同じ Cargo テストコマンドを実行する。この環境変数が未設定の場合、通常のテスト実行ではスキップされるが、`--ignored` で明示すると `Set STRATUM_RELEASE_CLI` のエラーで失敗する。

## CI パイプライン

GitHub Actions は [`.github/workflows/ci.yml`](../.github/workflows/ci.yml) で定義されたクロスプラットフォーム CI パイプラインを `main` ブランチへの push および pull request 時に実行する。`ui` ジョブがフロントエンドを 1 回ビルドして `ui/dist` を `ui-dist` アーティファクトとしてアップロードする。後続の `rust` マトリクスジョブ（`needs: ui`）は `ui-dist` を展開して 3 つの OS ターゲットを検証し、ホスト別の単体 CLI アーティファクトを作成する。

| ジョブ | ランナー | 主な実行手順 |
| --- | --- | --- |
| **`ui`** | `ubuntu-24.04` | `ui/` で `pnpm install --frozen-lockfile`、`pnpm --dir ui test`、`pnpm --dir ui build`、`ui/dist` を `ui-dist` アーティファクトとしてアップロード |
| **`rust`**（`needs: ui`） | `ubuntu-24.04`、`macos-latest`、`windows-latest` | `ui-dist` を `ui/dist` へダウンロードし、Linux のみ GTK と WebKit2GTK 4.1 の apt パッケージを導入する。フォーマット、厳格な Clippy、`cargo test --workspace` を実行する。ロックファイルを使う移行テストで同梱 SQLite のバージョンを検証して出力する。`node scripts/prepare-cli.mjs` でリリース CLI をステージングし、`TAURI_CONFIG` と `--locked --features custom-protocol` でデスクトップをビルドする。CLI の help と version をスモークテストして `stratum-cli-<host-tuple>` をアップロードする。 |
