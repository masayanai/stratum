import { describe, expect, it } from "vitest";
import type { EventKind, LineageEdge, LineageGraph, SessionDetail, SessionSummary, TrajectoryEvent } from "../api";
import { listSessions } from "../api";
import { createMockApi } from "../api/mock";
import { failureExcerpt } from "../components/ActionRow";
import { histogram, niceMax } from "../components/Charts";
import { findSlot } from "../components/Scrubber";
import { buildTrajectory, filterBlocks, groupActions, isError, navigableSteps, scrubSlots } from "../lib/episodes";
import { clock, compact, dayGroup, duration, elapsed, fullTime, relativeTime, shortId, tailPath } from "../lib/format";
import { ancestry, childLinks, lineageRows, parentLink, timeTicks } from "../lib/lineage";
import { formatRoute, parseRoute, sessionFilter } from "../lib/route";

const NOW = Date.UTC(2026, 11, 29, 3, 0);
const api = createMockApi({ now: NOW, live: false });
const CODEX = "codex:019a7c42-5be1-7d03-9f10-c6e2d18ba8f2";

function detailOf(kinds: (EventKind & { at?: number; ms?: number })[], edges: LineageEdge[] = []): SessionDetail {
  const events = kinds.map(
    ({ at, ms, ...kind }, index) =>
      ({ id: `e${index}`, index, turn_index: 0, timestamp_ms: at ?? null, duration_ms: ms ?? null, ...kind }) as TrajectoryEvent,
  );
  return {
    summary: { id: "s", started_at_ms: 0 } as SessionSummary,
    events,
    lineage: { root_session_id: "s", sessions: [], edges },
    insights: { phases: { 0: "verify" }, anomalies: [], similar_sessions: [], reasoning_ratio: null, digest: "", speech: "" },
  };
}
const think = (content = "x", at?: number) => ({ kind: "reasoning" as const, content, summary: null, phase: null, token_count: null, at });
const call = (id: string, category: "shell" | "file_read" = "shell", at?: number) => ({
  kind: "tool_call" as const, call_id: id, tool_name: "t", category, arguments_preview: "{}", command: "ls", target_path: null, spawn_hint: null, at,
});
const result = (id: string, exit = 0, at?: number) => ({
  kind: "tool_result" as const, call_id: id, tool_name: "t", is_error: exit !== 0, exit_code: exit, output_preview: "", output_byte_len: 0, has_more: false, diff_preview: null, at,
});

describe("buildTrajectory", () => {
  it("pairs results with calls by id when they arrive out of order", () => {
    const { steps, blocks, stepByEvent } = buildTrajectory(detailOf([think(), call("a"), call("b"), result("b", 1), result("a")]));
    expect(steps).toHaveLength(3);
    expect(blocks).toHaveLength(1);
    expect(isError(stepByEvent.get(2)!)).toBe(true);
    expect(stepByEvent.get(4)).toBe(stepByEvent.get(1));
  });

  it("derives missing durations from timestamps and phases from insights", () => {
    const { steps } = buildTrajectory(detailOf([think("x", 1000), call("a", "shell", 1500), result("a", 0, 4000), think("y", 9000)]));
    expect(steps.map((s) => s.durationMs)).toEqual([null, 2500, 5000]);
    expect(steps[0]).toMatchObject({ phase: "verify" });
  });

  it("keeps orphan results, and links edges that have no spawn event", () => {
    const edge: LineageEdge = { parent_session_id: "s", parent_event_index: 1, child_session_id: "c", relation: "fork", confidence: 1, evidence_reason: "" };
    const { steps } = buildTrajectory(detailOf([result("lost"), call("a")], [edge]));
    expect(steps[0]).toMatchObject({ type: "action", call: null });
    expect(steps[1]).toMatchObject({ links: [edge] });
  });

  it("links the headless runs in the sample exactly once each", async () => {
    const { steps } = buildTrajectory(await api.getSessionDetail(CODEX));
    const links = steps.flatMap((s) => (s.type === "action" ? s.links : []));
    expect(links.map((l) => l.confidence)).toEqual([1, 0.86]);
  });
});

