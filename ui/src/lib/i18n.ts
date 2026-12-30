import { createContext, useContext, useEffect, useState } from "react";
import type { Anomaly, CognitivePhase, HarnessKind, Relation, SessionSort, SessionStatus } from "../api";
import type { StepFilter } from "./episodes";
import { compact, type DayGroup, duration, HARNESS_LABEL, humanize, percent, plural, relativeTime } from "./format";
import type { View } from "./route";
import type { ThemeChoice } from "./theme";

export type Locale = "en" | "ja";

const number = (n: number) => n.toLocaleString("en-US");

const en = {
  locale: "en" as Locale,
  speechLang: "en-US",

  // Data
  duration: (ms: number | null | undefined) => duration(ms),
  relativeTime: (ms: number) => relativeTime(ms),
  day: { today: "Today", yesterday: "Yesterday", week: "Previous 7 days", older: "Older" } as Record<DayGroup, string>,
  harness: (h: HarnessKind) => (h === "hf_dataset" ? "Dataset" : HARNESS_LABEL[h]),
  phase: {
    orient: "Orient",
    hypothesize: "Hypothesize",
    plan: "Plan",
    act: "Act",
    verify: "Verify",
    backtrack: "Backtrack",
    conclude: "Conclude",
  } as Record<CognitivePhase, string>,
  relation: { native_subagent: "Subagent", cross_harness_headless: "Headless run", fork: "Fork" } as Record<Relation, string>,
  status: {
    running: "Running",
    completed: "Completed",
    failed: "Failed",
    interrupted: "Interrupted",
    unknown: "Unknown",
  } as Record<SessionStatus, string>,
  anomaly: (a: Anomaly) => a.description,
  anomalyKind: humanize,
  steps: (n: number) => plural(n, "step"),
  tokens: (n: number) => `${compact(n)} tokens`,
  reasoningShare: (ratio: number) => `${percent(ratio)} reasoning`,
  match: (confidence: number) => `${percent(confidence)} match`,
  live: "Live",
  passed: "Passed",
  failed: "failed",
  tokensShort: (n: number) => `${compact(n)} tok`,

  // Shared actions
  tryAgain: "Try again",
  close: "Close",
  openTrajectory: "Open trajectory",
  showMore: (n: number) => `Show ${number(n)} more`,
  importDataset: "Import dataset",

  view: { trajectory: "Trajectory", lineage: "Lineage", cohort: "Cohort" } as Record<View, string>,
  viewSwitch: "View",
  theme: { light: "Light", dark: "Dark", system: "System" } as Record<ThemeChoice, string>,
  themeSwitch: "Appearance",
  languageSwitch: "Language",
  toggleList: "Toggle trajectory list",
  toggleInspector: "Toggle inspector",
  reasoningShareHint: "Share of output tokens spent on reasoning",

  sources: "Sources",
  allTrajectories: "All trajectories",
  datasets: "Datasets",
  importOrExport: "Import or export",

  list: {
    title: "Trajectories",
    search: "Search trajectories",
    sortBy: "Sort by",
    sort: {
      started_at_ms: "Newest",
      duration_ms: "Longest",
      step_count: "Most steps",
      error_count: "Most errors",
      title: "Title",
    } as Record<SessionSort, string>,
    errors: "Errors",
    subagents: "Subagents",
    subagentsHint: "Include trajectories started by another agent",
    clearModel: (model: string) => `Clear model filter ${model}`,
    unnamedDataset: "Unnamed dataset",
    allDatasets: "All datasets",
    analyze: "Analyze",
    started: (n: number) => `Started ${plural(n, "other trajectory", "other trajectories")}`,
    startedByAgent: "Started by another agent",
    loadFailed: (e: string) => `Could not load trajectories. ${e}`,
    noMatch: (q: string) => `No trajectories match “${q}”.`,
    noneRunning: "No agents are running.",
    noDatasets: "No datasets imported. Drop a .jsonl, .json or .parquet file on the window to import one.",
    noErrors: "No trajectories with errors.",
    none: "No trajectories found.",
    resize: "Resize trajectory list",
  },

  projects: {
    title: "Projects",
    all: "All projects",
    noFolder: "No folder",
    clear: "Show all projects",
  },

  palette: {
    label: "Search and commands",
    placeholder: "Search trajectories, reasoning and commands",
    group: { commands: "Commands", trajectories: "Trajectories", steps: "Steps" },
    failed: (e: string) => `Search failed. ${e}`,
    noMatch: (q: string) => `Nothing matches “${q}”.`,
    show: { trajectory: "Show trajectory", lineage: "Show lineage", cohort: "Show cohort" } as Record<View, string>,
    openParent: "Open parent trajectory",
    showInspector: "Show inspector",
    hideInspector: "Hide inspector",
    showList: "Show trajectory list",
    hideList: "Hide trajectory list",
    exportTrajectories: "Export trajectories",
    rescan: "Rescan all logs",
    theme: { light: "Use light theme", dark: "Use dark theme", system: "Use system theme" } as Record<ThemeChoice, string>,
    /** Written in the language it switches to, so it can be found by someone who cannot read this one. */
    otherLanguage: "日本語で表示",
  },

  openFailed: (e: string) => `Could not open this trajectory. ${e}`,
  welcome: "Trajectories appear here after you run an agent or import a dataset.",

  trace: {
    show: "Show",
    filter: {
      all: "All steps",
      reasoning: "Reasoning",
      edits: "Edits",
      shell: "Shell",
      subagents: "Subagents",
      errors: "Errors",
    } as Record<StepFilter, string>,
    followLatest: "Follow latest",
    timeline: "Timeline",
    noSteps: "No steps",
    exit: (code: number) => `exit ${code}`,
    nothingSelected: "Nothing selected",
    reasoning: "Reasoning",
    prompt: "Prompt",
    answer: "Answer",
    state: "State",
    subagent: "Subagent",
    read: "Read",
    edit: "Edit",
    search: "Search",
    fetch: "Fetch",
    explored: (reads: number, searches: number) =>
      [reads && `Read ${plural(reads, "file")}`, searches && `${reads ? "ran" : "Ran"} ${plural(searches, "search", "searches")}`]
        .filter(Boolean)
        .join(", "),
    showOutput: "Show output",
    hideOutput: "Hide output",
    noText: "The harness recorded this step without its text.",
    showLess: "Show less",
    showAll: "Show all reasoning",
    preview: (size: string) => `Preview of ${size}. The inspector shows the full output.`,
    moreLines: (n: number) => `Show ${number(n)} more lines`,
    notIndexed: "The trajectory started here has not been indexed.",
    inspectInline: "Inspect inline",
    hideSteps: "Hide steps",
    peekFailed: (e: string) => `Could not load this trajectory. ${e}`,
    moreSteps: (n: number) => `Show ${number(n)} more steps`,
  },

  noLineage: "This trajectory did not start any other agents, and no other agent started it.",

  cohort: {
    failed: (e: string) => `Could not analyze these trajectories. ${e}`,
    empty: "No trajectories match the current filters.",
    summary: (n: number, passRate: number | null) =>
      `${plural(n, "trajectory", "trajectories")}${passRate == null ? "" : `, ${percent(passRate)} of graded runs passed`}`,
    sampled: (n: number) =>
      `Models, rewards and pass rate cover all matches. Other charts and similar tasks use the ${number(n)} most recent trajectories.`,
    reasoningShare: "Reasoning share of output",
    tokens: "Tokens per trajectory",
    reward: "Reward",
    phases: "Reasoning phases",
    failedCalls: "Failed calls by tool",
    models: "Models",
    warnings: "Warnings",
    similarTasks: "Similar tasks",
    filterModel: (model: string) => `Filter by model ${model}`,
    searchTool: (tool: string) => `Search trajectories with errors for ${tool}`,
    listErrors: "List trajectories with errors",
    median: (v: string) => `Median ${v}`,
    bin: (from: string, to: string, n: number) => `${from} to ${to}: ${n}`,
    chart: (title: string, n: number, median: string) => `${title}. ${n} trajectories, median ${median}.`,
    orMore: (v: string) => `${v} or more`,
  },

  inspector: {
    label: "Inspector",
    trajectory: "Trajectory",
    close: "Close inspector",
    tab: { output: "Output", diff: "Diff", arguments: "Arguments", json: "JSON" },
    started: "Started",
    duration: "Duration",
    tokens: "Tokens",
    exitCode: "Exit code",
    input: "Input",
    output: "Output",
    cost: "Cost",
    reward: "Reward",
    id: "ID",
    file: "File",
    cached: (ratio: number) => `${percent(ratio)} cached`,
    loadFailed: (e: string) => `Could not load the full event. ${e}`,
    startedTrajectory: "Started trajectory",
    startedBy: "Started by",
    openParent: "Open parent trajectory",
    similar: "Similar trajectories",
    warnings: "Warnings",
    summary: "Summary",
    listen: "Listen",
    stop: "Stop",
    copy: "Copy",
    copied: "Copied",
    copyFailed: "Copy failed",
    relation: "Relation",
    match: "Match",
    exact: "Exact",
    inferred: (confidence: number) => `${percent(confidence)}, inferred`,
    evidence: "Evidence",
  },

  transfer: {
    tab: { import: "Import", export: "Export" },
    files: "Files",
    filesHint: "Drop .jsonl, .json or .parquet files here,\nor enter one path per line",
    sample: "Use sample dataset",
    name: "Dataset name",
    nameHint: "Taken from the file name",
    importing: "Importing",
    imported: (n: number, dataset: string) => `Imported ${plural(n, "trajectory", "trajectories")} into ${dataset}.`,
    importedSome: (n: number) => `Imported ${number(n)}.`,
    trajectories: "Trajectories",
    allListed: (n: number) => `All ${number(n)} in the current list`,
    saveTo: "Save to",
    redact: "Redact secrets and home paths",
    overwrite: "Replace the file if it already exists",
    overwriteHint: "Applies to one export. Protected paths, such as Stratum's index and CLI access files, are refused either way.",
    outputExists: (path: string) => `Nothing was exported, because ${path} already exists. Choose another path, or select “Replace the file if it already exists” and export again.`,
    pathRefused: (e: string) => `Nothing was exported. This path is protected or unsafe to write to, and allowing replacement does not change that. Choose another path. ${e}`,
    export: "Export JSONL",
    exporting: "Exporting",
    exported: (n: number, path: string) => `Exported ${plural(n, "trajectory", "trajectories")} to ${path}.`,
  },

  cli: {
    title: "CLI access",
    rail: { off: "CLI access: off", on: "CLI access: on", problem: "CLI access: needs attention" },
    scope: "Lets programs under your account on this computer, including AI agents, search and read every trajectory, and sync, import and export.",
    privacy: "Only this computer can connect, and only while Stratum is open. An agent may still send what it reads to its model provider.",
    token: "Your choice is kept when Stratum restarts. Turning access off disconnects every program, and turning it on issues a new access token.",
    allow: "Allow CLI access",
    off: "Off. No connections are accepted.",
    on: "On. Accepting connections.",
    busy: { check: "Checking", on: "Turning on", off: "Turning off" },
    failed: {
      check: (e: string) => `Could not check CLI access. Connections may be accepted. ${e}`,
      on: (e: string) => `Could not turn on CLI access. ${e}`,
      off: (e: string) => `Could not turn off CLI access. Connections may still be accepted. ${e}`,
    },
    unconfirmed: (e: string) => `The change could not be confirmed, so CLI access may be on or off. Connections may still be accepted. ${e}`,
    onWithProblem: (e: string) => `Accepting connections, but Stratum reported a problem. ${e}`,
    savedOn: (e: string) => `Not accepting connections, but access may still be saved as allowed and start when Stratum restarts. ${e}`,
    unknown: (e: string) => `This window is not accepting connections, but the saved choice is unknown. If it was on, access may start when Stratum restarts. ${e}`,
    desktopRequired: "CLI access needs the desktop app. This browser preview uses sample data.",
    turnOn: "Turn on",
    turnOff: "Turn off and save",
    tryIt: "Check the connection from a terminal",
    agents: (command: string) => `Agents can start with ${command}.`,
    install: "Stratum cannot tell whether your terminal finds the CLI. If it does not, look for stratum-cli next to the Stratum executable (on macOS, in Stratum.app/Contents/MacOS) and add that folder to PATH. If your build does not include it, run this in a copy of the Stratum repository. It needs Rust.",
    copy: (command: string) => `Copy ${command}`,
  },
};

