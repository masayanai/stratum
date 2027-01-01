use crate::{index, lineage, Store};
use anyhow::{ensure, Result};
use rusqlite::{params, Connection, OptionalExtension};
use std::{
    borrow::BorrowMut,
    collections::{HashMap, VecDeque},
    fs,
    path::{Path, PathBuf},
    sync::{Mutex, MutexGuard},
    thread,
    time::{Duration, Instant, UNIX_EPOCH},
};
use stratum_types::{
    DatabaseCursor, DatabaseReader, EventKind, HarnessAdapter, HarnessKind, ParseBatch,
    SessionSummary, SyncReport, TooLarge,
};

pub(crate) fn database_changed(path: &Path, modified_ns: i64) -> bool {
    Stamp::read(path).is_ok_and(|stamp| stamp.modified_ns != modified_ns)
}

#[derive(PartialEq)]
struct Stamp {
    modified_ns: i64,
    size: u64,
    file_id: i64,
}

impl Stamp {
    fn read(path: &Path) -> Result<Self> {
        let name = path
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .to_ascii_lowercase();
        ensure!(
            !matches!(
                name.as_str(),
                "auth.json" | ".credentials.yaml" | "service.json" | ".env"
            ) && !name.starts_with(".env."),
            "refusing credential file"
        );
        let meta = fs::symlink_metadata(path)?;
        ensure!(meta.is_file(), "expected a regular session file");
        #[cfg(unix)]
        let file_id = std::os::unix::fs::MetadataExt::ino(&meta) as i64;
        #[cfg(windows)]
        let file_id = crate::windows_id(path)?.1 as i64;
        #[cfg(not(any(unix, windows)))]
        let file_id = 0;
        let mut modified = meta.modified()?;
        // SQLite writers may only update the companion WAL between checkpoints.
        if name.ends_with(".db") || name.ends_with(".sqlite") {
            let mut wal = path.as_os_str().to_owned();
            wal.push("-wal");
            if let Ok(wal) = fs::symlink_metadata(wal) {
                modified = modified.max(wal.modified()?);
            }
        }
        Ok(Self {
            modified_ns: modified.duration_since(UNIX_EPOCH)?.as_nanos().try_into()?,
            size: meta.len(),
            file_id,
        })
    }
}

// Prior summaries contain counts, but no turn or pending tool names.
// Restore that context from the index without rereading the log.
fn restore_context(
    tx: &Connection,
    session: &mut stratum_types::ParsedSession,
    previous: &[SessionSummary],
) -> Result<()> {
    let id = &session.summary.id;
    // Resolving a child can correct the parent's count while its append is parsed.
    if let Some(planned) = previous.iter().find(|s| s.id == *id) {
        let stored: Option<u32> = tx
            .query_row(
                "SELECT subagent_count FROM sessions WHERE id=?",
                [id],
                |r| r.get(0),
            )
            .optional()?;
        let count = &mut session.summary.subagent_count;
        *count = (*count + stored.unwrap_or(planned.subagent_count))
            .saturating_sub(planned.subagent_count);
    }
    let prior_turn: u32 = tx
        .query_row(
            "SELECT preview ->> 'turn_index' FROM events
         WHERE session_id=? ORDER BY event_index DESC LIMIT 1",
            [id],
            |r| r.get(0),
        )
        .optional()?
        .unwrap_or(0);
    for event in &mut session.events {
        event.turn_index += prior_turn;
        let EventKind::ToolResult {
            tool_name, call_id, ..
        } = &mut event.kind
        else {
            continue;
        };
        if tool_name != "tool" || call_id.is_empty() {
            continue;
        }
        if let Some(name) = tx
            .query_row(
                "SELECT preview ->> 'tool_name' FROM events
             WHERE session_id=? AND preview ->> 'kind'='tool_call'
             AND preview ->> 'call_id'=? ORDER BY event_index DESC LIMIT 1",
                params![id, call_id.as_str()],
                |r| r.get(0),
            )
            .optional()?
        {
            *tool_name = name;
        }
    }
    Ok(())
}