describe("stream", () => {
  const { blocks } = buildTrajectory(
    detailOf([think(), call("a", "file_read"), call("b", "file_read"), call("c", "file_read"), call("d"), result("d", 2), think("next")]),
  );

  it("folds runs of reads into one stop for j / k", () => {
    const first = blocks[0]!;
    expect(first.type === "episode" && groupActions(first.actions).map((r) => r.type)).toEqual(["group", "one"]);
    expect(navigableSteps(blocks, new Set())).toEqual([0, 1, 4, 6]);
    expect(navigableSteps(blocks, new Set([1]))).toEqual([0, 1, 2, 3, 4, 6]);
  });

  it("keeps the reasoning that led to an error", () => {
    expect(filterBlocks(blocks, "errors")).toMatchObject([{ reasoning: [{ index: 0 }], actions: [{ index: 4 }] }]);
    expect(filterBlocks(blocks, "reasoning")).toHaveLength(2);
  });
});

describe("scrubSlots", () => {
  it("fills the track exactly, in proportion, with instant steps still visible", () => {
    const { steps } = buildTrajectory(detailOf([{ ...think(), ms: 0 }, { ...think(), ms: 1000 }, { ...think(), ms: 3000 }]));
    const slots = scrubSlots(steps);
    const end = slots.at(-1)!;
    expect(end.x + end.width).toBeCloseTo(1);
    expect(slots[0]!.width).toBeGreaterThan(0);
    expect(slots[2]!.width / slots[1]!.width).toBeCloseTo(3, 1);
    expect(findSlot(slots, 0.5)).toBe(slots[2]);
    expect(findSlot(slots, -1)).toBe(slots[0]);
  });

  it("handles thousands of steps and none", () => {
    const { steps } = buildTrajectory(detailOf(Array.from({ length: 5000 }, () => ({ ...think(), ms: 5 }))));
    expect(scrubSlots(steps).every((s) => s.width > 0)).toBe(true);
    expect(scrubSlots([])).toEqual([]);
    expect(findSlot([], 0.5)).toBeNull();
  });
});

describe("lineage", () => {
  it("orders the tree and finds the path to a nested subagent", async () => {
    const graph = await api.getLineageTree("claude:agent-a41c97e2");
    expect(lineageRows(graph).map((r) => [r.depth, r.session.harness])).toEqual([
      [0, "codex"],
      [1, "claude_code"],
      [2, "claude_code"],
      [1, "deepseek_harness"],
    ]);
    expect(ancestry(graph, "claude:agent-a41c97e2")).toHaveLength(3);
  });

  it("follows parent_session_id where no edge records the link", () => {
    // The shape stratum-core returns: a native parent without an edge, then a cross-harness edge.
    const session = (id: string, started_at_ms: number, parent_session_id: string | null = null) =>
      ({ id, started_at_ms, parent_session_id }) as SessionSummary;
    const edge = { parent_session_id: "child", parent_event_index: 1, child_session_id: "last", confidence: 1 } as LineageEdge;
    const graph: LineageGraph = {
      root_session_id: "parent",
      sessions: [session("parent", 0), session("child", 1, "parent"), session("last", 2)],
      edges: [edge],
    };
    expect(lineageRows(graph).map((r) => [r.depth, r.session.id, r.edge])).toEqual([
      [0, "parent", null],
      [1, "child", null],
      [2, "last", edge],
    ]);
    expect(ancestry(graph, "last").map((s) => s.id)).toEqual(["parent", "child", "last"]);
    expect(childLinks(graph, "parent").map((l) => l.child.id)).toEqual(["child"]);
    expect(parentLink(graph, "child")).toMatchObject({ parent: { id: "parent" }, edge: null });
    expect(parentLink(graph, "last")).toMatchObject({ parent: { id: "child" }, edge });

    // An edge that repeats the native parent adds its evidence, not a second row.
    const both = { ...edge, parent_session_id: "parent", child_session_id: "child" };
    expect(lineageRows({ ...graph, edges: [edge, both] }).map((r) => r.edge)).toEqual([null, both, edge]);
  });

  it("survives a cycle in heuristic links", () => {
    const session = (id: string) => ({ id, started_at_ms: 0 }) as SessionSummary;
    const edge = (a: string, b: string) => ({ parent_session_id: a, child_session_id: b }) as LineageEdge;
    const graph: LineageGraph = { root_session_id: "a", sessions: [session("a"), session("b")], edges: [edge("a", "b"), edge("b", "a")] };
    expect(lineageRows(graph)).toHaveLength(2);
    expect(ancestry(graph, "b")).toHaveLength(2);
  });

  it("keeps the axis to a handful of ticks", () => {
    for (const span of [900, 45_000, 309_000, 7_200_000, 900_000_000]) expect(timeTicks(span).length).toBeLessThanOrEqual(8);
  });
});

