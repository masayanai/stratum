import { useCallback, useEffect, useRef, useState } from "react";
import type { CliStatus } from "../api";
import { DesktopRequiredError } from "../api/errors";
import { useApi } from "../lib/api-context";
import { errorMessage } from "../lib/hooks";
import { type Messages, useMessages } from "../lib/i18n";
import { CopyButton } from "./CopyButton";
import { Dialog } from "./Dialog";

type Action = "check" | "on" | "off";

export interface CliAccess {
  /** The backend's last answer. Null until it has one, and after a check that failed. */
  status: CliStatus | null;
  busy: Action | null;
  /** A call that got no answer. The backend reports its own failures in `status.error`. */
  failure: { during: Action; error: unknown } | null;
  run: (action: Action) => Promise<void>;
}

const STATUS_COMMAND = "stratum-cli status";
const HELP_COMMAND = "stratum-cli --help";
/** Run from the root of the repository. For builds that do not include the CLI. */
const INSTALL_COMMAND = "cargo install --path crates/stratum-cli --locked";

/** Lives in App, so a change that is still running outlasts the dialog. */
export function useCliAccess(): CliAccess {
  const api = useApi();
  const [state, setState] = useState<Omit<CliAccess, "run">>({ status: null, busy: null, failure: null });
  const pending = useRef<{ action: Action } | null>(null);

  const run = useCallback(
    async (action: Action) => {
      // Only a change may overtake, and only a check, whose reply is then dropped.
      if (pending.current && (action === "check" || pending.current.action !== "check")) return;
      const call = (pending.current = { action });
      setState((s) => ({ ...s, busy: action }));
      let next: Pick<CliAccess, "status" | "failure">;
      try {
        next = { status: await (action === "check" ? api.getCliStatus() : api.setCliEnabled(action === "on")), failure: null };
      } catch (error) {
        // Without an answer the change may or may not have happened, so ask. The backend's own account of it comes first.
        const status = action === "check" ? null : await api.getCliStatus().catch(() => null);
        const settled = status && (status.error || (status.enabled === (action === "on") && status.running === status.enabled));
        next = { status, failure: settled ? null : { during: action, error } };
      }
      if (pending.current !== call) return;
      pending.current = null;
      setState({ ...next, busy: null });
    },
    [api],
  );

  useEffect(() => void run("check"), [run]);
  return { ...state, run };
}

export type CliState = "off" | "on" | "problem";

export function cliState({ status, failure }: Pick<CliAccess, "status" | "failure">): CliState | null {
  if (!status) return failure && "problem";
  if (status.error || status.enabled !== status.running) return "problem";
  return status.running ? "on" : "off";
}

/**
 * Says only what the status itself proves. `error` does not tell which operation it came from, and the app may have
 * reloaded since, so nothing here guesses at that.
 */
function describe({ status, failure }: CliAccess, { cli }: Messages): string {
  if (failure?.error instanceof DesktopRequiredError) return cli.desktopRequired;
  // With no status either, even a change that looked refused may have gone through.
  if (failure && !status && failure.during !== "check") return cli.unconfirmed(errorMessage(failure.error));
  if (failure) return cli.failed[failure.during](errorMessage(failure.error));
  if (!status) return cli.busy.check;
  const { enabled, running, error } = status;
  if (running) return error ? cli.onWithProblem(error) : cli.on;
  if (enabled) return cli.savedOn(error ?? "");
  // The backend also answers `enabled: false` when it could not read the saved choice.
  return error ? cli.unknown(error) : cli.off;
}

export function CliAccessDialog({ access, onClose }: { access: CliAccess; onClose: () => void }) {
  const t = useMessages();
  const { status, busy, failure, run } = access;
  const toggle = useRef<HTMLInputElement>(null);
  const changing = busy === "on" || busy === "off";
  const waiting = changing || (busy === "check" && !status);
  const state = cliState(access);
  const problem = state === "problem" || failure !== null;
  const canCheck = !status && failure !== null;
  // The switch is already on here, so it cannot do this.
  const canTurnOn = !!status?.enabled && !status.running;
  // Whenever access might be on, or saved as on. The switch may show off then, and would grant access first.
  const canTurnOff = problem && state !== "off";

  useEffect(() => void run("check"), [run]);
  // These buttons go away once they have worked. Keyboard focus moves on to the switch.
  useEffect(() => {
    if (document.activeElement === document.body) toggle.current?.focus();
  }, [canCheck, canTurnOn, canTurnOff]);
  // Neither on nor off: an empty box would read as off.
  useEffect(() => {
    toggle.current!.indeterminate = canCheck;
  }, [canCheck]);

  return (
    <Dialog label={t.cli.title} className="sheet cli" onClose={onClose}>
      <h2>{t.cli.title}</h2>
      <div className="cli-scope" id="cli-scope">
        <p>{t.cli.scope}</p>
        <p>{t.cli.privacy}</p>
        <p>{t.cli.token}</p>
      </div>
      <label className="check">
        <input
          ref={toggle}
          type="checkbox"
          role={canCheck ? "checkbox" : "switch"}
          aria-describedby="cli-scope"
          checked={!!status?.enabled}
          disabled={!status}
          aria-disabled={!status ? undefined : changing}
          onChange={(e) => void run(e.target.checked ? "on" : "off")}
        />
        {t.cli.allow}
      </label>
      <p className={problem && !waiting ? "result danger" : "result"} role="status">
        {waiting ? t.cli.busy[busy] : describe(access, t)}
      </p>
      {status?.running && (
        <div className="field">
          <h3>{t.cli.tryIt}</h3>
          <Command text={STATUS_COMMAND} />
          <p className="note">{t.cli.agents(HELP_COMMAND)}</p>
          <p className="note">{t.cli.install}</p>
          <Command text={INSTALL_COMMAND} />
        </div>
      )}
      <div className="sheet-actions">
        {canCheck && (
          <button className="button" aria-disabled={waiting} onClick={() => void run("check")}>
            {t.tryAgain}
          </button>
        )}
        {canTurnOn && (
          <button className="button" aria-disabled={changing} onClick={() => void run("on")}>
            {t.cli.turnOn}
          </button>
        )}
        {canTurnOff && (
          <button className="button" aria-disabled={changing} onClick={() => void run("off")}>
            {t.cli.turnOff}
          </button>
        )}
        <button className="button" onClick={onClose}>
          {t.close}
        </button>
      </div>
    </Dialog>
  );
}

function Command({ text }: { text: string }) {
  const t = useMessages();
  return (
    <div className="command">
      <code>{text}</code>
      <CopyButton text={text} label={t.cli.copy(text)} />
    </div>
  );
}
