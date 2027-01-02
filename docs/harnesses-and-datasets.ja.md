# 対応ハーネス、データセット、プライバシー設計

[English](harnesses-and-datasets.md) | **日本語**

Stratum は macOS、Windows、Linux 上で 7 種類の AI コーディングエージェントハーネスのローカルログを自動検出し、Hugging Face 互換の軌跡データセットをインポートおよびエクスポートする。すべてのアダプタは検出段階でシンボリックリンクと認証情報ファイルを除外し、SQLite 索引やエクスポートファイルへ書き出す前に機密情報を伏字化する。

## ホームディレクトリとデータディレクトリの解決規則

すべてのアダプタは `stratum_types::home_dir()` と `stratum_adapters::data_roots(name)` を通じて参照先ディレクトリを決定する。

- **ホームディレクトリ（`~`）**：
  - **macOS と Linux**：絶対パスの `$HOME` を優先し、未設定時は `%USERPROFILE%`、`%HOMEDRIVE%%HOMEPATH%`、`std::env::home_dir()` の順に参照する。
  - **Windows**：絶対パスの `%USERPROFILE%` を優先し、未設定時は `%HOMEDRIVE%%HOMEPATH%`、`$HOME`、`std::env::home_dir()` の順に参照する。
- **共有データディレクトリ（`<data_dir>`）**（OpenCode と mini-swe-agent が使用）：
  - **macOS と Linux**：絶対パスの `$XDG_DATA_HOME/<name>` と `~/.local/share/<name>`。
  - **Windows**：絶対パスの `$XDG_DATA_HOME/<name>`、`%LOCALAPPDATA%\<name>`、`%APPDATA%\<name>`、および `%USERPROFILE%\.local\share\<name>`。
- **作業ディレクトリの正規化（`project_key` と `normalize_cwd`）**：ログに記録された `cwd` は閲覧側の OS と異なる OS で生成されている場合がある。Stratum はバックスラッシュを `/` へ統一し、Win32 逐語的接頭辞（`\\?\` および大文字小文字を区別しない `\\?\UNC\`）を取り除く。ルート（`/`、`C:/`）と UNC サーバー共有部（`//server/share`）は保護しつつ末尾のスラッシュを除去する。

## ローカルハーネスの自動検出パスと取り込み方式

各ハーネスの正規 ID 接頭辞、OS 別パス、取り込み方式は次の表の通りである。

| ハーネス | 正規 ID 接頭辞 | macOS と Linux の検出パス | Windows の検出パス | 取り込み方式 |
| --- | --- | --- | --- | --- |
| **Codex** | `codex:` | `~/.codex/sessions/**/rollout-*.jsonl`<br>`~/.codex/archived_sessions/**/rollout-*.jsonl`<br>および各 `.jsonl.zst` | `%USERPROFILE%\.codex\sessions\**\rollout-*.jsonl`<br>`%USERPROFILE%\.codex\archived_sessions\**\rollout-*.jsonl` | 追記型 JSONL |
| **Claude Code** | `claude:` | `~/.claude/projects/<project>/*.jsonl`<br>`~/.claude/projects/<project>/<session>/subagents/agent-*.jsonl` | `%USERPROFILE%\.claude\projects\<project>\*.jsonl`<br>`%USERPROFILE%\.claude\projects\<project>\<session>\subagents\agent-*.jsonl` | 追記型 JSONL |
| **OpenCode** | `opencode:` | `$XDG_DATA_HOME/opencode/opencode.db`<br>`~/.local/share/opencode/opencode.db`<br>`.../opencode/exports/**/*.json` | `%LOCALAPPDATA%\opencode\opencode.db`<br>`%APPDATA%\opencode\opencode.db`<br>`%USERPROFILE%\.local\share\opencode\opencode.db`<br>`...\opencode\exports\**\*.json` | 増分 SQLite WAL スナップショット（`opencode.db`）とスナップショット JSON（`exports`） |
| **Pi Coding Agent** | `pi:` | `~/.pi/agent/sessions/**/*.jsonl` | `%USERPROFILE%\.pi\agent\sessions\**\*.jsonl` | 追記型 v3 JSONL |
| **mini-swe-agent** | `mini_swe_agent:` | `$XDG_DATA_HOME/mini-swe-agent/**/*.traj.json`<br>`~/.local/share/mini-swe-agent/**/*.traj.json`<br>`~/.mini-swe-agent/**/*.traj.json` | `%LOCALAPPDATA%\mini-swe-agent\**\*.traj.json`<br>`%APPDATA%\mini-swe-agent\**\*.traj.json`<br>`%USERPROFILE%\.local\share\mini-swe-agent\**\*.traj.json`<br>`%USERPROFILE%\.mini-swe-agent\**\*.traj.json` | スナップショット JSON |
| **DeepSeek Harness** | `dsh:` | `~/.dsh/sessions/**/session.v3.jsonl.zstd` | `%USERPROFILE%\.dsh\sessions\**\session.v3.jsonl.zstd` | スナップショット Zstd v3 JSONL |
| **Grok Build** | `grok:` | `~/.grok/sessions/<project>/<session>/updates.jsonl` | `%USERPROFILE%\.grok\sessions\<project>\<session>\updates.jsonl` | 追記専用 JSONL |
| **Grok Build 2** | `grok:` | `~/.grok/agent-host/sessions/<session>/session.sqlite` | `%USERPROFILE%\.grok\agent-host\sessions\<session>\session.sqlite` | セッションごとの SQLite データベース |

