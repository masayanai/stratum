# Stratum のアーキテクチャ設計

[English](architecture.md) | **日本語**

Stratum は、軌跡データ契約、ハーネス別アダプタ、行動分析エンジン、SQLite 索引、デスクトップ本体を 5 つの Rust クレートへ分割し、React と TypeScript のフロントエンド（`ui/`）と組み合わせた構成をとる。構文解析、索引更新、SQLite クエリはすべて Tauri のブロッキングワーカースレッド上で実行し、UI スレッドを阻害しない。各読み取りリクエストは独立した読み取り専用の WAL スナップショットを参照する。

## ワークスペース構成

リポジトリのディレクトリ構成は以下の通りである。

```text
stratum/
├── crates/
│   ├── stratum-types/      # 共有軌跡モデル、各種トレイト（IPC、分析、取り込み）、パス正規化、シェル起動検出
│   ├── stratum-adapters/   # 6 ハーネスのアダプタ、Hugging Face データセット入出力、機密情報伏字化
│   ├── stratum-analytics/  # 純 Rust 製の認知フェーズ分類、異常検出、MinHash/TF-IDF 類似度、PAM クラスタリング、要約生成
│   └── stratum-core/       # SQLite WAL v6 ストア、FTS5 検索、有界並列同期、ライブ監視、系譜解決
├── src-tauri/              # Tauri v2 デスクトップバイナリ（10 個の非同期 IPC コマンド、ウィンドウおよびイベント制御）
├── ui/                     # React 19、TypeScript、Vite、@tanstack/react-virtual によるフロントエンド
└── fixtures/               # 決定的なテストフィクスチャおよび同梱の 10 件 SWE サンプル
```

各クレートの依存関係と責務は次の表に整理される。

| クレート | 主な依存 | 責務 |
| --- | --- | --- |
| `stratum-types` | `serde`、`serde_json`、`anyhow`、`shell-words` | 通信用の共有型（`SessionSummary`、`TrajectoryEvent`、`LineageEdge`、`SessionFilter`、`SessionProfile`）、`HarnessAdapter` と `Analytics` トレイト、OS 横断のパス関数（`home_dir`、`project_key`、`normalize_cwd`）、非実行型の `SpawnHint::from_shell`。 |
| `stratum-adapters` | `stratum-types`、`rusqlite`、`parquet`、`zstd`、`flate2`、`regex`、`time` | 6 種のローカルハーネスに対する自動検出と解析、Hugging Face データセットの入出力、`include_bytes!` によるサンプル同梱、索引化前およびエクスポート前の機密情報伏字化。 |
| `stratum-analytics` | `stratum-types`（標準ライブラリのみ） | 7 段階の認知フェーズ分類、5 種類の行動異常検出、64 置換 MinHash と疎 TF-IDF コサイン類似度、メドイドクラスタリング、英語の要約文および音声読み上げ用テキストの生成。 |
| `stratum-core` | `stratum-types`、`stratum-analytics`、`rusqlite`（同梱版）、`notify`、`regex`、`winapi-util`（Windows のみ） | スキーマ v6 への移行、FTS5 索引、メモリ上限付き並列同期、OpenCode DB の増分同期、ファイル監視、系譜解決、事前計算プロファイルのバックフィル、各種クエリ実行。 |
| `src-tauri`（`stratum`） | 上記 4 ライブラリクレート、`tauri` v2 | デスクトップアプリの起動処理、`AppState`（直列化した書き込み接続 `Arc<Mutex<Store>>` とリクエストごとの読み取り接続）、10 個の IPC ハンドラ、`stratum://session-updated` イベントの送出。 |

## SQLite WAL スキーマ v6 とクエリエンジン

`stratum-core` は同梱 SQLite を用いて単一ファイルへ索引を格納する。接続設定では以下の PRAGMA を有効にする。

- `PRAGMA foreign_keys = ON`
- `PRAGMA journal_mode = WAL`
- `PRAGMA synchronous = NORMAL`
- `PRAGMA temp_store = MEMORY`
- `busy_timeout = 5000 ms`

複数の読み取りリクエストが重なってもメモリ消費が肥大化しないよう、接続ごとのキャッシュ上限を明示的に制限している。

