import { useEffect, useMemo, useState } from "react";
import type { EventFullPayload, SessionDetail, SessionSummary } from "../api";
import { useApi } from "../lib/api-context";
import { buildDigest } from "../lib/digest";
import type { ActionStep, Step } from "../lib/episodes";
import { bytes, cost, elapsed, fullTime, homePath, percent } from "../lib/format";
import { errorMessage, useSpeech } from "../lib/hooks";
import { type Messages, useMessages } from "../lib/i18n";
import { parentLink } from "../lib/lineage";
import { actionParts } from "./ActionRow";
import { DiffView, Output } from "./Code";
import { CopyButton } from "./CopyButton";
import { Icon } from "./Icon";
import { LinkEvidence } from "./PortalCard";
import { stepLabel } from "./Scrubber";

/** Holding j or k must not queue a payload request per step. */
const LOAD_DELAY_MS = 90;

interface Props {
  detail: SessionDetail;
  step: Step | null;
  known: ReadonlyMap<string, SessionSummary>;
  onClose: () => void;
  onStep: (index: number) => void;
  onOpenSession: (id: string) => void;
}

export function Inspector({ detail, step, known, onClose, onStep, onOpenSession }: Props) {
  const t = useMessages();
  return (
    <aside className="inspector" aria-label={t.inspector.label}>
      <header>
        <h2 className="truncate">{step ? stepTitle(step, t) : t.inspector.trajectory}</h2>
        <button className="icon-button" aria-label={t.inspector.close} onClick={onClose}>
          <Icon name="close" size={14} />
        </button>
      </header>
      <div className="scroll">
        {step ? (
          <StepDetail key={`${detail.summary.id}:${step.index}`} detail={detail} step={step} onOpenSession={onOpenSession} />
        ) : (
          <SessionOverview key={detail.summary.id} detail={detail} known={known} onStep={onStep} onOpenSession={onOpenSession} />
        )}
      </div>
    </aside>
  );
}

const stepTitle = (step: Step, t: Messages) =>
  step.type === "action" ? ((step.call ?? step.result)?.tool_name ?? t.trace.subagent) : stepLabel(step, t);

type Tab = keyof Messages["inspector"]["tab"];

function StepDetail({ detail, step, onOpenSession }: { detail: SessionDetail; step: Step; onOpenSession: (id: string) => void }) {
  const t = useMessages();
  const { summary } = detail;
  const action = step.type === "action" ? step : null;
  const { payload, error } = usePayload(summary.id, step);
  const output = payload?.output ?? action?.result?.output_preview ?? "";
  const diff = payload?.diff ?? action?.result?.diff_preview ?? "";
  const args = payload?.arguments ?? action?.call?.arguments_preview ?? "";
  const tabs: Tab[] = ([diff && "diff", output && "output", args && "arguments", "json"] as const).filter((name) => name !== "");
  const [tab, setTab] = useState<Tab | null>(null);
  const active = tab && tabs.includes(tab) ? tab : tabs[0]!;
  const text = { output, diff, arguments: pretty(args), json: payload ? JSON.stringify(payload.raw, null, 2) : "" }[active];
  const command = action && actionParts(action, t).target;

  return (
    <>
      {command && <pre className="command">{command}</pre>}
      <dl className="facts-table num">
        {step.startMs != null && (
          <>
            <dt>{t.inspector.started}</dt>
            <dd title={fullTime(step.startMs)}>{elapsed(step.startMs - summary.started_at_ms)}</dd>
          </>
        )}
        {step.durationMs != null && (
          <>
            <dt>{t.inspector.duration}</dt>
            <dd>{t.duration(step.durationMs)}</dd>
          </>
        )}
        {step.type === "reasoning" && step.event.token_count != null && (
          <>
            <dt>{t.inspector.tokens}</dt>
            <dd>{step.event.token_count.toLocaleString("en-US")}</dd>
          </>
        )}
        {action?.result?.exit_code != null && (
          <>
            <dt>{t.inspector.exitCode}</dt>
            <dd className={action.result.exit_code ? "danger" : undefined}>{action.result.exit_code}</dd>
          </>
        )}
        {!!action?.result?.output_byte_len && (
          <>
            <dt>{t.inspector.output}</dt>
            <dd>{bytes(action.result.output_byte_len)}</dd>
          </>
        )}
      </dl>
      {action && <Links detail={detail} step={action} onOpenSession={onOpenSession} />}
      <section className="payload-view">
        <div className="payload-tabs">
          <div className="tabs" role="tablist">
            {tabs.map((name) => (
              <button key={name} role="tab" aria-selected={name === active} onClick={() => setTab(name)}>
                {t.inspector.tab[name]}
              </button>
            ))}
          </div>
          <CopyButton text={text} />
        </div>
        {error && active === "json" ? (
          <p className="note">{t.inspector.loadFailed(error)}</p>
        ) : (
          <div className="payload">{active === "diff" ? <DiffView diff={text} /> : <Output text={text} />}</div>
        )}
      </section>
    </>
  );
}

function Links({ detail, step, onOpenSession }: { detail: SessionDetail; step: ActionStep; onOpenSession: (id: string) => void }) {
  const t = useMessages();
  return step.links.map((link) => {
    const child = detail.lineage.sessions.find((s) => s.id === link.child_session_id);
    return (
      <section key={link.child_session_id}>
        <h3>{t.inspector.startedTrajectory}</h3>
        <LinkEvidence link={link} child={child} />
        {child && (
          <button className="button" onClick={() => onOpenSession(child.id)}>
            {t.openTrajectory}
          </button>
        )}
      </section>
    );
  });
}

