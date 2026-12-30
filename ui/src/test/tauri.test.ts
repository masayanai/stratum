import { clearMocks, mockIPC, mockWindows } from "@tauri-apps/api/mocks";
import { act, renderHook } from "@testing-library/react";
import { afterEach, expect, it, vi } from "vitest";
import { loadApi, type SessionSummary } from "../api";
import { projectKey, projectsOf } from "../api/projects";
import { folderName, homePath } from "../lib/format";
import { useTheme } from "../lib/theme";

afterEach(clearMocks);

it("uses Tauri when present, with the command and argument names the backend declares", async () => {
  const calls: [string, unknown][] = [];
  mockIPC((cmd, args) => void calls.push([cmd, args]));
  const api = await loadApi();
  await api.discoverAndSync(true);
  await api.listSessions({});
  await api.getLineageTree("s");
  await api.getCohortAnalytics({});
  await api.getSessionDetail("s");
  await api.getEventFullPayload("s", 3);
  await api.importDataset(["/a.jsonl"], "a");
  await api.exportDataset(["s"], "/out.jsonl", true, false);
  await api.exportDataset(["s"], "/out.jsonl", false, true);
  await api.searchGlobal("q", undefined, 5);
  await api.listProjects({ has_errors: true });
  await api.listProjects({ project: null });
  await api.listProjects(null);
  await api.getCliStatus();
  await api.setCliEnabled(true);
  await api.rotateCliToken();
  expect(calls).toEqual([
    ["discover_and_sync", { forceFull: true }],
    ["list_sessions", { filter: {} }],
    ["get_lineage_tree", { sessionId: "s" }],
    ["get_cohort_analytics", { filter: {} }],
    ["get_session_detail", { sessionId: "s" }],
    ["get_event_full_payload", { sessionId: "s", eventIndex: 3 }],
    ["import_dataset", { paths: ["/a.jsonl"], datasetName: "a" }],
    ["export_dataset", { sessionIds: ["s"], outputPath: "/out.jsonl", redactSecrets: true, force: false }],
    ["export_dataset", { sessionIds: ["s"], outputPath: "/out.jsonl", redactSecrets: false, force: true }],
    ["search_global", { query: "q", filter: undefined, limit: 5 }],
    ["list_projects", { filter: { has_errors: true } }],
    ["list_projects", { filter: { project: null } }],
    ["list_projects", { filter: null }],
    ["get_cli_status", {}],
    ["set_cli_enabled", { enabled: true }],
    ["rotate_cli_token", {}],
  ]);
});

it("derives projects from sessions when the backend cannot list them", async () => {
  vi.spyOn(console, "error").mockImplementationOnce(() => {});
  const session = (cwd: string | null, started_at_ms: number, error_count = 0) => ({ cwd, started_at_ms, error_count }) as SessionSummary;
  const sessions = [session("/w/a/app/", 5), session("/w/a/app", 9, 2), session("C:\\work\\app", 7), session(null, 1), session("/", 2)];
  const filters: unknown[] = [];
  mockIPC((cmd, args) => {
    if (cmd === "list_projects") throw new Error("unknown command");
    filters.push((args as { filter: unknown }).filter);
    return { sessions, total: sessions.length };
  });
  const projects = await (await loadApi()).listProjects({ project: "/w/a/app", only_roots: true });
  expect(filters).toMatchObject([{ only_roots: true, project: undefined, limit: 1000 }]);
  expect(projects).toEqual([
    { cwd: "/w/a/app", name: "app", parent_hint: "/w/a", session_count: 2, error_session_count: 1, latest_started_at_ms: 9 },
    { cwd: "C:/work/app", name: "app", parent_hint: "C:/work", session_count: 1, error_session_count: 0, latest_started_at_ms: 7 },
    { cwd: "/", name: "/", parent_hint: null, session_count: 1, error_session_count: 0, latest_started_at_ms: 2 },
    { cwd: "", name: "", parent_hint: null, session_count: 1, error_session_count: 0, latest_started_at_ms: 1 },
  ]);
});

it.each([
  ["C:\\", "C:/"],
  ["C:/", "C:/"],
  ["\\\\?\\C:\\", "C:/"],
  ["\\\\?\\UNC\\host\\share\\repo\\", "//host/share/repo"],
  ["d:\\\\", "d:/"],
  ["C:", "C:"],
  ["C:\\work\\", "C:/work"],
  ["///", "/"],
  ["/w/app//", "/w/app"],
  ["", ""],
  [null, ""],
])("keys the directory %j as %j, like the backend", (cwd, key) => {
  expect(projectKey(cwd)).toBe(key);
});

it("names a drive root by its key, with no parent", () => {
  const session = { cwd: "C:\\", started_at_ms: 1, error_count: 0 } as SessionSummary;
  expect(projectsOf([session])).toMatchObject([{ cwd: "C:/", name: "C:/", parent_hint: null }]);
});

it("gives the window frame the chosen theme, and hands it back to the system", async () => {
  mockWindows("main");
  const values: unknown[] = [];
  mockIPC((cmd, args) => void (cmd === "plugin:window|set_theme" && values.push((args as { value: unknown }).value)));
  const { result } = renderHook(useTheme);
  await vi.waitFor(() => expect(values).toEqual([null]));
  act(() => result.current[1]("dark"));
  await vi.waitFor(() => expect(values).toEqual([null, "dark"]));
  act(() => result.current[1]("system"));
  await vi.waitFor(() => expect(values).toEqual([null, "dark", null]));
});

it("preserves the slash in drive root labels, including verbatim paths", () => {
  expect(folderName("\\\\?\\C:\\")).toBe("C:/");
  expect(homePath("\\\\?\\D:\\Users\\Alex Doe\\work")).toBe("~/work");
  const session = { cwd: "\\\\?\\C:\\repo", started_at_ms: 1, error_count: 0 } as SessionSummary;
  expect(projectsOf([session])).toMatchObject([{ cwd: "C:/repo", name: "repo", parent_hint: "C:/" }]);
});