- **書き込み接続**（`Store::open`）：`cache_size = -16384`（16 MiB）、`mmap_size = 16777216`（16 MiB）。
- **リクエスト単位の読み取り接続**（`Store::open_reader`）：`SQLITE_OPEN_READ_ONLY` と `BEGIN DEFERRED` を指定し、`cache_size = -4096`（4 MiB）、`mmap_size = 4194304`（4 MiB）に制限する。各 IPC 読み取りは一貫した単一の WAL スナップショットを参照し、完了時に接続を解放する。

### テーブルとビューの構成

スキーマ v6 を構成するテーブルとビューは次の通りである。

| オブジェクト | 役割 |
| --- | --- |
| `sources` | ファイルカーソル（`path`、`modified_ns`、`size`、`file_id`、`next_offset`）。Unix の inode または Windows のファイルインデックス（`winapi-util`）でファイルのローテーションや差し替えを識別する。`.db` ファイルでは `.db` と `.db-wal` の新しい方の更新時刻を保持する。 |
| `sessions` | 正規化済み JSON の `summary` に加え、仮想生成列（`source_path`、`started_at_ms`、`harness`、`status`、`parent_id`、`source_kind`、`dataset_name`、`model`、`directory`、`project_path`、`cwd`、`duration_ms`、`step_count`、`error_count`、`subagent_count`、`title`、`source_slashes`、`rollout_path`）とカバリングインデックス（`by_time`、`by_project`、`by_cohort`、`by_rollout` 等）を持つ。 |
| `events` | 各テキスト項目を最大 `PREVIEW_BYTES = 4096` UTF-8 バイトに制限したイベントのプレビュー JSON を `(session_id, event_index)` で保持する。 |
| `payloads` | 完全な `EventFullPayload`（`output`、`diff`、`arguments`、`raw`）を `events(pk) ON DELETE CASCADE` で保持し、`get_event_full_payload` 呼び出し時のみ読み込む。 |
| `edges` | アダプタが明示的に出力した系譜エッジを `(owner, parent_id, child_id)` で保持する。子セッションが親セッションより先に検出された場合でもリンクを失わない。 |
| `invocations` | サブエージェント呼び出しおよびヘッドレスシェル実行の候補（`parent_id`、`event_index`、`call_id`、`target`、`native`、`cwd`、`model`、`start_ms`、`end_ms`、`captured`、解決済み `edge`）を保持する。子セッション削除時は `AFTER DELETE` トリガが解決済みエッジを消去する。 |
| `launchers` | シェルスクリプトが起動するハーネスまたは別のスクリプト（`name`、`target`、`runs`）と、シェル呼び出しが実行するスクリプト（`event_index`、`runs`）を保持する。前者はスクリプトを書き込んだ軌跡から得る。保存するのはマスク済みのファイル名のみで、スクリプト本文は保存しない。 |
| `lineage`（ビュー） | `edges` と解決済み `invocations` を `UNION ALL` で統合する。 |
| `search`（FTS5） | `unicode61` トークナイザを使う全文検索テーブル。正の `rowid` は `events.pk` に、負の `rowid`（`-sessions.pk`）はセッションメタデータ（`id`、`title`、`cwd`、`model`、`dataset_name`）に対応する。削除時はトリガで自動同期される。 |
| `session_analytics` | 事前計算済みの `profile`（`SessionProfile`）と `insights`（`TrajectoryInsights`）を `sessions(pk)` ごとに保持する。未計算行を追跡する部分インデックス `pending_profiles`（`WHERE profile IS NULL`）を備える。 |
| `database_cursors` | SQLite データベース形式の取得元（`opencode.db`）向けに、セッション単位の更新カーソル `(updated_ms, fingerprint)` を `sessions(pk)` ごとに保持する。 |

### スキーマのインプレース移行（v0 から v6）

`Store::open` は起動時に `IMMEDIATE` トランザクション内で古い索引を順次移行し、影響を受けないログの再解析を省く。

1. **v0 から v1**：`sessions` の rowid や FTS エントリを維持したまま仮想生成列とカバリングインデックスを追加する。
2. **v1 から v2**：`session_analytics` と `by_cohort` を作成し、既存セッションを未計算として登録したうえで最初の有界バッチをバックフィルする。
3. **v2 から v3**：Win32 逐語的パス接頭辞（`\\?\`、`\\?\UNC\`）を `cwd` で正規化し、`rollout_path` と `by_rollout` を追加する。
4. **v3 から v4**：`rollout_path` の大文字小文字を区別しない `//?/unc/` 正規化を修正し、保留中の UNC キャプチャを再解決する。あわせて `database_cursors` を作成し、`opencode.db` の `sources.modified_ns` を `-1` に更新して次回同期でセッション単位カーソルを構築する。
5. **v4 から v5**：`invocations.continues` と `invocations.uncounted` を追加する。起動とみなす条件が変わったため、次回同期ですべてのローカルログを一度だけ先頭から読み直す。ログファイルが既に存在しないセッションは以前の行を保持する。
6. **v5 から v6**：`launchers` テーブルと、`invocations` の `wrapped`、`projects`、`task`、`pending` を追加し、すべてのローカルログをもう一度だけ読み直す。v5 を経由しない索引でも読み直しは一度で済む。

