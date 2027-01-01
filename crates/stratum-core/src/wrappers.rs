//! Launches that reach a harness through a script or another command.
//!
//! The child often runs in a worktree that the call never names, so these links
//! rest on time, a shared project directory and a single possible parent session.
use crate::lineage::{failed, EARLY_MS, LATE_MS, PRINTED_LATER};
use anyhow::Result;
use rusqlite::{params, Connection, OptionalExtension, Row, Transaction};
use std::collections::{btree_map::Entry, BTreeMap, BTreeSet};
use stratum_types::*;

const INFERRED: f32 = 0.6;

fn name(harness: HarnessKind) -> Result<String> {
    Ok(serde_json::to_value(harness)?
        .as_str()
        .unwrap_or_default()
        .into())
}

/// A resumed session is not a new one, so its start says nothing about the call.
fn starts_session(launch: &ShellLaunch) -> bool {
    matches!(launch.continues, Continues::Nothing)
}

/// Remember what a script written in this session starts and in which projects,
/// but not its text.
pub(crate) fn record_script(tx: &Connection, session: &str, path: &str, text: &str) -> Result<()> {
    let file = path.rsplit(['/', '\\']).next().unwrap_or(path);
    if !is_script(file) {
        return Ok(());
    }
    let found = ShellCommand::from_text(text, None);
    let targets = found
        .launches
        .iter()
        .filter(|launch| starts_session(launch))
        .map(|launch| Ok((Some(name(launch.hint.harness)?), None)))
        .collect::<Result<BTreeSet<_>>>()?;
    let runs = found
        .scripts
        .into_iter()
        .filter(|script| script != file)
        .map(|script| (None, Some(script)));
    let mut insert = tx.prepare_cached(
        "INSERT INTO launchers(session_id,name,target,runs,projects) SELECT ?1,?2,?3,?4,?5
         WHERE NOT EXISTS (SELECT 1 FROM launchers
            WHERE session_id=?1 AND name=?2 AND target IS ?3 AND runs IS ?4 AND projects IS ?5)",
    )?;
    let projects = serde_json::to_string(&found.projects)?;
    for (target, script) in targets.into_iter().chain(runs) {
        insert.execute(params![session, file, target, script, projects])?;
    }
    Ok(())
}

/// Record a call that may start a harness indirectly. Whether its scripts do
/// may only become known later.
pub(crate) fn record_call(
    tx: &Connection,
    s: &SessionSummary,
    e: &TrajectoryEvent,
    call_id: &str,
    shell: &ShellCommand,
) -> Result<()> {
    if shell.launches.is_empty() && shell.scripts.is_empty() {
        return Ok(());
    }
    let first = shell.launches.first();
    // With several launches, one model or ID says nothing about the others.
    let only = first.filter(|_| shell.launches.len() == 1 && shell.scripts.is_empty());
    let end = e
        .timestamp_ms
        .map(|t| t.saturating_add(e.duration_ms.unwrap_or_default().max(0)));
    tx.prepare_cached(
        "INSERT INTO invocations(parent_id,event_index,call_id,target,native,cwd,model,start_ms,
            end_ms,captured,continues,wrapped,projects) VALUES(?,?,?,?,0,?,?,?,?,?,?,1,?)",
    )?
    .execute(params![
        s.id,
        e.index,
        call_id,
        first
            .map(|launch| name(launch.hint.harness))
            .transpose()?
            .unwrap_or_default(),
        first
            .and_then(|launch| launch.hint.cwd.as_deref())
            .or(s.cwd.as_deref()),
        only.and_then(|launch| launch.hint.model.as_deref()),
        e.timestamp_ms,
        end,
        only.and_then(|launch| launch.hint.native_id.as_deref()),
        only.map_or(Continues::Nothing, |launch| launch.continues) as i64,
        serde_json::to_string(&shell.projects)?,
    ])?;
    let mut insert = tx.prepare_cached(
        "INSERT INTO launchers(session_id,event_index,target,runs) VALUES(?,?,?,?)",
    )?;
    let targets = shell
        .launches
        .iter()
        .filter(|launch| only.is_some() || starts_session(launch))
        .map(|launch| name(launch.hint.harness))
        .collect::<Result<BTreeSet<_>>>()?;
    for target in targets {
        insert.execute(params![s.id, e.index, target, None::<&str>])?;
    }
    for script in &shell.scripts {
        insert.execute(params![s.id, e.index, None::<&str>, script])?;
    }
    Ok(())
}

