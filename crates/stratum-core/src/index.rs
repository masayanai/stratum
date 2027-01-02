use crate::{profiles, search::indexable, Store};
use anyhow::{ensure, Result};
use rusqlite::{params, Connection};
use std::{borrow::Cow, collections::HashMap};
use stratum_types::*;

// Preserve the original normalized event when no harness-specific raw record exists.
fn prepare(
    event: &TrajectoryEvent,
    payload: &mut Cow<'_, EventFullPayload>,
    body: &mut String,
) -> Result<(String, bool)> {
    body.clear();
    let mut clipped = false;
    let mut add = |value: &str| {
        body.push_str(value);
        body.push('\n');
        clipped |= value.len() > PREVIEW_BYTES;
    };
    match &event.kind {
        EventKind::UserPrompt { content } | EventKind::AssistantOutput { content } => add(content),
        EventKind::Reasoning {
            content, summary, ..
        } => {
            add(content);
            if let Some(text) = summary {
                add(text);
            }
        }
        EventKind::ToolCall {
            tool_name,
            arguments_preview,
            command,
            target_path,
            spawn_hint,
            ..
        } => {
            add(tool_name);
            for value in [command, target_path].into_iter().flatten() {
                add(value);
            }
            if let Some(prompt) = spawn_hint.as_ref().and_then(|hint| hint.prompt.as_ref()) {
                add(prompt);
            }
            body.push_str(payload.arguments.as_deref().unwrap_or(arguments_preview));
            if arguments_preview.len() > PREVIEW_BYTES {
                clipped = true;
                if payload.arguments.is_none() {
                    payload.to_mut().arguments = Some(arguments_preview.clone());
                }
            }
        }
        EventKind::ToolResult {
            tool_name,
            output_preview,
            output_byte_len,
            has_more,
            diff_preview,
            ..
        } => {
            add(tool_name);
            let output = payload.output.as_deref().unwrap_or(output_preview);
            body.push_str(output);
            let bytes = (*output_byte_len).max(output.len());
            let diff = payload.diff.as_ref().or(diff_preview.as_ref());
            if let Some(diff) = diff {
                body.push('\n');
                body.push_str(diff);
            }
            let diff_len = diff_preview.as_ref().map_or(0, String::len);
            clipped |= bytes != *output_byte_len
                || output_preview.len() > PREVIEW_BYTES
                || diff_len > PREVIEW_BYTES
                || (!has_more
                    && (bytes > output_preview.len()
                        || diff.is_some_and(|full| full.len() > diff_len)));
            if output_preview.len() > PREVIEW_BYTES && payload.output.is_none() {
                payload.to_mut().output = Some(output_preview.clone());
            }
            if diff_len > PREVIEW_BYTES && payload.diff.is_none() {
                payload.to_mut().diff.clone_from(diff_preview);
            }
        }
        EventKind::SubagentSpawn { link } => add(&link.evidence_reason),
        EventKind::SystemOrState { label, detail } => {
            add(label);
            add(detail);
        }
    }
    if !clipped {
        return Ok((serde_json::to_string(event)?, false));
    }
    if payload.raw.is_none() && !matches!(event.kind, EventKind::ToolResult { .. }) {
        payload.to_mut().raw = Some(serde_json::to_value(event)?);
    }
    let mut preview = event.clone();
    match &mut preview.kind {
        EventKind::UserPrompt { content } | EventKind::AssistantOutput { content } => clip(content),
        EventKind::Reasoning {
            content, summary, ..
        } => {
            clip(content);
            if let Some(text) = summary {
                clip(text);
            }
        }
        EventKind::ToolCall {
            tool_name,
            arguments_preview,
            command,
            target_path,
            spawn_hint,
            ..
        } => {
            clip(tool_name);
            clip(arguments_preview);
            for text in [command, target_path].into_iter().flatten() {
                clip(text);
            }
            if let Some(prompt) = spawn_hint.as_mut().and_then(|hint| hint.prompt.as_mut()) {
                clip(prompt);
            }
        }
        EventKind::ToolResult {
            tool_name,
            output_preview,
            output_byte_len,
            has_more,
            diff_preview,
            ..
        } => {
            clip(tool_name);
            *output_byte_len =
                (*output_byte_len).max(payload.output.as_ref().unwrap_or(output_preview).len());
            clip(output_preview);
            *has_more |= *output_byte_len > output_preview.len();
            if let Some(diff) = diff_preview {
                clip(diff);
            }
            *has_more |= payload
                .diff
                .as_ref()
                .is_some_and(|full| full.len() > diff_preview.as_ref().map_or(0, String::len));
        }
        EventKind::SubagentSpawn { link } => clip(&mut link.evidence_reason),
        EventKind::SystemOrState { label, detail } => {
            clip(label);
            clip(detail);
        }
    }
    Ok((serde_json::to_string(&preview)?, true))
}

