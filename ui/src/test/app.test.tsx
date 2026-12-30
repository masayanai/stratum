import { act, cleanup, render, screen, waitFor, within } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import type { StratumApi } from "../api";
import { createMockApi } from "../api/mock";
import { App } from "../App";
import { ApiContext } from "../lib/api-context";
import { buildTrajectory, filterBlocks, groupActions, isError } from "../lib/episodes";

const CODEX = "codex:019a7c42-5be1-7d03-9f10-c6e2d18ba8f2";
const TITLE = "Fix dropped records when a zstd log gains a second frame";
const CLAUDE_TITLE = "Review the uncommitted diff in crates/reader for correctness";

let api: StratumApi;
beforeEach(() => {
  api = createMockApi({ live: false });
});

async function open(hash = `#/trajectory/${encodeURIComponent(CODEX)}`, title = TITLE) {
  location.hash = hash;
  render(
    <ApiContext value={api}>
      <App />
    </ApiContext>,
  );
  await screen.findByRole("heading", { level: 1, name: title });
  return userEvent.setup();
}
const selected = () => document.querySelector("[data-selected]")?.closest("[data-step]") ?? null;
const heading = (name: string) => screen.findByRole("heading", { level: 1, name });

describe("App", () => {
  it("opens the newest trajectory on first launch", async () => {
    await open("", "Move billing webhooks to the outbox table");
    expect(location.hash).toContain("opencode");
  });

  it("reopens a newest-first list with an out-of-range stored session and step", async () => {
    const detail = await api.getSessionDetail(CODEX);
    detail.summary.started_at_ms = 9_000_000_000_000_000;
    detail.events[0]!.timestamp_ms = -9_000_000_000_000_000;
    const other = (await api.listSessions({ limit: 1 })).sessions[0]!;
    vi.spyOn(api, "listSessions").mockResolvedValue({ sessions: [detail.summary, other], total: 2 });
    vi.spyOn(api, "getSessionDetail").mockResolvedValue(detail);
    localStorage.setItem("stratum.inspector", "true");

    for (let launch = 0; launch < 2; launch++) {
      const user = await open("");
      const list = within(screen.getByRole("region", { name: "Trajectories" }));
      const row = list.getByTitle(TITLE);
      expect(row.getAttribute("aria-current")).toBe("true");
      expect(within(row).getByTitle("—").textContent).toBe("—");
      expect(within(list.getByTitle(other.title)).getByTitle(/JST$/)).toBeTruthy();
      const inspector = within(screen.getByRole("complementary", { name: "Inspector" }));
      expect(inspector.getByText("—")).toBeTruthy();
      await user.keyboard("j");
      expect(inspector.getByTitle("—")).toBeTruthy();
      await user.keyboard("3");
      expect(await screen.findByText(/trajectories, \d+% of graded runs passed/)).toBeTruthy();
      cleanup();
    }
  });

  it("moves with j and k, and inspects with Enter", async () => {
    const user = await open();
    await user.keyboard("jj");
    expect(selected()?.getAttribute("data-step")).toBe("1");
    expect(screen.queryByRole("complementary", { name: "Inspector" })).toBeNull();
    await user.keyboard("k{Enter}");
    expect(selected()?.getAttribute("data-step")).toBe("0");
    expect(screen.getByRole("complementary", { name: "Inspector" })).toBeTruthy();
  });

  it("crosses into a headless child with ] and back to the spawning step with [", async () => {
    const user = await open();
    await user.keyboard("]");
    await heading(CLAUDE_TITLE);
    await user.keyboard("[[");
    await heading(TITLE);
    const link = (await api.getSessionDetail(CODEX)).lineage.edges.find((e) => e.parent_session_id === CODEX)!;
    expect(location.hash).toContain(`step=${link.parent_event_index}`);
  });

  it("crosses native parent links that have no edge", async () => {
    const load = api.getSessionDetail;
    vi.spyOn(api, "getSessionDetail").mockImplementation(async (id) => {
      const detail = await load(id);
      return { ...detail, lineage: { ...detail.lineage, edges: [] } };
    });
    const user = await open();
    await user.keyboard("]");
    await heading(CLAUDE_TITLE);
    await user.keyboard("i");
    expect(await screen.findByRole("heading", { name: "Started by" })).toBeTruthy();
    await user.keyboard("2");
    expect(await screen.findAllByRole("treeitem")).toHaveLength(4);
    await user.keyboard("1[[");
    await heading(TITLE);
  });

  it("stops paging once the whole total was requested, even if rows were dropped", async () => {
    const load = api.listSessions;
    const list = vi.spyOn(api, "listSessions").mockImplementation(async (f) => ({ sessions: (await load(f)).sessions.slice(0, 5), total: 300 }));
    await open();
    await waitFor(() => expect(list.mock.calls.some(([f]) => f.limit === 400)).toBe(true));
    await act(() => new Promise((r) => setTimeout(r, 200)));
    expect(Math.max(...list.mock.calls.map(([f]) => f.limit ?? 0))).toBe(400);
  });

  it("ignores corrupt stored preferences", async () => {
    localStorage.setItem("stratum.list", "{");
    localStorage.setItem("stratum.listWidth", "null");
    await open();
    expect(screen.getByRole("separator", { name: "Resize trajectory list" }).getAttribute("aria-valuenow")).toBe("312");
  });

  it("previews a child inline without leaving the parent", async () => {
    const link = (await api.getSessionDetail(CODEX)).lineage.edges[0]!;
    const user = await open(`#/trajectory/${encodeURIComponent(CODEX)}?show=subagents&step=${link.parent_event_index}`);
    await user.click((await screen.findAllByRole("button", { name: "Inspect inline" }))[0]!);
    expect(await screen.findByText(/The invariant I need to check/)).toBeTruthy();
    expect(location.hash).toContain(encodeURIComponent(CODEX));
  });

  it("filters to errors and keeps the reasoning", async () => {
    const user = await open();
    await user.click(within(screen.getByRole("group", { name: "Show" })).getByRole("button", { name: "Errors" }));
    expect(screen.getByText("exit 101")).toBeTruthy();
    expect(screen.queryByText(/Checksums are on/)).toBeNull();
  });

  describe("jumping past the active filter", () => {
    const url = (show: string, step?: number) =>
      `#/trajectory/${encodeURIComponent(CODEX)}?show=${show}${step === undefined ? "" : `&step=${step}`}`;
    const pressed = () =>
      within(screen.getByRole("group", { name: "Show" }))
        .getAllByRole("button", { pressed: true })
        .map((b) => b.textContent);
    const row = (index: number) => document.querySelector(`[data-step="${index}"]`);
    const load = async () => buildTrajectory(await api.getSessionDetail(CODEX));
    /** Every step scrolled into view so far. */
    const watchScroll = () => {
      const seen: (string | null)[] = [];
      vi.spyOn(Element.prototype, "scrollIntoView").mockImplementation(function (this: Element) {
        seen.push(this.getAttribute("data-step"));
      });
      return seen;
    };
    afterEach(() => vi.restoreAllMocks());

    it("scrubbing to a hidden step clears the filter and scrolls to it", async () => {
      const user = await open(url("errors"));
      const target = (await load()).steps[0]!.index;
      expect(row(target)).toBeNull();
      const scrolled = watchScroll();
      act(() => screen.getByRole("slider", { name: "Timeline" }).focus());
      await user.keyboard("{ArrowRight}");
      expect(pressed()).toEqual(["All steps"]);
      expect(selected()).toBe(row(target));
      await waitFor(() => expect(scrolled).toContain(String(target)));
    });

    it("e clears a filter that hides the error and scrolls to it", async () => {
      const user = await open(url("reasoning"));
      const target = (await load()).steps.find(isError)!.index;
      expect(row(target)).toBeNull();
      const scrolled = watchScroll();
      await user.keyboard("e");
      expect(pressed()).toEqual(["All steps"]);
      expect(selected()).toBe(row(target));
      expect(row(target)).not.toBeNull();
      await waitFor(() => expect(scrolled).toContain(String(target)));
    });

    it("e keeps a filter that already shows the error", async () => {
      const user = await open(url("errors"));
      const target = (await load()).steps.find(isError)!.index;
      const scrolled = watchScroll();
      await user.keyboard("e");
      expect(pressed()).toEqual(["Errors"]);
      expect(selected()).toBe(row(target));
      await waitFor(() => expect(scrolled).toContain(String(target)));
    });

    it("opens the folded run around a hidden step", async () => {
      const { blocks } = await load();
      const run = blocks.flatMap((b) => (b.type === "episode" ? groupActions(b.actions) : [])).find((r) => r.type === "group")!;
      const target = run.type === "group" ? run.steps[1]!.index : -1;
      expect(filterBlocks(blocks, "errors").flatMap((b) => (b.type === "episode" ? b.actions : [])).some((s) => s.index === target)).toBe(false);
      const scrolled = watchScroll();
      await open(url("errors", target));
      await waitFor(() => expect(scrolled).toContain(String(target)));
      expect(pressed()).toEqual(["All steps"]);
      expect(selected()).toBe(row(target));
    });
  });

  it("searches steps from the palette and jumps to the match", async () => {
    const user = await open();
    await user.keyboard("{Meta>}k{/Meta}");
    await user.type(screen.getByPlaceholderText(/reasoning and commands/), "BM25 is flat");
    const option = await screen.findByRole("option", { name: /BM25 is flat/ });
    await user.click(option);
    await heading("Explain why recall drops at exactly 512 tokens");
    expect(location.hash).toMatch(/step=\d+/);
  });

  it("does not treat typing as shortcuts", async () => {
    const user = await open();
    await user.type(screen.getByRole("textbox", { name: "Search trajectories" }), "jk");
    expect(selected()).toBeNull();
  });

  it("shows lineage and cohort views", async () => {
    const user = await open();
    await user.keyboard("2");
    expect(await screen.findAllByRole("treeitem")).toHaveLength(4);
    await user.keyboard("3");
    expect(await screen.findByText(/trajectories, \d+% of graded runs passed/)).toBeTruthy();
  });

  it("appends steps when a live trajectory updates", async () => {
    vi.useFakeTimers({ shouldAdvanceTime: true });
    try {
      api = createMockApi({ live: true });
      await open("#/trajectory/opencode%3Ases_71c0e2f4aa", "Move billing webhooks to the outbox table");
      expect(screen.queryByText(/The migration is in/)).toBeNull();
      await act(() => vi.advanceTimersByTimeAsync(5000));
      await waitFor(() => expect(screen.getByText(/The migration is in/)).toBeTruthy());
    } finally {
      vi.useRealTimers();
    }
  });

  it("reports a failed load with a way to retry", async () => {
    vi.spyOn(api, "getSessionDetail").mockRejectedValueOnce(new Error("database is locked"));
    location.hash = `#/trajectory/${encodeURIComponent(CODEX)}`;
    render(
      <ApiContext value={api}>
        <App />
      </ApiContext>,
    );
    expect(await screen.findByText(/database is locked/)).toBeTruthy();
    await userEvent.click(screen.getByRole("button", { name: "Try again" }));
    await heading(TITLE);
  });
});
