import { act, cleanup, render, screen, waitFor, within } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import type { HarnessKind, ProjectSummary, StratumApi } from "../api";
import { createMockApi } from "../api/mock";
import { App } from "../App";
import { HarnessMark } from "../components/HarnessMark";
import { parentHints } from "../components/ProjectList";
import { ApiContext } from "../lib/api-context";
import { buildDigest } from "../lib/digest";
import { HARNESS_LABEL } from "../lib/format";
import { MESSAGES } from "../lib/i18n";
import { parseRoute, sessionFilter } from "../lib/route";

const CODEX = "codex:019a7c42-5be1-7d03-9f10-c6e2d18ba8f2";
const LOOP = "pi:2026-12-28T21-14-09_b7d1";
const TRACEKIT = "/Users/dev/src/tracekit";

let api: StratumApi;
beforeEach(() => {
  api = createMockApi({ live: false });
});
afterEach(() => vi.restoreAllMocks());

async function start(hash = `#/trajectory/${encodeURIComponent(CODEX)}`) {
  location.hash = hash;
  render(
    <ApiContext value={api}>
      <App />
    </ApiContext>,
  );
  await screen.findByRole("heading", { level: 1 });
  return userEvent.setup();
}
const pressed = (group: string) =>
  within(screen.getByRole("group", { name: group })).getAllByRole("button", { pressed: true }).map((b) => b.textContent);

describe("theme", () => {
  const root = document.documentElement;

  it("switches between light, dark and system, and remembers the choice", async () => {
    const user = await start();
    expect(pressed("Appearance")).toEqual(["System"]);
    expect(root.dataset.theme).toBe("light");
    await user.click(screen.getByRole("button", { name: "Dark" }));
    expect([root.dataset.theme, localStorage.getItem("stratum.theme"), pressed("Appearance")]).toEqual(["dark", "dark", ["Dark"]]);
    await user.click(screen.getByRole("button", { name: "Light" }));
    expect([root.dataset.theme, localStorage.getItem("stratum.theme")]).toEqual(["light", "light"]);
    await user.click(screen.getByRole("button", { name: "System" }));
    expect(localStorage.getItem("stratum.theme")).toBe("system");
  });

  it("starts from the stored choice, and offers the others in the palette", async () => {
    localStorage.setItem("stratum.theme", "dark");
    const user = await start();
    expect(root.dataset.theme).toBe("dark");
    await user.keyboard("{Meta>}k{/Meta}");
    await user.type(screen.getByPlaceholderText(/reasoning and commands/), "theme");
    expect(screen.queryByRole("option", { name: "Use dark theme" })).toBeNull();
    await user.click(screen.getByRole("option", { name: "Use light theme" }));
    expect(root.dataset.theme).toBe("light");
  });
});