/// The launcher reported a child in the output of this call. That shows what the call
/// starts if its script is unknown. Returns false if the call itself names only others.
pub(crate) fn record_report(tx: &Connection, session: &str, call: &str, cli: &str) -> Result<bool> {
    if cli != "codex" && cli != "grok" {
        return Ok(false);
    }
    let named: Option<bool> = tx
        .prepare_cached(
            "SELECT max(l.runs IS NOT NULL OR l.target=?3) FROM launchers l JOIN invocations i
                ON l.session_id=i.parent_id AND l.event_index=i.event_index
             WHERE i.parent_id=?1 AND i.call_id=?2",
        )?
        .query_row(params![session, call, cli], |r| r.get(0))?;
    if named == Some(false) {
        return Ok(false);
    }
    tx.prepare_cached(
        "INSERT INTO launchers(session_id,event_index,target)
         SELECT parent_id,event_index,?3 FROM invocations i
         WHERE parent_id=?1 AND call_id=?2 AND NOT EXISTS (
            SELECT 1 FROM launchers l WHERE l.session_id=i.parent_id
                AND l.event_index=i.event_index AND l.target=?3)",
    )?
    .execute(params![session, call, cli])?;
    Ok(true)
}

/// Whether an earlier call of the session can have started this harness: a command that
/// names it, or a script that names it, runs other scripts, or is not known.
pub(crate) fn may_launch(tx: &Connection, session: &str, before: u32, cli: &str) -> Result<bool> {
    Ok(tx
        .prepare_cached(
            "SELECT 1 FROM invocations i WHERE parent_id=?1 AND event_index<?2 AND native=0
             AND CASE WHEN wrapped=0 THEN target=?3 ELSE coalesce((
                SELECT max(l.runs IS NOT NULL OR l.target=?3) FROM launchers l
                WHERE l.session_id=i.parent_id AND l.event_index=i.event_index),1) END",
        )?
        .exists(params![session, before, cli])?)
}

struct Child {
    id: String,
    harness: String,
    native_id: Option<String>,
    source: Option<String>,
    rollout: Option<String>,
    started: i64,
    cwd: Option<String>,
    model: Option<String>,
}

impl Child {
    fn read(row: &Row<'_>) -> rusqlite::Result<Self> {
        Ok(Self {
            id: row.get(0)?,
            harness: row.get(1)?,
            native_id: row.get(2)?,
            source: row.get(3)?,
            rollout: row.get(4)?,
            started: row.get(5)?,
            cwd: row.get(6)?,
            model: row.get(7)?,
        })
    }
}

struct Call {
    row: i64,
    parent: String,
    index: u32,
    start: i64,
    captured: Option<String>,
    /// The script that starts the child, unless the command names the harness.
    script: Option<String>,
    project: Option<String>,
    /// A later call of the same session printed the child's ID.
    later: bool,
}

struct Claim {
    call: i64,
    started: i64,
    edge: LineageEdge,
}