const MAX_WORKERS: usize = 8;
const MAX_FILES: usize = 64;
const MAX_EVENTS: usize = 5000;
const MAX_INPUT_BYTES: u64 = 16 * 1024 * 1024;
pub(crate) const WRITE_BUDGET: Duration = Duration::from_millis(30);

fn cursor(db: &Connection, source: &str) -> Result<Option<(Stamp, u64)>> {
    Ok(db
        .prepare_cached("SELECT modified_ns,size,file_id,next_offset FROM sources WHERE path=?")?
        .query_row([source], |row| {
            Ok((
                Stamp {
                    modified_ns: row.get(0)?,
                    size: row.get(1)?,
                    file_id: row.get(2)?,
                },
                row.get(3)?,
            ))
        })
        .optional()?)
}

// A plan owns the cursor snapshot. No connection or mutex guard crosses into parse.
struct Plan {
    source: String,
    stamp: Stamp,
    old: Option<(Stamp, u64)>,
    offset: u64,
    previous: Vec<SessionSummary>,
    database: Option<DatabaseReader>,
}

impl Plan {
    fn new(
        db: &Connection,
        path: &Path,
        stamp: Stamp,
        adapter: &dyn HarnessAdapter,
        force: bool,
    ) -> Result<Option<Self>> {
        let source = path
            .to_str()
            .ok_or_else(|| anyhow::anyhow!("non-UTF8 session path"))?;
        let old = cursor(db, source)?;
        let mut offset = 0;
        if let Some((prior, cursor)) = old.as_ref().filter(|_| !force) {
            if stamp == *prior {
                return Ok(None);
            }
            if adapter.supports_append()
                && stamp.file_id != 0
                && stamp.file_id == prior.file_id
                && stamp.size > prior.size
                && stamp.modified_ns >= prior.modified_ns
            {
                offset = *cursor;
            }
        }
        let mut previous = Vec::new();
        if offset != 0 {
            let mut stmt = db.prepare_cached("SELECT summary FROM sessions WHERE source_path=?")?;
            let mut rows = stmt.query([source])?;
            while let Some(row) = rows.next()? {
                previous.push(serde_json::from_str(row.get_ref(0)?.as_str()?)?);
            }
        }
        Ok(Some(Self {
            source: source.into(),
            stamp,
            old,
            offset,
            previous,
            database: adapter.database_reader(path),
        }))
    }

    fn parse(&self, adapter: &dyn HarnessAdapter) -> Result<ParseBatch> {
        let path = Path::new(&self.source);
        let mut batch = adapter.parse(path, self.offset, &self.previous)?;
        ensure!(
            batch.next_offset >= self.offset && batch.next_offset <= self.stamp.size,
            "invalid parser offset"
        );
        ensure!(
            self.stamp == Stamp::read(path)?,
            "source changed during parse, retry on next sync"
        );
        for session in &mut batch.sessions {
            ensure!(
                session.summary.harness == adapter.harness(),
                "unexpected harness"
            );
            session.summary.source_path.clone_from(&self.source);
        }
        Ok(batch)
    }

    fn check_source(&self) -> Result<()> {
        ensure!(
            Stamp::read(Path::new(&self.source))? == self.stamp,
            "source changed before commit, retry on next sync"
        );
        // Codex restores a log to continue it. What the compressed form holds is older.
        if let Some(plain) = self.source.strip_suffix(".zst") {
            ensure!(
                !std::fs::symlink_metadata(plain).is_ok_and(|file| file.is_file()),
                "uncompressed log appeared, retry on next sync"
            );
        }
        Ok(())
    }