## 有界メモリの並列同期とライブ監視

前節で示した索引構造に対し、`stratum-core` はメモリ上限とトランザクション時間上限を守りながらログを取り込む。

### ファイル同期パイプライン（`stratum-core/src/sync.rs`）

`discover_and_sync` は以下の上限のもとで各アダプタの検出ファイルを処理する。

- **計画単位の分割**：1 チャンクあたり最大 `MAX_FILES = 64` ファイルを処理する。ファイル属性の取得は SQLite ロック外で行い、短時間のロックで `sources` のカーソルと比較して `Plan` を構築する。
- **並列解析**：未読バイト合計が `MAX_INPUT_BYTES = 16 MiB` 以下の通常ファイル群を、最大 `MAX_WORKERS = 8` 本（論理 CPU 数を上限とする）のスコープ付きスレッドで SQLite ロック外にて並列解析する。
- **圧縮ファイルと巨大ファイルの隔離**：`.zstd`、`.zst`、`.gz` の圧縮ログと 16 MiB を超えるファイルは 1 ファイル単独のウェーブとして処理し、コミット完了後に次のファイルを解析する。展開後の巨大ペイロードがメモリ上に滞留することを防ぐ。
- **短時間トランザクション**：書き込みトランザクションは `MAX_EVENTS = 5000` 件または `WRITE_BUDGET = 30 ms` で区切り、読み取り接続と監視スレッドの待機時間を抑える。各ファイルとカーソルは原子的単位でコミットする。解析からコミットまでにファイルが変化した場合はトランザクションをロールバックし、変化したファイルを次回同期へ回して残りのファイルを再実行する。
- **追記型 JSONL カーソル**：`Codex`、`ClaudeCode`、`Pi` は `supports_append()` を有効にする。`read_complete_lines` は改行文字 `\n` で終端した完全な行までしかバイトオフセットを進めず、書き込み途中のマルチバイト末尾を次回同期へ残す。追記時は `restore_context` が直前の `turn_index` と未解決のツール名を索引から復元する。

### OpenCode データベースの増分同期

`opencode.db` に対しては、`OpenCodeAdapter` がバイトオフセット方式ではなく `DatabaseReader` を提供する。

1. `SQLITE_OPEN_READ_ONLY | SQLITE_OPEN_NO_MUTEX` で開き、`PRAGMA query_only = ON`、4 MiB キャッシュ、`mmap_size = 0` を設定したうえで `BEGIN DEFERRED` により単一の WAL スナップショットを固定する。
2. `session_v2` を優先し、次に旧形式の `session` テーブルを読み込む。同一 ID が重複する場合は `session_v2` を正とする。
3. メッセージ本文の JSON を復号せずに、セッション属性、スキーマ種別、ネイティブ子件数、メッセージとパートの `(rowid, time_updated)` 列からセッション単位の `DatabaseCursor`（`updated_ms` と 64 ビットハッシュ `fingerprint`）を算出する。
4. `database_cursors` に保存済みの値と一致するセッションはスキップする。
5. 変更のあるセッションのみを 1 件ずつ読み込み、セッション本体、イベント、FTS、事前計算分析、系譜解決、カーソルを 1 トランザクションで原子的に書き込む。
6. 全セッションの確認を終えた時点で削除済みセッションを索引から取り除き、開始時のファイルスタンプを `sources` へ記録する。同期中に発生した追加の WAL 書き込みは次の同期で確実に検出される。強制再同期（`forceFull: true`）では保存済みカーソルを無視して全件を再構築する。

### ライブファイル監視（`stratum-core/src/watch.rs`）

`watch_sessions` は専用の `stratum-watch` スレッド上で `notify` v8 の再帰監視を実行する。

