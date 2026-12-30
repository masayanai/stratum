import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { listSessions, type SessionSummary } from "./api";
import { CliAccessDialog, cliState, useCliAccess } from "./components/CliAccess";
import { CommandPalette, type Command } from "./components/CommandPalette";
import { Header } from "./components/Header";
import { Inspector } from "./components/Inspector";
import { SessionList } from "./components/SessionList";
import { SourceRail } from "./components/SourceRail";
import { useApi } from "./lib/api-context";
import { buildTrajectory } from "./lib/episodes";
import { useAsync, useDebounced, useHotkeys, useStored, useThrottled } from "./lib/hooks";
import { MESSAGES, MessagesContext, useLocale } from "./lib/i18n";
import { ancestry, childLinks, parentLink } from "./lib/lineage";
import { sessionFilter, useRoute, type View } from "./lib/route";
import { THEMES, useTheme } from "./lib/theme";
import { CohortView } from "./views/CohortView";
import { ImportExportSheet, type TransferTab } from "./views/ImportExportSheet";
import { LineageView } from "./views/LineageView";
import { TraceView } from "./views/TraceView";

const PAGE = 200;
const LIST_WIDTH = { min: 280, max: 440, initial: 312 };

export function App() {
  const api = useApi();
  const [route, navigate] = useRoute();
  const [theme, setTheme] = useTheme();
  const [locale, setLocale] = useLocale();
  const t = MESSAGES[locale];
  const [listOpen, setListOpen] = useStored<boolean>("stratum.list", true);
  const [listWidth, setListWidth] = useStored("stratum.listWidth", LIST_WIDTH.initial);
  const [inspecting, setInspecting] = useStored<boolean>("stratum.inspector", false);
  const [palette, setPalette] = useState(false);
  const [transfer, setTransfer] = useState<TransferTab | null>(null);
  const [cliOpen, setCliOpen] = useState(false);
  const cli = useCliAccess();
  const [dropped, setDropped] = useState<string[]>([]);
  const [query, setQuery] = useState("");
  const [limit, setLimit] = useState(PAGE);
  const searchRef = useRef<HTMLInputElement>(null);

  // Session list
  const q = useDebounced(query.trim(), 80);
  const filter = { ...sessionFilter(route), ...(q ? { query: q, only_roots: false } : {}) };
  const filterKey = JSON.stringify(filter);
  const list = useAsync(() => listSessions(api, filter, limit), `${filterKey}:${limit}`);
  useEffect(() => setLimit(PAGE), [filterKey]);

  // Each project's count covers what the list would show if it were chosen, so every filter but the project applies.
  const { project: _, sort_by: __, ...projectFilter } = filter;
  const projects = useAsync(() => api.listProjects(projectFilter), JSON.stringify(projectFilter));

  // Open session. Falls back to the newest trajectory on first launch.
  const sessionId = route.session;
  const newest = list.data?.sessions[0]?.id;
  useEffect(() => {
    if (!sessionId && newest) navigate({ session: newest }, true);
  }, [sessionId, newest, navigate]);
  const detail = useAsync(sessionId ? () => api.getSessionDetail(sessionId) : null, sessionId ?? "");
  const current = detail.data;
  const trajectory = useMemo(() => current && buildTrajectory(current), [current]);
  const stale = !!current && current.summary.id !== sessionId;
  const step = !stale && route.step != null ? (trajectory?.stepByEvent.get(route.step) ?? null) : null;
  const cohort = useAsync(route.view === "cohort" ? () => api.getCohortAnalytics(filter) : null, `${route.view}:${filterKey}`);

  const known = useMemo(
    () => new Map<string, SessionSummary>([...(list.data?.sessions ?? []), ...(current?.lineage.sessions ?? [])].map((s) => [s.id, s])),
    [list.data, current],
  );

  // Live updates
  const refresh = () => {
    list.reload();
    projects.reload();
  };
  const reloadList = useThrottled(refresh, 1000);
  const reloadDetail = useThrottled(detail.reload, 250);
  useEffect(
    () =>
      api.onSessionUpdated((id) => {
        reloadList();
        if (id === sessionId) reloadDetail();
      }),
    [api, sessionId, reloadList, reloadDetail],
  );
  useEffect(
    () =>
      api.onFilesDropped((paths) => {
        setDropped(paths);
        setPalette(false);
        setCliOpen(false);
        setTransfer("import");
      }),
    [api],
  );
  useEffect(() => {
    api.discoverAndSync().then(
      (report) => report.updated > 0 && refresh(),
      (e) => console.error("Sync failed", e),
    );
  }, [api]);

  // Navigation
  const openSession = useCallback(
    (id: string, at?: number) => navigate({ session: id, step: at ?? null, show: "all", view: "trajectory" }),
    [navigate],
  );
  const openFromList = useCallback(
    (id: string) => navigate({ session: id, step: null, show: "all", ...(route.view === "cohort" ? { view: "trajectory" as View } : {}) }),
    [navigate, route.view],
  );
  const selectStep = useCallback(
    (index: number, inspect: boolean) => {
      navigate({ step: index }, true);
      if (inspect) setInspecting(true);
    },
    [navigate, setInspecting],
  );
  const setView = useCallback((view: View) => navigate({ view }), [navigate]);
  const path = current ? ancestry(current.lineage, current.summary.id) : [];
  const parent = path.at(-2);
  const openParent = () => {
    if (!parent || !current) return;
    openSession(parent.id, parentLink(current.lineage, current.summary.id)?.edge?.parent_event_index);
  };
  const openChild = () => {
    const linked = step?.type === "action" ? step.links[0]?.child_session_id : undefined;
    const id = linked ?? (current && childLinks(current.lineage, current.summary.id)[0]?.child.id);
    if (id) openSession(id);
  };
  const moveSession = (delta: number) => {
    const sessions = list.data?.sessions ?? [];
    const at = sessions.findIndex((s) => s.id === activeId);
    const next = sessions[at + delta];
    if (next) openFromList(next.id);
  };

  const listed = list.data?.sessions.some((s) => s.id === sessionId);
  const activeId = listed ? sessionId : (current?.lineage.root_session_id ?? sessionId);

  const sheet = transfer !== null || cliOpen;
  const overlay = palette || sheet;
  useHotkeys({ "mod+k": () => !sheet && setPalette(!palette) });
  useHotkeys(
    {
      "mod+b": () => setListOpen(!listOpen),
      "/": () => {
        setListOpen(true);
        requestAnimationFrame(() => searchRef.current?.select());
      },
      i: () => setInspecting(!inspecting),
      Escape: () => (inspecting ? setInspecting(false) : navigate({ step: null }, true)),
      "[": openParent,
      "]": openChild,
      J: () => moveSession(1),
      K: () => moveSession(-1),
      "1": () => setView("trajectory"),
      "2": () => setView("lineage"),
      "3": () => setView("cohort"),
    },
    !overlay,
  );

  const commands: Command[] = [
    { label: t.palette.show.trajectory, keys: "1", run: () => setView("trajectory") },
    { label: t.palette.show.lineage, keys: "2", run: () => setView("lineage") },
    { label: t.palette.show.cohort, keys: "3", run: () => setView("cohort") },
    ...(parent ? [{ label: t.palette.openParent, keys: "[", run: openParent }] : []),
    { label: inspecting ? t.palette.hideInspector : t.palette.showInspector, keys: "I", run: () => setInspecting(!inspecting) },
    { label: listOpen ? t.palette.hideList : t.palette.showList, keys: "⌘B", run: () => setListOpen(!listOpen) },
    { label: t.importDataset, run: () => setTransfer("import") },
    { label: t.palette.exportTrajectories, run: () => setTransfer("export") },
    { label: t.palette.rescan, run: () => void api.discoverAndSync(true).then(refresh, (e) => console.error("Rescan failed", e)) },
    { label: t.cli.title, terms: "cli access terminal command line agent アクセス ターミナル コマンドライン エージェント", run: () => setCliOpen(true) },
    ...THEMES.filter((choice) => choice !== theme).map((choice) => ({
      label: t.palette.theme[choice],
      terms: `theme appearance ${choice} mode`,
      run: () => setTheme(choice),
    })),
    { label: t.palette.otherLanguage, terms: "language 言語 english 英語 japanese 日本語", run: () => setLocale(locale === "ja" ? "en" : "ja") },
  ];

  const loadMore = useCallback(() => setLimit((n) => n + PAGE), []);
  const showInspector = inspecting && route.view !== "cohort" && !!current;

  return (
    <MessagesContext value={t}>
      <div className="app">
        <SourceRail
          source={route.source}
          onSource={(source) => {
            setListOpen(true);
            navigate({ source, dataset: null, model: null, ...(source === "hf_dataset" ? { project: null } : {}) });
          }}
          onImport={() => setTransfer("import")}
          cli={cliState(cli)}
          onCli={() => setCliOpen(true)}
        />
        {listOpen && (
          <div className="list-pane" style={{ width: listWidth }}>
            <SessionList
              list={list}
              projects={projects.data ?? []}
              route={route}
              navigate={navigate}
              query={query}
              onQuery={setQuery}
              searchRef={searchRef}
              activeId={activeId}
              onOpen={openFromList}
              // Compares what was asked for, not what arrived: dropped repeats would otherwise never catch up with the total.
              hasMore={!list.error && limit < (list.data?.total ?? 0)}
              onReachEnd={loadMore}
            />
            <Resizer label={t.list.resize} width={listWidth} onResize={setListWidth} />
          </div>
        )}
        <main className="main">
          <Header
            view={route.view}
            route={route}
            path={path}
            detail={current}
            listOpen={listOpen}
            inspecting={inspecting}
            theme={theme}
            onTheme={setTheme}
            onLocale={setLocale}
            onView={setView}
            onOpenSession={openSession}
            onToggleList={() => setListOpen(!listOpen)}
            onToggleInspector={() => setInspecting(!inspecting)}
          />
          <div className="workspace">
            <div className="stage" data-stale={stale || undefined}>
              {route.view === "cohort" ? (
                <CohortView
                  cohort={cohort}
                  known={known}
                  filter={{ query, model: route.model, errors: route.errors }}
                  onFilter={(change) => {
                    setListOpen(true);
                    if (change.query !== undefined) setQuery(change.query);
                    if (change.model !== undefined) navigate({ model: change.model }, true);
                    if (change.errors !== undefined) navigate({ errors: change.errors }, true);
                  }}
                  onOpen={openSession}
                />
              ) : detail.error ? (
                <div className="empty page">
                  <p>{t.openFailed(detail.error)}</p>
                  <button className="button" onClick={detail.reload}>
                    {t.tryAgain}
                  </button>
                </div>
              ) : !current || !trajectory ? (
                route.project == null && list.data?.total === 0 && (
                  <div className="empty page">
                    <p>{t.welcome}</p>
                    <button className="button primary" onClick={() => setTransfer("import")}>
                      {t.importDataset}
                    </button>
                  </div>
                )
              ) : route.view === "lineage" ? (
                <LineageView graph={current.lineage} activeId={current.summary.id} onOpen={openSession} />
              ) : (
                <TraceView
                  key={current.summary.id}
                  detail={current}
                  trajectory={trajectory}
                  selected={step?.index ?? null}
                  show={route.show}
                  hotkeys={!overlay}
                  onSelect={selectStep}
                  onShow={(show) => navigate({ show }, true)}
                  onOpenSession={openSession}
                />
              )}
            </div>
            {showInspector && (
              <Inspector
                detail={current}
                step={step}
                known={known}
                onClose={() => setInspecting(false)}
                onStep={(index) => navigate({ step: index, view: "trajectory" }, true)}
                onOpenSession={openSession}
              />
            )}
          </div>
        </main>

        {palette && <CommandPalette commands={commands} onOpen={openSession} onClose={() => setPalette(false)} />}
        {cliOpen && <CliAccessDialog access={cli} onClose={() => setCliOpen(false)} />}
        {transfer && (
          <ImportExportSheet
            tab={transfer}
            dropped={dropped}
            current={current && { id: current.summary.id, title: current.summary.title }}
            listTotal={list.data?.total ?? 0}
            loadListIds={() => listSessions(api, filter, list.data?.total ?? 0).then((r) => r.sessions.map((s) => s.id))}
            onTab={setTransfer}
            onImported={refresh}
            onClose={() => {
              setTransfer(null);
              setDropped([]);
            }}
          />
        )}
      </div>
    </MessagesContext>
  );
}

function Resizer({ label, width, onResize }: { label: string; width: number; onResize: (width: number) => void }) {
  const grab = useRef(0);
  const clamp = (w: number) => Math.max(LIST_WIDTH.min, Math.min(LIST_WIDTH.max, w));
  return (
    <div
      className="resizer"
      role="separator"
      aria-orientation="vertical"
      aria-label={label}
      aria-valuenow={width}
      aria-valuemin={LIST_WIDTH.min}
      aria-valuemax={LIST_WIDTH.max}
      tabIndex={0}
      onPointerDown={(e) => {
        e.currentTarget.setPointerCapture(e.pointerId);
        grab.current = e.clientX - width;
      }}
      onPointerMove={(e) => e.currentTarget.hasPointerCapture(e.pointerId) && onResize(clamp(e.clientX - grab.current))}
      onDoubleClick={() => onResize(LIST_WIDTH.initial)}
      onKeyDown={(e) => {
        if (e.key === "ArrowLeft") onResize(clamp(width - 16));
        if (e.key === "ArrowRight") onResize(clamp(width + 16));
      }}
    />
  );
}