    fn write(&self, db: &Connection, batch: ParseBatch) -> Result<Option<Vec<String>>> {
        self.check_source()?;
        // The watcher or another scan may have advanced the cursor during parsing.
        let current = cursor(db, &self.source)?;
        if current != self.old {
            if current
                .as_ref()
                .is_some_and(|(stamp, _)| stamp == &self.stamp)
            {
                return Ok(None);
            }
            anyhow::bail!("cursor changed during parse, retry on next sync");
        }
        if self.offset == 0 {
            db.prepare_cached("DELETE FROM sessions WHERE source_path=?")?
                .execute([&self.source])?;
            // Codex replaces a log by its compressed form, and back to continue it. The
            // session moves along by its ID. Forget the cursor of the other form, or it
            // could apply to a later file at that path.
            let other = match self.source.strip_suffix(".zst") {
                Some(plain) => plain.to_owned(),
                None => format!("{}.zst", self.source),
            };
            db.prepare_cached("DELETE FROM sources WHERE path=?")?
                .execute([other])?;
        }
        let mut ids = Vec::new();
        for mut session in batch.sessions {
            if self.offset != 0
                && matches!(
                    session.summary.harness,
                    HarnessKind::Codex
                        | HarnessKind::ClaudeCode
                        | HarnessKind::Pi
                        | HarnessKind::Grok
                )
            {
                restore_context(db, &mut session, &self.previous)?;
            }
            index::write(db, &session, self.offset != 0)?;
            ids.push(session.summary.id);
        }
        self.save_stamp(db, batch.next_offset)?;
        Ok(Some(ids))
    }

    fn save_stamp(&self, db: &Connection, next_offset: u64) -> Result<()> {
        db.prepare_cached(
            "INSERT OR REPLACE INTO sources(path,modified_ns,size,file_id,next_offset)
             VALUES(?,?,?,?,?)",
        )?
        .execute(params![
            self.source,
            self.stamp.modified_ns,
            self.stamp.size,
            self.stamp.file_id,
            next_offset
        ])?;
        Ok(())
    }

    fn sync_database(
        &self,
        writer: &Mutex<impl BorrowMut<Store>>,
        harness: HarnessKind,
        read: DatabaseReader,
        force: bool,
        updated: &mut impl FnMut(String),
    ) -> Result<Option<Vec<String>>> {
        let serial = (*lock_writer(writer)?).borrow_mut().database_sync.clone();
        let _snapshot = lock_writer(&serial)?;
        let mut known = HashMap::new();
        let mut indexed = Vec::new();
        {
            let mut guard = lock_writer(writer)?;
            let db = &(*guard).borrow_mut().db;
            if cursor(db, &self.source)? != self.old {
                return Ok(None); // Another scan won. Its start stamp governs retries.
            }
            let reuse = !force
                && self
                    .old
                    .as_ref()
                    .is_none_or(|(old, _)| old.file_id == self.stamp.file_id);
            let mut stmt = db.prepare_cached(
                "SELECT s.id,c.updated_ms,c.fingerprint FROM sessions s
                 LEFT JOIN database_cursors c ON c.session_pk=s.pk WHERE s.source_path=?",
            )?;
            let mut rows = stmt.query([&self.source])?;
            while let Some(row) = rows.next()? {
                let id: String = row.get(0)?;
                if reuse {
                    if let Some(updated_ms) = row.get(1)? {
                        known.insert(
                            id.clone(),
                            DatabaseCursor {
                                updated_ms,
                                fingerprint: row.get(2)?,
                            },
                        );
                    }
                }
                indexed.push(id);
            }
        }

        let mut ids = Vec::new();
        let path = Path::new(&self.source);
        let live = read(path, &known, &mut |mut session, revision| {
            ensure!(session.summary.harness == harness, "unexpected harness");
            session.summary.source_path.clone_from(&self.source);
            let id = &session.summary.id;
            {
                let mut guard = lock_writer(writer)?;
                let tx = (*guard).borrow_mut().db.transaction()?;
                index::write(&tx, &session, false)?;
                tx.execute(
                    "INSERT INTO database_cursors(session_pk,updated_ms,fingerprint)
                     SELECT pk,?,? FROM sessions WHERE id=?",
                    params![revision.updated_ms, revision.fingerprint, id],
                )?;
                lineage::resolve(&tx, std::slice::from_ref(id))?;
                tx.commit()?;
            }
            updated(id.clone());
            ids.push(session.summary.id);
            Ok(())
        })?;

        // Reconcile only after a complete read. A WAL writer can advance at any
        // time: record the *start* stamp so the next scan picks up later commits.
        ensure!(
            Stamp::read(path)?.file_id == self.stamp.file_id,
            "database replaced during sync"
        );
        let mut guard = lock_writer(writer)?;
        let tx = (*guard).borrow_mut().db.transaction()?;
        for id in indexed {
            if !live.contains(&id) {
                tx.prepare_cached("DELETE FROM sessions WHERE id=? AND source_path=?")?
                    .execute(params![id, self.source])?;
            }
        }
        self.save_stamp(&tx, 0)?;
        tx.commit()?;
        Ok(Some(ids))
    }
}

