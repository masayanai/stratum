import { DesktopRequiredError } from "../errors";
import { projectKey, projectsOf } from "../projects";
import type { Anomaly, CohortAnalytics, LineageGraph, SearchHit, SessionFilter, StratumApi, TrajectoryEvent } from "../types";
import { type MockSession, TrajectoryBuilder } from "./builder";
import { generatedSessions } from "./generated";
import { liveSteps, scenarios } from "./scenarios";

const LIVE_INTERVAL_MS = 4000;

/** In-memory stand-in for the Tauri backend, used in the browser and in tests. */
export function createMockApi({ now = Date.now(), live = true } = {}): StratumApi {
  const sessions = new Map([...scenarios(now), ...generatedSessions(now)].map((s) => [s.summary.id, s]));
  const listeners = new Set<(id: string) => void>();
  const reply = <T>(value: T): Promise<T> => Promise.resolve(structuredClone(value));

  const get = (id: string) => {
    const session = sessions.get(id);
    if (!session) throw new Error(`Session not found: ${id}`);
    return session;
  };

  const needsDesktop = async () => {
    throw new DesktopRequiredError("CLI access needs the desktop app. This browser preview uses sample data.");
  };

  let step = 0;
  const tick = () => {
    const session = [...sessions.values()].find((s) => s.summary.status === "running");
    const append = liveSteps[step++];
    if (!session || !append) return clearInterval(timer);
    appendTo(session, append);
    if (step === liveSteps.length) session.summary.status = "completed";
    listeners.forEach((l) => l(session.summary.id));
  };
  let timer: ReturnType<typeof setInterval> | undefined;

  return {
    discoverAndSync: () => reply({ scanned: sessions.size, updated: 0, skipped: sessions.size, too_large: 0, errors: [] }),

    listSessions: async (filter) => {
      const all = select(sessions, filter);
      const offset = filter.offset ?? 0;
      return reply({ sessions: all.slice(offset, offset + (filter.limit ?? 200)).map((s) => s.summary), total: all.length });
    },

    listProjects: async (filter = {}) => reply(projectsOf(select(sessions, { ...filter, project: undefined }).map((s) => s.summary))),

    getSessionDetail: async (id) => {
      const s = get(id);
      return reply({
        summary: s.summary,
        events: s.events,
        lineage: lineage(sessions, id),
        insights: {
          phases: {},
          anomalies: anomalies(s.events),
          similar_sessions: [...sessions.values()]
            .filter((o) => o !== s && o.summary.model === s.summary.model && o.summary.parent_session_id === null)
            .slice(0, 3)
            .map((o, i) => ({ session_id: o.summary.id, score: 0.82 - i * 0.09 })),
          reasoning_ratio: s.summary.token_usage.reasoning_tokens / s.summary.token_usage.output_tokens,
          digest: "",
          speech: "",
        },
      });
    },

    getEventFullPayload: async (id, index) => {
      const s = get(id);
      const raw = s.events[index];
      if (!raw) throw new Error(`Event ${index} not found`);
      return reply({
        session_id: id,
        event_index: index,
        output: null,
        diff: null,
        arguments: raw.kind === "tool_call" ? raw.arguments_preview : null,
        raw,
        ...s.full.get(index),
      });
    },

    getLineageTree: async (id) => reply(lineage(sessions, id)),

    searchGlobal: async (query, filter = {}, limit = 30) => {
      const q = query.trim().toLowerCase();
      const hits: SearchHit[] = [];
      if (!q) return hits;
      for (const { summary, events } of select(sessions, { ...filter, query: undefined })) {
        for (const e of events) {
          const text = eventText(e);
          const at = text.toLowerCase().indexOf(q);
          if (at < 0) continue;
          const from = Math.max(0, at - 40);
          hits.push({
            session_id: summary.id,
            event_index: e.index,
            title: summary.title,
            harness: summary.harness,
            snippet: `${from > 0 ? "…" : ""}${text.slice(from, at + q.length + 80)}`.replace(/\s+/g, " "),
          });
          if (hits.length >= limit) return hits;
        }
      }
      return hits;
    },

    importDataset: async (paths, name) => {
      const bad = paths.filter((p) => !/\.(jsonl?|parquet)$/i.test(p));
      return reply({
        imported: 0,
        dataset_name: name || paths[0]?.split(/[\\/]/).pop()?.replace(/\.\w+$/, "") || "dataset",
        errors: bad.length
          ? bad.map((p) => `${p}: expected .jsonl, .json or .parquet`)
          : ["Import needs the desktop app. This browser preview uses sample data."],
      });
    },

    exportDataset: async () => {
      throw new Error("Export needs the desktop app. This browser preview uses sample data.");
    },

    getCohortAnalytics: async (filter) => reply(cohort(select(sessions, filter))),

    getCliStatus: () => reply({ enabled: false, running: false, protocol_version: 1, endpoint: null, error: null }),
    setCliEnabled: needsDesktop,
    rotateCliToken: needsDesktop,

    onSessionUpdated: (handler) => {
      listeners.add(handler);
      if (live && !timer) timer = setInterval(tick, LIVE_INTERVAL_MS);
      return () => {
        listeners.delete(handler);
        if (listeners.size === 0) {
          clearInterval(timer);
          timer = undefined;
        }
      };
    },
    onFilesDropped: () => () => {},
  };
}