describe("listSessions", () => {
  it("pages past the backend's 1000-row cap and drops rows repeated across pages", async () => {
    const calls: [number, number][] = [];
    const capped = {
      ...api,
      listSessions: async ({ limit = 0, offset = 0 }) => {
        calls.push([offset, limit]);
        // The second page overlaps the first by one, as if a session had just started.
        const from = offset === 1000 ? 999 : offset;
        const sessions = Array.from({ length: Math.min(limit, 1000) }, (_, i) => ({ id: `s${from + i}` }) as SessionSummary);
        return { sessions, total: 2300 };
      },
    };
    const { sessions } = await listSessions(capped, {}, 2300);
    expect(calls).toEqual([[0, 1000], [1000, 1000], [2000, 300]]);
    expect(new Set(sessions.map((s) => s.id)).size).toBe(sessions.length);
    expect(sessions).toHaveLength(2299);
  });
});

describe("route", () => {
  it("round-trips through the URL", () => {
    const hash = formatRoute({ ...parseRoute(""), view: "lineage", session: "hf:org/set:12", step: 7, source: "pi", errors: true });
    expect(parseRoute(hash)).toMatchObject({ view: "lineage", session: "hf:org/set:12", step: 7, source: "pi", errors: true, children: false });
  });
  it("maps sources to backend filters", () => {
    expect(sessionFilter(parseRoute("#/trajectory?source=live"))).toMatchObject({ status: "running", only_roots: true });
    expect(sessionFilter(parseRoute("#/trajectory?source=codex"))).toMatchObject({ harnesses: ["codex"] });
  });
});

describe("format", () => {
  const limit = 8_640_000_000_000_000;

  it("keeps both Date limits and pre-epoch times in the localized JST format", () => {
    for (const ms of [-limit, limit]) {
      expect(clock(ms)).toMatch(/^\d{2}:\d{2}$/);
      expect(fullTime(ms)).toContain(`${clock(ms)}:`);
    }
    expect(relativeTime(-limit, NOW)).toBe("Apr 20");
    expect(relativeTime(limit, NOW, "ja")).toBe("たった今");
    expect(fullTime(-86_400_000)).toBe("1969-12-31 09:00:00 JST");
    expect(relativeTime(-86_400_000, NOW, "ja")).toBe("12月31日");
  });

  it("uses a placeholder for invalid timestamps, including future and past i64 values", () => {
    const outOfRange = [9_000_000_000_000_000, limit + 1, -limit - 1, Number(2n ** 63n - 1n), -(2 ** 63)];
    for (const value of [...outOfRange, NaN, Infinity, -Infinity, new Date(NaN), "NaN", null, undefined]) {
      const ms = value as number; // Exercise malformed runtime values outside the IPC type.
      expect(clock(ms)).toBe("—");
      expect(fullTime(ms)).toBe("—");
      expect(relativeTime(ms, NOW)).toBe("—");
      expect(relativeTime(ms, NOW, "ja")).toBe("—");
    }
    expect(relativeTime(NOW, NaN)).toBe("—");
    expect(dayGroup(NaN, NOW)).toBe("older");
  });

  it("does not display non-finite offsets or durations", () => {
    for (const ms of [NaN, Infinity, -Infinity]) {
      expect(elapsed(ms)).toBe("—");
      expect(duration(ms, "ja")).toBe("—");
    }
    expect(duration(null)).toBe("");
  });

  it("formats durations, counts, times and paths", () => {
    expect([0, 950, 1500, 59_700, 60_000, 3_725_000].map((ms) => duration(ms))).toEqual(["0ms", "950ms", "1.5s", "1m 00s", "1m 00s", "1h 02m"]);
    expect(elapsed(3_725_000)).toBe("1:02:05");
    expect([999, 1500, 12_345, 999_600].map(compact)).toEqual(["999", "1.5k", "12k", "1.0M"]);
    // 03:00 UTC is 12:00 JST
    expect(relativeTime(NOW - 2 * 3_600_000, NOW)).toBe("10:00");
    expect(tailPath("/Users/a/b/c/d/e")).toBe("…/c/d/e");
    expect(shortId("019a7c42-c6e2d18ba8f2")).toBe("8ba8f2");
  });
  it("excerpts the first error, not the preamble", () => {
    const log = [...Array(20).fill("ok"), "thread 'x' panicked at a.rs:1", "left: 1", ...Array(20).fill("tail")].join("\n");
    expect(failureExcerpt(log).split("\n")[0]).toContain("panicked");
    expect(failureExcerpt("short")).toBe("short");
  });
  it("bins outliers into the last bar", () => {
    const values = [...Array(99).fill(80), 5000];
    expect(niceMax(values)).toBe(100);
    expect(histogram(values, 100).at(-1)).toBe(1);
  });
});