impl Store {
    /// None means skipped. Some contains the session IDs committed for this source.
    pub fn sync_file(
        &mut self,
        adapter: &dyn HarnessAdapter,
        path: &Path,
        force: bool,
    ) -> Result<Option<Vec<String>>> {
        let Some(plan) = Plan::new(&self.db, path, Stamp::read(path)?, adapter, force)? else {
            return Ok(None);
        };
        if let Some(read) = plan.database {
            return plan.sync_database(
                &Mutex::new(self),
                adapter.harness(),
                read,
                force,
                &mut |_| {},
            );
        }
        let batch = plan.parse(adapter)?;
        let tx = self.db.transaction()?;
        let ids = plan.write(&tx, batch)?;
        if let Some(ids) = &ids {
            lineage::resolve(&tx, ids)?;
            plan.check_source()?;
        }
        tx.commit()?;
        Ok(ids)
    }

    pub fn discover_and_sync(
        &mut self,
        adapters: &[Box<dyn HarnessAdapter>],
        force: bool,
        updated: impl FnMut(String),
    ) -> SyncReport {
        scan(&Mutex::new(self), adapters, force, updated)
    }
}

pub fn discover_and_sync(
    writer: &Mutex<Store>,
    adapters: &[Box<dyn HarnessAdapter>],
    force: bool,
    updated: impl FnMut(String),
) -> SyncReport {
    scan(writer, adapters, force, updated)
}

fn scan(
    writer: &Mutex<impl BorrowMut<Store>>,
    adapters: &[Box<dyn HarnessAdapter>],
    force: bool,
    mut updated: impl FnMut(String),
) -> SyncReport {
    let mut report = SyncReport::default();
    for adapter in adapters {
        let result = adapter.discover().and_then(|paths| {
            sync_paths(
                writer,
                adapter.as_ref(),
                paths,
                force,
                &mut report,
                &mut updated,
            )
        });
        if let Err(err) = result {
            report
                .errors
                .push(format!("{:?}: {err}", adapter.harness()));
        }
    }
    // Finish legacy profiles without blocking the watcher across batches.
    // A session replaced during discovery already has a fresh profile.
    if let Err(err) = backfill_profiles(writer) {
        report.errors.push(format!("backfilling analytics: {err}"));
    }
    report
}

fn backfill_profiles(writer: &Mutex<impl BorrowMut<Store>>) -> Result<()> {
    loop {
        let mut guard = lock_writer(writer)?;
        let tx = (*guard).borrow_mut().db.transaction()?;
        if !crate::profiles::backfill(&tx)? {
            return Ok(());
        }
        tx.commit()?;
    }
}

// Keep discovery order deterministic for overlapping session IDs.
fn parse_group<'a>(
    adapter: &dyn HarnessAdapter,
    group: &'a [Plan],
    workers: usize,
) -> Vec<(&'a Plan, Result<ParseBatch>)> {
    let parse = |chunk: &'a [Plan]| {
        chunk
            .iter()
            .map(|plan| (plan, plan.parse(adapter)))
            .collect::<Vec<_>>()
    };
    if group.len() == 1 || workers == 1 {
        return parse(group);
    }
    thread::scope(|scope| {
        let handles: Vec<_> = group
            .chunks(group.len().div_ceil(workers))
            .map(|chunk| scope.spawn(move || parse(chunk)))
            .collect();
        handles
            .into_iter()
            .flat_map(|handle| handle.join().unwrap())
            .collect()
    })
}

fn lock_writer<S>(writer: &Mutex<S>) -> Result<MutexGuard<'_, S>> {
    writer
        .lock()
        .map_err(|_| anyhow::anyhow!("index lock poisoned"))
}