export type Messages = typeof en;

const ANOMALY_JA: Record<string, string> = {
  repeated_shell_failure: "同じコマンドの失敗",
  loop_detected: "同じ操作の繰り返し",
  edit_test_loop: "編集とテストの繰り返し",
  exploration_stall: "調査の停滞",
  unverified_edit: "未検証の編集",
  error_burst: "エラーの集中",
};

/** The backend words its warnings in English. Each kind has one Japanese sentence, with the count taken from that text. */
function anomalyJa({ kind, description }: Anomaly): string {
  const n = /\b(\d+) (?:times|consecutive|tool errors|edit-and-test)/.exec(description)?.[1];
  switch (kind) {
    case "repeated_shell_failure":
    case "loop_detected":
      return n ? `シェルコマンドが${n}回続けて失敗しました` : "シェルコマンドが繰り返し失敗しました";
    case "edit_test_loop":
      return n ? `編集後のテストが${n}回続けて失敗しました` : "編集後のテストが繰り返し失敗しました";
    case "exploration_stall":
      return n ? `編集も検証もせず、調査だけが${n}ステップ続きました` : "編集も検証もせず、調査だけが続きました";
    case "unverified_edit":
      return "編集後にテストやビルドで確認しないまま終了しました";
    case "error_burst":
      return n ? `短い間にツールのエラーが${n}回発生しました` : "短い間にツールのエラーが集中しました";
    default:
      return description;
  }
}

