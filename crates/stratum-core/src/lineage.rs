//! Index only spawning commands and captured identifiers. Never execute commands,
//! read referenced files, or retain a second copy of the prompt for matching.
use crate::wrappers;
use anyhow::Result;
use regex::Regex;
use rusqlite::{params, Connection, OptionalExtension, Transaction};
use serde_json::Value;
use std::{borrow::Cow, sync::LazyLock};
use stratum_types::*;

static SESSION_ID: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?i)\b(?:session|thread)[_ -]?id["']?\s*[:=]\s*["']?([a-z0-9_.:-]+)"#).unwrap()
});
static AGENT_ID: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?i)\bagent[_ -]?id["']?\s*[:=]\s*["']?([a-z0-9_.:-]+)"#).unwrap()
});
static ROLLOUT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"((?:[a-zA-Z]:)?[\\/][^\s"']*[\\/]rollout-[^\s"']+\.jsonl)"#).unwrap()
});

// The line that the shared launcher of agent-harness prints when a run ends. Output
// that is JSON itself has escaped quotes.
static CHILD_SESSION: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r#"\bchild-session: \{\\*"harness\\*": \\*"([a-z-]+)\\*", \\*"session_id\\*": \\*"([0-9A-Za-z-]+)\\*"[,}]"#,
    )
    .unwrap()
});

/// What an output says about sessions.
enum Report<'a> {
    /// The launcher reports one child, with this harness and ID.
    One(&'a str, &'a str),
    /// The launcher reports several children. None of them belongs to a certain call.
    Several,
    None,
}

fn report(output: &str) -> Report<'_> {
    let mut children = CHILD_SESSION
        .captures_iter(output)
        .map(|found| found.extract())
        .map(|(_, [harness, id])| (harness, id))
        .filter(|(_, id)| is_uuid(id));
    match children.next() {
        None => Report::None,
        Some(first) if children.all(|child| child == first) => Report::One(first.0, first.1),
        Some(_) => Report::Several,
    }
}

/// The only session that a result names with a label such as `session_id:`. A
/// result with several IDs is a list of sessions, not the report of a child. What
/// the launcher reports counts before any other label, such as one in a child's answer.
fn printed_session(output: &str) -> Option<String> {
    match report(output) {
        Report::One(_, id) => return Some(id.to_owned()),
        Report::Several => return None,
        Report::None => {}
    }
    let mut ids = SESSION_ID
        .captures_iter(output)
        .map(|found| found[1].trim_end_matches(['.', ':']).to_owned())
        .filter(|id| is_uuid(id));
    let first = ids.next()?;
    ids.all(|id| id == first).then_some(first)
}

/// Remember an ID that a call prints after an earlier one launched something.
fn record_printed(tx: &Connection, s: &SessionSummary, index: u32, output: &str) -> Result<()> {
    let launched = tx
        .prepare_cached("SELECT 1 FROM invocations WHERE parent_id=? AND native=0")?
        .exists([&s.id])?;
    if !launched {
        return Ok(());
    }
    // A report about a harness that this session did not launch is about someone else's
    // child, even if a session of another harness has the same ID.
    let mut output = Cow::Borrowed(output);
    if let Report::One(cli, _) = report(&output) {
        if !wrappers::may_launch(tx, &s.id, index, cli)? {
            output = CHILD_SESSION.replace_all(&output, "").into_owned().into();
        }
    }
    if let Some(id) = printed_session(&output).filter(|id| *id != s.native_id) {
        tx.prepare_cached(
            "INSERT OR REPLACE INTO printed(session_id,native_id,event_index) VALUES(?,?,?)",
        )?
        .execute(params![s.id, id, index])?;
    }
    Ok(())
}