pub(crate) fn sync_paths(
    writer: &Mutex<impl BorrowMut<Store>>,
    adapter: &dyn HarnessAdapter,
    paths: Vec<PathBuf>,
    force: bool,
    report: &mut SyncReport,
    updated: &mut impl FnMut(String),
) -> Result<()> {
    report.scanned += paths.len() as u32;
    let workers = thread::available_parallelism()
        .map_or(1, usize::from)
        .min(MAX_WORKERS);
    // Bound the previous summaries retained for append scans as well as parsed files.
    for paths in paths.chunks(MAX_FILES) {
        let mut plans = Vec::with_capacity(paths.len());
        let stamps: Vec<_> = paths.iter().map(|p| Stamp::read(p)).collect();
        let mut guard = lock_writer(writer)?;
        let db = &(*guard).borrow_mut().db;
        for (path, stamp) in paths.iter().zip(stamps) {
            match stamp.and_then(|stamp| Plan::new(db, path, stamp, adapter, force)) {
                Ok(Some(plan)) => plans.push(plan),
                Ok(None) => report.skipped += 1,
                Err(err) => report.errors.push(format!("{}: {err}", path.display())),
            }
        }
        drop(guard);

        let mut remaining = plans.as_slice();
        while !remaining.is_empty() {
            if let Some(read) = remaining[0].database {
                let plan = &remaining[0];
                match plan.sync_database(writer, adapter.harness(), read, force, updated) {
                    Ok(Some(_)) => report.updated += 1,
                    Ok(None) => report.skipped += 1,
                    Err(err) => report.errors.push(format!("{}: {err}", plan.source)),
                }
                remaining = &remaining[1..];
                continue;
            }
            let (group, rest) = remaining.split_at(wave_len(remaining));
            sync_group(writer, adapter, group, workers, report, updated)?;
            remaining = rest;
        }
    }
    Ok(())
}

// Size on disk is not a bound on decoded bytes. Give compressed streams and
// oversized snapshots their own wave and commit it before starting more work.
fn wave_len(plans: &[Plan]) -> usize {
    let mut bytes = 0_u64;
    for (i, plan) in plans.iter().enumerate() {
        if plan.database.is_some() {
            return i;
        }
        let ext = Path::new(&plan.source).extension().and_then(|s| s.to_str());
        bytes = bytes.saturating_add(plan.stamp.size.saturating_sub(plan.offset));
        if matches!(ext, Some("zstd" | "zst" | "gz")) || bytes > MAX_INPUT_BYTES {
            return i.max(1);
        }
    }
    plans.len()
}

/// Notes a file that could not be indexed. The sync goes on with the others.
fn failed(report: &mut SyncReport, source: &str, err: &anyhow::Error) {
    report.too_large += u32::from(err.is::<TooLarge>());
    report.errors.push(format!("{source}: {err}"));
}

