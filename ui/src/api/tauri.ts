import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import { projectsOf } from "./projects";
import type { ProjectSummary, SessionListResponse, StratumApi } from "./types";

function subscribe<T>(event: string, handler: (payload: T) => void): () => void {
  const pending = listen<T>(event, (e) => handler(e.payload));
  pending.catch((error) => console.error(`Could not listen to ${event}`, error));
  return () => void pending.then((unlisten) => unlisten(), () => {});
}

export const tauriApi: StratumApi = {
  discoverAndSync: (forceFull) => invoke("discover_and_sync", { forceFull }),
  listSessions: (filter) => invoke("list_sessions", { filter }),
  listProjects: async (filter) => {
    try {
      return await invoke<ProjectSummary[]>("list_projects", { filter });
    } catch (error) {
      console.error("Could not list projects; using the newest sessions instead", error);
      const { sessions } = await invoke<SessionListResponse>("list_sessions", {
        filter: { ...filter, project: undefined, sort_by: "started_at_ms", limit: 1000, offset: 0 },
      });
      return projectsOf(sessions);
    }
  },
  getSessionDetail: (sessionId) => invoke("get_session_detail", { sessionId }),
  getEventFullPayload: (sessionId, eventIndex) => invoke("get_event_full_payload", { sessionId, eventIndex }),
  getLineageTree: (sessionId) => invoke("get_lineage_tree", { sessionId }),
  searchGlobal: (query, filter, limit) => invoke("search_global", { query, filter, limit }),
  importDataset: (paths, datasetName) => invoke("import_dataset", { paths, datasetName }),
  exportDataset: (sessionIds, outputPath, redactSecrets, force) =>
    invoke("export_dataset", { sessionIds, outputPath, redactSecrets, force }),
  getCohortAnalytics: (filter) => invoke("get_cohort_analytics", { filter }),
  getCliStatus: () => invoke("get_cli_status"),
  setCliEnabled: (enabled) => invoke("set_cli_enabled", { enabled }),
  rotateCliToken: () => invoke("rotate_cli_token"),
  onSessionUpdated: (handler) =>
    subscribe<{ session_id: string }>("stratum://session-updated", (p) => handler(p.session_id)),
  onFilesDropped: (handler) => subscribe<{ paths: string[] }>("tauri://drag-drop", (p) => handler(p.paths)),
};
