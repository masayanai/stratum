import { useEffect, useState } from "react";
import { Dialog } from "../components/Dialog";
import { useApi } from "../lib/api-context";
import { errorMessage } from "../lib/hooks";
import { useMessages } from "../lib/i18n";

export type TransferTab = "import" | "export";

interface Props {
  tab: TransferTab;
  /** Files dropped on the window before or while the sheet is open. */
  dropped: string[];
  current: { id: string; title: string } | null;
  /** Number of trajectories in the filtered list, and a loader for their IDs. */
  listTotal: number;
  loadListIds: () => Promise<string[]>;
  onTab: (tab: TransferTab) => void;
  onImported: () => void;
  onClose: () => void;
}

export function ImportExportSheet(props: Props) {
  const t = useMessages();
  return (
    <Dialog label={t.importOrExport} className="sheet" onClose={props.onClose}>
      <div className="tabs" role="tablist">
        {(["import", "export"] as const).map((tab) => (
          <button key={tab} role="tab" aria-selected={tab === props.tab} onClick={() => props.onTab(tab)}>
            {t.transfer.tab[tab]}
          </button>
        ))}
      </div>
      {props.tab === "import" ? <ImportForm {...props} /> : <ExportForm {...props} />}
    </Dialog>
  );
}

/** `path` is set when the export was refused because of that output path. */
type Result = { ok: string } | { error: string; path?: string } | null;

function useSubmit() {
  const [busy, setBusy] = useState(false);
  const [result, setResult] = useState<Result>(null);
  const submit = async (work: () => Promise<Result>) => {
    setBusy(true);
    setResult(null);
    try {
      setResult(await work());
    } catch (e) {
      setResult({ error: errorMessage(e) });
    } finally {
      setBusy(false);
    }
  };
  return { busy, result, submit };
}

/** Relative to the repository root; the backend has to resolve it from there. */
const SAMPLE_DATASET = "fixtures/hf/sample_swe_traces.jsonl";

function ImportForm({ dropped, onImported, onClose }: Props) {
  const api = useApi();
  const t = useMessages();
  const [paths, setPaths] = useState("");
  const [name, setName] = useState("");
  const { busy, result, submit } = useSubmit();
  const addPaths = (added: string[]) => setPaths((p) => [...new Set([...splitPaths(p), ...added])].join("\n"));
  useEffect(() => {
    if (dropped.length) addPaths(dropped);
  }, [dropped]);

  return (
    <form
      onSubmit={(e) => {
        e.preventDefault();
        void submit(async () => {
          const report = await api.importDataset(splitPaths(paths), name.trim() || undefined);
          if (report.imported > 0) onImported();
          if (report.errors.length) return { error: [report.imported > 0 && t.transfer.importedSome(report.imported), ...report.errors].filter(Boolean).join("\n") };
          return { ok: t.transfer.imported(report.imported, report.dataset_name) };
        });
      }}
    >
      <div className="field">
        <label>
          {t.transfer.files}
          <textarea
            className="mono"
            rows={4}
            value={paths}
            onChange={(e) => setPaths(e.target.value)}
            placeholder={t.transfer.filesHint}
            spellCheck={false}
          />
        </label>
        <button type="button" className="link" onClick={() => addPaths([SAMPLE_DATASET])}>
          {t.transfer.sample}
        </button>
      </div>
      <label>
        {t.transfer.name}
        <input value={name} onChange={(e) => setName(e.target.value)} placeholder={t.transfer.nameHint} spellCheck={false} />
      </label>
      <Footer result={result} onClose={onClose} action={busy ? t.transfer.importing : t.importDataset} disabled={busy || splitPaths(paths).length === 0} />
    </form>
  );
}

/** The backend words these for the CLI too, so they mention its flag and are only in English. */
const OUTPUT_EXISTS = /^Output exists\b/;
const PATH_REFUSED = /^(Unsafe (export|dataset) path|Expected a local drive path|Cannot export over the desktop index or CLI state)\b/;

function ExportForm({ current, listTotal, loadListIds, onClose }: Props) {
  const api = useApi();
  const t = useMessages();
  const [scope, setScope] = useState<"current" | "list">(current ? "current" : "list");
  const [path, setPath] = useState("~/Downloads/trajectories.jsonl");
  const [redact, setRedact] = useState(true);
  // Consent covers one export to the path on screen, so submitting or editing the path withdraws it.
  const [overwrite, setOverwrite] = useState(false);
  const { busy, result, submit } = useSubmit();
  // A refusal says nothing about any other path, even if it arrives after the path was edited.
  const refusedPath = result && "path" in result ? result.path : undefined;
  const refused = refusedPath === path;
  return (
    <form
      onSubmit={(e) => {
        e.preventDefault();
        setOverwrite(false);
        void submit(async () => {
          const ids = scope === "current" && current ? [current.id] : await loadListIds();
          // Send the path exactly as shown: on Unix, surrounding spaces name a different file.
          try {
            const report = await api.exportDataset(ids, path, redact, overwrite);
            return { ok: t.transfer.exported(report.exported, report.output_path) };
          } catch (e) {
            const error = errorMessage(e);
            if (OUTPUT_EXISTS.test(error)) return { error: t.transfer.outputExists(path), path };
            if (PATH_REFUSED.test(error)) return { error: t.transfer.pathRefused(error), path };
            throw e;
          }
        });
      }}
    >
      <fieldset>
        <legend>{t.transfer.trajectories}</legend>
        {current && (
          <label className="check">
            <input type="radio" name="scope" checked={scope === "current"} onChange={() => setScope("current")} />
            <span className="truncate">{current.title}</span>
          </label>
        )}
        <label className="check">
          <input type="radio" name="scope" checked={scope === "list"} onChange={() => setScope("list")} />
          <span className="num">{t.transfer.allListed(listTotal)}</span>
        </label>
      </fieldset>
      <label>
        {t.transfer.saveTo}
        <input
          className="mono"
          value={path}
          onChange={(e) => {
            setPath(e.target.value);
            setOverwrite(false);
          }}
          aria-invalid={refused}
          aria-describedby={refused ? RESULT_ID : undefined}
          spellCheck={false}
        />
      </label>
      <label className="check">
        <input type="checkbox" checked={redact} onChange={(e) => setRedact(e.target.checked)} />
        {t.transfer.redact}
      </label>
      <div className="field">
        <label className="check">
          <input type="checkbox" checked={overwrite} disabled={busy} onChange={(e) => setOverwrite(e.target.checked)} aria-describedby="overwrite-hint" />
          {t.transfer.overwrite}
        </label>
        <p className="note" id="overwrite-hint">
          {t.transfer.overwriteHint}
        </p>
      </div>
      <Footer result={refusedPath === undefined || refused ? result : null} onClose={onClose} action={busy ? t.transfer.exporting : t.transfer.export} disabled={busy || !path.trim() || (scope === "list" && listTotal === 0)} />
    </form>
  );
}

const RESULT_ID = "transfer-result";

function Footer({ result, action, disabled, onClose }: { result: Result; action: string; disabled: boolean; onClose: () => void }) {
  const t = useMessages();
  return (
    <>
      <p className={result && "error" in result ? "result danger" : "result"} id={RESULT_ID} role="status">
        {result && ("error" in result ? result.error : result.ok)}
      </p>
      <div className="sheet-actions">
        <button type="button" className="button" onClick={onClose}>
          {t.close}
        </button>
        <button type="submit" className="button primary" disabled={disabled}>
          {action}
        </button>
      </div>
    </>
  );
}

const splitPaths = (text: string) => text.split("\n").map((p) => p.trim()).filter(Boolean);
