//! One-time cleanup of HF imports predating pre-index redaction.
use crate::{index, query, supported_version};
use anyhow::{ensure, Context, Result};
use rusqlite::{params, Connection, OptionalExtension, Transaction, TransactionBehavior};
use stratum_adapters::redact;
use stratum_types::{EventKind, HarnessKind, ParsedSession, SessionSummary, SourceKind};

/// Stream summaries in the schema transaction. Reserve *every* destination
/// before modifying a session, including identities that will not change.
pub(super) fn preflight(tx: &Transaction<'_>) -> Result<()> {
    let mut select = tx.prepare(
        "SELECT pk,id,summary FROM sessions WHERE harness='hf_dataset' AND source_kind='imported'",
    )?;
    let mut reserve =
        tx.prepare("INSERT INTO hf_redactions(session_pk,old_id,new_id) VALUES (?,?,?)")?;
    let mut rows = select.query([])?;
    while let Some(row) = rows.next()? {
        let pk: i64 = row.get(0)?;
        let old: String = row.get(1)?;
        let mut session = ParsedSession::new(query::decode(row, 2)?);
        ensure!(
            session.summary.id == old,
            "Inconsistent legacy HF session identity"
        );
        redact::parsed_session(&mut session)?;
        reserve
            .execute(params![pk, old, session.summary.id])
            .context("Cannot reserve legacy HF session IDs. Check for duplicate destinations")?;
    }
    ensure!(
        !tx.prepare(
            "SELECT 1 FROM hf_redactions r JOIN sessions s ON s.id=r.new_id WHERE s.pk<>r.session_pk"
        )?.exists([])?,
        "A legacy HF destination belongs to another session"
    );
    Ok(())
}

fn pending(db: &Connection) -> Result<bool> {
    Ok(db.prepare("SELECT 1 FROM hf_redactions")?.exists([])?)
}

pub(super) fn require_clean(db: &Connection) -> Result<()> {
    supported_version(db)?;
    // An index at this fork's old v5 or v6 lacks the queue and trigram search, so
    // its number says nothing. An older build could also still write to it. The
    // writer adds everything in one transaction.
    ensure!(
        db.prepare("SELECT 1 FROM sqlite_schema WHERE name='hf_redactions'")?
            .exists([])?,
        "Open this index for writing once to upgrade it before reading"
    );
    ensure!(
        !pending(db)?,
        "Legacy HF cleanup must finish before reading this index"
    );
    Ok(())
}

pub(super) fn resume(db: &mut Connection) -> Result<()> {
    while pending(db)? {
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        supported_version(&tx)?;
        // Keep only keys for a small batch and one fully loaded trajectory.
        let batch = tx
            .prepare(
                "SELECT session_pk,old_id,new_id FROM hf_redactions ORDER BY session_pk LIMIT 16",
            )?
            .query_map([], |r| r.try_into())?
            .collect::<rusqlite::Result<Vec<(i64, String, String)>>>()?;
        for (pk, old, new) in batch {
            rewrite(&tx, pk, &old, &new)?;
            ensure!(
                tx.execute("DELETE FROM hf_redactions WHERE session_pk=?", [pk])? == 1,
                "Could not record legacy HF cleanup progress"
            );
        }
        tx.commit()?;
    }
    Ok(())
}

