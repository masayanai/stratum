use crate::Store;
use anyhow::Result;
use notify::{event::ModifyKind, Event, EventKind, RecursiveMode, Watcher};
use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
    sync::{mpsc, Arc, Mutex},
    thread,
    time::{Duration, Instant},
};
use stratum_types::{HarnessAdapter, HarnessKind};

// macOS can defer a change event until close, even for a flushed append.
// Probe a bounded set of recent sources. Revalidate changes through discovery.
fn recent_appends(store: &Store) -> rusqlite::Result<HashSet<PathBuf>> {
    let mut stmt = store.db.prepare_cached(
        "SELECT path,size,modified_ns FROM sources ORDER BY modified_ns DESC LIMIT 64",
    )?;
    let mut rows = stmt.query([])?;
    let mut paths = HashSet::new();
    while let Some(row) = rows.next()? {
        let path = PathBuf::from(row.get::<_, String>(0)?);
        let size: u64 = row.get(1)?;
        if path
            .symlink_metadata()
            .is_ok_and(|m| m.is_file() && m.len() != size)
            || (path.ends_with("opencode.db") && crate::sync::database_changed(&path, row.get(2)?))
        {
            paths.insert(path);
        }
    }
    Ok(paths)
}

// A mount or directory replacement can change identity between probes
// without the path ever appearing absent.
fn root_id(path: &Path) -> Option<(u64, u64)> {
    let meta = path.symlink_metadata().ok()?;
    if !meta.is_dir() {
        return None;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        Some((meta.dev(), meta.ino()))
    }
    #[cfg(windows)]
    {
        crate::windows_id(path).ok()
    }
    #[cfg(not(any(unix, windows)))]
    Some((0, 0))
}

// Unattached roots stay eligible for the worker's periodic retry.
fn attach_roots(
    roots: &[(HarnessKind, PathBuf)],
    mut watch: impl FnMut(&Path) -> notify::Result<()>,
) -> HashMap<PathBuf, (u64, u64)> {
    let mut attached = HashMap::new();
    for (_, root) in roots {
        if let Some(id) = root_id(root) {
            match watch(root) {
                Ok(()) => {
                    attached.insert(root.clone(), id);
                }
                Err(err) => eprintln!("Cannot watch {} yet: {err}", root.display()),
            }
        }
    }
    attached
}

/// The session file that an event can have changed.
fn changed_file(kind: &EventKind, mut path: PathBuf) -> Option<PathBuf> {
    let log = path
        .extension()
        .and_then(|ext| ext.to_str()?.strip_suffix("-wal"));
    let database = log.map(str::to_owned);
    match kind {
        EventKind::Access(_) => return None,
        // Codex removes a log after it wrote the compressed form next to it. Only then
        // does that form count. Some systems do not tell which name of a moved file this is.
        EventKind::Remove(_) | EventKind::Modify(ModifyKind::Name(_))
            if path.extension().is_some_and(|ext| ext == "jsonl") && !path.exists() =>
        {
            path.as_mut_os_string().push(".zst");
            return Some(path);
        }
        // Grok databases are only read once the log next to them is gone.
        EventKind::Remove(_) if database.as_deref() != Some("sqlite") => return None,
        _ => {}
    }
    if let Some(extension) = database.filter(|ext| ext == "db" || ext == "sqlite") {
        path.set_extension(extension);
    }
    Some(path)
}