const ja: Messages = {
  locale: "ja",
  speechLang: "ja-JP",

  duration: (ms) => duration(ms, "ja"),
  relativeTime: (ms) => relativeTime(ms, Date.now(), "ja"),
  day: { today: "今日", yesterday: "昨日", week: "過去7日間", older: "それ以前" },
  harness: (h) => (h === "hf_dataset" ? "データセット" : HARNESS_LABEL[h]),
  phase: {
    orient: "状況把握",
    hypothesize: "仮説",
    plan: "計画",
    act: "実行",
    verify: "検証",
    backtrack: "方針転換",
    conclude: "結論",
  },
  relation: { native_subagent: "サブエージェント", cross_harness_headless: "ヘッドレス実行", fork: "フォーク" },
  status: { running: "実行中", completed: "完了", failed: "失敗", interrupted: "中断", unknown: "不明" },
  anomaly: anomalyJa,
  anomalyKind: (kind) => ANOMALY_JA[kind] ?? humanize(kind),
  steps: (n) => `${number(n)}ステップ`,
  tokens: (n) => `${compact(n)}トークン`,
  reasoningShare: (ratio) => `推論 ${percent(ratio)}`,
  match: (confidence) => `一致度 ${percent(confidence)}`,
  live: "実行中",
  passed: "合格",
  failed: "失敗",
  tokensShort: (n) => `${compact(n)} tok`,

  tryAgain: "再試行",
  close: "閉じる",
  openTrajectory: "軌跡を開く",
  showMore: (n) => `残り${number(n)}件を表示`,
  importDataset: "データセットをインポート",

  view: { trajectory: "軌跡", lineage: "系譜", cohort: "コホート分析" },
  viewSwitch: "表示",
  theme: { light: "ライト", dark: "ダーク", system: "自動" },
  themeSwitch: "外観",
  languageSwitch: "言語",
  toggleList: "軌跡一覧の表示を切り替え",
  toggleInspector: "詳細パネルの表示を切り替え",
  reasoningShareHint: "出力トークンのうち推論に使われた割合",

  sources: "取得元",
  allTrajectories: "すべての軌跡",
  datasets: "データセット",
  importOrExport: "インポート・エクスポート",

  list: {
    title: "軌跡一覧",
    search: "軌跡を検索",
    sortBy: "並べ替え",
    sort: {
      started_at_ms: "新しい順",
      duration_ms: "長い順",
      step_count: "ステップ数順",
      error_count: "エラー数順",
      title: "タイトル順",
    },
    errors: "エラー",
    subagents: "サブエージェント",
    subagentsHint: "ほかのエージェントが開始した軌跡も表示",
    clearModel: (model) => `モデル ${model} での絞り込みを解除`,
    unnamedDataset: "名称未設定のデータセット",
    allDatasets: "すべてのデータセット",
    analyze: "分析",
    started: (n) => `ほかの軌跡を${number(n)}件開始`,
    startedByAgent: "ほかのエージェントが開始",
    loadFailed: (e) => `軌跡を読み込めませんでした。${e}`,
    noMatch: (q) => `「${q}」に一致する軌跡はありません。`,
    noneRunning: "実行中のエージェントはありません。",
    noDatasets: "データセットはまだありません。.jsonl、.json、.parquet ファイルをウィンドウにドロップするとインポートできます。",
    noErrors: "エラーのある軌跡はありません。",
    none: "軌跡がありません。",
    resize: "軌跡一覧の幅を変更",
  },

  projects: {
    title: "プロジェクト",
    all: "すべてのプロジェクト",
    noFolder: "フォルダなし",
    clear: "すべてのプロジェクトを表示",
  },

  palette: {
    label: "検索とコマンド",
    placeholder: "軌跡、推論、コマンドを検索",
    group: { commands: "コマンド", trajectories: "軌跡", steps: "ステップ" },
    failed: (e) => `検索できませんでした。${e}`,
    noMatch: (q) => `「${q}」に一致する項目はありません。`,
    show: { trajectory: "軌跡を表示", lineage: "系譜を表示", cohort: "コホート分析を表示" },
    openParent: "親の軌跡を開く",
    showInspector: "詳細パネルを表示",
    hideInspector: "詳細パネルを隠す",
    showList: "軌跡一覧を表示",
    hideList: "軌跡一覧を隠す",
    exportTrajectories: "軌跡をエクスポート",
    rescan: "すべてのログを再スキャン",
    theme: { light: "ライトモードにする", dark: "ダークモードにする", system: "外観をシステム設定に合わせる" },
    otherLanguage: "Switch to English",
  },

  openFailed: (e) => `この軌跡を開けませんでした。${e}`,
  welcome: "エージェントを実行するか、データセットをインポートすると、ここに軌跡が表示されます。",

  trace: {
    show: "表示するステップ",
    filter: {
      all: "すべて",
      reasoning: "推論",
      edits: "編集",
      shell: "シェル",
      subagents: "サブエージェント",
      errors: "エラー",
    },
    followLatest: "最新を追う",
    timeline: "タイムライン",
    noSteps: "ステップなし",
    exit: (code) => `終了コード ${code}`,
    nothingSelected: "未選択",
    reasoning: "推論",
    prompt: "指示",
    answer: "回答",
    state: "状態",
    subagent: "サブエージェント",
    read: "読み取り",
    edit: "編集",
    search: "検索",
    fetch: "取得",
    explored: (reads, searches) =>
      [reads && `${number(reads)}ファイルを読み取り`, searches && `${number(searches)}回検索`].filter(Boolean).join("、"),
    showOutput: "出力を表示",
    hideOutput: "出力を隠す",
    noText: "このステップの本文はログに記録されていません。",
    showLess: "折りたたむ",
    showAll: "推論をすべて表示",
    preview: (size) => `全${size}のうち先頭部分です。全文は詳細パネルで確認できます。`,
    moreLines: (n) => `残り${number(n)}行を表示`,
    notIndexed: "ここで開始された軌跡は、まだ取り込まれていません。",
    inspectInline: "ここで見る",
    hideSteps: "ステップを隠す",
    peekFailed: (e) => `この軌跡を読み込めませんでした。${e}`,
    moreSteps: (n) => `残り${number(n)}ステップを表示`,
  },

  noLineage: "この軌跡には、開始元のエージェントも、ここから開始したエージェントもありません。",

  cohort: {
    failed: (e) => `軌跡を分析できませんでした。${e}`,
    empty: "現在の条件に一致する軌跡はありません。",
    summary: (n, passRate) => `軌跡 ${number(n)}件${passRate == null ? "" : `、採点済みの合格率 ${percent(passRate)}`}`,
    sampled: (n) => `モデル、報酬、合格率は一致した全件の集計です。ほかのグラフと類似タスクは、新しい順に${number(n)}件を対象にしています。`,
    reasoningShare: "出力に占める推論の割合",
    tokens: "軌跡あたりのトークン数",
    reward: "報酬",
    phases: "推論の段階",
    failedCalls: "ツール別の失敗回数",
    models: "モデル",
    warnings: "警告",
    similarTasks: "類似タスク",
    filterModel: (model) => `モデル ${model} で絞り込む`,
    searchTool: (tool) => `${tool} を含むエラーのある軌跡を検索`,
    listErrors: "エラーのある軌跡を一覧表示",
    median: (v) => `中央値 ${v}`,
    bin: (from, to, n) => `${from}〜${to}：${n}件`,
    chart: (title, n, median) => `${title}。軌跡${n}件、中央値${median}。`,
    orMore: (v) => `${v}以上`,
  },

  inspector: {
    label: "詳細パネル",
    trajectory: "軌跡",
    close: "詳細パネルを閉じる",
    tab: { output: "出力", diff: "差分", arguments: "引数", json: "JSON" },
    started: "開始",
    duration: "所要時間",
    tokens: "トークン",
    exitCode: "終了コード",
    input: "入力",
    output: "出力",
    cost: "費用",
    reward: "報酬",
    id: "ID",
    file: "ファイル",
    cached: (ratio) => `キャッシュ ${percent(ratio)}`,
    loadFailed: (e) => `イベントの全文を読み込めませんでした。${e}`,
    startedTrajectory: "開始した軌跡",
    startedBy: "開始元",
    openParent: "親の軌跡を開く",
    similar: "類似する軌跡",
    warnings: "警告",
    summary: "要約",
    listen: "読み上げ",
    stop: "停止",
    copy: "コピー",
    copied: "コピー済み",
    copyFailed: "コピーできませんでした",
    relation: "関係",
    match: "一致度",
    exact: "完全一致",
    inferred: (confidence) => `${percent(confidence)}（推定）`,
    evidence: "根拠",
  },

  transfer: {
    tab: { import: "インポート", export: "エクスポート" },
    files: "ファイル",
    filesHint: ".jsonl、.json、.parquet ファイルをここにドロップするか、\nパスを1行に1つずつ入力",
    sample: "サンプルデータセットを使う",
    name: "データセット名",
    nameHint: "未入力の場合はファイル名を使用",
    importing: "インポート中",
    imported: (n, dataset) => `${number(n)}件の軌跡を ${dataset} にインポートしました。`,
    importedSome: (n) => `${number(n)}件をインポートしました。`,
    trajectories: "対象の軌跡",
    allListed: (n) => `現在の一覧の全${number(n)}件`,
    saveTo: "保存先",
    redact: "機密情報とホームディレクトリのパスを伏せる",
    overwrite: "同名のファイルがあれば上書きする",
    overwriteHint: "1回のエクスポートにだけ適用されます。Stratum の索引や CLI アクセスのファイルなど、保護されたパスには、選択にかかわらず書き込みません。",
    outputExists: (path) => `${path} はすでに存在するため、エクスポートしませんでした。別の保存先を指定するか、「同名のファイルがあれば上書きする」を選んでもう一度エクスポートしてください。`,
    pathRefused: (e) => `エクスポートしませんでした。この保存先は保護されているか、安全に書き込めません。上書きを選んでも結果は変わりません。別の保存先を指定してください。${e}`,
    export: "JSONL をエクスポート",
    exporting: "エクスポート中",
    exported: (n, path) => `${number(n)}件の軌跡を ${path} にエクスポートしました。`,
  },

  cli: {
    title: "CLI アクセス",
    rail: { off: "CLI アクセス：オフ", on: "CLI アクセス：オン", problem: "CLI アクセス：要確認" },
    scope: "このコンピューター上であなたのアカウントで動くプログラム（AI エージェントを含む）に、すべての軌跡の検索と閲覧、同期、インポート、エクスポートを許可します。",
    privacy: "接続できるのはこのコンピューターからだけで、Stratum の起動中に限ります。ただし、エージェントが読み取った内容をモデルの提供元に送信することはあります。",
    token: "この設定は Stratum を再起動しても保たれます。オフにするとすべてのプログラムが切断され、オンにすると新しいアクセストークンが発行されます。",
    allow: "CLI アクセスを許可",
    off: "オフです。接続は受け付けません。",
    on: "オンです。接続を受け付けています。",
    busy: { check: "確認しています", on: "オンにしています", off: "オフにしています" },
    failed: {
      check: (e) => `CLI アクセスの状態を確認できませんでした。接続を受け付けている可能性があります。${e}`,
      on: (e) => `CLI アクセスをオンにできませんでした。${e}`,
      off: (e) => `CLI アクセスをオフにできませんでした。まだ接続を受け付けている可能性があります。${e}`,
    },
    unconfirmed: (e) => `変更の結果を確認できないため、CLI アクセスがオンかオフかわかりません。まだ接続を受け付けている可能性があります。${e}`,
    onWithProblem: (e) => `接続を受け付けていますが、問題が報告されています。${e}`,
    savedOn: (e) => `接続は受け付けていませんが、許可する設定が保存されたままの可能性があります。その場合、Stratum を再起動するとオンになります。${e}`,
    unknown: (e) => `このウィンドウでは接続を受け付けていませんが、保存された設定を確認できません。オンで保存されていた場合、Stratum を再起動すると接続を受け付ける可能性があります。${e}`,
    desktopRequired: "CLI アクセスを使うにはデスクトップアプリが必要です。このブラウザー版では、サンプルデータを表示しています。",
    turnOn: "オンにする",
    turnOff: "オフにして保存",
    tryIt: "ターミナルで接続を確認",
    agents: (command) => `エージェントには、まず ${command} を実行するよう指示してください。`,
    install: "ターミナルで CLI を使えるかどうかを、Stratum から確認することはできません。コマンドが見つからない場合は、Stratum の実行ファイルと同じフォルダー（macOS では Stratum.app/Contents/MacOS）に stratum-cli があるか確認し、そのフォルダーを PATH に追加してください。CLI が含まれていないビルドでは、Stratum のリポジトリを取得し、その中で次を実行してください。Rust が必要です。",
    copy: (command) => `${command} をコピー`,
  },
};

export const MESSAGES: Record<Locale, Messages> = { en, ja };

export const MessagesContext = createContext<Messages>(en);
export const useMessages = () => useContext(MessagesContext);

const KEY = "stratum.locale";

/** The stored choice, else the first system language. Blocked storage means no choice was kept. */
function readLocale(): Locale {
  let stored: string | null = null;
  try {
    stored = localStorage.getItem(KEY);
  } catch {
    // Fall through to the system language.
  }
  if (stored === "en" || stored === "ja") return stored;
  return navigator.language.toLowerCase().startsWith("ja") ? "ja" : "en";
}

export function useLocale(): [Locale, (locale: Locale) => void] {
  const [locale, setLocale] = useState(readLocale);
  // The page language also picks Japanese or Chinese shapes for shared characters.
  useEffect(() => {
    document.documentElement.lang = locale;
  }, [locale]);
  const choose = (next: Locale) => {
    setLocale(next);
    try {
      localStorage.setItem(KEY, next);
    } catch {
      // The choice still applies until the window closes.
    }
  };
  return [locale, choose];
}
