import type { CognitivePhase, HarnessKind } from "../types";
import { type MockSession, TrajectoryBuilder } from "./builder";

/** Small deterministic PRNG, so previews and tests see the same history every time. */
function mulberry(seed: number) {
  return () => {
    seed = (seed + 0x6d2b79f5) | 0;
    let t = Math.imul(seed ^ (seed >>> 15), 1 | seed);
    t = (t + Math.imul(t ^ (t >>> 7), 61 | t)) ^ t;
    return ((t ^ (t >>> 14)) >>> 0) / 4294967296;
  };
}

const LOCAL: [HarnessKind, string, string, string][] = [
  ["claude_code", "claude-opus-5-6", "Add keyset pagination to the audit log endpoint", "ledger"],
  ["codex", "gpt-6.3-astra", "Trace the 300ms stall when opening large diffs", "tracekit"],
  ["opencode", "kimi-k3.1-pro", "Write property tests for the interval tree", "tracekit"],
  ["claude_code", "claude-sonnet-5-6", "検索結果の並び順が不安定になる原因を調べる", "ranker"],
  ["pi", "qwen-4-coder", "Upgrade the linter config to flat format", "storefront"],
  ["codex", "gpt-6.3-astra", "Reduce cold start by lazy loading the PDF worker", "fieldnotes"],
  ["deepseek_harness", "deepseek-v4", "Prove the retry budget cannot starve new requests", "ledger"],
  ["claude_code", "claude-opus-5-6", "Replace the hand-written CSV parser", "ledger"],
  ["opencode", "gemini-4-carbon", "Find duplicate feature flags and remove them", "storefront"],
  ["mini_swe_agent", "glm-5.5", "Fix ordering of inherited model Meta options", "django"],
  ["codex", "gpt-6-luna", "Document the on-disk index format", "tracekit"],
  ["claude_code", "claude-haiku-5-5", "Summarise failing nightly jobs", "infra"],
  ["pi", "qwen-4-coder", "Convert callbacks in the upload client to async", "fieldnotes"],
  ["deepseek_harness", "deepseek-v4", "Derive a tighter bound for the bloom filter size", "ranker"],
  ["grok", "grok-4.7", "Review the retry change for races", "ledger"],
];

const ISSUES = [
  "Fix rounding in Quantity.__round__ for dimensionless units",
  "Preserve column order when merging on a MultiIndex",
  "Raise a clear error for recursive fixture dependencies",
  "Handle None in the ASGI lifespan scope",
  "Avoid double-escaping in admindocs template tags",
  "Respect max_features when bootstrap is disabled",
  "Keep dtype when concatenating empty frames",
  "Close the socket when a chunked response is aborted",
];
const DATASET_MODELS = ["glm-5.5", "deepseek-v4", "qwen-4-coder"];
const PHASES: CognitivePhase[] = ["orient", "hypothesize", "plan", "act", "verify", "backtrack"];
const THOUGHTS: Record<CognitivePhase, string> = {
  orient: "I need to see how this is wired before forming an opinion. The entry point and its tests should be enough.",
  hypothesize: "The value is computed twice and only the first result is cached. That would explain why it depends on call order.",
  plan: "The change belongs in one place. I'll adjust the shared helper and leave the callers alone.",
  act: "Applying the edit now.",
  verify: "The targeted test passes. I'll run the neighbouring suite as well, since the helper is shared.",
  backtrack: "That made a different test fail, so the assumption was wrong. The helper is called with a list here, not a tuple.",
  conclude: "The behaviour matches the request and the suite is clean.",
};

export function generatedSessions(now: number): MockSession[] {
  const random = mulberry(20261229);
  const pick = <T>(list: readonly T[]) => list[Math.floor(random() * list.length)]!;
  const out: MockSession[] = [];

  const fill = (b: TrajectoryBuilder, rounds: number, failRate: number) => {
    for (let i = 0; i < rounds; i++) {
      const phase = i === 0 ? "orient" : pick(PHASES);
      b.think(phase, THOUGHTS[phase], 2 + random() * 14, Math.round(60 + random() * 700));
      if (phase === "orient") b.search("def |class ", "src/", "src/core.py:41\nsrc/helpers.py:12").read("src/core.py", "1-120");
      if (phase === "act" || phase === "backtrack")
        b.edit("src/helpers.py", "--- a/src/helpers.py\n+++ b/src/helpers.py\n@@ -12,3 +12,4 @@\n-    return cache.get(key)\n+    key = tuple(key)\n+    return cache.get(key)");
      const failed = random() < failRate;
      b.run("pytest tests/test_helpers.py -q", failed ? "F....\n1 failed, 4 passed in 0.88s" : ".....\n5 passed in 0.84s", 2 + random() * 9, failed ? 1 : 0);
    }
    return b.think("conclude", THOUGHTS.conclude, 3).say("Done. The change is limited to the shared helper.");
  };

  for (let i = 0; i < 70; i++) {
    const [harness, model, title, project] = LOCAL[i % LOCAL.length]!;
    const prefix = { codex: "codex", claude_code: "claude", opencode: "opencode", pi: "pi", mini_swe_agent: "mini_swe_agent", deepseek_harness: "dsh", grok: "grok", hf_dataset: "hf" }[harness];
    const id = Math.floor(random() * 0xffffffff).toString(16).padStart(8, "0");
    out.push(
      fill(
        new TrajectoryBuilder({
          id: `${prefix}:${id}-${i}`,
          harness,
          title,
          model,
          cwd: `/Users/dev/src/${project}`,
          git_branch: "main",
          status: random() < 0.08 ? "interrupted" : "completed",
          started_at_ms: now - (3 + i * 5.3 + random() * 3) * 3_600_000,
          source_path: `/Users/dev/logs/${id}.jsonl`,
        }),
        2 + Math.floor(random() * 7),
        0.12,
      ).build(),
    );
  }

  for (let i = 0; i < 60; i++) {
    const resolved = random() < 0.58;
    out.push(
      fill(
        new TrajectoryBuilder({
          id: `hf:swe-rollouts-sample:${i}`,
          harness: "hf_dataset",
          source_kind: "imported",
          dataset_name: "swe-rollouts-sample",
          title: pick(ISSUES),
          model: DATASET_MODELS[i % 3]!,
          cwd: "/testbed",
          status: resolved ? "completed" : "failed",
          resolved,
          reward: resolved ? 1 : Math.round(random() * 5) / 10,
          tags: !resolved && random() < 0.35 ? ["loop_detected"] : [],
          started_at_ms: now - (240 + i) * 3_600_000,
          source_path: "/Users/dev/datasets/swe-rollouts-sample/train.parquet",
        }),
        2 + Math.floor(random() * 9),
        resolved ? 0.14 : 0.42,
      ).build(),
    );
  }
  return out;
}
