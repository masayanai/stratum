import { projectKey } from "../api/projects";
import type { HarnessKind } from "../api";
import type { Locale } from "./i18n";

/** Product names, the same in every language. */
export const HARNESS_LABEL: Record<HarnessKind, string> = {
  codex: "Codex",
  claude_code: "Claude Code",
  opencode: "OpenCode",
  pi: "Pi",
  mini_swe_agent: "mini-swe-agent",
  deepseek_harness: "DeepSeek Harness",
  grok: "Grok",
  hf_dataset: "Hugging Face",
};

const UNKNOWN_TIME = "—";
const UNITS = {
  en: { ms: "ms", s: "s", m: "m ", h: "h " },
  ja: { ms: "ms", s: "秒", m: "分", h: "時間" },
};

export function duration(ms: number | null | undefined, locale: Locale = "en"): string {
  if (ms == null) return "";
  if (!Number.isFinite(ms)) return UNKNOWN_TIME;
  const u = UNITS[locale];
  if (ms < 1000) return `${Math.round(ms)}${u.ms}`;
  const s = ms / 1000;
  if (s < 59.5) return `${s < 10 ? s.toFixed(1) : Math.round(s)}${u.s}`;
  const total = Math.round(s);
  const h = Math.floor(total / 3600);
  const m = Math.floor((total % 3600) / 60);
  const two = (n: number) => String(n).padStart(2, "0");
  return h > 0 ? `${h}${u.h}${two(m)}${u.m.trim()}` : `${m}${u.m}${two(total % 60)}${u.s}`;
}

/** Offset from the start of a session, as m:ss or h:mm:ss. */
export function elapsed(ms: number): string {
  if (!Number.isFinite(ms)) return UNKNOWN_TIME;
  const total = Math.max(0, Math.floor(ms / 1000));
  const h = Math.floor(total / 3600);
  const m = Math.floor((total % 3600) / 60);
  const s = String(total % 60).padStart(2, "0");
  return h > 0 ? `${h}:${String(m).padStart(2, "0")}:${s}` : `${m}:${s}`;
}

export function compact(n: number): string {
  if (n < 1000) return String(Math.round(n));
  if (n < 999_500) return `${(n / 1000).toFixed(n < 9950 ? 1 : 0)}k`;
  return `${(n / 1_000_000).toFixed(n < 9_950_000 ? 1 : 0)}M`;
}

export function bytes(n: number): string {
  if (n < 1024) return `${n} B`;
  if (n < 1024 * 1024) return `${(n / 1024).toFixed(1)} KB`;
  return `${(n / 1024 / 1024).toFixed(1)} MB`;
}

export const percent = (ratio: number) => `${Math.round(ratio * 100)}%`;
export const cost = (usd: number) => (usd < 0.01 ? "<$0.01" : `$${usd.toFixed(2)}`);
export const plural = (n: number, one: string, many = `${one}s`) => `${n.toLocaleString("en-US")} ${n === 1 ? one : many}`;

const JST = "Asia/Tokyo";
const clockFormat = new Intl.DateTimeFormat("en-GB", { timeZone: JST, hour: "2-digit", minute: "2-digit" });
const dayFormat = {
  en: new Intl.DateTimeFormat("en-US", { timeZone: JST, month: "short", day: "numeric" }),
  ja: new Intl.DateTimeFormat("ja-JP", { timeZone: JST, month: "long", day: "numeric" }),
};
const fullFormat = new Intl.DateTimeFormat("en-CA", {
  timeZone: JST,
  year: "numeric",
  month: "2-digit",
  day: "2-digit",
  hour: "2-digit",
  minute: "2-digit",
  second: "2-digit",
  hourCycle: "h23",
});

// Stored i64 timestamps can exceed the inclusive range accepted by Date and Intl.
const validTimestamp = (ms: number) => Number.isFinite(ms) && Math.abs(ms) <= 8_640_000_000_000_000;

export const clock = (ms: number) => validTimestamp(ms) ? clockFormat.format(ms) : UNKNOWN_TIME;
export const fullTime = (ms: number) => validTimestamp(ms) ? `${fullFormat.format(ms).replace(",", "")} JST` : UNKNOWN_TIME;

export function relativeTime(ms: number, now = Date.now(), locale: Locale = "en"): string {
  if (!validTimestamp(ms) || !validTimestamp(now)) return UNKNOWN_TIME;
  const min = Math.floor((now - ms) / 60_000);
  if (min < 1) return locale === "ja" ? "たった今" : "now";
  if (min < 60) return locale === "ja" ? `${min}分前` : `${min}m ago`;
  const day = dayGroup(ms, now);
  return day === "today" || day === "yesterday" ? clock(ms) : dayFormat[locale].format(ms);
}

const jstDay = (ms: number) => Math.floor((ms + 9 * 3_600_000) / 86_400_000);

export type DayGroup = "today" | "yesterday" | "week" | "older";

export function dayGroup(ms: number, now = Date.now()): DayGroup {
  // Keep finite values in sort order even when they fall outside the Date range.
  if (!Number.isFinite(ms) || !Number.isFinite(now)) return "older";
  const diff = jstDay(now) - jstDay(ms);
  if (diff <= 0) return "today";
  if (diff === 1) return "yesterday";
  return diff < 7 ? "week" : "older";
}

export function shortId(nativeId: string): string {
  const hex = nativeId.replace(/^(session|ses|rollout|agent)[-_]/, "");
  return hex.length > 8 ? hex.slice(-6) : hex;
}

/** The last part of a path, or the whole path when it is a root. */
export function folderName(path: string) {
  const key = projectKey(path);
  return key.slice(key.lastIndexOf("/") + 1) || key;
}

export const homePath = (path: string) => projectKey(path).replace(/^(?:[a-z]:)?\/(?:Users|home)\/[^/]+/i, "~");

/** Keeps the informative tail of a long path. */
export function tailPath(path: string, segments = 3): string {
  const parts = homePath(path).split("/");
  return parts.length <= segments + 1 ? parts.join("/") : `…/${parts.slice(-segments).join("/")}`;
}

export const humanize = (key: string) => {
  const text = key.replace(/_/g, " ");
  return text.charAt(0).toUpperCase() + text.slice(1);
};