初回スキャン（`discover_and_sync`）とライブ監視（`watch_roots`）は同一のディレクトリ集合を対象とする。

### 各アダプタの解析仕様

6 つのアダプタはそれぞれのログ形式に合わせて以下を解析する。

1. **Codex（`crates/stratum-adapters/src/codex.rs`）**
   - `session_meta`、`turn_context`、`response_item`（`message`、`reasoning`、`function_call`、`custom_tool_call`、各種出力、`compaction`）、`event_msg`、`token_usage_record` を解析する。
   - `source.subagent.thread_spawn.parent_thread_id`、`forked_from_id`、`parent_thread_id` から `parent_session_id` を抽出する。
   - `encrypted_content` は削除し、`compaction` 項目は不透明データを索引化せず `SystemOrState` の区切りイベントとして記録する。
   - 終了コードは構造化フィールド `output.exit_code`、または出力先頭の `Process exited with code` および `Exit code:` 行から抽出する。
   - コマンドは `item_completed` レコードから読み取る。コマンド自体が呼び出しであり、失敗した場合は、その呼び出しの結果を失敗とする。`exec` ツールのスクリプトは複数のコマンドを起動できるため、コマンドごとに `exec_command` という名前の独立した `ToolCall` と `ToolResult` を、コマンドライン、ディレクトリ、開始時刻、所要時間とともに記録する。スクリプト自体の呼び出しのカテゴリは `other` とする。出力は通常スクリプトも返すため、コマンドが失敗した場合、エージェントを起動した可能性がある場合、セッション ID を出力した場合だけ結果にも保存する。拒否されたコマンドは起動として扱わない。0.148 より前の Codex はこのレコードを書かない。
   - Codex が `rollout-*.jsonl.zst` に圧縮したログも読む。メモリ上でストリームとして展開し、`~/.codex` 以下には何も書き込まない。伏字化は圧縮前のログと同じである。展開後のサイズは圧縮サイズの 100 倍まで（下限 1 MiB、上限 128 MiB）とし、超えるログは読み飛ばして同期レポートの `too_large` に数える。索引にあるそのセッションの内容は残る。圧縮ログが壊れている場合も同様に残る。後述の JSON 構造の上限を超えるレコードを含む圧縮ログも、同様に読み飛ばして数える。
   - Codex はログを圧縮形式に置き換え、セッションを再開すると元に戻す。セッションの ID とリンクは変わらず、索引には一度だけ登録する。両方のファイルがある間は、圧縮前のファイルだけを使う。
   - `turn_aborted` レコードごとに、ラベル `turn-aborted` の `SystemOrState` イベントを記録する。ただし、親から複製された履歴は除く。