function appendTo(session: MockSession, write: (b: TrajectoryBuilder) => void) {
  const { summary, events } = session;
  const b = new TrajectoryBuilder({ ...summary, started_at_ms: summary.started_at_ms + (summary.duration_ms ?? 0) });
  write(b);
  const offset = events.length;
  for (const e of b.events) events.push({ ...e, index: e.index + offset, id: `${summary.id}#${e.index + offset}`, turn_index: 1 });
  b.full.forEach((payload, index) => session.full.set(index + offset, payload));
  summary.duration_ms = b.now - summary.started_at_ms;
  summary.step_count = events.length;
  summary.reasoning_step_count = events.filter((e) => e.kind === "reasoning").length;
  summary.tool_call_count = events.filter((e) => e.kind === "tool_call").length;
}

function select(sessions: Map<string, MockSession>, f: SessionFilter): MockSession[] {
  const q = f.query?.trim().toLowerCase();
  const sort = f.sort_by ?? "started_at_ms";
  return [...sessions.values()]
    .filter(({ summary: s, events }) => {
      if (f.harnesses?.length && !f.harnesses.includes(s.harness)) return false;
      if (f.source_kind && s.source_kind !== f.source_kind) return false;
      if (f.model && s.model?.trim() !== f.model) return false;
      if (f.project != null && projectKey(s.cwd) !== projectKey(f.project)) return false;
      if (f.dataset_name && s.dataset_name !== f.dataset_name) return false;
      if (f.status && s.status !== f.status) return false;
      if (f.only_roots && s.parent_session_id) return false;
      if (f.has_errors != null && s.error_count > 0 !== f.has_errors) return false;
      if (f.has_subagents != null && s.subagent_count > 0 !== f.has_subagents) return false;
      const metadata = [s.id, s.title, s.cwd, s.model, s.dataset_name].join("\n").toLowerCase();
      return !q || metadata.includes(q) || events.some((e) => eventText(e).toLowerCase().includes(q));
    })
    .sort((a, b) =>
      sort === "title" ? a.summary.title.localeCompare(b.summary.title) : (b.summary[sort] ?? 0) - (a.summary[sort] ?? 0),
    );
}

function eventText(e: TrajectoryEvent): string {
  switch (e.kind) {
    case "tool_call":
      return `${e.tool_name}\n${e.command ?? e.target_path ?? e.arguments_preview}`;
    case "tool_result":
      return `${e.tool_name}\n${e.output_preview}`;
    case "subagent_spawn":
      return "";
    case "system_or_state":
      return e.detail;
    default:
      return e.content;
  }
}

function lineage(sessions: Map<string, MockSession>, id: string): LineageGraph {
  let root = id;
  for (let parent = sessions.get(root)?.summary.parent_session_id; parent; parent = sessions.get(root)?.summary.parent_session_id)
    root = parent;
  const graph: LineageGraph = { root_session_id: root, sessions: [], edges: [] };
  const visit = (at: string) => {
    const s = sessions.get(at);
    if (!s) return;
    graph.sessions.push(s.summary);
    graph.edges.push(...s.edges);
    s.edges.forEach((e) => visit(e.child_session_id));
  };
  visit(root);
  return graph;
}

function anomalies(events: TrajectoryEvent[]): Anomaly[] {
  const out: Anomaly[] = [];
  let command: string | null = null;
  let first = 0;
  let failures = 0;
  const flush = () => {
    if (failures >= 3) out.push({ kind: "loop_detected", event_index: first, description: `The same command failed ${failures} times in a row` });
    failures = 0;
  };
  for (const e of events) {
    if (e.kind === "tool_call" && e.command !== command) {
      flush();
      command = e.command;
      first = e.index;
    } else if (e.kind === "tool_result" && e.is_error) failures++;
  }
  flush();
  return out;
}

function cohort(sessions: MockSession[]): CohortAnalytics {
  const count = (keys: (string | null)[]) => {
    const out: Record<string, number> = {};
    for (const k of keys) if (k) out[k] = (out[k] ?? 0) + 1;
    return out;
  };
  const s = sessions.map((x) => x.summary);
  const judged = s.filter((x) => x.resolved != null);
  const events = sessions.flatMap((x) => x.events);
  const clusters = new Map<string, string[]>();
  for (const x of s) clusters.set(x.title, [...(clusters.get(x.title) ?? []), x.id]);
  return {
    session_count: s.length,
    model_counts: count(s.map((x) => x.model)),
    token_counts: s.map((x) => x.token_usage.input_tokens + x.token_usage.output_tokens),
    reasoning_ratios: s.map((x) => x.token_usage.reasoning_tokens / x.token_usage.output_tokens),
    phase_counts: count(events.map((e) => (e.kind === "reasoning" ? e.phase : null))),
    tool_errors: count(events.map((e) => (e.kind === "tool_result" && e.is_error ? e.tool_name : null))),
    anomaly_counts: count(s.flatMap((x) => x.tags.filter((t) => t === "loop_detected"))),
    rewards: s.flatMap((x) => x.reward ?? []),
    pass_rate: judged.length ? judged.filter((x) => x.resolved).length / judged.length : null,
    clusters: [...clusters]
      .filter(([, ids]) => ids.length > 2)
      .sort((a, b) => b[1].length - a[1].length)
      .slice(0, 12)
      .map(([label, session_ids]) => ({ label, session_ids })),
  };
}