function SessionOverview({ detail, known, onStep, onOpenSession }: Omit<Props, "step" | "onClose">) {
  const t = useMessages();
  const { summary: s, insights, lineage } = detail;
  const usage = s.token_usage;
  const startedBy = parentLink(lineage, s.id);
  return (
    <>
      <Summary detail={detail} />
      {insights.anomalies.length > 0 && (
        <section>
          <h3>{t.inspector.warnings}</h3>
          {insights.anomalies.map((a) => (
            <button key={`${a.kind}${a.event_index}`} className="row-link" title={a.description} onClick={() => onStep(a.event_index)}>
              <span className="warn">
                <Icon name="warning" size={14} />
              </span>
              <span className="grow">{t.anomaly(a)}</span>
              <Icon name="chevron" size={12} />
            </button>
          ))}
        </section>
      )}
      <dl className="facts-table num">
        <dt>{t.inspector.started}</dt>
        <dd>{fullTime(s.started_at_ms)}</dd>
        <dt>{t.inspector.input}</dt>
        <dd className="fact-pair">
          <span>{t.tokens(usage.input_tokens)}</span>
          {usage.cached_tokens > 0 && usage.input_tokens > 0 && <span>{t.inspector.cached(Math.min(1, usage.cached_tokens / usage.input_tokens))}</span>}
        </dd>
        <dt>{t.inspector.output}</dt>
        <dd className="fact-pair">
          <span>{t.tokens(usage.output_tokens)}</span>
          {insights.reasoning_ratio != null && <span>{t.reasoningShare(insights.reasoning_ratio)}</span>}
        </dd>
        {usage.cost_usd != null && (
          <>
            <dt>{t.inspector.cost}</dt>
            <dd>{cost(usage.cost_usd)}</dd>
          </>
        )}
        {s.reward != null && (
          <>
            <dt>{t.inspector.reward}</dt>
            <dd>{s.reward}</dd>
          </>
        )}
        <dt>{t.inspector.id}</dt>
        <dd className="mono wrap">{s.native_id}</dd>
        {s.source_path && (
          <>
            <dt>{t.inspector.file}</dt>
            <dd className="mono wrap">{homePath(s.source_path)}</dd>
          </>
        )}
      </dl>
      {startedBy && (
        <section>
          <h3>{t.inspector.startedBy}</h3>
          <LinkEvidence link={startedBy.edge} child={startedBy.parent} />
          <button className="button" onClick={() => onOpenSession(startedBy.parent.id)}>
            {t.inspector.openParent}
          </button>
        </section>
      )}
      {insights.similar_sessions.length > 0 && (
        <section>
          <h3>{t.inspector.similar}</h3>
          {insights.similar_sessions.map(({ session_id, score }) => {
            const other = known.get(session_id);
            return (
              <button key={session_id} className="row-link" onClick={() => onOpenSession(session_id)}>
                <span className="grow truncate">{other ? other.title : session_id}</span>
                <span className="num muted">{percent(score)}</span>
                <Icon name="chevron" size={12} />
              </button>
            );
          })}
        </section>
      )}
    </>
  );
}

function Summary({ detail }: { detail: SessionDetail }) {
  const t = useMessages();
  // The backend writes in English only.
  const { digest, speech } = t.locale === "en" ? detail.insights : { digest: "", speech: "" };
  const text = useMemo(() => digest || buildDigest(detail, t), [digest, detail, t]);
  const voice = useSpeech();
  return (
    <section>
      <div className="summary-head">
        <h3>{t.inspector.summary}</h3>
        {voice && (
          <button className="toggle" onClick={() => (voice.speaking ? voice.stop() : voice.speak(speech || text, t.speechLang))}>
            <Icon name={voice.speaking ? "stop" : "play"} size={12} />
            {voice.speaking ? t.inspector.stop : t.inspector.listen}
          </button>
        )}
      </div>
      <p className="summary">{text}</p>
    </section>
  );
}

/** Loads the result's payload, plus the call's arguments when only a preview is in memory. */
function usePayload(sessionId: string, step: Step) {
  const api = useApi();
  const [state, setState] = useState<{ payload: EventFullPayload | null; error: string | null }>({ payload: null, error: null });
  const call = step.type === "action" ? step.call?.index : undefined;
  const result = step.type === "action" ? step.result?.index : undefined;
  useEffect(() => {
    let current = true;
    const timer = setTimeout(async () => {
      try {
        const [main, other] = await Promise.all(
          [result ?? call ?? step.index, result !== undefined ? call : undefined].map((i) =>
            i === undefined ? null : api.getEventFullPayload(sessionId, i),
          ),
        );
        if (!current || !main) return;
        const payload = other ? { ...main, arguments: other.arguments ?? main.arguments, raw: { call: other.raw, result: main.raw } } : main;
        setState({ payload, error: null });
      } catch (e) {
        if (current) setState({ payload: null, error: errorMessage(e) });
      }
    }, LOAD_DELAY_MS);
    return () => {
      current = false;
      clearTimeout(timer);
    };
  }, [api, sessionId, step.index, call, result]);
  return state;
}

function pretty(json: string): string {
  try {
    return JSON.stringify(JSON.parse(json), null, 2);
  } catch {
    return json;
  }
}