/// Returns true when a result shows that a counted spawn never started a child.
pub(crate) fn record(
    tx: &Connection,
    s: &SessionSummary,
    e: &TrajectoryEvent,
    payload: &EventFullPayload,
) -> Result<bool> {
    if s.source_kind != SourceKind::Local {
        return Ok(false);
    }
    match &e.kind {
        EventKind::ToolCall {
            call_id,
            command,
            category,
            spawn_hint,
            arguments_preview,
            target_path,
            ..
        } => {
            let arguments = || {
                serde_json::from_str::<Value>(
                    payload.arguments.as_deref().unwrap_or(arguments_preview),
                )
                .unwrap_or_default()
            };
            let native = *category == ToolCategory::Subagent;
            let mut continues = Continues::Nothing;
            let hint = if native {
                SpawnHint {
                    harness: s.harness,
                    native_id: spawn_hint.as_ref().and_then(|h| h.native_id.clone()),
                    cwd: None,
                    model: None,
                    prompt: None,
                }
            } else if *category == ToolCategory::Shell {
                let Some(mut shell) =
                    ShellCommand::parse(command.as_deref(), &arguments(), s.cwd.as_deref())
                else {
                    return Ok(false);
                };
                for (path, text) in &shell.written {
                    wrappers::record_script(tx, &s.id, path, text)?;
                }
                let Some(direct) = shell.launches.iter().position(|launch| !launch.wrapped) else {
                    wrappers::record_call(tx, s, e, call_id, &shell)?;
                    return Ok(false);
                };
                let launch = shell.launches.swap_remove(direct);
                continues = launch.continues;
                launch.hint
            } else {
                if let (ToolCategory::FileEdit, Some(path)) = (category, target_path) {
                    if is_script(path) {
                        let arguments = arguments();
                        // Grok 2 calls it `contents`.
                        let text = arguments["content"].as_str();
                        if let Some(text) = text.or(arguments["contents"].as_str()) {
                            wrappers::record_script(tx, &s.id, path, text)?;
                        }
                    }
                }
                return Ok(false);
            };
            let task = (native && s.harness == HarnessKind::Codex)
                .then(|| arguments()["task_name"].as_str().map(str::to_owned))
                .flatten();
            let end = e
                .timestamp_ms
                .map(|t| t.saturating_add(e.duration_ms.unwrap_or_default().max(0)));
            tx.execute(
                "INSERT INTO invocations(parent_id,event_index,call_id,target,native,cwd,model,start_ms,end_ms,captured,continues,task)
                VALUES(?1,?2,?3,json_extract(?4,'$'),?5,?6,?7,?8,?9,?10,?11,?12)",
                params![s.id,e.index,call_id,serde_json::to_string(&hint.harness)?,native,hint.cwd,hint.model,e.timestamp_ms,end,hint.native_id,continues as i64,task])?;
        }
        EventKind::ToolResult {
            call_id,
            output_preview,
            is_error,
            ..
        } if !call_id.is_empty() => {
            let out = payload.output.as_deref().unwrap_or(output_preview);
            record_printed(tx, s, e.index, out)?;
            let Some((native, wrapped, target)) = tx
                .prepare_cached(
                    "SELECT native,wrapped,target FROM invocations WHERE parent_id=? AND call_id=?",
                )?
                .query_row(params![s.id, call_id], |r| {
                    Ok((r.get::<_, bool>(0)?, r.get(1)?, r.get::<_, String>(2)?))
                })
                .optional()?
            else {
                return Ok(false);
            };
            // A command that names its harness can show the report of another one's child.
            let reported = match report(out) {
                Report::One(cli, id) if !native => {
                    let fits = match wrapped {
                        true => wrappers::record_report(tx, &s.id, call_id, cli)?,
                        false => cli == target,
                    };
                    fits.then(|| id.to_owned())
                }
                _ => None,
            };
            let agent = payload.raw.as_ref().and_then(|r| r["agentId"].as_str());
            let agent = agent.filter(|_| native);
            let failed = native
                && *is_error
                && matches!(s.harness, HarnessKind::ClaudeCode | HarnessKind::Grok);
            let printed = || AGENT_ID.captures(out).filter(|_| native);
            let captured = agent
                .map(str::to_owned)
                .or_else(|| printed().map(|c| c[1].to_owned()));
            // The text of a failed call can mention any session.
            let captured = captured.or_else(|| {
                if failed {
                    return None;
                }
                // The label inside a report that does not count says nothing either.
                let rest = CHILD_SESSION.replace_all(out, "");
                let id = reported.or_else(|| SESSION_ID.captures(&rest).map(|c| c[1].to_owned()));
                id.or_else(|| ROLLOUT.captures(out).map(|c| project_key(&c[1])))
            });
            // Claude and Grok report the ID of every child they start. An error
            // without one normally means the call was denied or invalid. Keep
            // the row: a fork can still prove otherwise, before or after this.
            if failed && captured.is_none() {
                let changed = tx.execute(
                    "UPDATE invocations SET end_ms=coalesce(?,end_ms), uncounted=1
                    WHERE parent_id=? AND call_id=? AND uncounted=0 AND captured IS NULL",
                    params![e.timestamp_ms, s.id, call_id],
                )?;
                return Ok(changed > 0);
            }
            // Codex continues the session that the command named, whatever else it
            // prints. Others may continue it under a new ID, which then has to
            // belong to a session that this call started.
            tx.execute(
                "UPDATE invocations SET end_ms=coalesce(?1,end_ms), pending=1,
                    captured=CASE WHEN continues=?5 AND target='codex' THEN captured
                        ELSE coalesce(?2,captured) END,
                    continues=CASE WHEN continues=?5 AND target<>'codex'
                        AND lower(?2)<>lower(captured) THEN 0 ELSE continues END
                WHERE parent_id=?3 AND call_id=?4",
                params![
                    e.timestamp_ms,
                    captured,
                    s.id,
                    call_id,
                    Continues::Named as i64
                ],
            )?;
        }
        _ => {}
    }
    Ok(false)
}

