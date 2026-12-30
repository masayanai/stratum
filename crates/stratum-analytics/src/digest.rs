use std::collections::{BTreeMap, BTreeSet};
use stratum_types::{
    Anomaly, CognitivePhase, EventKind, SessionStatus, SessionSummary, SourceKind, ToolCategory,
    TrajectoryEvent,
};

use crate::util::{basename, is_result_error, phase_key, short_path, truncate_chars};

/// Builds a concise 2-4 sentence human digest and a TTS-friendly spoken version (`speech`)
/// summarizing the trajectory's goal, cognitive rhythm, actions/subagents, anomalies, and outcome.
pub(crate) fn build_digest_and_speech(
    s: &SessionSummary,
    events: &[&TrajectoryEvent],
    phases: &BTreeMap<u32, CognitivePhase>,
    anomalies: &[Anomaly],
) -> (String, String) {
    if events.is_empty() && s.step_count == 0 {
        let msg = "No steps were recorded in this trajectory.".to_string();
        return (msg.clone(), msg);
    }

    let step_total = (events.len() as u32).max(s.step_count);
    let mut reasoning_cnt = 0_u32;
    let mut tool_calls = 0_u32;
    let mut error_cnt = 0_u32;
    let mut subagent_cnt = 0_u32;
    let mut edited_files: Vec<String> = Vec::new();
    let mut edited_seen: BTreeSet<String> = BTreeSet::new();
    let mut first_prompt: Option<&str> = None;

    for event in events {
        match &event.kind {
            EventKind::UserPrompt { content } => {
                if first_prompt.is_none() && !content.trim().is_empty() {
                    first_prompt = Some(content.trim());
                }
            }
            EventKind::Reasoning { .. } => reasoning_cnt += 1,
            EventKind::ToolCall {
                category,
                target_path,
                ..
            } => {
                tool_calls += 1;
                if *category == ToolCategory::Subagent {
                    subagent_cnt += 1;
                }
                if *category == ToolCategory::FileEdit {
                    if let Some(p) = target_path.as_deref() {
                        let sp = short_path(p);
                        if !sp.is_empty() && edited_seen.insert(sp.clone()) {
                            edited_files.push(sp);
                        }
                    }
                }
            }
            EventKind::ToolResult {
                is_error,
                exit_code,
                ..
            } => {
                if is_result_error(*is_error, *exit_code) {
                    error_cnt += 1;
                }
            }
            EventKind::SubagentSpawn { .. } => {
                subagent_cnt += 1;
            }
            _ => {}
        }
    }

    reasoning_cnt = reasoning_cnt.max(s.reasoning_step_count);
    tool_calls = tool_calls.max(s.tool_call_count);
    error_cnt = error_cnt.max(s.error_count);
    // The index corrects this count when a spawn was denied, unlike the events.
    let delegations = if s.source_kind == SourceKind::Local {
        s.subagent_count
    } else {
        s.subagent_count.max(subagent_cnt)
    };

    // Sentence 1: Goal & step volume
    let raw_goal = if !s.title.trim().is_empty() && s.title.trim() != s.native_id {
        s.title.trim()
    } else {
        first_prompt.unwrap_or_default()
    };
    let clean_goal = sanitize_goal(raw_goal);

    let sentence_1 = if !clean_goal.is_empty() {
        format!(
            "Worked on \"{clean_goal}\" across {step_total} {} ({reasoning_cnt} reasoning, {tool_calls} tool {}).",
            plural_word(step_total, "step", "steps"),
            plural_word(tool_calls, "call", "calls"),
        )
    } else {
        format!(
            "Executed {step_total} {} with {reasoning_cnt} reasoning {} and {tool_calls} tool {}.",
            plural_word(step_total, "step", "steps"),
            plural_word(reasoning_cnt, "block", "blocks"),
            plural_word(tool_calls, "call", "calls"),
        )
    };

    // Sentence 2: Reasoning rhythm, key edits & subagent delegations
    let distinct_phases = summarize_phase_progression(phases);
    let mut activity_parts: Vec<String> = Vec::new();
    if !distinct_phases.is_empty() {
        activity_parts.push(format!(
            "progressed through {} phases",
            distinct_phases.join(", ")
        ));
    }
    if !edited_files.is_empty() {
        let shown: Vec<&str> = edited_files.iter().take(2).map(String::as_str).collect();
        if edited_files.len() > 2 {
            activity_parts.push(format!(
                "edited {} and {} other {}",
                shown.join(", "),
                edited_files.len() - 2,
                plural_word((edited_files.len() - 2) as u32, "file", "files")
            ));
        } else {
            activity_parts.push(format!("edited {}", shown.join(" and ")));
        }
    }
    if delegations > 0 {
        activity_parts.push(format!(
            "delegated {delegations} child {}",
            plural_word(delegations, "trajectory", "trajectories")
        ));
    }

    let sentence_2 = if !activity_parts.is_empty() {
        let joined = join_clauses(&activity_parts);
        format!("{}.", capitalize_first(&joined))
    } else {
        String::new()
    };

    // Sentence 3: Warnings (if any)
    let sentence_3 = match anomalies.len() {
        0 => String::new(),
        1 => format!(
            "Flagged 1 warning: {}",
            lower_first_sentence(&anomalies[0].description)
        ),
        n => format!(
            "Flagged {n} warnings, including: {}",
            lower_first_sentence(&anomalies[0].description)
        ),
    };

    // Sentence 4: Outcome, errors & evaluation status
    let status_phrase = match s.status {
        SessionStatus::Completed => "Completed",
        SessionStatus::Failed => "Failed",
        SessionStatus::Running => "Currently running",
        SessionStatus::Interrupted => "Interrupted",
        SessionStatus::Unknown => "Finished",
    };
    let error_phrase = if error_cnt == 0 {
        "with zero tool errors".to_string()
    } else {
        format!(
            "with {error_cnt} tool {}",
            plural_word(error_cnt, "error", "errors")
        )
    };
    let eval_phrase = match (s.resolved, s.reward.filter(|r| r.is_finite())) {
        (Some(true), Some(r)) => format!(" and passed evaluation (reward {r:.2})"),
        (Some(false), Some(r)) => format!(" and failed evaluation (reward {r:.2})"),
        (Some(true), None) => " and passed evaluation".to_string(),
        (Some(false), None) => " and failed evaluation".to_string(),
        (None, Some(r)) => format!(" with reward {r:.2}"),
        (None, None) => String::new(),
    };
    let sentence_4 = format!("{status_phrase} {error_phrase}{eval_phrase}.");

    let mut digest_parts = Vec::with_capacity(4);
    digest_parts.push(sentence_1);
    if !sentence_2.is_empty() {
        digest_parts.push(sentence_2);
    }
    if !sentence_3.is_empty() {
        digest_parts.push(sentence_3);
    }
    digest_parts.push(sentence_4);

    let digest = digest_parts.join(" ");
    let speech = format_for_tts(&digest, &edited_files);
    (digest, speech)
}