pub(crate) fn write(tx: &Connection, session: &ParsedSession, append: bool) -> Result<()> {
    let id = &session.summary.id;
    ensure!(!id.is_empty(), "empty session ID");
    if !append {
        tx.prepare_cached("DELETE FROM sessions WHERE id=?1")?
            .execute([id])?;
    }
    let mut summary = session.summary.clone();
    clip(&mut summary.title);
    let pk: i64 = tx
        .prepare_cached(
            "INSERT INTO sessions(id,summary) VALUES (?1,?2)
         ON CONFLICT(id) DO UPDATE SET summary=excluded.summary RETURNING pk",
        )?
        .query_row(params![id, serde_json::to_string(&summary)?], |row| {
            row.get(0)
        })?;
    write_contents(tx, session, &summary, pk, append)
}

// The legacy importer has already updated exactly one existing owner by pk.
// Share preview, FTS, payload, analytics and lineage indexing without upserting it.
pub(super) fn write_contents(
    tx: &Connection,
    session: &ParsedSession,
    summary: &SessionSummary,
    pk: i64,
    append: bool,
) -> Result<()> {
    let id = &summary.id;
    let mut search = tx.prepare_cached(
        "INSERT OR REPLACE INTO search(rowid,body,session_id,event_index) VALUES (?1,?2,?3,?4)",
    )?;
    let metadata = [
        id.as_str(),
        &session.summary.title,
        summary.cwd.as_deref().unwrap_or_default(),
        summary.model.as_deref().unwrap_or_default(),
        summary.dataset_name.as_deref().unwrap_or_default(),
    ]
    .join("\n");
    search.execute(params![-pk, indexable(&metadata), id, 0])?;

    let mut payloads = HashMap::new();
    for payload in &session.payloads {
        ensure!(
            &payload.session_id == id,
            "payload belongs to a different session"
        );
        ensure!(
            payloads.insert(payload.event_index, payload).is_none(),
            "duplicate payload"
        );
    }
    let mut insert =
        tx.prepare_cached("INSERT INTO events(session_id,event_index,preview) VALUES (?1,?2,?3)")?;
    let mut insert_payload =
        tx.prepare_cached("INSERT INTO payloads(event_pk,payload) VALUES (?1,?2)")?;
    // Reuse scratch space across large tool results in the same trajectory.
    let mut body = String::new();
    let mut encoded = Vec::new();
    // Most adapters supply the final previews in order. Reuse them directly.
    // Appends and clipped events must be analyzed as they appear in the index.
    let mut reload = append || !session.events.is_sorted_by_key(|event| event.index);
    let mut unstarted = 0;
    for event in &session.events {
        let mut payload = payloads
            .remove(&event.index)
            .map(Cow::Borrowed)
            .unwrap_or_else(|| {
                Cow::Owned(EventFullPayload {
                    session_id: id.clone(),
                    event_index: event.index,
                    ..Default::default()
                })
            });
        let (preview, clipped) = prepare(event, &mut payload, &mut body)?;
        reload |= clipped;
        unstarted += u32::from(crate::lineage::record(tx, summary, event, &payload)?);
        let key = insert.insert(params![id, event.index, preview])?;
        if payload.raw.is_some()
            || payload.output.is_some()
            || payload.arguments.is_some()
            || payload.diff.is_some()
        {
            encoded.clear();
            // Raw harness records commonly repeat the full output. Reserve room
            // for both copies and field names to avoid multi-MiB reallocations.
            if let Some(output) = &payload.output {
                let copies = if payload.raw.is_some() { 2 } else { 1 };
                encoded.reserve(output.len() * copies + 512);
            }
            serde_json::to_writer(&mut encoded, &payload)?;
            insert_payload.execute(params![key, std::str::from_utf8(&encoded)?])?;
        }
        search.execute(params![key, indexable(&body), id, event.index])?;
    }
    drop((body, encoded));
    ensure!(payloads.is_empty(), "payload without matching event");
    let mut summary = Cow::Borrowed(summary);
    if unstarted > 0 {
        // Appends resume from the stored count, so correct it there too.
        let count = &mut summary.to_mut().subagent_count;
        *count = count.saturating_sub(unstarted);
        tx.execute(
            "UPDATE sessions SET summary=? WHERE pk=?",
            params![serde_json::to_string(&summary)?, pk],
        )?;
    }
    let stored;
    let previews = if reload {
        stored = profiles::events(tx, id)?;
        &stored
    } else {
        &session.events
    };
    profiles::write(tx, pk, &summary, previews)?;
    let spawns = session.events.iter().filter_map(|event| match &event.kind {
        EventKind::SubagentSpawn { link } => Some(link),
        _ => None,
    });
    for edge in spawns.chain(&session.edges) {
        tx.execute(
            "INSERT OR REPLACE INTO edges(owner,parent_id,child_id,edge) VALUES (?1,?2,?3,?4)",
            params![
                id,
                edge.parent_session_id,
                edge.child_session_id,
                serde_json::to_string(edge)?
            ],
        )?;
    }
    Ok(())
}

impl Store {
    /// Atomically replace entire sessions, including stale events and FTS entries.
    pub fn upsert_sessions(&mut self, sessions: &[ParsedSession]) -> Result<()> {
        let tx = self.db.transaction()?;
        for session in sessions {
            write(&tx, session, false)?;
        }
        let ids = sessions
            .iter()
            .filter(|s| s.summary.source_kind == SourceKind::Local)
            .map(|s| s.summary.id.clone())
            .collect::<Vec<_>>();
        crate::lineage::resolve(&tx, &ids)?;
        tx.commit()?;
        Ok(())
    }
}