// Clocks and log writers can disagree slightly about when a child started.
pub(crate) const EARLY_MS: i64 = 5000;
pub(crate) const LATE_MS: i64 = 30_000;
/// The printed ID is certain, but which of the session's calls started it is not.
pub(crate) const PRINTED_LATER: f32 = 0.95;

/// Whether the result of this call is an error. It may have started nothing, so an
/// ID that the session prints later can belong to someone else's child. It is also
/// no launch in the background: what it started, it started before it returned.
pub(crate) fn failed(tx: &Connection, parent: &str, index: u32) -> Result<bool> {
    Ok(tx
        .prepare_cached(
            "SELECT 1 FROM events c JOIN events r ON r.session_id=c.session_id
                AND r.event_index>c.event_index AND r.preview ->> 'kind'='tool_result'
                AND r.preview ->> 'call_id'=c.preview ->> 'call_id'
             WHERE c.session_id=?1 AND c.event_index=?2 AND r.preview ->> 'is_error'",
        )?
        .exists(params![parent, index])?)
}

struct Invocation {
    parent: String,
    index: u32,
    target: String,
    native: bool,
    cwd: Option<String>,
    model: Option<String>,
    start: Option<i64>,
    end: Option<i64>,
    captured: Option<String>,
    continues: bool,
    uncounted: i64,
    task: Option<String>,
    child: Option<String>,
}