// Resolve against the original key before redaction can turn it into a
// generic mask. Previously processed sessions have already updated incoming
// references, so the remaining queue suffices even after an interruption.
fn remap_links(db: &Connection, session: &mut ParsedSession) -> Result<()> {
    let mut lookup = db.prepare_cached("SELECT new_id FROM hf_redactions WHERE old_id=?")?;
    let mut remap = |id: &mut String| -> Result<()> {
        if let Some(new) = lookup.query_row([&*id], |r| r.get(0)).optional()? {
            *id = new;
        }
        Ok(())
    };
    if let Some(parent) = &mut session.summary.parent_session_id {
        remap(parent)?;
    }
    let spawns = session
        .events
        .iter_mut()
        .filter_map(|event| match &mut event.kind {
            EventKind::SubagentSpawn { link } => Some(link),
            _ => None,
        });
    for edge in spawns.chain(&mut session.edges) {
        remap(&mut edge.parent_session_id)?;
        remap(&mut edge.child_session_id)?;
    }
    // A clipped spawn also has a normalized copy in the lazy payload.
    for raw in session.payloads.iter_mut().filter_map(|p| p.raw.as_mut()) {
        if raw["kind"] == "subagent_spawn" {
            for path in ["/link/parent_session_id", "/link/child_session_id"] {
                if let Some(serde_json::Value::String(id)) = raw.pointer_mut(path) {
                    remap(id)?;
                }
            }
        }
    }
    Ok(())
}

fn rewrite(tx: &Transaction<'_>, pk: i64, old: &str, new: &str) -> Result<()> {
    let summary: SessionSummary = tx.query_row(
        "SELECT summary FROM sessions WHERE pk=? AND id=?",
        params![pk, old],
        |row| query::decode(row, 0),
    )?;
    ensure!(
        summary.id == old
            && summary.harness == HarnessKind::HfDataset
            && summary.source_kind == SourceKind::Imported,
        "Legacy HF session owner changed during cleanup"
    );
    let mut session = query::load_session(tx, summary)?;
    remap_links(tx, &mut session)?;
    redact::parsed_session(&mut session)?;
    ensure!(
        session.summary.id == new,
        "Legacy HF destination changed during cleanup"
    );

    // Preserve the session pk. Event deletion cascades to payloads and FTS.
    // UPDATE (never REPLACE) also rejects a new owner arriving after preflight.
    tx.execute("DELETE FROM events WHERE session_id=?", [old])?;
    tx.execute("DELETE FROM edges WHERE owner=?", [old])?;
    if old != new {
        incoming(tx, old, new)?;
    }
    let mut summary = session.summary.clone();
    stratum_types::clip(&mut summary.title);
    ensure!(
        tx.execute(
            "UPDATE sessions SET id=?,summary=? WHERE pk=? AND id=?",
            params![new, serde_json::to_string(&summary)?, pk, old],
        )? == 1,
        "Missing legacy HF owner"
    );
    index::write_contents(tx, &session, &summary, pk, false)
}

// Other sessions can own a link to this session. Update both the indexed
// endpoints and the serialized links, including spawn previews. HF imports
// never generate invocations themselves, but can be referenced by one.
fn incoming(tx: &Transaction<'_>, old: &str, new: &str) -> Result<()> {
    tx.execute(
        "UPDATE sessions SET summary=json_set(summary,'$.parent_session_id',?2) WHERE parent_id=?1",
        [old, new],
    )?;
    tx.execute(
        "UPDATE invocations SET edge=json_set(edge,'$.child_session_id',?2) WHERE child_id=?1",
        [old, new],
    )?;
    for end in ["parent", "child"] {
        let spawns = format!(
            "SELECT pk FROM events WHERE session_id IN (SELECT owner FROM edges WHERE {end}_id=?1)
               AND preview ->> '$.link.{end}_session_id'=?1"
        );
        tx.prepare_cached(&format!(
            "UPDATE payloads SET payload=json_set(payload,'$.raw.link.{end}_session_id',?2)
             WHERE event_pk IN ({spawns}) AND payload ->> '$.raw.link.{end}_session_id'=?1"
        ))?
        .execute([old, new])?;
        tx.prepare_cached(&format!(
            "UPDATE events SET preview=json_set(preview,'$.link.{end}_session_id',?2)
             WHERE pk IN ({spawns})"
        ))?
        .execute([old, new])?;
        tx.prepare_cached(&format!(
            "UPDATE edges SET {end}_id=?2,edge=json_set(edge,'$.{end}_session_id',?2)
             WHERE {end}_id=?1"
        ))?
        .execute([old, new])?;
    }
    Ok(())
}