- `.db-wal` への変更通知は対応する `.db` パスへ読み替える。
- 書き込みが連続する場面では 150 ms 単位で変更通知をまとめ、書き込み完了を待たずに増分反映する。
- 2 秒間隔の定期プローブでは、監視対象ディレクトリの識別子（Unix は `(dev, ino)`、Windows は `(volume_serial, file_index)`）を検査して後から作成または置換されたルートへ再接続する。さらに直近 64 件の `sources` についてファイルサイズおよび `.db-wal` 更新時刻を照合し、macOS の FSEvents で通知が遅延する追記も拾い上げる。
- 変化を検知したパスは `adapter.discover()` で許可対象であることを再確認してから同期し、更新されたセッション ID ごとに `stratum://session-updated` を送出する。

## ハーネス横断の系譜解決

Stratum はシェルコマンドを一切実行せず、コマンド文字列とツール出力の静的解析のみで 3 種類の親子関係（`native_subagent`、`cross_harness_headless`、`fork`）を解決する。

1. **ネイティブおよび明示リンク**：各アダプタは `parent_session_id` と明示的な `LineageEdge` を抽出する（Codex の `thread_spawn` と `forked_from_id`、Claude Code のサブエージェントログ、OpenCode の `parent_id` と `fork_session_id`、Pi の `parentSession`、DSH の `childSessionId`）。
2. **ヘッドレス CLI 起動の検出**（`stratum-types/src/spawn.rs`）：引用符の外側でのみシェル演算子を分割し、コメント、ヒアドキュメント、環境変数代入と、`env`、`timeout`、`nohup`、`nice` などの前置コマンドを取り除く。`sh`、`bash`、`zsh` の `-c` ラッパーを展開し、`cd` および `-C`、`--cd`、`--cwd`、`--dir` オプションで作業ディレクトリを追跡する。Windows のパス区切りと `.exe` 拡張子も正規化したうえで、以下の呼び出しを検出する。
   - `codex exec`
   - `claude -p` および `claude --print`
   - `opencode run`
   - `pi -p`、`pi --print`、`pi --mode json`
   - `dsh --profile headless`

   ヘルプやバージョンを表示するだけのコマンドは無視する。セッション指定のフラグは CLI ごとに解釈する。`-s` は `opencode run` ではセッション ID だが、`codex exec` ではサンドボックスの指定である。

   **ラッパー経由の起動**も検出する。別のコマンドに引数として渡された起動（`dispatch reviewer codex exec ...`）と、軌跡がヒアドキュメントまたはファイル書き込みツールで作成したシェルスクリプトによる起動が対象である。スクリプトから別のスクリプトへの呼び出しは 1 段まで辿る。スクリプトファイル自体は開かない。
3. **出力からの識別子抽出と双方向解決**（`stratum-core/src/lineage.rs`）：記録済み呼び出しのツール結果から `agent_id`、`session_id`、`thread_id`、`rollout-*.jsonl` パスを抽出する。すべてのコミットバッチで親子双方向の再解決を次の優先順で実行する。
   - **完全一致（一致度 `1.0`）**：抽出した識別子または正規化パスが、対象ハーネスのローカルセッションの `native_id`、`source_path`、`rollout_path` のいずれかに一致する。出力に表示されただけの識別子は、呼び出しの 5 秒より前に開始したセッションには結び付けない。セッションを再開するコマンド（`codex exec resume`、`claude --resume`）は対象外とする。
   - **Claude Code の `fork-context-ref`（一致度 `1.0`）**：親セッション ID と起動元 `Agent` または `Task` メッセージ UUID に一意に一致する子セッションを結ぶ。
   - **時間窓と作業ディレクトリによる推定（モデル一致時は `0.95`、それ以外は `0.75`）**：対象ハーネスのローカルルートセッション（`parent_id IS NULL`）のうち、正規化済み `cwd` が一致し、`started_at_ms` が `[start - 5s, end + 30s]` に収まる候補を選ぶ。最高スコアの候補が複数ある場合は曖昧として採用しない。
   - **Codex のタスク名（一致度 `1.0`）**：子の `agent_path` の末尾が、子の開始前に親が最後に行った同名の `spawn_agent` 呼び出しの `task_name` に一致する。
   - **ラッパー経由の起動（一致度 `0.6`）**（`stratum-core/src/wrappers.rs`）：より強いリンクを持たない子だけを対象とする。時間窓は同じだが、`cwd` の一致の代わりに、呼び出しの `cwd` またはコマンド内のパスとプロジェクトディレクトリ（ホームまたはマウント先の 2 階層下）を共有することを条件とする。複数のセッションが該当する場合は結び付けない。それ以外は直近の先行する呼び出しを採用する。1 回の呼び出しに結び付ける子は 1 つまでで、`subagent_count` は変えない。セッション ID が出力されていれば一致度は `1.0` になる。