fn sync_group(
    writer: &Mutex<impl BorrowMut<Store>>,
    adapter: &dyn HarnessAdapter,
    group: &[Plan],
    workers: usize,
    report: &mut SyncReport,
    updated: &mut impl FnMut(String),
) -> Result<()> {
    let mut ready = VecDeque::new();
    for (plan, result) in parse_group(adapter, group, workers) {
        match result {
            Ok(batch) => {
                let count = batch.sessions.iter().map(|s| s.events.len()).sum::<usize>();
                ready.push_back((plan, batch, count));
            }
            Err(err) => failed(report, &plan.source, &err),
        }
    }
    while !ready.is_empty() {
        let mut guard = lock_writer(writer)?;
        let start = Instant::now();
        let mut tx = (*guard).borrow_mut().db.transaction()?;
        let mut ids = Vec::new();
        let mut written = Vec::new();
        let mut events = 0;
        while let Some((_, _, count)) = ready.front() {
            // Never split one file from its cursor, even for oversized snapshots.
            if !written.is_empty()
                && (events + count > MAX_EVENTS || start.elapsed() >= WRITE_BUDGET)
            {
                break;
            }
            let (plan, batch, count) = ready.pop_front().unwrap();
            let save = tx.savepoint()?;
            match plan.write(&save, batch) {
                Ok(Some(changed)) => {
                    save.commit()?;
                    events += count;
                    written.push((plan, count));
                    ids.extend(changed);
                }
                Ok(None) => report.skipped += 1,
                Err(err) => report.errors.push(format!("{}: {err}", plan.source)),
            }
        }
        lineage::resolve(&tx, &ids)?;
        // Earlier files can change while later files or lineage are written.
        // Roll back and reparse the survivors outside the lock in discovery order.
        if let Some((index, err)) = written
            .iter()
            .enumerate()
            .find_map(|(i, (plan, _))| plan.check_source().err().map(|err| (i, err)))
        {
            tx.rollback()?;
            drop(guard);
            let (stale, _) = written.remove(index);
            report.errors.push(format!("{}: {err}", stale.source));
            for (plan, count) in written.into_iter().rev() {
                match plan.parse(adapter) {
                    Ok(batch) => ready.push_front((plan, batch, count)),
                    Err(err) => failed(report, &plan.source, &err),
                }
            }
            continue;
        }
        tx.commit()?;
        drop(guard);
        report.updated += written.len() as u32;
        ids.into_iter().for_each(&mut *updated);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::borrow::Borrow;
    use stratum_adapters::codex::Codex;

    #[test]
    fn commits_each_compressed_or_oversized_snapshot_before_parsing_another() -> Result<()> {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use stratum_types::ParsedSession;

        struct Probe(AtomicUsize);

        impl HarnessAdapter for Probe {
            fn harness(&self) -> HarnessKind {
                HarnessKind::DeepseekHarness
            }
            fn discover(&self) -> Result<Vec<PathBuf>> {
                unreachable!()
            }
            fn parse(&self, path: &Path, _: u64, _: &[SessionSummary]) -> Result<ParseBatch> {
                // Counting until notification catches both parallel parsing and
                // a serial parser accumulating results in an unbounded queue.
                assert_eq!(self.0.fetch_add(1, Ordering::SeqCst), 0);
                let id = path.file_name().unwrap().to_string_lossy();
                Ok(ParseBatch {
                    sessions: vec![ParsedSession::new(SessionSummary::new(
                        self.harness(),
                        id,
                        "",
                    ))],
                    next_offset: 0,
                })
            }
        }

        let dir = tempfile::tempdir()?;
        let paths =
            ["a.jsonl", "b.zstd", "c.zstd", "d.jsonl", "e.jsonl"].map(|name| dir.path().join(name));
        for path in &paths {
            fs::write(path, b"x")?;
        }
        fs::File::create(&paths[3])?.set_len(MAX_INPUT_BYTES + 1)?;
        let writer = Mutex::new(Store::open(":memory:")?);
        let probe = Probe(AtomicUsize::new(0));
        let mut report = SyncReport::default();
        sync_paths(
            &writer,
            &probe,
            paths.to_vec(),
            false,
            &mut report,
            &mut |_| {
                assert_eq!(probe.0.fetch_sub(1, Ordering::SeqCst), 1);
            },
        )?;
        assert!(report.errors.is_empty(), "{:?}", report.errors);
        assert_eq!(report.updated as usize, paths.len());
        assert_eq!(probe.0.load(Ordering::SeqCst), 0);
        Ok(())
    }

    // The first borrow snapshots cursors. The second opens the write transaction
    // after every parser has returned, independent of worker scheduling.
    struct ChangeBeforeWrite {
        store: Store,
        borrows: usize,
        root: PathBuf,
    }

    impl Borrow<Store> for ChangeBeforeWrite {
        fn borrow(&self) -> &Store {
            &self.store
        }
    }

    impl BorrowMut<Store> for ChangeBeforeWrite {
        fn borrow_mut(&mut self) -> &mut Store {
            self.borrows += 1;
            if self.borrows == 2 {
                let path = self.root.join("rollout-rewrite.jsonl");
                let file = fs::File::create(&path).unwrap();
                file.set_len(LOG.len() as u64).unwrap();
                file.set_modified(UNIX_EPOCH).unwrap();
                fs::remove_file(self.root.join("rollout-removed.jsonl")).unwrap();
            }
            &mut self.store
        }
    }

    const LOG: &str = include_str!("../../../fixtures/codex/rollout-main.jsonl");

    #[test]
    fn an_append_keeps_a_count_corrected_while_it_was_parsed() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("rollout-main.jsonl");
        let adapter = Codex(dir.path().into());
        fs::write(&path, LOG)?;
        let mut store = Store::open(":memory:")?;
        store.sync_file(&adapter, &path, false)?;
        fs::write(&path, format!("{LOG}{}\n", LOG.lines().last().unwrap()))?;
        let plan = Plan::new(&store.db, &path, Stamp::read(&path)?, &adapter, false)?.unwrap();
        assert!(plan.offset > 0);
        let batch = plan.parse(&adapter)?;
        let expected = batch.sessions[0].summary.subagent_count + 1;
        store.db.execute(
            "UPDATE sessions SET summary=json_set(summary,'$.subagent_count',subagent_count+1)",
            [],
        )?;
        plan.write(&store.db, batch)?;
        let count: u32 = store
            .db
            .query_row("SELECT subagent_count FROM sessions", [], |r| r.get(0))?;
        assert_eq!(count, expected);
        Ok(())
    }

    #[test]
    fn rejects_a_database_whose_log_changed_after_the_parse() -> Result<()> {
        struct Database;

        impl HarnessAdapter for Database {
            fn harness(&self) -> HarnessKind {
                HarnessKind::Grok
            }
            fn discover(&self) -> Result<Vec<PathBuf>> {
                unreachable!()
            }
            fn parse(&self, _: &Path, _: u64, _: &[SessionSummary]) -> Result<ParseBatch> {
                Ok(ParseBatch {
                    sessions: vec![],
                    next_offset: 0,
                })
            }
        }

        let dir = tempfile::tempdir()?;
        let store = Store::open(":memory:")?;
        for name in ["opencode.db", "session.sqlite"] {
            let path = dir.path().join(name);
            fs::write(&path, b"x")?;
            fs::File::options()
                .write(true)
                .open(&path)?
                .set_modified(UNIX_EPOCH + Duration::from_secs(1))?;
            let stamp = Stamp::read(&path)?;
            let plan = Plan::new(&store.db, &path, stamp, &Database, false)?.unwrap();
            let batch = plan.parse(&Database)?;
            // The writer touches only the log. The database itself stays the same.
            fs::write(dir.path().join(format!("{name}-wal")), b"change")?;
            let err = plan.write(&store.db, batch).unwrap_err().to_string();
            assert!(
                err.contains("source changed before commit"),
                "{name}: {err}"
            );
        }
        let sources: i64 = store
            .db
            .query_row("SELECT count(*) FROM sources", [], |r| r.get(0))?;
        assert_eq!(sources, 0);
        Ok(())
    }

    #[test]
    fn rejects_same_size_rewrite_and_removal_after_parallel_parse() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        let paths = ["rewrite", "removed"].map(|name| root.join(format!("rollout-{name}.jsonl")));
        for path in &paths {
            fs::write(path, LOG)?;
        }
        let writer = Mutex::new(ChangeBeforeWrite {
            store: Store::open(root.join("index.sqlite"))?,
            borrows: 0,
            root: root.into(),
        });
        let mut report = SyncReport::default();
        sync_paths(
            &writer,
            &Codex(root.into()),
            paths.to_vec(),
            false,
            &mut report,
            &mut |_| panic!("stale update"),
        )?;
        assert_eq!(report.updated, 0);
        assert_eq!(report.errors.len(), 2);
        assert!(report.errors[0].contains("source changed before commit"));
        let db = writer.into_inner().unwrap().store.db;
        for table in ["sources", "sessions", "events"] {
            let count: i64 =
                db.query_row(&format!("SELECT count(*) FROM {table}"), [], |r| r.get(0))?;
            assert_eq!(count, 0, "{table}");
        }
        Ok(())
    }
}