2. **Claude Code（`crates/stratum-adapters/src/claude_code.rs`）**
   - 検出対象を 2 階層のプロジェクトログ（`<project>/*.jsonl`）と 4 階層のサブエージェントログ（`<project>/<session>/subagents/agent-*.jsonl`）に限定する。
   - `user`、`assistant`、`fork-context-ref`、`custom-title` の 4 種のみを許可リストで取り込み、リクエスト本文、ルーティング認証情報、所有者情報、添付ファイルは取り込まない。
   - UUID 名のトランスクリプトでは、ファイル名と異なる `sessionId` を持つ複製履歴行を除外し、再開やフォーク時に元のセッションが上書きされないようにする。
   - `agentId`、`parentSessionId`、`toolUseResult.agentId`、および `fork-context-ref`（`parentLastUuid` と親の `Agent` または `Task` メッセージ UUID の一致）でサブエージェント系譜を結ぶ。
   - 入力、出力、キャッシュのトークンはメッセージ ID ごとに一度だけ数える。Claude はコンテンツブロックごとに 1 行を記録し、各行にメッセージ全体の使用量を繰り返すためである。別のセッションの識別子を持つ複製行は除外する。複数のセッションのログに含まれるメッセージは、それぞれのセッションで一度ずつ数える。

3. **OpenCode（`crates/stratum-adapters/src/opencode.rs`）**
   - `opencode.db` を読み取り専用（`PRAGMA query_only = ON`、キャッシュ 4 MiB、`mmap_size = 0`）で開き、同期ごとに単一の WAL スナップショットを固定する。
   - `session_v2`、`session_message`、`session_part` と旧形式の `session`、`message`、`part` の双方に対応する。同一 ID が両方に存在する場合は `session_v2` を採用し、旧形式の行を混ぜない。
   - セッション単位の `DatabaseCursor`（`updated_ms` とメタデータ、スキーマ種別、子件数、メッセージとパートの rowid および更新時刻から計算するハッシュ値）で差分を判定し、変化したセッションのみを復号して書き換える。
   - `parent_id` は `NativeSubagent`、`fork_session_id` は `fork_boundary` 付きの `Fork` エッジとして出力する。同じディレクトリ配下の `exports/` にある JSON エクスポートも読み込む。

4. **Pi Coding Agent（`crates/stratum-adapters/src/pi.rs`）**
   - バージョン 3 のセッション JSONL（`type: "session"`、`version: 3`）を解析し、ヘッダの `sessionId` または `id`（未指定時はファイル名の `_` 以降）をネイティブ ID とする。
   - `message`（`user`、`system`、`assistant` の `thinking`、`text`、`toolCall` ブロック、`toolResult`）、`model_change`、`thinking_level_change`、`compaction`、`branch_summary`、`context_edit`（ラベル `context_edit` の `SystemOrState`）、`session_info`（タイトル）、`parentSession` を取り込む。

