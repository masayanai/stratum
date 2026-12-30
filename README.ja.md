# Stratum

[English](README.md) | **日本語**

Stratum は、AI コーディングエージェントの実行軌跡を推論過程を軸に閲覧、リアルタイム監視、系譜追跡、コホート分析するためのデスクトップアプリケーションである。Rust と Tauri v2 で構築されており、ローカルのログを SQLite WAL データベースと FTS5 全文検索へ索引化する。実行中セッションの増分更新を監視しつつ、Hugging Face 互換データセットのインポートとエクスポートに対応する。

![Stratum の概要](docs/assets/stratum-overview-ja.png)

## 対応ハーネスとデータセット

Stratum は 6 種類のローカルハーネスからセッションログを自動検出し、変更を監視する。ローカルに保存した Hugging Face 互換データセットも取り込める。

| 取得元 | 自動検出パス | 形式と取り込み方式 |
| --- | --- | --- |
| **Codex** | `~/.codex/sessions/**/rollout-*.jsonl`、`~/.codex/archived_sessions/**/rollout-*.jsonl` | 追記型 JSONL |
| **Claude Code** | `~/.claude/projects/<project>/*.jsonl`、`.../subagents/agent-*.jsonl` | 追記型 JSONL |
| **OpenCode** | `<data_dir>/opencode/opencode.db`、`<data_dir>/opencode/exports/**/*.json` | 読み取り専用 SQLite WAL 増分スナップショット（`session_v2` と旧形式）および JSON エクスポート |
| **Pi Coding Agent** | `~/.pi/agent/sessions/**/*.jsonl` | 追記型 v3 JSONL |
| **mini-swe-agent** | `<data_dir>/mini-swe-agent/**/*.traj.json`、`~/.mini-swe-agent/**/*.traj.json` | v1 と v2 のスナップショット JSON |
| **DeepSeek Harness** | `~/.dsh/sessions/**/session.v3.jsonl.zstd` | Zstandard 圧縮 v3 JSONL |
| **Hugging Face データセット** | ドラッグアンドドロップまたはパス指定（10 件の SWE サンプルを同梱） | `.jsonl`、`.json`、`.gz`、`.zst`、`.parquet` |

`<data_dir>` は、macOS と Linux では絶対パスの `$XDG_DATA_HOME` と `~/.local/share` を指す。Windows ではこれらに加えて `%LOCALAPPDATA%` と `%APPDATA%` を参照する。ホームディレクトリは Unix では `$HOME`、Windows では `%USERPROFILE%`（未設定時は `%HOMEDRIVE%%HOMEPATH%`）から解決する。検出規則、対応スキーマ、機密情報の伏字化の詳細は [docs/harnesses-and-datasets.ja.md](docs/harnesses-and-datasets.ja.md) にまとめている。

## 主な機能

以下の 7 つの機能群によって、単一セッションの精査から複数セッションの傾向把握までを一貫して行える。