`get_lineage_tree` は再帰 CTE（`UNION` による循環排除付き）で連結成分を辿り、各 `(parent_id, child_id)` ペアに対して最も一致度の高いエッジを返す。

## 事前計算分析とコホートエンジン

`stratum-analytics` は外部依存を持たない純 Rust 実装であり、計算結果を索引書き込みと同一トランザクションで `session_analytics` へ保存する。

- **認知フェーズ分類（`phases.rs`）**：各 `Reasoning` イベントを `orient`、`hypothesize`、`plan`、`act`、`verify`、`backtrack`、`conclude` の 7 段階へ分類する。直前および直後のツール種別とエラー有無、箇条書き構造、英語と日本語の語彙手がかり（重み上限 6.0）、前フェーズからの遷移整合性ボーナスを合算して決定的に選ぶ。
- **行動異常の検出（`anomalies.rs`）**：以下の 5 種類の警告を決定的に検出する。
  - `repeated_shell_failure`：ファイル編集を挟まず同一シェルコマンドが 3 回以上連続失敗した場合、またはシェルコマンドが 3 回以上連続失敗した場合。
  - `edit_test_loop`：ファイル編集と検証失敗の組が合格を挟まず 3 周期以上連続した場合。
  - `exploration_stall`：6 ステップ以上連続した読み取りと検索の中で同一対象を 3 回以上反復した場合、10 ステップ以上連続して調査のみを行った場合、または終了済みセッションの末尾が 7 ステップ以上の調査で終わった場合。
  - `unverified_edit`：ファイル編集後にテストやビルド検証を実行せずセッションが終了した場合。
  - `error_burst`：複数ツールまたは複数カテゴリにまたがる 3 回以上の連続失敗、あるいは完了済みアクション 6 件の窓内で 4 回以上の失敗が発生した場合。
- **類似度計算とクラスタリング（`clustering.rs`）**：タイトル、先頭 3 件のユーザープロンプト（英語バイグラム、ASCII 4-gram、CJK 3-gram を含む）、ツール名、正規化コマンド先頭語、編集ファイル名、行動系列の 2-gram と 3-gram、フェーズ、異常種別から `SimilaritySignature` を抽出する。
  - 全特徴量から **64 置換の MinHash**（`[[u64; 32]; 2]`）を計算し、重み上位 **96 語** の対数重み付き語彙を疎 TF-IDF コサイン類似度用に保持する。
  - 類似度スコアは `0.85 * cosine + 0.15 * minhash_jaccard` とする。250 件を超えるコホートのクラスタリングでは、MinHash ジャカード係数が `0.03` 未満の組を枝刈りする。
  - **類似セッション**：直近 150 件の候補からスコア `0.10` 以上の上位 5 件を返す。
  - **コホートクラスタリング**：固定小数点整数による決定的な中心性シード選択（`CLUSTER_SIM_THRESHOLD = 0.20`）と 2 パスの PAM メドイド改善を行い、類似度が `0.15` 未満の外れ値を分離したうえで最大 `MAX_CLUSTERS = 12` クラスタへ整形し、重複しないラベルを付与する。
- **コホートのサンプリング仕様（`query.rs`）**：`get_cohort_analytics` は一覧のページングと並べ替え順を無視する。一致セッション数が `COHORT_SAMPLE_LIMIT = 1_000` を超える場合、イベント分布、異常件数、トークン分布、クラスタは直近 1,000 件のプロファイルから計算する一方、`session_count`、`model_counts`、`rewards`、`pass_rate` は `by_cohort` カバリングインデックス経由で一致全件から集計する。
- **増分バックフィル**：旧スキーマからの移行後、`profiles::backfill` は 1 トランザクションあたり最大 64 件かつ 30 ms 予算内で未計算プロファイルを順次埋める。バックフィル完了前に到着した読み取り接続は、欠落したプロファイルのみ自身のスナップショット内でオンデマンド計算する。

## Tauri IPC 層

`src-tauri/src/main.rs` は `tauri::async_runtime::spawn_blocking` で裏打ちされた 10 個の非同期コマンドを公開する。トップレベルの呼び出し引数は `camelCase`、ネストした構造体と列挙型文字列は `snake_case` を用いる。