impl Invocation {
    fn resolve(&self, tx: &Transaction<'_>) -> Result<Option<LineageEdge>> {
        let mut edge = LineageEdge {
            parent_session_id: self.parent.clone(),
            parent_event_index: self.index,
            child_session_id: String::new(),
            relation: if self.native {
                Relation::NativeSubagent
            } else {
                Relation::CrossHarnessHeadless
            },
            evidence_reason: String::new(),
            confidence: 1.0,
        };
        if let Some(id) = &self.captured {
            // An explicit ID rules out a conflicting heuristic, even before that child arrives.
            let child = tx
                .query_row(
                    "SELECT id,started_at_ms FROM sessions WHERE harness=?1 AND id<>?2 AND source_kind='local'
                     AND pk IN (SELECT pk FROM sessions WHERE summary ->> 'native_id'=?3
                                UNION ALL SELECT pk FROM sessions WHERE source_path=?3
                                UNION ALL SELECT pk FROM sessions WHERE rollout_path=?3)",
                    params![self.target, self.parent, id],
                    |r| Ok((r.get(0)?, r.get::<_, i64>(1)?)),
                )
                .optional()?;
            let Some((child, started)) = child else {
                return Ok(None);
            };
            // A command can print the ID of any earlier session, such as when
            // it searches old logs. It cannot have launched that session.
            // Zero means that the child's log has no usable timestamp.
            if !self.native
                && !self.continues
                && started != 0
                && self
                    .start
                    .is_some_and(|start| started < start.saturating_sub(EARLY_MS))
            {
                return Ok(None);
            }
            edge.child_session_id = child;
            edge.evidence_reason = format!(
                "Matched {} {} in tool invocation",
                self.target,
                if id.contains(['/', '\\']) {
                    "rollout path"
                } else if self.native {
                    "agent ID"
                } else {
                    "session/thread ID"
                }
            );
            return Ok(Some(edge));
        }
        if let (true, Some(task)) = (self.native, &self.task) {
            // A name can be reused, so take the last call before the child started.
            let child = tx
                .query_row(
                    "SELECT min(s.id) FROM sessions s
                 JOIN events e ON e.session_id=s.id AND e.event_index=0
                 WHERE s.parent_id=?1 AND s.harness='codex' AND s.started_at_ms>=?4-?5
                 AND e.preview ->> 'label'='agent-path'
                 AND substr(e.preview ->> 'detail',-length(?3)-1)='/'||?3
                 AND NOT EXISTS (SELECT 1 FROM invocations later
                     WHERE later.parent_id=?1 AND later.task=?3 AND later.event_index>?2
                     AND later.start_ms<=s.started_at_ms)
                 AND (?4<=s.started_at_ms OR NOT EXISTS (SELECT 1 FROM invocations earlier
                     WHERE earlier.parent_id=?1 AND earlier.task=?3 AND earlier.event_index<?2))
                 HAVING count(*)=1",
                    params![self.parent, self.index, task, self.start, EARLY_MS],
                    |r| r.get::<_, Option<String>>(0),
                )
                .optional()?
                .flatten();
            let Some(child) = child else { return Ok(None) };
            edge.child_session_id = child;
            edge.evidence_reason =
                "Codex agent path matched the parent session and task name".into();
            return Ok(Some(edge));
        }
        if self.native {
            if self.target != "claude_code" {
                return Ok(None);
            }
            // A fork-context-ref can precede its Agent result. Require the
            // explicit parent ID and a unique match to the spawning message.
            let child = tx
                .query_row(
                    "SELECT min(s.id) FROM sessions s
                 JOIN events call ON call.session_id=s.parent_id AND call.event_index=?2
                 WHERE s.parent_id=?1 AND s.harness='claude_code'
                 AND EXISTS (SELECT 1 FROM events fork WHERE fork.session_id=s.id
                     AND fork.preview ->> 'label'='fork-context-ref'
                     AND fork.preview ->> 'detail'=call.preview ->> 'id')
                 HAVING count(*)=1",
                    params![self.parent, self.index],
                    |r| r.get(0),
                )
                .optional()?;
            let Some(child) = child else { return Ok(None) };
            edge.child_session_id = child;
            edge.evidence_reason =
                "Claude fork-context-ref matched parent session and Agent message UUID".into();
            return Ok(Some(edge));
        }
        // `codex exec resume` never starts a new session.
        if self.continues && self.target == "codex" {
            return Ok(None);
        }
        let (Some(start), Some(end)) = (self.start, self.end) else {
            return Ok(None);
        };
        // A later call printed the ID of a session that started during this one.
        // Of several launches, the last one before the child started counts. With
        // a second session that launched and printed the same, neither does. What a
        // script starts may not be known yet, so any script in that session counts.
        let later = tx
            .prepare_cached(
                "SELECT min(s.id),count(*) FROM printed p
                 JOIN sessions s ON s.summary ->> 'native_id'=p.native_id
                 WHERE p.session_id=?1 AND p.event_index>?2 AND s.harness=?3 AND s.id<>?1
                 AND s.parent_id IS NULL AND s.source_kind='local'
                 AND s.started_at_ms BETWEEN ?4-?6 AND ?5+?7
                 AND NOT EXISTS (SELECT 1 FROM invocations later
                     WHERE later.parent_id=?1 AND later.target=?3 AND later.event_index>?2
                     AND later.native=0 AND later.wrapped=0 AND later.start_ms<=s.started_at_ms)
                 AND (?4<=s.started_at_ms OR NOT EXISTS (SELECT 1 FROM invocations earlier
                     WHERE earlier.parent_id=?1 AND earlier.target=?3 AND earlier.event_index<?2
                     AND earlier.native=0 AND earlier.wrapped=0
                     AND earlier.end_ms+?7>=s.started_at_ms))
                 AND NOT EXISTS (SELECT 1 FROM printed q
                     JOIN invocations other ON other.parent_id=q.session_id
                     WHERE q.native_id=p.native_id AND q.session_id<>?1
                     AND other.event_index<q.event_index AND other.native=0
                     AND (other.wrapped=1 OR other.target=?3)
                     AND other.start_ms<=s.started_at_ms+?6
                     AND other.end_ms>=s.started_at_ms-?7)",
            )?
            .query_row(
                params![
                    self.parent,
                    self.index,
                    self.target,
                    start,
                    end,
                    EARLY_MS,
                    LATE_MS
                ],
                |r| Ok((r.get::<_, Option<String>>(0)?, r.get::<_, u32>(1)?)),
            )?;
        let child = later.0.filter(|_| later.1 == 1 && !self.continues);
        if let Some(child) = child {
            if !failed(tx, &self.parent, self.index)? {
                edge.child_session_id = child;
                edge.confidence = PRINTED_LATER;
                edge.evidence_reason = format!(
                    "Started during this {} command, and a later call printed its session ID",
                    self.target
                );
                return Ok(Some(edge));
            }
        }
        let Some(cwd) = self.cwd.as_deref() else {
            return Ok(None);
        };
        let mut candidates = tx.prepare_cached(
            "SELECT id,started_at_ms,cwd,model FROM sessions
             WHERE harness=? AND id<>? AND parent_id IS NULL AND source_kind='local'
             AND started_at_ms BETWEEN ? AND ?",
        )?;
        let mut rows = candidates.query(params![
            self.target,
            self.parent,
            start.saturating_sub(EARLY_MS),
            end.saturating_add(LATE_MS)
        ])?;
        let mut ambiguous = false;
        let mut best = 0.;
        let mut error = None;
        while let Some(row) = rows.next()? {
            let dir: Option<String> = row.get(2)?;
            if dir.and_then(|d| normalize_cwd(None, &d)).as_deref() != Some(cwd) {
                continue;
            }
            if !(start..=end).contains(&row.get(1)?) {
                let error = match error {
                    Some(error) => error,
                    None => *error.insert(failed(tx, &self.parent, self.index)?),
                };
                if error {
                    continue;
                }
            }
            let model: Option<String> = row.get(3)?;
            let matched = match (&self.model, model) {
                (Some(flag), Some(m)) if *flag != m => continue,
                (Some(_), Some(_)) => true,
                _ => false,
            };
            let score = if matched { 0.95 } else { 0.75 };
            if score == best {
                ambiguous = true;
                continue;
            }
            if score < best {
                continue;
            }
            best = score;
            ambiguous = false;
            edge.child_session_id = row.get(0)?;
            edge.confidence = score;
            let delta = row.get::<_, i64>(1)?.saturating_sub(start);
            edge.evidence_reason = format!(
                "Matched {} headless command in {} at {:+} ms from call start{}",
                self.target,
                cwd,
                delta,
                if matched { " with matching model" } else { "" }
            );
        }
        Ok((best > 0. && !ambiguous).then_some(edge))
    }
}