5. **mini-swe-agent（`crates/stratum-adapters/src/mini_swe.rs`）**
   - 旧 v1 形式（アシスタント本文の `THOUGHT:` と ```` ```bash ```` コードブロックを分離し、直後の `user` メッセージを `ToolResult` として対応付ける）と、v2 および `mini-swe-agent-1.1` 形式（ネイティブの `tool_calls`、`reasoning_content` または `thinking`、トークン使用量、`instance_cost`、`resolved`、`reward`、`exit_status`）の両方に対応する。
   - `trajectory_format` が含まれる場合は `mini-swe-agent-*` 接頭辞を検証する。

6. **DeepSeek Harness（`crates/stratum-adapters/src/dsh.rs`）**
   - Zstandard 圧縮された v3 JSONL（`session.v3.jsonl.zstd`）をストリーム復号する。複数行にまたがる JSON オブジェクト、改行を挟まない連結 Zstd フレーム、書き込み途中の不完全な末尾フレームを許容する。
   - `user/message`、`system/message`、`assistant/message`（`reasoning-chunks`、`text-chunks`、`tool-call-chunks`）、`tool/call`、`tool/result`、`session/title`、`model/selection`、`session/end`、`session/error`、承認および再試行の状態イベントを解析する。
   - 委譲ツールまたはその出力に明示的な `childSessionId` がある場合に限り `SubagentSpawn` エッジを生成し、`claude -p` や `codex exec` といった他ハーネスのシェル実行を DSH の子セッションと誤認しない。

7. **Grok Build（`crates/stratum-adapters/src/grok.rs`）**
   - 開くファイルは `updates.jsonl`、`summary.json`、`subagents/<child>/meta.json` の 3 種類に限る。同じディレクトリにあるシステムプロンプト、プロンプト文脈、会話履歴、イベントログは開かず、後述のデータベースを除き、`sessions/` の外にあるファイルも開かない。
   - 保存するのは、ユーザー入力、思考、応答、ツール呼び出しとその最終結果、ターンの終了、圧縮の印だけである。フックの記録と未知の種類のレコードは破棄し、プロンプトの前に置かれた `<system-reminder>` ブロックも取り除く。
   - `summary.json` からは作業ディレクトリ、モデル、タイトル、セッションの種類、ブランチ、作成時刻だけを、`meta.json` からは親子のセッション ID だけを取り出す。
   - 16 MiB を超えるレコードは読み飛ばす。`~/.grok` より下のディレクトリにシンボリックリンクが含まれるパスは拒否する。
   - Grok 2 は代わりに `agent-host/` へ書き込む（`grok/agent_host.rs`）。そこで開くのは `agent-host/sessions/<session>/session.sqlite` だけである。ソケット、ロック、設定、モデルのキャッシュ、デーモンのログ、書き起こし、端末出力、共有データベースなど、ほかのファイルは開かない。
   - データベースは不変ファイルとして開き、ロックを取らず、`-wal` と `-shm` にも触れない。`-wal` に未反映の変更がある間はそのセッションを飛ばし、以前の内容を保つ。そのため、実行中のセッションは遅れて表示されることがある。読み取れないレコードがあるセッションはエラーとして報告し、同じく以前の内容を保つ。
   - 保存するのは、プロンプト、応答、思考、ツール呼び出しとその結果、ターンの終了、トークン使用量だけである。システムプロンプト、プロジェクトの指示、暗号化された思考、ファイルのチェックポイント、再生用イベントは破棄する。このデータベースに親セッションの記録はない。

## Hugging Face データセットのインポートとエクスポート

ローカルハーネスの自動検出に加え、`stratum-adapters` は外部データセットの入出力を提供する。

### 対応するインポート形式

`import_dataset`（`crates/stratum-adapters/src/hf_dataset.rs`）は、インポート画面へのドラッグアンドドロップまたは改行区切りのパス入力から以下のファイルを取り込む。

- **対応拡張子**：`.jsonl`、`.json`、`.jsonl.gz`、`.json.gz`、`.jsonl.zst`、`.json.zst`、`.parquet`（Snappy と Zstd 圧縮に対応）。
- **同梱サンプル**：インポート画面で「サンプルデータセットを使う」を選ぶと、`fixtures/hf/sample_swe_traces.jsonl`（SWE 軌跡 10 件、合格 6 件、不合格 4 件、差分、ツールエラー、サブエージェント呼び出しを含む）を読み込む。このサンプルは `include_bytes!` でバイナリに埋め込まれているため、ソースリポジトリがない環境でも動作する。
- **先頭 `~` の展開**：パスの先頭が `~/` の場合は `stratum_types::home_dir()` で展開する。シンボリックリンクと機密ファイルパスは拒否する。

### 受け付ける行スキーマ

各レコード（JSONL の 1 行、JSON 配列の要素、単一 JSON オブジェクト、または Parquet の 1 行）は、次のいずれかの配列フィールド（JSON 配列または配列をエンコードした JSON 文字列）を持つ必要がある。

- `messages`（OpenAI および Anthropic チャット形式）
- `conversations`（ShareGPT および Hermes 形式）
- `history`（SWE-agent の history 形式）
- `trajectory`（SWE および強化学習の軌跡形式）

ロールと内容の正規化規則は以下の通りである。

- **ロール**（`role`、`from`、`type`）：`human` を `user` へ、`gpt`、`bot`、`model` を `assistant` へ、`thought`、`thinking` を `reasoning` へ、`function`、`function_call`、`tool_use`、`toolCall`、`action` を `ToolCall` へ、`observation`、`tool_result`、`toolResult` を `ToolResult` へ写像する。
- **推論テキスト**：`reasoning_content`、`thinking`、`thought`、または `type: "thinking"` もしくは `"reasoning"` のコンテンツブロックを抽出する。
- **ツール呼び出し**：`tool_calls[]`、`function_call`、`type: "tool_call" | "tool_use" | "toolCall" | "function_call"` のブロック、JSON 文字列化された ShareGPT の `value`、および SWE の `action` 文字列（`Bash` ツールの `{"command": ...}` として正規化）を処理する。
- **セッションメタデータ**：`instance_id`、`session_id`、`id`、`model`、`reward` または `score`、`resolved` または `/info/resolved`、`repo` と `split` タグ、`started_at_ms`、`timestamp_ms`、`timestamp`、および `token_usage` または `usage`（`output_tokens_details.reasoning_tokens`、`prompt_tokens_details.cached_tokens`、`cost.total`、`/info/model_stats/instance_cost` を含む）を読み取る。識別子は、常に元のフィールドを連結するのではなく、後述の v2 規則で決定する。

### インポートの識別子と旧データのクリーンアップ

Stratum は表示フィールドを決める前に各行をサニタイズする。`bench:42` のような可読なネイティブ ID を保持するのは、データセット名と取得元 ID が空でなく、`:` と `%` を含まず、個別にも連結後にも伏字化が不要で、リテラル `[REDACTED]` を含まない場合だけである。この場合の正規セッション ID は `hf:bench:42` になる。

それ以外の入力には `v2.<dataset-owner>.<record-identity>` のネイティブ ID を使い、`hf:v2.<64 hex>.<64 hex>` のような正規 ID を生成する。長さで区切った SHA-256 の入力は、データセット、取得元、試行、行の領域を区別し、機密性のある元の文字列を ID に含めない。インスタンスと試行の両方がある行では両方をハッシュし、どちらもない行ではファイル名の幹と行番号を使う。重複した識別子には `.duplicate-N` を付ける。任意の文字列が `hf:` で始まっていても、行のキーを変更する指示とは解釈しない。

Stratum が出力した v2 エクスポートの擬似識別子を再インポート時に保持するには、エクスポートされた `session_id`、`instance_id`、`harness`、`dataset_name` の各フィールドが一致し、インポートで同じデータセット所有者を再現する必要がある。通常は、元のインポートで使ったデータセット名を指定する。ファイル名から決まる既定名が異なる場合は、`stratum-cli import ./exports/trajectories.jsonl --dataset-name bench` のように明示する。別のデータセット名を使うと所有者が変わり、新しい擬似識別子を生成する。元のデータセット名が表示用に伏字化されていた場合、所有者を再現するには伏字化前の元の名前が必要である。画面に表示された伏字済みの名前だけでは所有者を再現できない場合がある。

スキーマ v6 では、以前に索引化した Hugging Face インポートにも同じ伏字化と識別子の規則を適用する。移行の事前検査では、すべての移行先を 1 つのトランザクションで予約する。クリーンアップは 1 トランザクションあたり最大 16 セッションを処理し、中断後に再開できる。要約、切り詰めたプレビュー、遅延ペイロード、生 JSON、FTS エントリ、分析結果、系譜参照を再構築する。待ち行列が空になるまで読み取りと CLI RPC を拒否する。安全な可読 ID は保持し、機密性のある ID や曖昧な旧 ID は安定した v2 擬似識別子へ変更する。

### 解析リソースの上限と通常ファイルの規則

解析リソースの正確な上限を次の表に統一する。共有の上限は、1 回の Hugging Face インポートの全ファイル、または Pi と DSH の 1 回の解析に適用する。適用範囲の列に個別の指定がある場合は、その指定に従う。

| 対象 | 適用範囲 | 上限 |
| --- | --- | ---: |
| 展開後の入力 | Hugging Face インポートまたは Pi、DSH の解析ごと | 128 MiB |
| 展開後のレコード | 検査する Hugging Face、Pi、DSH のレコードごと | 16 MiB |
| レコード数 | Hugging Face インポートまたは Pi、DSH の解析ごと | 250,000 件 |
| イベント数 | Hugging Face インポートまたは Pi、DSH の解析ごと。Pi の追記解析では既に蓄積されたステップも含む | 150,000 件 |
| 検査対象の名前と ID | Hugging Face のデータセット名、ネイティブ ID、ツール呼び出し ID、ツール名。Pi と DSH のセッション ID。DSH のツール名とモデル名 | 検査する値ごとに 1,024 バイト |
| Hugging Face 入力の `instance_id` | 入力値ごと | 1,024 バイト |
| Hugging Face 入力の `session_id`、`id` | 入力値ごと | 1,027 バイト |
| 保持する遅延ペイロードの推定量 | Hugging Face インポートまたは Pi、DSH の解析ごと | 384 MiB |
| JSON 構造 | 検査する Hugging Face の文書またはレコード、Pi と DSH のレコード、文字列内 JSON ごと | 値の木を割り当てる前に重み付き構造単位 2,000,000 |
| 文字列内 JSON のデコード深さ | 伏字化する文字列ごと | 128 |
| セッション数 | Hugging Face インポートごと | 50,000 件 |
| ファイル数 | アダプタ API の Hugging Face インポートごと | 1,024（CLI ブリッジでは 100） |
| 報告するエラー数 | Hugging Face インポートごと | 100 件。各エラーは伏字化してプレビュー長に制限 |
| 値の数 | Parquet の列ごと | 2,000,000 |

1,024 バイトの上限は、表に列挙した検査対象だけに適用し、すべての識別子と文字列を制限するものではない。検査する JSON 入力ごとに、`{` を 12 単位、`[` と `,` をそれぞれ 1 単位として数える。引用符で囲まれた内容はこの構造単位を消費しない。Parquet では、宣言された非圧縮列サイズと実体化した JSON 行のバイト数も展開後の上限に算入する。リソース上限を超えた場合は、デスクトップが一部のバッチを登録する前にインポートを中断する。文書全体の構文エラーでは、そのファイルから解析済みだった先頭部分を破棄し、他の有効なインポート結果はレポートに残す。

Parquet のインポートでは、行全体を実体化する前に、ページヘッダ、辞書参照、デルタ符号化の長さ、10 進数の JSON サイズ、入れ子 JSON のコストを事前検査する。検査には、レコードごとの 16 MiB と展開後の入力全体の 128 MiB という既存の上限を使う。10 進数の JSON サイズは、符号拡張を除いた 512 バイトまで正確に計算する。それより大きい値には保守的な上限を使い、10 の累乗に近い値では 1 桁多く見積もることがある。Raw Snappy ページのバッファも展開後の入力上限で制限する。

インポートでは、データセットの最終構成要素をシンボリックリンクとリパースポイントを辿らずに開き、開いたハンドルから、ハードリンクのない通常のディスクファイルであることを確認する。最終構成要素のシンボリックリンク、ハードリンク、ディレクトリ、デバイス、パイプ、その他の特殊ファイルを拒否する。上位ディレクトリのシンボリックリンクを一律には拒否しない。Windows ではローカルドライブのパスを要求し、予約済みデバイス名、デバイス名前空間、代替データストリーム、末尾が空白またはピリオドのパス構成要素を拒否する。

### タイムスタンプの処理

Hugging Face、Pi、DSH のメタデータでは、`-8_640_000_000_000_000..=8_640_000_000_000_000` ミリ秒の範囲にあるタイムスタンプを受け付ける。Hugging Face の入力では、絶対値が `100_000_000_000` 未満の `timestamp` を秒として扱い、オーバーフローを検査してミリ秒へ変換する。明示した `started_at_ms` と `timestamp_ms` はミリ秒のまま使う。範囲外のイベント時刻は未設定とする。無効なセッション開始時刻には最も早い有効なイベント時刻または `0` を使い、無効な終了時刻からは継続時間を導出しない。

生ペイロードでは、既知のアダプタ時刻キーにある範囲外の数値だけを取り除く。有効な ISO 文字列は生の表記を保持し、ユーザーコンテンツやツール引数内にある同名フィールドは変更しない。UI でも `Date` と `Intl` への入力をすべて検査し、無効または範囲外の時刻は例外を発生させずにダッシュ記号で表示する。

### エクスポート形式

`export_dataset` は、選択したセッションを 1 行 1 セッションの Hugging Face 互換 JSONL として出力する（UI の既定保存先は `~/Downloads/trajectories.jsonl`）。書き出し前に SQLite から遅延ペイロード（`EventFullPayload`）を読み込み、プレビューで省略されたプロンプト、推論、応答、ツール引数、ツール出力、差分の全文を復元する。

出力される各行のトップレベル構造は次の通りである。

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

セッションタグに `repo:` または `split:` が含まれる場合は、同名のトップレベル文字列フィールドとして出力する。

### 非公開の原子的エクスポートと上書き許可

Tauri IPC と CLI ブリッジは同じエクスポート処理を使う。既存の上位ディレクトリにシンボリックリンクがないことは要求せず、既存の上位ディレクトリを正規化する。そのうえで機密パスとアプリケーションが管理するパスを検査し、索引、そのサイドカー、CLI 状態は、ファイルがまだ存在しない場合も拒否する。最終構成要素のシンボリックリンクと通常ファイル以外の出力先を拒否し、既存ファイルにはハードリンクがないことも要求する。上書きを許可した場合も、保護されたパスは拒否する。再確認するのは正規化した親ディレクトリのパスであり、親ディレクトリの inode 識別子ではない。

出力先と同じファイルシステムにある非公開の一時ファイルへ完全な出力を書き込み、同期する。Unix では `0600`、Windows では永続 ACL に対応したファイルシステム上で所有者だけに許可した保護 DACL を設定する。公開前に失敗した場合は一時ファイルを削除する。最初に出力先が存在しなかった場合は、force を指定した場合も、既存ファイルを置き換えない原子的な公開を行う。既存ファイルを置き換えるには `force: true` または CLI の `--force` を指定する。ステージング後に、出力先が最初に承認した通常ファイルと同一でハードリンクがないことを確認してから rename する。

デスクトップの「同名のファイルがあれば上書きする」は、表示中のパスへの 1 回のエクスポートだけを許可する。送信、パスの編集、フォームを閉じる操作で許可を取り消す。CLI では既存ファイルを置き換えるたびに `--force` を指定する。

強制置換には、確認時と使用時の競合が残る。汎用のファイルシステムでは、rename の直前に確認した inode が出力先に残っていることを、その rename の原子的条件にできない。したがって、強制置換は出力先ディレクトリが攻撃的に操作されないことを前提とする。機密データのエクスポートには非公開ディレクトリを使う。自動伏字化を適用した場合も、外部へ共有する前に内容を確認する。

## プライバシーと機密情報の伏字化規則

伏字化の処理は `crates/stratum-adapters/src/redact.rs` に集約されており、要約、プレビュー、FTS5 検索本文、遅延ペイロード、およびエラーメッセージを生成する前に適用される。

### ファイルとシンボリックリンクの保護

- **検出時のシンボリックリンク拒否**：ハーネスのファイル検出（`collect_inner`）、行読み取り（`read_complete_lines`）、同期スタンプ確認（`Stamp::read`）では、走査するパスで `symlink_metadata` を確認し、シンボリックリンクを拒否する。データセットのインポートとエクスポートでも、すべての上位ディレクトリに同じ保証を適用するわけではない。
- **最終構成要素と開いたハンドルの検査**：データセットのインポートでは、最終構成要素のシンボリックリンクを拒否し、開いたハンドルが通常ファイルでリンク数が 1 であることを確認する。エクスポートでも、最終構成要素のシンボリックリンクと通常ファイル以外の出力先を拒否し、強制置換では既存の出力先ファイルの識別子を再確認する。既存の上位ディレクトリは正規化し、正規化した親ディレクトリのパスを再確認するが、ステージング前後で親ディレクトリの inode を比較することはない。OS ごとのシンボリックリンク拒否、非ブロッキング、リパースポイント、デバイスの検査を行っても、inode を条件とする原子的な rename を保証するものではない。
- **認証情報ファイルの拒否（`is_sensitive`）**：パスの構成要素に（大文字小文字を区別せず）`auth.json`、`.credentials.yaml`、`.credentials.json`、`service.json`、`.env` を含むもの（`.env.local` や `auth.json.bak-1` のように `.` または `-` で続く派生名を含む）、および機密情報正規表現に一致するパスは読み込みを拒否する。

### 構造化 JSON のサニタイズ

構造化 JSON 値に対するサニタイズは `redact::value` が実行する。

- **削除するレコードとキー**：
  - `"type": "session-owner"` のオブジェクトは全項目を消去する。
  - `"type": "api-request-blob"` のオブジェクトからは `"message"` を削除する。
  - `session_owner.` で始まるキー、`api_request_route.credential`、`api_request_blob.message`、`credential`、`credentialid`、`credential_id`、`authorization`、`signature`、および機密情報正規表現に一致するキーを削除する。
- **`[REDACTED]` へ置換するキー**：
  - `apikey`、`api_key`、`token`、`authtoken`、`accesstoken`、`refreshtoken`、`secret`、`secret_key`、`secretkey`、`clientsecret`、`sshpass`、`mysql_pwd`、`private_key`、および `_api_key`、`_token`、`_secret`、`_secret_access_key`、`_mysql_pwd`、`cookie`、`cookies`、`password`、`passwd` で終わるキーの値を `"[REDACTED]"` へ置換する。
- **文字列内に埋め込まれた JSON**：`{`、`[`、`"` で始まる文字列値（JSON 文字列化されたツール引数など）は一度デコードして再帰的にサニタイズしてから再シリアライズするため、JSON 構文を壊さずに内側の機密値を伏字化できる。入れ子のデコードには、上限表の深さと文字列ごとの構造上限を適用する。どちらかを超える文字列は、上限なしでデコードせずに `[REDACTED]` へ置き換える。

### 平文テキストの伏字化

平文テキストに対する伏字化は `redact::text` が実行する。正規表現とシェルの単語の読み取り（`redact/shell.rs`）により、変数名や CLI オプション名を残したまま次の機密値を `[REDACTED]` へ置換する。

- 設定代入と CLI オプション：`<prefix>_api_key`、`token`（`access_`、`refresh_`、`auth_`、`private_` 付きを含む）、`password` または `passwd` で終わる名前（`PGPASSWORD` など）、`SSHPASS`、`MYSQL_PWD`、`secret`、`secret_key`、`secret_access_key`、`credential`、`credential_id`、`authorization` に続く `:` または `=` の値、および `--api-key`、`--password`、`--token`、`--secret` の引数。エスケープされた空白、連結された引用符、`$'..'` 文字列、ほかのテキストに含まれる JSON のエスケープ済み引用符をまたいで、シェルの単語の終わりまで伏字化する。
- パスワードを渡す引数：`sshpass -p`、`mysql`、`mariadb` とその関連ツールの `-pVALUE`、および値にコロンを含む curl の `-u`、`-U`、`--user`、`--proxy-user`。
- 上記の名前、フラグ、プログラムの追加の引数形式。
- `Bearer <token>` 形式の認証ヘッダ。
- Cookie：`Cookie` と `Set-Cookie` ヘッダのすべての組、`cookie` で終わる名前への代入値、`--cookie` と curl の `-b name=value` の値、および `"name": "Cookie"` と記録されたヘッダの値。curl コマンドでは、エスケープされた空白、改行、連結された引用符、`$'..'` 文字列をまたいで、シェルの単語の終わりまで伏字化する。
- URL 内の認証情報：すべてのスキームの `user:password@` と、`http` および `https` の `token@`。スキームとホストは残す。
- 主要サービスのトークン接頭辞：`xai-`、`sk-`、`rk-`、`key-`、`glpat-`、`hf_`、`ghp_`、`gho_`、`ghu_`、`ghs_`、`ghr_`、`github_pat_`、`xox[baprs]-`、`AKIA[A-Z0-9]{16}`、`AIza...`、および 3 セグメント JWT（`eyJ...`）。`\n` や `%3D` などのエスケープの直後にある場合も対象とする。
- 複数行の PEM 秘密鍵ブロック（`-----BEGIN ... PRIVATE KEY-----` から `-----END ... PRIVATE KEY-----`）。鍵が同じ出力の次のコンテンツブロックに続く場合は、鍵の終わりまでをすべて伏字化する。鍵の一部を含む JSON ブロックは全体を伏字化する。

### エクスポート時のホームパス伏字化

エクスポート時に「機密情報とホームディレクトリのパスを伏せる」（既定で有効）が選択されている場合、`redact::export` は上記の規則に加えて各 OS のホームディレクトリ接頭辞を `~` へ書き換える。

- Unix：`/Users/<name>` および `/home/<name>` を `~` へ置換する。
- Windows および Win32 逐語的パス：`C:\Users\<name>\`、`c:/users/<name>/`、`\\?\C:\Users\<name Name>\` を `~\` または `~/` へ置換する。

自動伏字化は意図しない漏えいのリスクを低減するが、独自形式の秘密情報をすべて検出できるわけではない。外部へ共有する前に、エクスポート済み JSONL の内容を確認することが望ましい。