- **推論中心の軌跡ビュー**：仮想スクロール対応のエピソード表示、異常マーカー付きタイムラインスクラバー、ステップ絞り込み（すべて、推論、編集、シェル、サブエージェント、エラー）、連続した読み取りと検索の折りたたみ、実行中セッションの自動追従を備える。詳細パネルでは出力、差分、引数、生 JSON の全文を必要に応じて遅延読み込みする。
- **サブエージェントとハーネス横断の系譜表示**：各ハーネス固有のサブエージェント起動、OpenCode と Pi のフォーク、シェル経由のヘッドレス CLI 実行（`codex exec`、`claude -p`、`opencode run`、`pi -p` または `--mode json`、`dsh --profile headless`。シェルスクリプトやラッパーコマンド経由も含む）を親子関係として結合する。親軌跡の中で子軌跡のステップを展開でき、推定リンクには一致度と根拠を表示する。
- **プロジェクトによる絞り込み**：Unix パス、Windows ドライブパス、UNC パスを正規化した作業ディレクトリ単位でセッションを集計し、件数、エラー件数、フォルダ未設定の区分をサイドバーに表示する。
- **コホート分析とクラスタリング**：一致した全セッションを対象にモデル分布、評価報酬、合格率を集計する。直近 1,000 件の事前計算済みプロファイルを用いて、64 置換の MinHash と最大 96 語の疎 TF-IDF コサイン類似度に基づく PAM メドイドクラスタリング、7 段階の認知フェーズ集計、ツール別エラー数、5 種類の行動異常検出を実行する。
- **日本語と英語の切り替えと外観テーマ**：システム言語に応じた自動判定と画面上の言語切替（`EN` と `日本語`）を提供する。外観はライト、ダーク、自動（システム設定に追従）の 3 種を切り替えられ、ネイティブウィンドウ枠にも反映する。
- **Web Speech API による音声読み上げ**：軌跡の要約を英語または日本語で生成し、プラットフォームの Web Speech API（`speechSynthesis`）を用いて詳細パネルから読み上げる。
- **データセットのインポートと伏字付きエクスポート**：チャット形式、ShareGPT と Hermes 形式、SWE の action と observation 形式を JSON、JSONL、gzip、Zstd、Parquet から取り込む。同梱の 10 件のサンプルは、インポート画面の「サンプルデータセットを使う」から読み込める。エクスポート時は Hugging Face 互換 JSONL へ書き出し、既定で機密情報とホームディレクトリパスを伏字化する。

## 対応プラットフォームと索引ファイルの保存先

Stratum は **macOS**（`.app`、`.dmg`）、**Windows 10 と 11**（`.exe`、MSVC、WebView2）、**Linux**（WebKit2GTK 4.1、`.deb`、`.AppImage`）に対応する。

| プラットフォーム | ローカル SQLite 索引ファイル |
| --- | --- |
| **macOS** | `~/Library/Application Support/io.github.masayanai.stratum/stratum.sqlite3` |
| **Windows** | `%LOCALAPPDATA%\io.github.masayanai.stratum\stratum.sqlite3` |
| **Linux** | `$XDG_DATA_HOME/io.github.masayanai.stratum/stratum.sqlite3`（未設定時は `~/.local/share/io.github.masayanai.stratum/stratum.sqlite3`） |

起動時に古いバージョンの索引を検出すると、スキーマ `user_version = 4` へインプレース移行する。索引ファイルにはプロンプト、ツール出力、インポート済みデータが含まれるため、機密情報を含むローカルデータとして取り扱う必要がある。

## キーボードショートカット

画面操作とステップ移動には以下のショートカットを利用できる。入力欄にフォーカスがある間は、修飾キーなしのショートカットを無効化する。

| キー | 動作 |
| --- | --- |
| `Cmd/Ctrl + K` | コマンドパレットと全文検索を開く、または閉じる |
| `Cmd/Ctrl + B` | 軌跡一覧サイドバーの表示を切り替える |
| `/` | 軌跡の検索欄にフォーカスする |
| `1`、`2`、`3` | 軌跡、系譜、コホート分析の各ビューへ切り替える |
| `j`、`k` または `↓`、`↑` | 次のステップ、または前のステップを選択する |
| `Shift + J`、`Shift + K` | 次の軌跡、または前の軌跡を開く |
| `[`、`]` | 親の軌跡、または子の軌跡へ移動する |
| `Enter` | 選択中ステップの詳細パネルを開く |
| `Space` | 選択中ステップ、または折りたたまれた調査グループを開閉する |
| `e` | 次のエラーステップへ移動する |
| `i` | 詳細パネルの表示を切り替える |
| `Esc` | 詳細パネルを閉じる、またはステップ選択を解除する |

## クイックスタートとビルド手順

### 前提ツール

安定版の **Rust**（Edition 2021）、**Node.js**、**pnpm**、および OS ごとの Tauri v2 依存関係を用意する。

- **macOS**：Xcode Command Line Tools（`xcode-select --install`）。
- **Windows 10 と 11**：Visual Studio Build Tools（「C++ によるデスクトップ開発」ワークロード）、Windows SDK、Microsoft Edge WebView2 Runtime。
- **Linux（Ubuntu 24.04）**：
  ```sh
  sudo apt install build-essential pkg-config libwebkit2gtk-4.1-dev libgtk-3-dev \
    libayatana-appindicator3-dev librsvg2-dev libssl-dev libxdo-dev
  ```