// The call failed without naming a child, so its count was removed. The child's
// own log can still prove that it started, until another fork makes that unclear.
fn recount(tx: &Transaction<'_>, call: &Invocation, change: i64) -> Result<()> {
    tx.execute(
        "UPDATE sessions SET summary=json_set(summary,'$.subagent_count',max(0,subagent_count+?)) WHERE id=?",
        params![change, call.parent],
    )?;
    tx.execute(
        "UPDATE session_analytics SET profile=NULL,insights=NULL
         WHERE session_pk=(SELECT pk FROM sessions WHERE id=?)",
        [&call.parent],
    )?;
    tx.execute(
        "UPDATE invocations SET uncounted=? WHERE parent_id=? AND event_index=?",
        params![if change > 0 { 2 } else { 1 }, call.parent, call.index],
    )?;
    Ok(())
}

// Reconsider both directions, including a child discovered before its caller,
// a result appended later, and new candidates that invalidate an earlier guess.
pub(crate) fn resolve(tx: &Transaction<'_>, ids: &[String]) -> Result<()> {
    if ids.is_empty() {
        return Ok(());
    }
    // Resolve each invocation once against the final state of the entire batch.
    let mut stmt = tx.prepare_cached(
        "WITH touched AS MATERIALIZED (
            SELECT id,harness,summary ->> 'native_id' AS native_id,source_path,rollout_path,started_at_ms,parent_id
            FROM sessions WHERE id IN (SELECT value FROM json_each(?)) AND source_kind='local'
         )
         SELECT parent_id,event_index,target,native,cwd,model,start_ms,end_ms,captured,continues<>0,uncounted,task,child_id FROM invocations
         WHERE wrapped=0 AND rowid IN (
            SELECT i.rowid FROM touched s JOIN invocations i ON i.parent_id=s.id
            UNION ALL SELECT i.rowid FROM touched s JOIN invocations i ON i.child_id=s.id
            UNION ALL SELECT i.rowid FROM touched s JOIN invocations i ON i.parent_id=s.parent_id AND i.native=1
            UNION ALL SELECT i.rowid FROM touched s JOIN invocations i ON i.target=s.harness
                AND i.captured IN (s.native_id,s.source_path,s.rollout_path)
            UNION ALL SELECT i.rowid FROM touched s JOIN invocations i ON i.target=s.harness
                AND i.captured IS NULL AND i.native=0
                AND i.start_ms<=s.started_at_ms+5000 AND i.end_ms>=s.started_at_ms-30000
            UNION ALL SELECT i.rowid FROM touched s JOIN printed p ON p.session_id=s.id
                JOIN printed q ON q.native_id=p.native_id
                JOIN invocations i ON i.parent_id=q.session_id AND i.native=0
         )")?;
    let calls = stmt
        .query_map([serde_json::to_string(ids)?], |r| {
            Ok(Invocation {
                parent: r.get(0)?,
                index: r.get(1)?,
                target: r.get(2)?,
                native: r.get(3)?,
                cwd: r
                    .get::<_, Option<String>>(4)?
                    .and_then(|dir| normalize_cwd(None, &dir)),
                model: r.get(5)?,
                start: r.get(6)?,
                end: r.get(7)?,
                captured: r.get(8)?,
                continues: r.get(9)?,
                uncounted: r.get(10)?,
                task: r.get(11)?,
                child: r.get(12)?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut touched = ids.to_vec();
    for call in calls {
        let edge = call.resolve(tx)?;
        let child = edge.as_ref().map(|edge| edge.child_session_id.clone());
        if child != call.child {
            touched.extend(child.into_iter().chain(call.child.clone()));
        }
        let edge = edge.map(|edge| serde_json::to_string(&edge)).transpose()?;
        match (call.uncounted, edge.is_some()) {
            (1, true) => recount(tx, &call, 1)?,
            (2, false) => recount(tx, &call, -1)?,
            _ => {}
        }
        tx.execute(
            "UPDATE invocations SET edge=? WHERE parent_id=? AND event_index=?",
            params![edge, call.parent, call.index],
        )?;
    }
    // Wrapped launches only claim what no stronger link has claimed.
    wrappers::resolve(tx, &touched)
}