fn summarize_phase_progression(phases: &BTreeMap<u32, CognitivePhase>) -> Vec<&'static str> {
    let mut seq: Vec<&'static str> = Vec::new();
    for &phase in phases.values() {
        let name = phase_key(phase);
        if seq.last().copied() != Some(name) && !seq.contains(&name) {
            seq.push(name);
            if seq.len() >= 4 {
                break;
            }
        }
    }
    seq
}

fn sanitize_goal(raw: &str) -> String {
    let mut cleaned = String::new();
    for ch in raw.chars() {
        if matches!(ch, '`' | '"' | '#' | '*') {
            continue;
        }
        cleaned.push(ch);
    }
    truncate_chars(&cleaned, 68)
}

fn format_for_tts(digest: &str, edited_files: &[String]) -> String {
    let mut s = digest.to_string();
    for f in edited_files {
        let base = basename(f);
        if base != f && !base.is_empty() {
            s = s.replace(f, base);
        }
    }
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '"' | '`' | '*' | '#' | '[' | ']' | '~' => {}
            '(' => out.push_str(", "),
            ')' => {}
            '/' | '_' => out.push(' '),
            '…' => out.push_str("..."),
            other => out.push(other),
        }
    }
    // Collapse extra spaces and tidy punctuation artifacts
    let collapsed = out.split_whitespace().collect::<Vec<_>>().join(" ");
    collapsed
        .replace(" ,", ",")
        .replace(", ,", ",")
        .replace(",.", ".")
        .replace(", :", ":")
}

fn join_clauses(parts: &[String]) -> String {
    match parts.len() {
        0 => String::new(),
        1 => parts[0].clone(),
        2 => format!("{} and {}", parts[0], parts[1]),
        n => {
            let head = parts[..n - 1].join(", ");
            format!("{head}, and {}", parts[n - 1])
        }
    }
}

fn capitalize_first(s: &str) -> String {
    let mut chars = s.chars();
    let Some(first) = chars.next() else {
        return String::new();
    };
    let mut out = String::new();
    for ch in first.to_uppercase() {
        out.push(ch);
    }
    out.push_str(chars.as_str());
    out
}

fn lower_first_sentence(s: &str) -> String {
    let trimmed = s.trim();
    let mut chars = trimmed.chars();
    let Some(first) = chars.next() else {
        return String::new();
    };
    let rest = chars.as_str();
    // Preserve acronyms like "SQL..." when second char is uppercase
    if rest.chars().next().is_some_and(|c| c.is_ascii_uppercase()) {
        trimmed.to_string()
    } else {
        let mut out = String::new();
        for ch in first.to_lowercase() {
            out.push(ch);
        }
        out.push_str(rest);
        out
    }
}

fn plural_word<'a>(n: u32, singular: &'a str, plural: &'a str) -> &'a str {
    if n == 1 {
        singular
    } else {
        plural
    }
}