### 開発モードでの起動

リポジトリのルートディレクトリで以下を実行する。

```sh
pnpm --dir ui install --frozen-lockfile
pnpm --dir ui dev
```

ブラウザで `http://localhost:1420` を開くと、モックデータを用いたフロントエンド単体の確認ができる。実際のローカルログを読み込むデスクトップ開発では、Vite を起動したまま別の端末で Rust 側を起動する。

```sh
cargo run --manifest-path src-tauri/Cargo.toml
```

### リリースビルドとバンドル作成

各プラットフォームでのリリースビルド手順を示す。

**macOS（`.app`、`.dmg`）**

```sh
pnpm --dir ui install --frozen-lockfile
pnpm dlx @tauri-apps/cli@2 build --bundles app
# ローカル実行用のアドホック署名（必要な場合）
codesign --force --deep --sign - target/release/bundle/macos/Stratum.app
```

`.dmg` イメージを作成する場合は `--bundles dmg` を指定するか、`--bundles` オプションを省略する。

**Windows 10 と 11（PowerShell）**

```powershell
pnpm --dir ui install --frozen-lockfile
pnpm --dir ui build
cargo build --release --manifest-path src-tauri/Cargo.toml --features custom-protocol
.\target\release\stratum.exe
```

**Linux**

```sh
pnpm --dir ui install --frozen-lockfile
pnpm --dir ui build
cargo build --release --manifest-path src-tauri/Cargo.toml --features custom-protocol
./target/release/stratum
```

Tauri v2 CLI（`pnpm dlx @tauri-apps/cli@2 build`）を使うと、プラットフォーム別の配布パッケージ（`.dmg`、`.msi`、NSIS `.exe`、`.deb`、`.AppImage`）を `target/release/bundle/` 配下へ出力できる。

### テストと検証

フロントエンドとワークスペース全体のテストおよび静的解析は、以下のコマンドで実行する。

```sh
pnpm --dir ui test
pnpm --dir ui build
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
cargo fmt --all --check
```

WebKit2GTK を備えないヘッドレス Linux 環境では、デスクトップクレートを除外して 4 つのライブラリクレートを検証できる。

```sh
cargo test --workspace --exclude stratum
cargo clippy --workspace --exclude stratum --all-targets -- -D warnings
```

ベンチマークと実ログを用いたスモークテストは既定で無効化されており、明示的に実行する。

```sh
cargo test --release -p stratum-core --test scale -- --ignored --nocapture
cargo test --release -p stratum-core --test perf_loop -- --ignored --nocapture
cargo test --release -p stratum-core --test smoke_local -- --ignored --nocapture
```

## 詳細ドキュメント

設計、ハーネス仕様、ビルド環境の詳細は以下の文書にまとめている。

- [アーキテクチャ設計](docs/architecture.ja.md)（[English](docs/architecture.md)）
- [対応ハーネス、データセット、プライバシー設計](docs/harnesses-and-datasets.ja.md)（[English](docs/harnesses-and-datasets.md)）
- [クロスプラットフォームのビルド、テスト、CI](docs/cross-platform.ja.md)（[English](docs/cross-platform.md)）
- [共有型と IPC 契約](crates/stratum-types/README.md)

## ライセンス

Stratum は **GNU Affero General Public License v3.0**（`AGPL-3.0-only`）の下で公開している。ライセンスの全文は [LICENSE](LICENSE) に記載している。

## 商標について

Stratum は独立したオープンソースプロジェクトである。Stratum は OpenAI、Anthropic、Anomaly/OpenCode、Earendil Works、Princeton/SWE-agent、DeepSeek、Hugging Face のいずれとも提携しておらず、これらの組織による承認や後援も受けていない。画面上に表示される製品名、ロゴ、ブランドは、それぞれの権利者に帰属する。これらの名称と標章は、対応する軌跡形式およびハーネスを識別する目的でのみ使用している。
