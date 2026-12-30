import { useEffect, useState } from "react";
import { useMessages } from "../lib/i18n";
import { Icon } from "./Icon";

/** `label` says what is copied, for when a view has more than one of these. */
export function CopyButton({ text, label }: { text: string; label?: string }) {
  const t = useMessages();
  const [result, setResult] = useState<"copied" | "copyFailed" | null>(null);
  useEffect(() => {
    if (!result) return;
    const timer = setTimeout(() => setResult(null), 1200);
    return () => clearTimeout(timer);
  }, [result]);
  const copy = async () => {
    try {
      await navigator.clipboard.writeText(text);
      setResult("copied");
    } catch {
      setResult("copyFailed");
    }
  };
  return (
    <button className="icon-button" aria-label={result ? t.inspector[result] : (label ?? t.inspector.copy)} disabled={!text} onClick={() => void copy()}>
      {result ? <span className="copied">{t.inspector[result]}</span> : <Icon name="copy" size={14} />}
    </button>
  );
}