describe("language", () => {
  const japanese = /[ぁ-んァ-ヶ一-龠]/;

  it("follows the system language until one is chosen", async () => {
    vi.spyOn(navigator, "language", "get").mockReturnValue("ja-JP");
    const user = await start();
    expect(document.documentElement.lang).toBe("ja");
    expect(screen.getByRole("tab", { name: "軌跡" })).toBeTruthy();
    await user.click(screen.getByRole("button", { name: "English" }));
    expect([document.documentElement.lang, localStorage.getItem("stratum.locale")]).toEqual(["en", "en"]);
    expect(screen.getByRole("tab", { name: "Trajectory" })).toBeTruthy();
  });

  it("translates every view in place", async () => {
    localStorage.setItem("stratum.inspector", "true");
    const user = await start();
    await user.click(screen.getByRole("button", { name: "日本語" }));
    expect(localStorage.getItem("stratum.locale")).toBe("ja");

    const list = within(screen.getByRole("region", { name: "軌跡一覧" }));
    expect(list.getByRole("textbox", { name: "軌跡を検索" })).toBeTruthy();
    expect(list.getByText("すべてのプロジェクト")).toBeTruthy();
    expect(list.getAllByText(/^\d+ステップ$/).length).toBeGreaterThan(5);
    expect(list.getByText("今日")).toBeTruthy();
    expect(screen.getAllByText("状況把握").length).toBeGreaterThan(0);
    expect(within(screen.getByRole("group", { name: "表示するステップ" })).getByRole("button", { name: "推論" })).toBeTruthy();
    expect(within(screen.getByRole("complementary", { name: "詳細パネル" })).getByText(/^Codexが約4分かけて/)).toBeTruthy();

    await user.keyboard("2");
    expect(await screen.findByRole("tree", { name: "系譜" })).toBeTruthy();
    expect(screen.getAllByText("ヘッドレス実行").length).toBeGreaterThan(0);
    await user.keyboard("3");
    expect(await screen.findByText(/^軌跡 [\d,]+件、採点済みの合格率 \d+%$/)).toBeTruthy();
    expect(screen.getByText("同じ操作の繰り返し")).toBeTruthy();

    await user.click(screen.getByRole("button", { name: "インポート・エクスポート" }));
    await user.click(screen.getByRole("tab", { name: "エクスポート" }));
    expect(screen.getByRole("button", { name: "JSONL をエクスポート" })).toBeTruthy();
  });

  it("switches from the palette, found by either name", async () => {
    const user = await start();
    await user.keyboard("{Meta>}k{/Meta}");
    await user.type(screen.getByPlaceholderText(/reasoning and commands/), "japanese");
    await user.click(screen.getByRole("option", { name: "日本語で表示" }));
    expect(pressed("言語")).toEqual(["日本語"]);
    await user.keyboard("{Meta>}k{/Meta}");
    await user.type(screen.getByPlaceholderText("軌跡、推論、コマンドを検索"), "言語");
    await user.click(screen.getByRole("option", { name: "Switch to English" }));
    expect(pressed("Language")).toEqual(["EN"]);
  });

  it("reads the summary aloud in the chosen language, ignoring the backend's English text", async () => {
    const speak = vi.fn<(u: { text: string; lang: string }) => void>();
    const define = (name: string, value: unknown) => Object.defineProperty(window, name, { configurable: true, value });
    define("speechSynthesis", { speak, cancel: () => {} });
    define("SpeechSynthesisUtterance", class { constructor(readonly text: string) {} });
    try {
      localStorage.setItem("stratum.inspector", "true");
      const load = api.getSessionDetail;
      vi.spyOn(api, "getSessionDetail").mockImplementation(async (id) => {
        const d = await load(id);
        return { ...d, insights: { ...d.insights, digest: "Written digest.", speech: "Spoken digest." } };
      });
      const user = await start();
      await user.click(screen.getByRole("button", { name: "Listen" }));
      await user.click(screen.getByRole("button", { name: "Stop" }));
      await user.click(screen.getByRole("button", { name: "日本語" }));
      await user.click(screen.getByRole("button", { name: "読み上げ" }));
      await user.click(screen.getByRole("button", { name: "停止" }));
      expect(speak.mock.calls.map(([u]) => u.lang)).toEqual(["en-US", "ja-JP"]);
      expect(speak.mock.calls[0]![0].text).toBe("Spoken digest.");
      expect(speak.mock.calls[1]![0].text).toMatch(/^Codexが約4分かけて「Fix dropped/);
    } finally {
      // Unmount first: a playing summary still needs the speech engine to stop.
      cleanup();
      Reflect.deleteProperty(window, "speechSynthesis");
      Reflect.deleteProperty(window, "SpeechSynthesisUtterance");
    }
  });

  it("writes the digest and warnings in Japanese", async () => {
    const digest = buildDigest(await api.getSessionDetail(LOOP), MESSAGES.ja);
    expect(digest).toContain("シェルコマンドが4回続けて失敗しました。");
    expect(digest).toMatch(/実行は失敗しました。$/);
    const warn = (kind: string, description: string) => MESSAGES.ja.anomaly({ kind, event_index: 0, description });
    expect(warn("edit_test_loop", "Edited v2.rs and failed verification 3 times in a row without passing.")).toBe("編集後のテストが3回続けて失敗しました");
    expect(warn("error_burst", "Encountered 5 tool errors within 7 consecutive actions.")).toBe("短い間にツールのエラーが5回発生しました");
    expect(warn("new_kind", "As written.")).toBe("As written.");
  });

  it("labels a failed command's exit code in Japanese", async () => {
    const user = await start(`#/trajectory/${encodeURIComponent(CODEX)}?show=errors`);
    expect(await screen.findByText("exit 101")).toBeTruthy();
    await user.click(screen.getByRole("button", { name: "日本語" }));
    expect(screen.getByText("終了コード 101")).toBeTruthy();
    expect(screen.queryByText("exit 101")).toBeNull();
  });

  it("formats times in Japanese", () => {
    const { duration, relativeTime } = MESSAGES.ja;
    expect([1500, 12_000, 290_000, 3_725_000].map((ms) => duration(ms))).toEqual(["1.5秒", "12秒", "4分50秒", "1時間02分"]);
    expect(relativeTime(Date.now() - 5 * 60_000)).toBe("5分前");
    expect(relativeTime(Date.UTC(2026, 0, 5))).toBe("1月5日");
  });

  it("leaves no Japanese message in English, or the reverse", () => {
    const strings = (o: object): [string, string][] =>
      Object.entries(o).flatMap(([k, v]): [string, string][] => (typeof v === "string" ? [[k, v]] : v && typeof v === "object" ? strings(v) : []));
    const same = ["locale", "speechLang", "id", "json", "otherLanguage"];
    expect(strings(MESSAGES.ja).filter(([k, v]) => !same.includes(k) && !japanese.test(v))).toEqual([]);
    expect(strings(MESSAGES.en).filter(([k, v]) => !same.includes(k) && japanese.test(v))).toEqual([]);
  });
});