/// Drop the watcher to disconnect the worker. Only adapter-approved files can
/// reach the parser, including when a new session appears under a watched root.
pub fn watch_sessions(
    writer: Arc<Mutex<Store>>,
    adapters: Vec<Box<dyn HarnessAdapter>>,
    roots: Vec<(HarnessKind, PathBuf)>,
    mut updated: impl FnMut(String) + Send + 'static,
) -> Result<impl Send> {
    let (send, recv) = mpsc::channel();
    let mut watcher = notify::recommended_watcher(move |event: notify::Result<Event>| {
        if let Ok(event) = event {
            for path in event.paths {
                if let Some(path) = changed_file(&event.kind, path) {
                    let _ = send.send(path);
                }
            }
        }
    })?;
    let mut attached = attach_roots(&roots, |root| watcher.watch(root, RecursiveMode::Recursive));
    // The worker must not keep its own event channel alive after drop.
    let watcher = Arc::new(Mutex::new(watcher));
    let handle = Arc::downgrade(&watcher);
    thread::Builder::new()
        .name("stratum-watch".into())
        .spawn(move || {
            let interval = Duration::from_secs(2);
            let mut probe = Instant::now() + interval;
            loop {
                let mut paths = HashSet::new();
                match recv.recv_timeout(probe.saturating_duration_since(Instant::now())) {
                    Ok(first) => {
                        // Batch bursts without waiting for an active writer to go silent.
                        paths.insert(first);
                        thread::sleep(Duration::from_millis(150));
                        paths.extend(recv.try_iter());
                    }
                    Err(mpsc::RecvTimeoutError::Disconnected) => return,
                    Err(mpsc::RecvTimeoutError::Timeout) => {}
                }
                if Instant::now() >= probe {
                    probe = Instant::now() + interval;
                    {
                        let Some(handle) = handle.upgrade() else {
                            return;
                        };
                        let Ok(mut watcher) = handle.lock() else {
                            return;
                        };
                        for (_, root) in &roots {
                            let current = root_id(root);
                            if attached.get(root).copied() == current {
                                continue;
                            }
                            if attached.remove(root).is_some() {
                                let _ = watcher.unwatch(root);
                            }
                            if let Some(id) = current {
                                if watcher.watch(root, RecursiveMode::Recursive).is_ok() {
                                    attached.insert(root.clone(), id);
                                    // Discover files written before registration.
                                    paths.insert(root.clone());
                                }
                            }
                        }
                    }
                    let Ok(store) = writer.lock() else { return };
                    if let Ok(recent) = recent_appends(&store) {
                        paths.extend(recent);
                    }
                }
                for adapter in &adapters {
                    if !roots.iter().any(|(kind, root)| {
                        *kind == adapter.harness() && paths.iter().any(|p| p.starts_with(root))
                    }) {
                        continue;
                    }
                    let Ok(files) = adapter.discover() else {
                        continue;
                    };
                    let files = files
                        .into_iter()
                        .filter(|file| file.ancestors().any(|p| paths.contains(p)))
                        .collect();
                    if let Err(err) = crate::sync::sync_paths(
                        &writer,
                        adapter.as_ref(),
                        files,
                        false,
                        &mut Default::default(),
                        &mut updated,
                    ) {
                        eprintln!("Live session update failed: {err}");
                    }
                }
            }
        })?;
    Ok(watcher)
}

#[test]
fn database_log_events_name_the_database() {
    use notify::event::{AccessKind, RemoveKind, RenameMode};
    let change = EventKind::Modify(ModifyKind::Any);
    let moved = EventKind::Modify(ModifyKind::Name(RenameMode::From));
    let removal = EventKind::Remove(RemoveKind::File);
    for (kind, path, expected) in [
        (change, "a/opencode.db-wal", Some("a/opencode.db")),
        (change, "a/session.sqlite-wal", Some("a/session.sqlite")),
        (change, "a/session.sqlite-shm", Some("a/session.sqlite-shm")),
        (change, "a/log.jsonl", Some("a/log.jsonl")),
        (removal, "a/session.sqlite-wal", Some("a/session.sqlite")),
        (removal, "a/session.sqlite", None),
        (removal, "a/log.jsonl", Some("a/log.jsonl.zst")),
        (removal, "a/log.jsonl.zst", None),
        (moved, "a/log.jsonl", Some("a/log.jsonl.zst")),
        (moved, "Cargo.toml", Some("Cargo.toml")),
        (removal, "a/opencode.db-wal", None),
        (
            EventKind::Access(AccessKind::Any),
            "a/session.sqlite-wal",
            None,
        ),
    ] {
        let found = changed_file(&kind, path.into());
        assert_eq!(found, expected.map(PathBuf::from), "{kind:?} {path}");
    }
}

#[test]
fn failed_initial_root_does_not_block_other_watches() -> Result<()> {
    let bad = tempfile::tempdir()?;
    let good = tempfile::tempdir()?;
    let roots = [
        (HarnessKind::Codex, bad.path().to_owned()),
        (HarnessKind::Pi, good.path().to_owned()),
    ];
    let attached = attach_roots(&roots, |path| {
        if path == bad.path() {
            Err(notify::Error::generic("unavailable"))
        } else {
            Ok(())
        }
    });
    assert_eq!(attached.len(), 1);
    assert_eq!(attached.get(good.path()).copied(), root_id(good.path()));
    Ok(())
}