/// The call that most likely started this child, if only one session qualifies.
fn owner(tx: &Transaction<'_>, child: &Child) -> Result<Option<Claim>> {
    // Direct launches and native links are stronger evidence.
    if tx
        .prepare_cached(
            "SELECT 1 FROM invocations WHERE child_id=?1 AND wrapped=0
             UNION ALL SELECT 1 FROM edges WHERE child_id=?1",
        )?
        .exists([&child.id])?
    {
        return Ok(None);
    }
    let cwd = child.cwd.as_deref().and_then(|d| normalize_cwd(None, d));
    let root = cwd.as_deref().and_then(project_root);
    let mut starts = tx.prepare_cached(
        "SELECT r.runs FROM launchers r
         WHERE r.session_id=?1 AND r.event_index=?2 AND (r.target=?3 OR EXISTS (
            SELECT 1 FROM launchers s WHERE s.name=r.runs AND (s.target=?3 OR EXISTS (
                SELECT 1 FROM launchers n WHERE n.name=s.runs AND n.target=?3))))
         ORDER BY r.runs IS NOT NULL LIMIT 1",
    )?;
    // The call may name only a script that this session wrote, while the script
    // names the project.
    let mut inside = tx.prepare_cached(
        "SELECT 1 FROM launchers r CROSS JOIN launchers s ON s.name=r.runs
         WHERE r.session_id=?1 AND r.event_index=?2 AND s.session_id=?1 AND s.target=?3
            AND EXISTS (SELECT 1 FROM json_each(s.projects) p WHERE p.value=?4)",
    )?;
    let mut stmt = tx.prepare_cached(
        "SELECT rowid,parent_id,event_index,start_ms,captured,cwd,model,projects,continues,end_ms FROM invocations
         WHERE wrapped=1 AND start_ms<=?1+?3 AND end_ms>=?1-?4 AND parent_id<>?2
         ORDER BY start_ms DESC,event_index DESC",
    )?;
    let mut printed = tx.prepare_cached(
        "SELECT 1 FROM printed WHERE session_id=?1 AND native_id=?2 AND event_index>?3",
    )?;
    let mut rows = stmt.query(params![child.started, child.id, EARLY_MS, LATE_MS])?;
    let mut calls = Vec::new();
    while let Some(row) = rows.next()? {
        let (parent, index): (String, u32) = (row.get(1)?, row.get(2)?);
        let model: Option<String> = row.get(6)?;
        if model.is_some() && child.model.is_some() && model != child.model {
            continue;
        }
        let Some(script) = starts
            .query_row(params![parent, index, child.harness], |r| r.get(0))
            .optional()?
        else {
            continue;
        };
        let resumes: bool = row.get(8)?;
        let here: Option<String> = row.get(5)?;
        let here = here.and_then(|dir| normalize_cwd(None, &dir));
        let projects: Vec<String> = row
            .get::<_, Option<String>>(7)?
            .map(|json| serde_json::from_str(&json))
            .transpose()?
            .unwrap_or_default();
        let shared = match &root {
            Some(root) => {
                projects.contains(root)
                    || inside.exists(params![parent, index, child.harness, root])?
            }
            None => false,
        };
        let project = root
            .clone()
            .filter(|_| shared)
            .or_else(|| cwd.clone().filter(|_| cwd == here))
            .filter(|_| !resumes);
        let later = !resumes && printed.exists(params![parent, child.native_id, index])?;
        let during = (row.get(3)?..=row.get(9)?).contains(&child.started);
        let error = (later || project.is_some() && !during) && failed(tx, &parent, index)?;
        let later = later && !error;
        // A failed call can only have started what began while it ran.
        let project = project.filter(|_| during || !error);
        calls.push(Call {
            later,
            row: row.get(0)?,
            parent,
            index,
            start: row.get(3)?,
            captured: row.get(4)?,
            script,
            project,
        });
    }
    let named = |call: &Call| {
        call.captured.is_some()
            && [&child.native_id, &child.source, &child.rollout].contains(&&call.captured)
    };
    let exact = calls.iter().any(named);
    // A printed ID rules out every other child, even before that child arrives.
    calls.retain(|call| match exact {
        true => named(call),
        false => call.captured.is_none(),
    });
    let later = !exact && calls.iter().any(|call| call.later);
    calls.retain(|call| match (exact, later) {
        (true, _) => true,
        (_, true) => call.later,
        _ => call.project.is_some(),
    });
    if calls.iter().any(|call| call.parent != calls[0].parent) {
        return Ok(None);
    }
    // Another session that launched directly and printed the same ID is as likely.
    if later
        && tx
            .prepare_cached(
                "SELECT 1 FROM printed q JOIN invocations i ON i.parent_id=q.session_id
                 WHERE q.native_id=?1 AND q.session_id<>?2 AND i.event_index<q.event_index
                 AND i.target=?3 AND i.native=0 AND i.wrapped=0
                 AND i.start_ms<=?4+?5 AND i.end_ms>=?4-?6",
            )?
            .exists(params![
                child.native_id,
                calls[0].parent,
                child.harness,
                child.started,
                EARLY_MS,
                LATE_MS
            ])?
    {
        return Ok(None);
    }
    // Newest first, so this is the nearest call before the child started.
    let nearest = calls.iter().position(|call| call.start <= child.started);
    let Some(call) = nearest.or(calls.len().checked_sub(1)).map(|i| &calls[i]) else {
        return Ok(None);
    };
    let how = match &call.script {
        Some(script) => format!("Ran {script}, which a transcript shows starting"),
        None => "Passed to another command to start".into(),
    };
    let why = if exact {
        "and printed its session ID".into()
    } else if later {
        format!(
            "at {:+} ms from call start, and a later call printed its session ID",
            child.started.saturating_sub(call.start)
        )
    } else {
        format!(
            "in {} at {:+} ms from call start, with no other possible parent session",
            call.project.as_deref().unwrap_or_default(),
            child.started.saturating_sub(call.start)
        )
    };
    Ok(Some(Claim {
        call: call.row,
        started: child.started,
        edge: LineageEdge {
            parent_session_id: call.parent.clone(),
            parent_event_index: call.index,
            child_session_id: child.id.clone(),
            relation: Relation::CrossHarnessHeadless,
            evidence_reason: format!("{how} {}, {why}", child.harness),
            confidence: match (exact, later) {
                (true, _) => 1.0,
                (_, true) => PRINTED_LATER,
                _ => INFERRED,
            },
        },
    }))
}