describe("projects", () => {
  const panel = () => within(screen.getByRole("region", { name: "Projects" }));
  const rows = () => [...document.querySelectorAll(".session")];

  it("lists projects with counts and filters the list and the URL", async () => {
    const list = vi.spyOn(api, "listSessions");
    const user = await start();
    const { total } = await api.listSessions({ only_roots: true, project: TRACEKIT });
    const row = await panel().findByRole("button", { name: new RegExp(`^tracekit ?${total}$`) });
    expect(panel().getByRole("button", { name: /^All projects/, pressed: true })).toBeTruthy();
    expect(document.querySelector(".session-project")).not.toBeNull();

    await user.click(row);
    expect(parseRoute(location.hash).project).toBe(TRACEKIT);
    await waitFor(() => expect(list.mock.lastCall?.[0].project).toBe(TRACEKIT));
    await waitFor(() => expect(rows()).toHaveLength(total));
    // One project is showing, so its name is not repeated on every row.
    expect(document.querySelector(".session-project")).toBeNull();
    expect(panel().getAllByRole("button").length).toBeGreaterThan(5);

    await user.click(panel().getByRole("button", { name: /^All projects/ }));
    expect(parseRoute(location.hash).project).toBeNull();
  });

  it("keeps the chosen project visible when folded or without matches, and clears it", async () => {
    const user = await start(`#/trajectory/${encodeURIComponent(CODEX)}?project=${encodeURIComponent(TRACEKIT)}&source=mini_swe_agent`);
    expect(await panel().findByRole("button", { name: /^tracekit ?0$/, pressed: true })).toBeTruthy();
    await user.click(panel().getByRole("button", { name: "Projects" }));
    expect(panel().getAllByRole("button")).toHaveLength(2);
    await user.click(panel().getByRole("button", { name: /^tracekit ?0$/ }));
    expect(parseRoute(location.hash).project).toBeNull();
    expect(panel().getAllByRole("button")).toHaveLength(1);
  });

  it("refreshes counts when a trajectory updates", async () => {
    let update = (_: string) => {};
    vi.spyOn(api, "onSessionUpdated").mockImplementation((handler) => ((update = handler), () => {}));
    const list = vi.spyOn(api, "listProjects");
    await start();
    const before = list.mock.calls.length;
    act(() => update("x"));
    await waitFor(() => expect(list.mock.calls.length).toBeGreaterThan(before), { timeout: 2000 });
  });

  it("tells an empty directory key apart from no filter", () => {
    expect(sessionFilter(parseRoute("#/trajectory?project="))).toMatchObject({ project: "" });
    expect(sessionFilter(parseRoute("#/trajectory"))).not.toHaveProperty("project");
  });

  it("adds a parent hint only to folders that share a name, as short as it can be", () => {
    const at = (cwd: string) => ({ cwd, name: cwd.split("/").at(-1)!, parent_hint: cwd.slice(0, cwd.lastIndexOf("/")) }) as ProjectSummary;
    const hints = parentHints(["/Users/me/a/src/app", "/Users/me/b/src/app", "/Users/me/x/web", "/srv/y/web", "/srv/solo"].map(at));
    expect([...hints]).toEqual([
      ["/Users/me/a/src/app", "a/src"],
      ["/Users/me/b/src/app", "b/src"],
      ["/Users/me/x/web", "x"],
      ["/srv/y/web", "y"],
    ]);
  });
});

describe("HarnessMark", () => {
  // The start of the first path in each official SVG, with the fill it is drawn in.
  const OFFICIAL: Record<Exclude<HarnessKind, "grok">, [path: string, fill: string]> = {
    codex: ["M508.749 317.399C516.777", "currentColor"],
    claude_code: ["M18.7657 62.4437L37.1822", "#D97757"],
    opencode: ["M180 240H60V120H180V240Z", "currentColor"],
    pi: ["M165.29 165.29H517.36V400", "#F09082"],
    mini_swe_agent: ["M894.314 770.292c-1.091", "#000"],
    deepseek_harness: ["M23.748 4.651c-.254", "#4D6BFE"],
    hf_dataset: ["M94.25 70.08a8.28", "#fff"],
  };
  it.each(Object.entries(OFFICIAL) as [HarnessKind, [string, string]][])("draws the official %s mark", (harness, [path, fill]) => {
    render(<HarnessMark harness={harness} size={20} />);
    const mark = screen.getByRole("img", { name: HARNESS_LABEL[harness] });
    const first = mark.querySelector("path")!;
    expect(first.getAttribute("d")!.startsWith(path)).toBe(true);
    expect(first.getAttribute("fill")).toBe(fill);
    expect([mark.getAttribute("width"), mark.querySelectorAll("[stroke]").length]).toEqual(["20", 0]);
  });
  it("draws a plain letter for Grok", () => {
    render(<HarnessMark harness="grok" size={20} />);
    const mark = screen.getByRole("img", { name: "Grok" });
    expect(mark.querySelector("path")!.getAttribute("fill")).toBe("currentColor");
  });
});