| コマンド | 種別 | 動作 |
| --- | --- | --- |
| `discover_and_sync` | 書込 | 6 ハーネスを走査し（`forceFull?`）、系譜解決と分析バックフィルを実行して `stratum://session-updated` を送出する。 |
| `list_sessions` | 読取 | FTS5、ハーネス、取得元、データセット、モデル、プロジェクト、状態、ルート限定、エラー有無、サブエージェント有無で絞り込んだページ結果を返す（既定 100 件、上限 1000 件）。 |
| `list_projects` | 読取 | `project` 以外の有効フィルタを適用し、正規化済み `cwd` 単位の `ProjectSummary[]` を返す。 |
| `get_session_detail` | 読取 | `summary`、有界プレビューの `events`、`lineage`、`insights`（直近 150 件から抽出した上位 5 件の類似セッションを含む）を返す。 |
| `get_event_full_payload` | 読取 | 指定した `(sessionId, eventIndex)` の完全な `output`、`diff`、`arguments`、`raw` JSON を遅延取得する。 |
| `get_lineage_tree` | 読取 | 連結された `LineageTree`（`root_session_id`、`sessions`、`edges`）を返す。 |
| `search_global` | 読取 | イベント本文に対する FTS5 のリテラル前方一致検索を実行し、ランク順の `SearchHit[]` を返す（既定 50 件、上限 500 件）。 |
| `import_dataset` | 書込 | ローカルの Hugging Face ファイル（`.jsonl`、`.json`、`.gz`、`.zst`、`.parquet`）を解析して原子的に取り込む。 |
| `export_dataset` | 読取 | 遅延ペイロードから未省略テキストを復元し、Hugging Face 互換 JSONL へ書き出す（機密情報とホームパスの伏字化を選択可能）。 |
| `get_cohort_analytics` | 読取 | 事前計算済み `SessionProfile` と全件母数から `CohortAnalytics` を算出する。 |

イベントの送受信は以下の 2 系統である。

- `stratum://session-updated`（`{ session_id: string }`）：ソースのコミット完了時に送出される。フロントエンドは一覧とプロジェクトの再取得を 1,000 ms 間隔、表示中セッション詳細の再取得を 250 ms 間隔で間引く。
- `tauri://drag-drop`（`{ paths: string[] }`）：ドロップされたファイルパスを入力済みの状態でインポート画面を開く。

詳細な型定義は [crates/stratum-types/README.md](../crates/stratum-types/README.md) にまとめている。

## 参考ベンチマーク測定結果

以下の数値は、リリースビルドで合成ベンチマーク（`crates/stratum-core/tests/perf_loop.rs` および `scale.rs`）を実行した参考値である。測定環境は macOS（`aarch64-apple-darwin`、Apple M5、論理 CPU 10 コア、メモリ 32 GiB）である。`perf_loop` の各項目は毎回新しい子プロセスを起動して 3 回測定した中央値であり、ワーカースレッドを含む総 CPU 時間とピーク RSS を `getrusage` で取得した。これらは単一環境での合成データ測定値であり、あらゆる環境での性能下限を保証するものではない。

| ベンチマーク項目 | 測定時間 | ピーク RSS |
| --- | ---: | ---: |
| セッション詳細クエリ 10 回（10,000 セッション、105,000 イベント、各 150 候補比較） | 17.9 ms（CPU） | 9.5 MiB |
| コホート分析クエリ 1 回（総数 10,000 件、クラスタリング対象 1,000 件） | 19.7 ms（CPU） | 17.9 MiB |
| 圧縮 DSH スナップショット 8 ファイル同期（展開後 64 MiB） | 418.4 ms（CPU） | 76.6 MiB |
| 圧縮 DSH スナップショット 64 ファイル負荷試験（展開後 512 MiB） | 3,157.4 ms（CPU） | 76.8 MiB |
| 読み取り専用 WAL 接続 8 本同時走査（各 96 MiB のペイロード読み出し） | 166.0 ms（CPU） | 14.8 MiB |
| 合成セッション 14,336 件（2,048 ファイル、32 コミット）の索引化（`scale.rs`） | 818.5 ms（経過） | 未計測 |
| 14,336 セッション索引での `list_sessions` 絞り込み取得と `list_projects`（`scale.rs`） | 0.18 ms と 0.77 ms（中央値） | 未計測 |