fn rows(tx: &Transaction<'_>, sql: &str, json: &str) -> Result<BTreeSet<i64>> {
    let mut stmt = tx.prepare_cached(sql)?;
    let rows = stmt.query_map([json], |r| r.get(0))?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

/// Sessions that started while one of these calls could have launched them.
fn children(tx: &Transaction<'_>, calls: &BTreeSet<i64>) -> Result<Vec<Child>> {
    let mut stmt = tx.prepare_cached(
        "SELECT DISTINCT s.id,s.harness,s.summary ->> 'native_id',s.source_path,s.rollout_path,
            s.started_at_ms,s.summary ->> 'cwd',s.model
         FROM json_each(?1) j CROSS JOIN invocations i ON i.rowid=j.value
         CROSS JOIN sessions s INDEXED BY by_time
            ON s.started_at_ms BETWEEN i.start_ms-?2 AND i.end_ms+?3
         WHERE s.parent_id IS NULL AND s.source_kind='local' AND s.id<>i.parent_id",
    )?;
    let json = serde_json::to_string(calls)?;
    let rows = stmt.query_map(params![json, EARLY_MS, LATE_MS], Child::read)?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

/// Match every wrapped call that `touched` sessions, new calls or newly learned
/// scripts can affect. Each child is always judged against all calls, so the
/// result does not depend on the order in which logs are indexed.
pub(crate) fn resolve(tx: &Transaction<'_>, touched: &[String]) -> Result<()> {
    // CROSS JOIN keeps SQLite from scanning all sessions or launchers first.
    let mut calls = rows(
        tx,
        "WITH fresh AS (SELECT name FROM launchers WHERE pending=1 AND name IS NOT NULL),
            learned AS (SELECT name FROM fresh
                UNION SELECT l.name FROM fresh f CROSS JOIN launchers l ON l.runs=f.name
                    WHERE l.name IS NOT NULL)
         SELECT rowid FROM invocations WHERE wrapped=1 AND pending=1
         UNION SELECT i.rowid FROM learned f CROSS JOIN launchers r ON r.runs=f.name AND r.name IS NULL
            CROSS JOIN invocations i ON i.parent_id=r.session_id AND i.event_index=r.event_index
            WHERE i.wrapped=1
         UNION SELECT i.rowid FROM json_each(?1) j JOIN invocations i ON i.child_id=j.value
            WHERE i.wrapped=1
         UNION SELECT i.rowid FROM json_each(?1) j CROSS JOIN sessions s ON s.id=j.value
            CROSS JOIN invocations i ON i.wrapped=1
                AND i.start_ms<=s.started_at_ms+5000 AND i.end_ms>=s.started_at_ms-30000
            WHERE s.parent_id IS NULL AND s.source_kind='local'
         UNION SELECT i.rowid FROM json_each(?1) j CROSS JOIN printed p ON p.session_id=j.value
            CROSS JOIN sessions s ON s.summary ->> 'native_id'=p.native_id
            CROSS JOIN printed q ON q.native_id=p.native_id
            CROSS JOIN invocations i ON i.parent_id=q.session_id AND i.wrapped=1
                AND i.start_ms<=s.started_at_ms+5000 AND i.end_ms>=s.started_at_ms-30000
            WHERE s.parent_id IS NULL AND s.source_kind='local'",
        &serde_json::to_string(touched)?,
    )?;
    tx.execute(
        "UPDATE launchers SET pending=0 WHERE pending=1 AND name IS NOT NULL",
        [],
    )?;
    if calls.is_empty() {
        return Ok(());
    }
    let mut claims = BTreeMap::new();
    for child in children(tx, &calls)? {
        let claim = owner(tx, &child)?;
        claims.insert(child.id, claim);
    }
    // A child can move between calls. Update the ones that gain or lose it too.
    calls.extend(claims.values().flatten().map(|claim| claim.call));
    calls.extend(rows(
        tx,
        "SELECT i.rowid FROM json_each(?1) j JOIN invocations i ON i.child_id=j.value
         WHERE i.wrapped=1",
        &serde_json::to_string(&claims.keys().collect::<Vec<_>>())?,
    )?);
    for child in children(tx, &calls)? {
        if let Entry::Vacant(slot) = claims.entry(child.id.clone()) {
            slot.insert(owner(tx, &child)?);
        }
    }
    // A call stores one child. Keep the best evidence, then the earliest start.
    let mut best: BTreeMap<i64, Claim> = BTreeMap::new();
    for claim in claims.into_values().flatten() {
        let replaces = best.get(&claim.call).is_none_or(|old| {
            claim.edge.confidence > old.edge.confidence
                || (claim.edge.confidence == old.edge.confidence && claim.started < old.started)
        });
        if replaces {
            best.insert(claim.call, claim);
        }
    }
    let mut update = tx.prepare_cached("UPDATE invocations SET edge=?,pending=0 WHERE rowid=?")?;
    for call in calls {
        let edge = best
            .get(&call)
            .map(|claim| serde_json::to_string(&claim.edge))
            .transpose()?;
        update.execute(params![edge, call])?;
    }
    Ok(())
}
