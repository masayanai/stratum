use crate::{redact, util::tool_category};
use anyhow::{anyhow, bail, ensure, Context, Result};
use flate2::read::GzDecoder;
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use std::borrow::{Borrow, Cow};
use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufRead, BufReader, BufWriter, Read, Write};
use std::path::{Component, Path, PathBuf};
use stratum_types::{
    EventFullPayload, EventKind, ExportReport, HarnessKind, ImportReport, ParsedSession,
    SessionStatus, SessionSummary, SpawnHint, TokenUsage, ToolCategory, TrajectoryEvent,
};
use tempfile::NamedTempFile;

mod parquet_budget;

const PREVIEW_LIMIT: usize = 4096;
const SAMPLE_PATH: &str = "fixtures/hf/sample_swe_traces.jsonl";

// Limits apply to one import (across all files) or one local log parse.
// The large Pi/DSH benchmark uses ~54 MiB decoded with 2 MiB records.
pub(crate) const MAX_DECODED_BYTES: usize = 128 << 20;
pub(crate) const MAX_RECORD_BYTES: usize = 16 << 20;
pub(crate) const MAX_RECORDS: usize = 250_000;
pub(crate) const MAX_EVENTS: usize = 150_000;
pub(crate) const MAX_ID_BYTES: usize = 1024;
const JSON_STRUCTURE_UNITS: usize = 2_000_000;
const MAX_RETAINED_BYTES: usize = 384 << 20;
const MAX_SESSIONS: usize = 50_000;
const MAX_ERRORS: usize = 100;
const MAX_FILES: usize = 1024;
const MAX_DATE_MS: i64 = 8_640_000_000_000_000;

pub(crate) fn valid_date(ms: i64) -> bool {
    (-MAX_DATE_MS..=MAX_DATE_MS).contains(&ms)
}

// Raw payloads retain the source representation (including valid ISO
// strings). Remove only out-of-range numeric dates in adapter metadata,
// never similarly named fields in user content or tool arguments.
pub(crate) fn scrub_dates(raw: &mut Value, fields: &[&str]) {
    let Some(map) = raw.as_object_mut() else {
        return;
    };
    for &key in fields {
        if let Some(value) = map.get(key) {
            let number = value
                .as_f64()
                .or_else(|| value.as_str()?.parse::<f64>().ok());
            if number.is_some_and(|ms| !ms.is_finite() || ms.abs() > MAX_DATE_MS as f64) {
                map.remove(key);
            }
        }
    }
}

// Tiny JSON containers can cost far more in memory than their encoding.
// Count structural punctuation before allocating the tree. Weight objects
// more heavily because serde_json uses a B-tree for their members. Quoted
// data (including code and tool output) doesn't consume this budget.
pub(crate) fn fits_json_budget(bytes: &[u8]) -> bool {
    if bytes.len() <= JSON_STRUCTURE_UNITS / 12 {
        return true;
    }
    let mut units = 0;
    let mut quoted = false;
    let mut escaped = false;
    for &byte in bytes {
        if escaped {
            escaped = false;
        } else if byte == b'"' {
            quoted = !quoted;
        } else if quoted {
            escaped = byte == b'\\';
        } else {
            units += match byte {
                b'{' => 12,
                b'[' | b',' => 1,
                _ => continue,
            };
            if units > JSON_STRUCTURE_UNITS {
                return false;
            }
        }
    }
    true
}

// Also bound the accumulated lazy data. Multiple small records can each fit
// their decoded limits and still retain millions of small JSON objects.
#[derive(Default)]
pub(crate) struct PayloadBudget(usize);

impl PayloadBudget {
    fn charge(&mut self, bytes: usize) -> Result<()> {
        self.0 = self.0.saturating_add(bytes);
        limit(self.0 <= MAX_RETAINED_BYTES, "retained payload")
    }

    pub(crate) fn add(&mut self, payloads: &[EventFullPayload]) -> Result<()> {
        fn raw_cost(value: &Value) -> usize {
            std::mem::size_of::<Value>()
                + match value {
                    // Approximate one allocated B-tree node, plus member data.
                    Value::Object(map) => {
                        640 + map
                            .iter()
                            .map(|(k, v)| k.len() + raw_cost(v))
                            .sum::<usize>()
                    }
                    Value::Array(items) => items.iter().map(raw_cost).sum(),
                    Value::String(s) => s.len(),
                    _ => 0,
                }
        }
        for payload in payloads {
            let fields: usize = [&payload.arguments, &payload.output, &payload.diff]
                .into_iter()
                .flatten()
                .map(String::len)
                .sum();
            self.charge(
                2 * payload.session_id.len() + payload.raw.as_ref().map_or(0, raw_cost) + fields,
            )?;
        }
        Ok(())
    }
}

// Never submit a partially parsed batch to Store on resource exhaustion.
#[derive(Debug)]
struct ImportLimit(&'static str);

impl std::fmt::Display for ImportLimit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "dataset {} limit exceeded", self.0)
    }
}

impl std::error::Error for ImportLimit {}

fn limit(within: bool, resource: &'static str) -> Result<()> {
    ensure!(within, ImportLimit(resource));
    Ok(())
}

#[derive(Default)]
struct Import {
    sessions: Vec<ParsedSession>,
    errors: Vec<String>,
    decoded: usize,
    records: usize,
    events: usize,
    payloads: PayloadBudget,
    // Every allocated ID is reserved, including generated suffixes.
    next_suffix: HashMap<String, usize>,
}

impl Import {
    fn charge(&mut self, bytes: usize) -> Result<()> {
        self.decoded = self.decoded.saturating_add(bytes);
        limit(self.decoded <= MAX_DECODED_BYTES, "decoded byte")
    }

    fn record(&mut self) -> Result<()> {
        self.records += 1;
        limit(self.records <= MAX_RECORDS, "record count")
    }

    fn error(&mut self, path: &Path, row: Option<usize>, error: impl std::fmt::Display) {
        if self.errors.len() == MAX_ERRORS {
            return;
        }
        if self.errors.len() == MAX_ERRORS - 1 {
            self.errors
                .push("Import error reporting limit reached".into());
            return;
        }
        let location = row.map(|n| format!(" row {n}")).unwrap_or_default();
        let message = format!("{}{location}: {error}", path.display());
        self.errors
            .push(stratum_types::preview(&redact::text(&message)));
    }

    fn unique_id(&mut self, base: String, dataset: &Dataset) -> String {
        use std::collections::hash_map::Entry;
        match self.next_suffix.entry(base.clone()) {
            Entry::Vacant(slot) => {
                slot.insert(2);
                base
            }
            Entry::Occupied(slot) => {
                let mut n = *slot.get();
                let duplicate = dataset.versioned("duplicate", &[&base]);
                loop {
                    let candidate = format!("{duplicate}.duplicate-{n}");
                    n += 1;
                    if let Entry::Vacant(slot) = self.next_suffix.entry(candidate.clone()) {
                        slot.insert(2);
                        self.next_suffix.insert(base, n);
                        return candidate;
                    }
                }
            }
        }
    }

    fn row(&mut self, mut row: Value, number: usize, path: &Path, dataset: &Dataset) -> Result<()> {
        // Preserve identity separately from the display mask. Only a digest of
        // an original sensitive component may cross this boundary.
        let identity = dataset.sanitize_row(&mut row, path, number)?;
        match parse_row(&row, identity, path, &dataset.label, self) {
            Ok(session) => {
                limit(self.sessions.len() < MAX_SESSIONS, "session count")?;
                self.sessions.push(session);
            }
            Err(error) if error.is::<ImportLimit>() => return Err(error),
            Err(error) => self.error(path, Some(number), error),
        }
        Ok(())
    }
}

pub fn import_dataset(
    paths: &[String],
    dataset_name: Option<&str>,
) -> Result<(ImportReport, Vec<ParsedSession>)> {
    limit(paths.len() <= MAX_FILES, "file count")?;
    let paths = paths
        .iter()
        .map(|path| import_path(Path::new(path)))
        .collect::<Result<Vec<_>>>()?;
    let dataset_name = dataset_name
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| default_dataset_name(&paths));
    limit(dataset_name.len() <= MAX_ID_BYTES, "dataset name")?;
    let dataset = Dataset::new(&dataset_name);
    let mut import = Import::default();
    for path in paths {
        let first = import.sessions.len();
        if let Err(error) = import_file(&path, &dataset, &mut import) {
            if error.is::<ImportLimit>() {
                return Err(error);
            }
            // A syntax error anywhere in a JSON document invalidates that
            // document. Never replace sessions from a valid-looking prefix.
            import.sessions.truncate(first);
            import.error(&path, None, error);
        }
        for index in first..import.sessions.len() {
            let native_id =
                import.unique_id(import.sessions[index].summary.native_id.clone(), &dataset);
            limit(native_id.len() <= MAX_ID_BYTES, "identifier length")?;
            let session = &mut import.sessions[index];
            if native_id != session.summary.native_id {
                // A duplicate of a short readable key now carries a longer
                // versioned ID in both the event and the lazy payload.
                let growth = native_id
                    .len()
                    .saturating_sub(session.summary.native_id.len());
                import
                    .payloads
                    .charge(2 * growth * session.payloads.len())?;
                set_native_id(session, native_id);
            }
        }
    }
    Ok((
        ImportReport {
            dataset_name: dataset.label,
            imported: import.sessions.len() as u32,
            errors: import.errors,
        },
        import.sessions,
    ))
}

/// Export a private JSONL file, refusing to replace an existing entry.
pub fn export_dataset(
    sessions: &[ParsedSession],
    output_path: &Path,
    redact_secrets: bool,
) -> Result<ExportReport> {
    export_dataset_stream(
        sessions.iter().map(Ok),
        output_path,
        redact_secrets,
        false,
        |_| Ok(()),
    )
}

/// Stage one session at a time. The caller can protect application-owned paths
/// using the absolute destination with its existing ancestors resolved.
pub fn export_dataset_stream<S: Borrow<ParsedSession>>(
    sessions: impl IntoIterator<Item = Result<S>>,
    output_path: &Path,
    redact_secrets: bool,
    force: bool,
    check_path: impl Fn(&Path) -> Result<()>,
) -> Result<ExportReport> {
    let output_path = expand_home(output_path)?;
    let exported = atomic_export(&output_path, force, check_path, |file| {
        let mut writer = BufWriter::new(file);
        let mut count = 0;
        for session in sessions {
            let mut row = export_session(session?.borrow());
            if redact_secrets {
                redact::export(&mut row);
            }
            serde_json::to_writer(&mut writer, &row).context("serializing exported dataset row")?;
            writer.write_all(b"\n").context("writing dataset newline")?;
            count += 1;
        }
        writer.flush().context("flushing exported dataset")?;
        Ok(count)
    })?;
    Ok(ExportReport {
        exported,
        output_path: output_path.display().to_string(),
    })
}

fn export_target(path: &Path, check_path: impl Fn(&Path) -> Result<()>) -> Result<PathBuf> {
    let name = path.file_name().context("Missing output file name")?;
    ensure!(
        !redact::is_sensitive(path)
            && path
                .as_os_str()
                .as_encoded_bytes()
                .ends_with(name.as_encoded_bytes()),
        "Unsafe export path"
    );
    // Check before mkdir: even creating the CLI state directory with default
    // permissions would interfere with the desktop's private initialization.
    let absolute = std::path::absolute(path)?;
    let parent = absolute.parent().context("Missing output directory")?;
    let mut existing = parent;
    while !existing.try_exists()? {
        existing = existing.parent().context("Missing output directory")?;
    }
    let missing = parent.strip_prefix(existing)?;
    ensure!(
        missing
            .components()
            .all(|c| matches!(c, Component::Normal(_))),
        "Unsafe export path"
    );
    let directory = existing.canonicalize()?.join(missing);
    let target = directory.join(name);
    ensure!(!redact::is_sensitive(&target), "Unsafe export path");
    check_path(&target)?;
    if !missing.as_os_str().is_empty() {
        fs::create_dir_all(&directory)?;
    }
    // Also check the on-disk spelling (notably Windows short names). Never
    // use a resolved leaf as the rename target: it could be a symlink.
    if target.symlink_metadata().is_ok_and(|m| m.is_file()) {
        let resolved = target.canonicalize()?;
        ensure!(!redact::is_sensitive(&resolved), "Unsafe export path");
        check_path(&resolved)?;
    }
    Ok(target)
}

type FileId = (u64, u64);

fn destination(path: &Path) -> Result<Option<FileId>> {
    let meta = match path.symlink_metadata() {
        Ok(meta) => meta,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    ensure!(meta.is_file(), "Unsafe export path");
    #[cfg(unix)]
    let id = regular_id(&meta);
    #[cfg(windows)]
    let id = windows::regular_id(&windows::open(path, false)?)?;
    Ok(Some(id.context("Unsafe export path")?))
}

fn atomic_export(
    output_path: &Path,
    force: bool,
    check_path: impl Fn(&Path) -> Result<()>,
    write: impl FnOnce(&mut File) -> Result<u32>,
) -> Result<u32> {
    let target = export_target(output_path, check_path)?;
    let initial = destination(&target)?;
    ensure!(
        force || initial.is_none(),
        "Output exists. Use --force to replace it."
    );
    let parent = target.parent().context("Missing output directory")?;
    ensure!(parent.canonicalize()? == parent, "Unsafe export path");
    // tempfile uses exclusive creation with mode 0600 on Unix. Keep the same
    // open handle through flush and sync. Dropping it rolls back failed rows.
    #[cfg(unix)]
    let mut staged = NamedTempFile::new_in(parent)?;
    #[cfg(windows)]
    let mut staged = windows::private_tempfile(parent)?;
    let count = write(staged.as_file_mut())?;
    staged
        .as_file()
        .sync_all()
        .context("syncing exported dataset")?;
    ensure!(
        parent.canonicalize()? == parent
            && destination(staged.path())? == Some(file_id(staged.as_file())?),
        "Unsafe export path"
    );
    if initial.is_some() {
        // Recheck after the potentially long export. Rename never opens or
        // writes through the old destination, even if the leaf changes again.
        ensure!(destination(&target)? == initial, "Unsafe export path");
        staged.persist(target).map_err(|e| e.error)?;
    } else {
        // Even with force, do not replace a file that appeared during export.
        if let Err(e) = staged.persist_noclobber(target) {
            if e.error.kind() == io::ErrorKind::AlreadyExists {
                bail!("Output exists. Use --force to replace it.");
            }
            return Err(e.error.into());
        }
    }
    Ok(count)
}

#[cfg(unix)]
fn regular_id(meta: &fs::Metadata) -> Option<FileId> {
    use std::os::unix::fs::MetadataExt;
    (meta.is_file() && meta.nlink() == 1).then(|| (meta.dev(), meta.ino()))
}

fn file_id(file: &File) -> Result<FileId> {
    #[cfg(unix)]
    let id = regular_id(&file.metadata()?);
    #[cfg(windows)]
    let id = windows::regular_id(file)?;
    id.context("Expected a regular dataset file without hard links")
}

fn open_dataset(path: &Path) -> Result<File> {
    #[cfg(unix)]
    let file = {
        use std::os::unix::fs::OpenOptionsExt;
        OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_NOCTTY)
            .open(path)?
    };
    #[cfg(windows)]
    let file = windows::open(path, true)?;
    // A preliminary path check cannot vouch for the object we actually read.
    file_id(&file)?;
    Ok(file)
}

#[cfg(windows)]
mod windows {
    use super::*;
    use std::os::windows::{
        ffi::OsStrExt,
        fs::OpenOptionsExt,
        io::{AsRawHandle, FromRawHandle},
    };
    use std::path::Prefix;
    use std::ptr::null_mut;
    use windows_sys::Win32::{
        Foundation::{LocalFree, GENERIC_READ, GENERIC_WRITE, INVALID_HANDLE_VALUE},
        Security::{
            Authorization::{
                ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
            },
            SECURITY_ATTRIBUTES,
        },
        Storage::FileSystem::*,
        System::SystemServices::FILE_PERSISTENT_ACLS,
    };

    // Windows has no O_NONBLOCK for file opens. Exclude device/pipe namespaces
    // and alternate data streams, then inspect the handle without following a
    // final reparse point. MetadataExt's link count isn't stable Rust yet.
    pub(super) fn check_path(path: &Path) -> Result<()> {
        for part in path.components() {
            match part {
                Component::Prefix(p) => ensure!(
                    matches!(p.kind(), Prefix::Disk(_) | Prefix::VerbatimDisk(_)),
                    "Expected a local drive path"
                ),
                Component::Normal(name) => {
                    let name = name.to_string_lossy();
                    // DOS devices are reserved even with an extension.
                    let stem = name
                        .split('.')
                        .next()
                        .unwrap_or_default()
                        .trim_end()
                        .to_ascii_uppercase();
                    let port = stem
                        .strip_prefix("COM")
                        .or_else(|| stem.strip_prefix("LPT"));
                    ensure!(
                        !name.contains(':')
                            && !name.ends_with([' ', '.'])
                            && !matches!(
                                stem.as_str(),
                                "CON" | "CONIN$" | "CONOUT$" | "PRN" | "AUX" | "NUL"
                            )
                            && !port.is_some_and(
                                |s| s.chars().count() == 1 && "0123456789¹²³".contains(s)
                            ),
                        "Unsafe dataset path"
                    );
                }
                _ => {}
            }
        }
        Ok(())
    }

    #[test]
    fn rejects_device_names_and_alternate_streams() {
        for name in [
            r"\\.\pipe\in.json",
            r"C:\dir\NUL.json",
            "com1.jsonl",
            "LPT².json",
            "data:stream.json",
        ] {
            assert!(check_path(Path::new(name)).is_err());
        }
        assert!(check_path(Path::new(r"C:\dir\rows.jsonl")).is_ok());
    }

    pub(super) fn open(path: &Path, read: bool) -> io::Result<File> {
        OpenOptions::new()
            .access_mode(if read { GENERIC_READ } else { 0 })
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .open(path)
    }

    pub(super) fn regular_id(file: &File) -> io::Result<Option<FileId>> {
        let handle = file.as_raw_handle();
        let mut info = BY_HANDLE_FILE_INFORMATION::default();
        // SAFETY: file owns the borrowed handle and info is a writable output.
        unsafe {
            if GetFileType(handle) != FILE_TYPE_DISK {
                return Ok(None);
            }
            if GetFileInformationByHandle(handle, &mut info) == 0 {
                return Err(io::Error::last_os_error());
            }
        }
        Ok(
            (info.dwFileAttributes & (FILE_ATTRIBUTE_DIRECTORY | FILE_ATTRIBUTE_REPARSE_POINT)
                == 0
                && info.nNumberOfLinks == 1)
                .then_some((
                    info.dwVolumeSerialNumber.into(),
                    (u64::from(info.nFileIndexHigh) << 32) | u64::from(info.nFileIndexLow),
                )),
        )
    }

    pub(super) fn private_tempfile(parent: &Path) -> Result<NamedTempFile> {
        // Arbitrary output directories can have public inheritable permissions.
        // Create with a protected owner-only DACL before writing any contents.
        let staged = tempfile::Builder::new().make_in(parent, |path| {
            let path: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
            let mut attrs = SECURITY_ATTRIBUTES {
                nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
                ..Default::default()
            };
            // SAFETY: both strings are NUL-terminated. The allocated security
            // descriptor lives through CreateFileW and is freed exactly once.
            unsafe {
                if ConvertStringSecurityDescriptorToSecurityDescriptorW(
                    windows_sys::w!("D:P(A;;FA;;;OW)"),
                    SDDL_REVISION_1,
                    &mut attrs.lpSecurityDescriptor,
                    null_mut(),
                ) == 0
                {
                    return Err(io::Error::last_os_error());
                }
                let handle = CreateFileW(
                    path.as_ptr(),
                    GENERIC_READ | GENERIC_WRITE,
                    FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                    &attrs,
                    CREATE_NEW,
                    FILE_ATTRIBUTE_TEMPORARY,
                    null_mut(),
                );
                let file = if handle == INVALID_HANDLE_VALUE {
                    Err(io::Error::last_os_error())
                } else {
                    Ok(File::from_raw_handle(handle))
                };
                LocalFree(attrs.lpSecurityDescriptor);
                file
            }
        })?;
        // FAT-like volumes can silently ignore the requested DACL.
        let mut flags = 0;
        // SAFETY: the handle is borrowed from staged. All unused outputs are null.
        let ok = unsafe {
            GetVolumeInformationByHandleW(
                staged.as_file().as_raw_handle(),
                null_mut(),
                0,
                null_mut(),
                null_mut(),
                &mut flags,
                null_mut(),
                0,
            )
        };
        ensure!(
            ok != 0 && flags & FILE_PERSISTENT_ACLS != 0,
            "Cannot create private export"
        );
        Ok(staged)
    }
}

fn default_dataset_name(paths: &[PathBuf]) -> String {
    if paths.len() == 1 {
        let name = paths[0]
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("huggingface");
        for suffix in [
            ".jsonl.zst",
            ".jsonl.gz",
            ".json.zst",
            ".json.gz",
            ".jsonl",
            ".json",
            ".parquet",
        ] {
            if let Some(stem) = name.strip_suffix(suffix) {
                return stem.to_owned();
            }
        }
    }
    "huggingface".to_owned()
}

fn import_path(path: &Path) -> Result<PathBuf> {
    let path = dataset_path(path)?;
    // Installed apps should never fall back to the build machine's checkout.
    if path == Path::new(SAMPLE_PATH) || !cfg!(debug_assertions) {
        return Ok(path);
    }
    // Prefer the user's working directory. Only resolve plain relative paths
    // inside the checkout. The sample also works without a checkout (open_text).
    if path
        .components()
        .all(|c| matches!(c, std::path::Component::Normal(_)))
        && !path.exists()
    {
        let local = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../..")
            .join(&path);
        if local.is_file() {
            return dataset_path(&local);
        }
    }
    Ok(path)
}

fn expand_home(path: &Path) -> Result<PathBuf> {
    let path = if let Ok(rest) = path.strip_prefix("~") {
        stratum_types::home_dir()
            .context("Home directory unavailable")?
            .join(rest)
    } else {
        path.to_owned()
    };
    #[cfg(windows)]
    windows::check_path(&path)?;
    Ok(path)
}

fn dataset_path(path: &Path) -> Result<PathBuf> {
    let path = expand_home(path)?;
    ensure!(
        !redact::is_sensitive(&path) && !path.is_symlink(),
        "Unsafe dataset path"
    );
    Ok(path)
}

fn import_file(path: &Path, dataset: &Dataset, import: &mut Import) -> Result<()> {
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();

    if name.ends_with(".parquet") {
        return parquet_budget::read(path, dataset, import);
    }

    let stem = name
        .strip_suffix(".gz")
        .or_else(|| name.strip_suffix(".zst"))
        .unwrap_or(&name);
    ensure!(
        stem.ends_with(".jsonl") || stem.ends_with(".json"),
        "unsupported dataset extension (expected JSONL, JSON, .jsonl.zst/.gz, or .parquet)"
    );
    let reader = open_text(path, &name)?;
    if stem.ends_with(".jsonl") {
        let mut reader = BufReader::new(reader);
        let mut line = Vec::new();
        for number in 1.. {
            line.clear();
            let remaining = (MAX_DECODED_BYTES - import.decoded).min(MAX_RECORD_BYTES);
            let result = reader
                .by_ref()
                .take(remaining as u64 + 1)
                .read_until(b'\n', &mut line);
            import.charge(line.len())?;
            limit(line.len() <= MAX_RECORD_BYTES, "record byte")?;
            match result {
                Ok(0) => break,
                Err(error) => {
                    import.error(path, Some(number), error);
                    break;
                }
                Ok(_) => {}
            }
            import.record()?;
            if line.iter().all(u8::is_ascii_whitespace) {
                continue;
            }
            limit(fits_json_budget(&line), "JSON structure")?;
            match serde_json::from_slice(&line) {
                Ok(row) => import.row(row, number, path, dataset)?,
                Err(error) => import.error(path, Some(number), error),
            }
        }
    } else {
        let mut bytes = Vec::new();
        let result = reader
            .take((MAX_DECODED_BYTES - import.decoded) as u64 + 1)
            .read_to_end(&mut bytes);
        import.charge(bytes.len())?;
        result.context("reading JSON dataset")?;
        limit(fits_json_budget(&bytes), "JSON structure")?;
        import_json(&bytes, path, dataset, import)?;
    }
    Ok(())
}

// Parse a top-level JSON array one row at a time. Keep the JSON decoder on a
// bounded slice, even for a large array of tiny or deeply nested values.
fn import_json(bytes: &[u8], path: &Path, dataset: &Dataset, import: &mut Import) -> Result<()> {
    let bytes = bytes.trim_ascii();
    let Some(mut rest) = bytes.strip_prefix(b"[") else {
        limit(bytes.len() <= MAX_RECORD_BYTES, "record byte")?;
        import.record()?;
        return import.row(
            serde_json::from_slice(bytes).context("parsing JSON dataset")?,
            1,
            path,
            dataset,
        );
    };
    rest = rest.trim_ascii_start();
    if rest == b"]" {
        return Ok(());
    }
    for number in 1.. {
        import.record()?;
        let mut values =
            serde_json::Deserializer::from_slice(&rest[..rest.len().min(MAX_RECORD_BYTES + 1)])
                .into_iter::<Value>();
        let row = values.next().context("expected JSON array element")?;
        if row.as_ref().is_err_and(|e| e.is_eof()) && rest.len() > MAX_RECORD_BYTES {
            return Err(ImportLimit("record byte").into());
        }
        let row = row.context("parsing JSON dataset")?;
        limit(values.byte_offset() <= MAX_RECORD_BYTES, "record byte")?;
        import.row(row, number, path, dataset)?;
        rest = rest[values.byte_offset()..].trim_ascii_start();
        if rest == b"]" {
            break;
        }
        rest = rest
            .strip_prefix(b",")
            .context("expected JSON array delimiter")?
            .trim_ascii_start();
    }
    Ok(())
}

fn open_text(path: &Path, lowercase_name: &str) -> Result<Box<dyn Read>> {
    // Bundle only the sample, so installed apps need neither a checkout nor a fixed cwd.
    if path == Path::new(SAMPLE_PATH) && !path.try_exists()? {
        return Ok(Box::new(
            &include_bytes!(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../../fixtures/hf/sample_swe_traces.jsonl"
            ))[..],
        ));
    }
    let file = open_dataset(path).context("opening dataset")?;
    if lowercase_name.ends_with(".gz") {
        Ok(Box::new(GzDecoder::new(file)))
    } else if lowercase_name.ends_with(".zst") {
        let mut decoder = zstd::stream::read::Decoder::new(file).context("opening zstd stream")?;
        decoder.window_log_max(MAX_DECODED_BYTES.ilog2())?;
        Ok(Box::new(decoder))
    } else {
        Ok(Box::new(file))
    }
}

fn parse_row(
    row: &Value,
    identity: RowIdentity,
    path: &Path,
    dataset_name: &str,
    import: &mut Import,
) -> Result<ParsedSession> {
    let object = row
        .as_object()
        .ok_or_else(|| anyhow!("expected a JSON object"))?;
    let messages = row_messages(row)?;
    limit(messages.len() <= MAX_RECORDS, "message count")?;
    let RowIdentity { title, native_id } = identity;
    limit(native_id.len() <= MAX_ID_BYTES, "identifier length")?;
    let mut session = ParsedSession::new(SessionSummary::new(
        HarnessKind::HfDataset,
        native_id,
        redact::text(&path.to_string_lossy()),
    ));
    session.summary.dataset_name = Some(dataset_name.to_owned());
    session.summary.title = title;
    session.summary.model = object.get("model").and_then(scalar_string);
    session.summary.reward = object
        .get("reward")
        .or_else(|| object.get("score"))
        .and_then(numeric);
    session.summary.resolved = object
        .get("resolved")
        .and_then(boolean)
        .or_else(|| row.pointer("/info/resolved").and_then(boolean));
    session.summary.status = match session.summary.resolved {
        Some(true) => SessionStatus::Completed,
        Some(false) => SessionStatus::Failed,
        None => match session.summary.reward {
            Some(reward) if reward > 0.0 => SessionStatus::Completed,
            Some(_) => SessionStatus::Failed,
            None => SessionStatus::Unknown,
        },
    };
    for key in ["repo", "split"] {
        if let Some(value) = object.get(key).and_then(scalar_string) {
            session.summary.tags.push(format!("{key}:{value}"));
        }
    }
    let row_usage = object
        .get("token_usage")
        .or_else(|| object.get("usage"))
        .filter(|usage| usage.is_object());
    if let Some(usage) = row_usage {
        apply_usage(&mut session.summary.token_usage, usage);
    }
    let start = ["started_at_ms", "timestamp_ms"]
        .into_iter()
        .find_map(|key| object.get(key).and_then(explicit_ms))
        .or_else(|| object.get("timestamp").and_then(timestamp_ms));

    let mut state = MessageState::default();
    for (message_index, message) in messages.iter().enumerate() {
        if !message.is_object() {
            bail!("message {} must be an object", message_index + 1);
        }
        if row_usage.is_none() {
            if let Some(usage) = message_usage(message) {
                apply_usage(&mut session.summary.token_usage, usage);
            }
        }
        if session.summary.model.is_none() {
            session.summary.model = message.get("model").and_then(scalar_string);
        }
        let before = session.events.len();
        parse_message(
            &mut session,
            message,
            message_index as u32,
            &mut state,
            MAX_EVENTS - import.events,
        )?;
        import.payloads.add(&session.payloads[before..])?;
        import.events += session.events.len() - before;
        limit(import.events <= MAX_EVENTS, "event count")?;
    }
    if session.summary.token_usage.cost_usd.is_none() {
        session.summary.token_usage.cost_usd = row
            .pointer("/info/model_stats/instance_cost")
            .and_then(numeric);
    }
    if session.events.is_empty() {
        bail!("row contains no importable message content or tool activity");
    }
    finalize_summary(&mut session, start);
    Ok(session)
}

pub(crate) fn set_native_id(session: &mut ParsedSession, native_id: String) {
    session.summary.id = format!("hf:{native_id}");
    session.summary.native_id = native_id;
    for event in &mut session.events {
        event.id = format!("{}:event:{}", session.summary.id, event.index);
    }
    for payload in &mut session.payloads {
        payload.session_id.clone_from(&session.summary.id);
    }
}

// Legacy native IDs always include a colon. Keep readable, unambiguous
// dataset:source IDs and reserve a colon-free namespace for everything else.
// Length framing preserves the exact source strings, including literal "hf:"
// prefixes and separators. Stable pseudonyms reveal equality, not plaintext.
fn identity_hash(domain: &str, parts: &[&str]) -> String {
    use std::fmt::Write as _;
    let mut hash = Sha256::new();
    hash.update(b"stratum/hf/v2\0");
    for part in std::iter::once(domain).chain(parts.iter().copied()) {
        hash.update((part.len() as u64).to_be_bytes());
        hash.update(part.as_bytes());
    }
    let mut hex = String::with_capacity(64);
    for byte in hash.finalize() {
        write!(&mut hex, "{byte:02x}").expect("writing to a String");
    }
    hex
}

// Return the dataset fingerprint only for a complete canonical v2 key.
fn versioned_owner(native: &str) -> Option<&str> {
    fn is_hash(value: &str) -> bool {
        value.len() == 64
            && value
                .bytes()
                .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
    }
    let mut parts = native.strip_prefix("v2.")?.split('.');
    let owner = parts.next()?;
    if !is_hash(owner) || !is_hash(parts.next()?) {
        return None;
    }
    if let Some(suffix) = parts.next() {
        let number = suffix.strip_prefix("duplicate-")?;
        let n = number.parse::<usize>().ok()?;
        if !(2..=MAX_SESSIONS).contains(&n) || n.to_string() != number {
            return None;
        }
    }
    parts.next().is_none().then_some(owner)
}

struct Dataset<'a> {
    original: &'a str,
    label: String,
    owner: String,
}

struct RowIdentity {
    title: String,
    native_id: String,
}

impl<'a> Dataset<'a> {
    fn new(name: &'a str) -> Self {
        Self {
            original: name,
            label: redact::text(name),
            owner: identity_hash("dataset", &[name]),
        }
    }

    fn versioned(&self, domain: &str, parts: &[&str]) -> String {
        format!("v2.{}.{}", self.owner, identity_hash(domain, parts))
    }

    fn single(&self, source: &str, display: &str) -> String {
        if self.label == self.original
            && source == display
            && [self.original, source].iter().all(|part| {
                !part.is_empty() && !part.contains([':', '%']) && !part.contains("[REDACTED]")
            })
        {
            let native = format!("{}:{source}", self.original);
            // A delimiter can form an assignment even when neither component
            // by itself is sensitive (e.g. a dataset called "token").
            if redact::text(&native) == native {
                return native;
            }
        }
        self.versioned("source", &[source])
    }

    fn legacy_source<'b>(&self, native: &'b str) -> Option<&'b str> {
        native.strip_prefix(self.original)?.strip_prefix(':')
    }

    // Require both exported string fields, the HF harness and the right owner.
    // A lone "hf:..." value is ordinary input, never an instruction to rekey.
    fn own_export(&self, row: &Value) -> Option<String> {
        let native = row.get("instance_id")?.as_str()?;
        let label = row.get("dataset_name")?.as_str()?;
        if row.get("harness")?.as_str()? != "hf_dataset"
            || row.get("session_id")?.as_str()?.strip_prefix("hf:")? != native
            || (label != self.original && label != self.label)
        {
            return None;
        }
        if versioned_owner(native) == Some(&self.owner) {
            return Some(native.to_owned());
        }
        // Old exports did not distinguish "a:b" from the pair ("a", "b").
        // Treat the entire legacy suffix as a single source, exactly as in
        // the index cleanup. Never infer a new composite from a colon.
        let source = self.legacy_source(native)?;
        Some(self.single(source, &redact::text(source)))
    }

    fn sanitize_row(&self, row: &mut Value, path: &Path, number: usize) -> Result<RowIdentity> {
        fn sources(row: &Value) -> (Option<String>, Option<String>) {
            (
                row.get("instance_id").and_then(scalar_string),
                ["session_id", "id"]
                    .into_iter()
                    .find_map(|key| row.get(key).and_then(scalar_string)),
            )
        }

        let (instance, attempt) = sources(row);
        limit(
            instance.as_ref().is_none_or(|id| id.len() <= MAX_ID_BYTES)
                && attempt
                    .as_ref()
                    .is_none_or(|id| id.len() <= MAX_ID_BYTES + "hf:".len()),
            "identifier length",
        )?;
        let exported = self.own_export(row);
        // Derive all display and message fields from the sanitized row.
        redact::value(row);
        let (visible_instance, visible_attempt) = sources(row);
        let (title, native_id) = if let Some(native) = exported {
            let title = row
                .get("stratum_title")
                .and_then(Value::as_str)
                .map(stratum_types::preview)
                .or(visible_instance)
                .unwrap_or_else(|| "[REDACTED]".to_owned());
            (title, native)
        } else {
            match (instance, attempt) {
                (Some(instance), Some(attempt)) => {
                    let title = format!(
                        "{}:{}",
                        visible_instance.as_deref().unwrap_or("[REDACTED]"),
                        visible_attempt.as_deref().unwrap_or("[REDACTED]")
                    );
                    (title, self.versioned("attempt", &[&instance, &attempt]))
                }
                (Some(source), None) | (None, Some(source)) => {
                    let title = visible_instance
                        .or(visible_attempt)
                        .unwrap_or_else(|| "[REDACTED]".to_owned());
                    let native = self.single(&source, &title);
                    (title, native)
                }
                (None, None) => {
                    let stem = path.file_stem().and_then(|s| s.to_str()).unwrap_or("row");
                    (
                        format!("{}:row-{number}", redact::text(stem)),
                        self.versioned("row", &[stem, &number.to_string()]),
                    )
                }
            }
        };
        Ok(RowIdentity { title, native_id })
    }
}

// Calculate from the complete original key, before any in-place scrubbing.
// A cleaned v2 session retains its pseudonym even after its original label
// is gone. Only the migration helper may trust the persisted owner that way.
pub(crate) fn cleaned_native_id(summary: &SessionSummary) -> String {
    let dataset = Dataset::new(summary.dataset_name.as_deref().unwrap_or_default());
    if summary.id.strip_prefix("hf:") == Some(&summary.native_id) {
        if versioned_owner(&summary.native_id).is_some() {
            return summary.native_id.clone();
        }
        if let Some(source) = dataset.legacy_source(&summary.native_id) {
            return dataset.single(source, &redact::text(source));
        }
    }
    dataset.versioned("legacy", &[&summary.id, &summary.native_id])
}

fn row_messages(row: &Value) -> Result<Cow<'_, [Value]>> {
    let object = row
        .as_object()
        .ok_or_else(|| anyhow!("expected a JSON object"))?;
    for key in ["messages", "conversations", "history", "trajectory"] {
        if let Some(value) = object.get(key) {
            if let Some(messages) = value.as_array() {
                return Ok(Cow::Borrowed(messages));
            }
            if let Some(text) = value.as_str() {
                let parsed: Value = serde_json::from_str(text)
                    .with_context(|| format!("decoding JSON string in {key}"))?;
                if let Value::Array(messages) = parsed {
                    return Ok(Cow::Owned(messages));
                }
                bail!("{key} JSON string must contain an array");
            }
            bail!("{key} must be an array");
        }
    }
    bail!("missing messages[], conversations[], history[], or trajectory[]")
}

#[derive(Default)]
struct MessageState {
    tool_names: HashMap<String, String>,
    last_call: Option<(String, String)>,
}

fn parse_message(
    session: &mut ParsedSession,
    message: &Value,
    turn_index: u32,
    state: &mut MessageState,
    remaining_events: usize,
) -> Result<()> {
    let role = message_role(message);
    let timestamp = message
        .get("timestamp_ms")
        .and_then(explicit_ms)
        .or_else(|| message.get("timestamp").and_then(timestamp_ms));
    match role.as_str() {
        "system" => {
            let content = content_text(message.get("content").or_else(|| message.get("value")));
            if !content.is_empty() {
                push_event(
                    session,
                    turn_index,
                    timestamp,
                    EventKind::SystemOrState {
                        label: "system".to_owned(),
                        detail: content,
                    },
                    message,
                    EventFullPayload::default(),
                );
            }
        }
        "user" => {
            let content = content_text(message.get("content").or_else(|| message.get("value")));
            if !content.is_empty() {
                push_event(
                    session,
                    turn_index,
                    timestamp,
                    EventKind::UserPrompt { content },
                    message,
                    EventFullPayload::default(),
                );
            }
        }
        "reasoning" => push_reasoning(session, message, turn_index, timestamp),
        "function_call" => {
            push_reasoning(session, message, turn_index, timestamp);
            push_tool_call(session, message, 0, turn_index, timestamp, state)?;
            if message
                .get("observation")
                .is_some_and(|value| !value.is_null())
            {
                push_tool_result(session, message, turn_index, timestamp, state);
            }
        }
        "tool" => push_tool_result(session, message, turn_index, timestamp, state),
        _ => {
            push_reasoning(session, message, turn_index, timestamp);
            let content = content_text(message.get("content").or_else(|| message.get("value")));
            if !content.is_empty() {
                push_event(
                    session,
                    turn_index,
                    timestamp,
                    EventKind::AssistantOutput { content },
                    message,
                    EventFullPayload::default(),
                );
            }
            let calls = message
                .get("tool_calls")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .chain(
                    message
                        .get("function_call")
                        .filter(|value| !value.is_null()),
                )
                .chain(
                    message
                        .get("content")
                        .and_then(Value::as_array)
                        .into_iter()
                        .flatten()
                        .filter(|block| is_tool_call(block)),
                );
            let mut calls = calls.peekable();
            if calls.peek().is_none() && message.get("action").is_some_and(|value| !value.is_null())
            {
                push_tool_call(session, message, 0, turn_index, timestamp, state)?;
            }
            for (call_index, call) in calls.enumerate() {
                limit(call_index < remaining_events, "event count")?;
                push_tool_call(session, call, call_index, turn_index, timestamp, state)?;
            }
        }
    }
    Ok(())
}

fn message_role(message: &Value) -> String {
    let explicit_role = message
        .get("role")
        .or_else(|| message.get("from"))
        .or_else(|| message.get("type"))
        .and_then(Value::as_str);
    if explicit_role.is_none() {
        if message.get("action").is_some_and(|value| !value.is_null()) {
            return "function_call".to_owned();
        }
        if message
            .get("observation")
            .is_some_and(|value| !value.is_null())
        {
            return "tool".to_owned();
        }
    }
    let role = explicit_role.unwrap_or("assistant").to_ascii_lowercase();
    match role.as_str() {
        "human" => "user".to_owned(),
        "gpt" | "bot" | "model" => "assistant".to_owned(),
        "thought" | "thinking" => "reasoning".to_owned(),
        "function" | "function_call" | "tool_use" | "toolcall" | "action" => {
            "function_call".to_owned()
        }
        "observation" | "tool_result" | "toolresult" => "tool".to_owned(),
        other => other.to_owned(),
    }
}

fn is_tool_call(value: &Value) -> bool {
    value
        .get("type")
        .and_then(Value::as_str)
        .map(|kind| {
            matches!(
                kind,
                "tool_call" | "tool_use" | "toolCall" | "function_call"
            )
        })
        .unwrap_or(false)
}

fn push_reasoning(
    session: &mut ParsedSession,
    message: &Value,
    turn_index: u32,
    timestamp: Option<i64>,
) {
    let reasoning = reasoning_text(message);
    if !reasoning.is_empty() {
        push_event(
            session,
            turn_index,
            timestamp,
            EventKind::Reasoning {
                content: reasoning,
                summary: None,
                phase: None,
                token_count: None,
            },
            message,
            EventFullPayload::default(),
        );
    }
}

fn reasoning_text(message: &Value) -> String {
    let mut reasoning = ["reasoning_content", "thinking", "thought"]
        .into_iter()
        .find_map(|key| {
            message
                .get(key)
                .map(|value| content_text(Some(value)))
                .filter(|text| !text.is_empty())
        })
        .unwrap_or_default();
    if reasoning.is_empty() && message_role(message) == "reasoning" {
        reasoning = content_text(message.get("value").or_else(|| message.get("content")));
    }
    if reasoning.is_empty() {
        if let Some(blocks) = message.get("content").and_then(Value::as_array) {
            reasoning = blocks
                .iter()
                .filter(|block| {
                    block
                        .get("type")
                        .and_then(Value::as_str)
                        .map(|kind| matches!(kind, "thinking" | "reasoning"))
                        .unwrap_or(false)
                })
                .map(|block| content_text(Some(block)))
                .filter(|text| !text.is_empty())
                .collect::<Vec<_>>()
                .join("\n\n");
        }
    }
    reasoning
}

fn push_tool_call(
    session: &mut ParsedSession,
    call: &Value,
    call_index: usize,
    turn_index: u32,
    timestamp: Option<i64>,
    state: &mut MessageState,
) -> Result<()> {
    let raw_call = call;
    let decoded;
    let call = if call.get("value").and_then(Value::as_str).is_some()
        && call.get("name").is_none()
        && call.get("function").is_none()
    {
        match serde_json::from_str::<Value>(call["value"].as_str().unwrap_or_default()) {
            Ok(value) if value.is_object() => {
                decoded = value;
                &decoded
            }
            _ => call,
        }
    } else {
        call
    };
    let function = call.get("function").filter(|value| value.is_object());
    let call_id = ["id", "call_id", "tool_call_id"]
        .into_iter()
        .find_map(|key| call.get(key).and_then(scalar_string))
        .unwrap_or_else(|| format!("call-{turn_index}-{call_index}"));
    let has_explicit_name = function
        .and_then(|function| function.get("name"))
        .or_else(|| call.get("name"))
        .or_else(|| call.get("tool_name"))
        .and_then(scalar_string)
        .is_some();
    let has_explicit_arguments = ["arguments", "args", "input"]
        .into_iter()
        .any(|key| call.get(key).is_some_and(|value| !value.is_null()));
    let swe_command = call
        .get("action")
        .and_then(Value::as_str)
        .filter(|command| !command.is_empty() && !has_explicit_name && !has_explicit_arguments);
    let tool_name = if swe_command.is_some() {
        "Bash".to_owned()
    } else {
        function
            .and_then(|function| function.get("name"))
            .or_else(|| call.get("name"))
            .or_else(|| call.get("tool_name"))
            .or_else(|| call.get("action"))
            .and_then(scalar_string)
            .unwrap_or_else(|| "function".to_owned())
    };
    limit(
        call_id.len() <= MAX_ID_BYTES && tool_name.len() <= MAX_ID_BYTES,
        "tool identifier length",
    )?;
    let arguments = if let Some(command) = swe_command {
        json!({"command": command}).to_string()
    } else {
        function
            .and_then(|function| function.get("arguments"))
            .or_else(|| call.get("arguments"))
            .or_else(|| call.get("args"))
            .or_else(|| call.get("input"))
            .or_else(|| call.get("value"))
            .map(argument_text)
            .unwrap_or_else(|| "{}".to_owned())
    };
    let arguments_json = serde_json::from_str::<Value>(&arguments).ok();
    let category = tool_category(&tool_name);
    let command = arguments_json
        .as_ref()
        .and_then(|args| args.get("command").or_else(|| args.get("cmd")))
        .and_then(scalar_string);
    let target_path = arguments_json.as_ref().and_then(|args| {
        ["path", "file_path", "filename"]
            .into_iter()
            .find_map(|key| args.get(key).and_then(scalar_string))
    });
    let spawn_hint = if category == ToolCategory::Subagent {
        Some(SpawnHint {
            harness: HarnessKind::HfDataset,
            native_id: None,
            cwd: arguments_json
                .as_ref()
                .and_then(|args| args.get("cwd"))
                .and_then(scalar_string),
            model: arguments_json
                .as_ref()
                .and_then(|args| args.get("model"))
                .and_then(scalar_string),
            prompt: arguments_json
                .as_ref()
                .and_then(|args| args.get("prompt").or_else(|| args.get("task")))
                .and_then(scalar_string),
        })
    } else {
        None
    };
    let (arguments_preview, _) = preview(&arguments);
    state.tool_names.insert(call_id.clone(), tool_name.clone());
    state.last_call = Some((call_id.clone(), tool_name.clone()));
    push_event(
        session,
        turn_index,
        timestamp,
        EventKind::ToolCall {
            call_id,
            tool_name,
            category,
            arguments_preview,
            command,
            target_path,
            spawn_hint,
        },
        raw_call,
        EventFullPayload {
            arguments: Some(arguments),
            ..EventFullPayload::default()
        },
    );
    Ok(())
}

fn push_tool_result(
    session: &mut ParsedSession,
    message: &Value,
    turn_index: u32,
    timestamp: Option<i64>,
    state: &MessageState,
) {
    let fallback = state.last_call.as_ref();
    let call_id = ["tool_call_id", "call_id", "tool_use_id", "cause"]
        .into_iter()
        .find_map(|key| message.get(key).and_then(scalar_string))
        .or_else(|| fallback.map(|(id, _)| id.clone()))
        .unwrap_or_else(|| format!("call-{turn_index}-0"));
    let tool_name = message
        .get("name")
        .or_else(|| message.get("tool_name"))
        .and_then(scalar_string)
        .or_else(|| state.tool_names.get(&call_id).cloned())
        .or_else(|| fallback.map(|(_, name)| name.clone()))
        .unwrap_or_else(|| "tool".to_owned());
    let output = ["content", "observation", "output", "value"]
        .into_iter()
        .find_map(|key| {
            message
                .get(key)
                .map(|value| content_text(Some(value)))
                .filter(|text| !text.is_empty())
        })
        .unwrap_or_default();
    let exit_code = message
        .get("exit_code")
        .or_else(|| message.get("returncode"))
        .and_then(Value::as_i64)
        .and_then(|code| i32::try_from(code).ok());
    let is_error = message
        .get("is_error")
        .or_else(|| message.get("isError"))
        .and_then(boolean)
        .or_else(|| {
            message
                .get("error")
                .map(|error| !error.is_null() && error != &Value::Bool(false))
        })
        .or_else(|| {
            message
                .get("status")
                .and_then(Value::as_str)
                .map(|status| status.eq_ignore_ascii_case("error"))
        })
        .unwrap_or_else(|| exit_code.is_some_and(|code| code != 0));
    let diff = message.get("diff").and_then(scalar_string);
    let (output_preview, has_more) = preview(&output);
    let diff_preview = diff.as_deref().map(|diff| preview(diff).0);
    push_event(
        session,
        turn_index,
        timestamp,
        EventKind::ToolResult {
            call_id,
            tool_name,
            is_error,
            exit_code,
            output_preview,
            output_byte_len: output.len(),
            has_more,
            diff_preview,
        },
        message,
        EventFullPayload {
            output: Some(output),
            diff,
            ..EventFullPayload::default()
        },
    );
}

fn push_event(
    session: &mut ParsedSession,
    turn_index: u32,
    timestamp_ms: Option<i64>,
    kind: EventKind,
    raw: &Value,
    mut payload: EventFullPayload,
) {
    let index = session.events.len() as u32;
    session.events.push(TrajectoryEvent {
        id: format!("{}:event:{index}", session.summary.id),
        index,
        turn_index,
        timestamp_ms,
        duration_ms: None,
        kind,
    });
    payload.session_id = session.summary.id.clone();
    payload.event_index = index;
    let mut raw = raw.clone();
    scrub_dates(&mut raw, &["timestamp", "timestamp_ms", "started_at_ms"]);
    payload.raw = Some(raw);
    session.payloads.push(payload);
}

fn finalize_summary(session: &mut ParsedSession, start: Option<i64>) {
    session.summary.step_count = session.events.len() as u32;
    session.summary.reasoning_step_count = session
        .events
        .iter()
        .filter(|event| matches!(event.kind, EventKind::Reasoning { .. }))
        .count() as u32;
    session.summary.tool_call_count = session
        .events
        .iter()
        .filter(|event| matches!(event.kind, EventKind::ToolCall { .. }))
        .count() as u32;
    session.summary.error_count = session
        .events
        .iter()
        .filter(|event| matches!(event.kind, EventKind::ToolResult { is_error: true, .. }))
        .count() as u32;
    session.summary.subagent_count = session
        .events
        .iter()
        .filter(|event| {
            matches!(
                event.kind,
                EventKind::ToolCall {
                    category: ToolCategory::Subagent,
                    ..
                } | EventKind::SubagentSpawn { .. }
            )
        })
        .count() as u32;
    let timestamps = session.events.iter().filter_map(|event| event.timestamp_ms);
    session.summary.started_at_ms = start.or_else(|| timestamps.clone().min()).unwrap_or(0);
    if let Some(last) = timestamps.max() {
        session.summary.ended_at_ms = Some(last);
        session.summary.duration_ms =
            Some(last.saturating_sub(session.summary.started_at_ms).max(0));
    }
}

fn content_text(value: Option<&Value>) -> String {
    match value {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(text)) => text.clone(),
        Some(Value::Array(blocks)) => blocks
            .iter()
            .filter(|block| {
                !block
                    .get("type")
                    .and_then(Value::as_str)
                    .map(|kind| {
                        matches!(
                            kind,
                            "thinking" | "reasoning" | "tool_use" | "tool_call" | "toolCall"
                        )
                    })
                    .unwrap_or(false)
            })
            .map(|block| content_text(Some(block)))
            .filter(|text| !text.is_empty())
            .collect::<Vec<_>>()
            .join("\n"),
        Some(value @ Value::Object(object)) => {
            for key in ["text", "content", "thinking", "value"] {
                if let Some(value) = object.get(key) {
                    return content_text(Some(value));
                }
            }
            value.to_string()
        }
        Some(other) => other.to_string(),
    }
}

fn argument_text(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        Value::Null => "{}".to_owned(),
        other => other.to_string(),
    }
}

fn scalar_string(value: &Value) -> Option<String> {
    match value {
        Value::String(text) if !text.is_empty() => Some(text.clone()),
        Value::Number(number) => Some(number.to_string()),
        Value::Bool(value) => Some(value.to_string()),
        Value::Object(object) => object
            .get("id")
            .or_else(|| object.get("name"))
            .and_then(scalar_string),
        _ => None,
    }
}

fn numeric(value: &Value) -> Option<f64> {
    value
        .as_f64()
        .or_else(|| value.as_str().and_then(|text| text.parse().ok()))
}

fn boolean(value: &Value) -> Option<bool> {
    value
        .as_bool()
        .or_else(|| match value.as_str()?.to_ascii_lowercase().as_str() {
            "true" | "1" | "yes" | "resolved" => Some(true),
            "false" | "0" | "no" | "unresolved" => Some(false),
            _ => None,
        })
}

fn explicit_ms(value: &Value) -> Option<i64> {
    value
        .as_i64()
        .or_else(|| value.as_str()?.parse().ok())
        .filter(|&ms| valid_date(ms))
}

fn timestamp_ms(value: &Value) -> Option<i64> {
    let number = explicit_ms(value)?;
    if number.unsigned_abs() < 100_000_000_000 {
        number.checked_mul(1000)
    } else {
        Some(number)
    }
}

fn message_usage(message: &Value) -> Option<&Value> {
    message
        .get("usage")
        .or_else(|| message.pointer("/extra/response/usage"))
        .filter(|usage| usage.is_object())
}

fn apply_usage(total: &mut TokenUsage, usage: &Value) {
    total.input_tokens += usage_number(usage, &["input_tokens", "prompt_tokens", "input"]);
    total.output_tokens += usage_number(usage, &["output_tokens", "completion_tokens", "output"]);
    total.reasoning_tokens += usage_number(usage, &["reasoning_tokens", "reasoning"]).max(
        usage_number(usage, &["output_tokens_details.reasoning_tokens"]),
    );
    total.cached_tokens += usage_number(usage, &["cached_tokens", "cache_read", "cacheRead"]).max(
        usage_number(usage, &["prompt_tokens_details.cached_tokens"]),
    );
    let cost = ["cost_usd", "total_cost", "cost"]
        .into_iter()
        .find_map(|key| usage.get(key).and_then(numeric))
        .or_else(|| usage.pointer("/cost/total").and_then(numeric));
    if let Some(cost) = cost {
        total.cost_usd = Some(total.cost_usd.unwrap_or(0.0) + cost);
    }
}

fn usage_number(usage: &Value, keys: &[&str]) -> u64 {
    keys.iter()
        .find_map(|key| {
            let value = if key.contains('.') {
                let mut parts = key.split('.');
                usage.pointer(&format!(
                    "/{}/{}",
                    parts.next().unwrap_or_default(),
                    parts.next().unwrap_or_default()
                ))
            } else {
                usage.get(*key)
            }?;
            value
                .as_u64()
                .or_else(|| value.as_f64().map(|number| number.max(0.0) as u64))
        })
        .unwrap_or(0)
}

fn preview(text: &str) -> (String, bool) {
    if text.len() <= PREVIEW_LIMIT {
        return (text.to_owned(), false);
    }
    let mut end = PREVIEW_LIMIT;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    (text[..end].to_owned(), true)
}

// The index stores either a normalized event or the adapter's original
// message. A single original message may contain both reasoning and output.
pub(crate) fn full_text<'a>(
    preview: &'a str,
    raw: Option<&Value>,
    harness: HarnessKind,
    reasoning: bool,
) -> std::borrow::Cow<'a, str> {
    let Some((prefix, raw)) = preview.strip_suffix('…').zip(raw) else {
        return preview.into();
    };
    let matches_preview = |full: &String| full.len() > preview.len() && full.starts_with(prefix);
    let text = match harness {
        _ if raw.get("kind").is_some() && raw.get("turn_index").is_some() => {
            raw_string(Some(raw), &["content", "detail"])
        }
        // Pi emits individual assistant blocks, DSH individual stream entries.
        HarnessKind::Pi => {
            let message = &raw["message"];
            match (message["role"].as_str(), message["content"].as_array()) {
                (Some("assistant"), Some(blocks)) => blocks
                    .iter()
                    .filter(|block| block["type"] == if reasoning { "thinking" } else { "text" })
                    .map(|block| content_text(Some(block)))
                    .find(matches_preview),
                _ => raw_string(Some(message), &["content"]),
            }
        }
        HarnessKind::DeepseekHarness => {
            let data = raw.get("data").unwrap_or(raw);
            data["stream"]
                .as_array()
                .into_iter()
                .flatten()
                .map(crate::dsh::stream_text)
                .find(matches_preview)
                .or_else(|| {
                    raw_string(
                        Some(data.get("message").unwrap_or(data)),
                        &["content", "text"],
                    )
                })
        }
        HarnessKind::OpenCode => {
            raw_string(Some(raw), &["text", "reasoning", "content", "description"])
        }
        HarnessKind::MiniSweAgent if reasoning => {
            raw_string(Some(raw), &["reasoning_content", "thinking"]).or_else(|| {
                raw["content"]
                    .as_str()
                    .map(|s| crate::mini_swe::split_bash_blocks(s).0)
            })
        }
        HarnessKind::HfDataset if reasoning => Some(reasoning_text(raw)),
        _ => raw_string(Some(raw), &["content", "value", "detail"]),
    };
    text.filter(matches_preview)
        .map_or_else(|| preview.into(), Into::into)
}

fn export_session(session: &ParsedSession) -> Value {
    let payloads = session
        .payloads
        .iter()
        .map(|payload| (payload.event_index, payload))
        .collect::<HashMap<_, _>>();
    let mut messages = Vec::new();
    for event in &session.events {
        let payload = payloads.get(&event.index).copied();
        let raw = payload.and_then(|payload| payload.raw.as_ref());
        let harness = session.summary.harness;
        match &event.kind {
            EventKind::UserPrompt { content } => messages
                .push(json!({"role": "user", "content": full_text(content, raw, harness, false)})),
            EventKind::SystemOrState { label, detail } => {
                messages.push(json!({"role": "system", "name": label, "content": full_text(detail, raw, harness, false)}));
            }
            EventKind::Reasoning { content, .. } => {
                let assistant = ensure_assistant(&mut messages);
                append_text(
                    assistant,
                    "reasoning_content",
                    &full_text(content, raw, harness, true),
                );
            }
            EventKind::AssistantOutput { content } => {
                let assistant = ensure_assistant(&mut messages);
                append_text(
                    assistant,
                    "content",
                    &full_text(content, raw, harness, false),
                );
            }
            EventKind::ToolCall {
                call_id,
                tool_name,
                arguments_preview,
                ..
            } => {
                let arguments = payload
                    .and_then(|payload| payload.arguments.clone())
                    .or_else(|| raw_string(raw, &["arguments", "args", "input"]))
                    .unwrap_or_else(|| arguments_preview.clone());
                let assistant = ensure_assistant(&mut messages);
                assistant["tool_calls"]
                    .as_array_mut()
                    .expect("initialized tool_calls")
                    .push(json!({
                        "id": call_id,
                        "type": "function",
                        "function": {"name": tool_name, "arguments": arguments}
                    }));
            }
            EventKind::ToolResult {
                call_id,
                tool_name,
                is_error,
                exit_code,
                output_preview,
                diff_preview,
                ..
            } => {
                let output = payload
                    .and_then(|payload| payload.output.clone())
                    .or_else(|| raw_string(raw, &["content", "output", "observation"]))
                    .unwrap_or_else(|| output_preview.clone());
                let diff = payload
                    .and_then(|payload| payload.diff.clone())
                    .or_else(|| diff_preview.clone());
                let mut message = json!({
                    "role": "tool",
                    "tool_call_id": call_id,
                    "name": tool_name,
                    "content": output,
                });
                if *is_error {
                    message["is_error"] = Value::Bool(true);
                }
                if let Some(exit_code) = exit_code {
                    message["exit_code"] = json!(exit_code);
                }
                if let Some(diff) = diff {
                    message["diff"] = Value::String(diff);
                }
                messages.push(message);
            }
            EventKind::SubagentSpawn { link } => {
                messages.push(json!({
                    "role": "system",
                    "name": "subagent_spawn",
                    "content": serde_json::to_string(link).unwrap_or_default(),
                }));
            }
        }
    }
    for message in &messages {
        debug_assert!(
            message.get("role").and_then(Value::as_str) != Some("assistant")
                || !message["content"].as_str().unwrap_or_default().is_empty()
                || !message["reasoning_content"]
                    .as_str()
                    .unwrap_or_default()
                    .is_empty()
                || !message["tool_calls"].as_array().is_none_or(Vec::is_empty)
        );
    }

    let mut row = Map::new();
    row.insert("session_id".to_owned(), json!(session.summary.id));
    row.insert("instance_id".to_owned(), json!(session.summary.native_id));
    row.insert("harness".to_owned(), json!(session.summary.harness));
    row.insert(
        "dataset_name".to_owned(),
        json!(session.summary.dataset_name),
    );
    if session.summary.harness == HarnessKind::HfDataset
        && versioned_owner(&session.summary.native_id).is_some()
    {
        row.insert("stratum_title".to_owned(), json!(session.summary.title));
    }
    row.insert("model".to_owned(), json!(session.summary.model));
    row.insert("token_usage".to_owned(), json!(session.summary.token_usage));
    row.insert("reward".to_owned(), json!(session.summary.reward));
    row.insert("resolved".to_owned(), json!(session.summary.resolved));
    for tag in &session.summary.tags {
        if let Some((key, value)) = tag.split_once(':') {
            if matches!(key, "repo" | "split") {
                row.insert(key.to_owned(), json!(value));
            }
        }
    }
    row.insert("messages".to_owned(), Value::Array(messages));
    Value::Object(row)
}

fn ensure_assistant(messages: &mut Vec<Value>) -> &mut Value {
    if messages
        .last()
        .and_then(|message| message.get("role"))
        .and_then(Value::as_str)
        != Some("assistant")
    {
        messages.push(json!({
            "role": "assistant",
            "content": "",
            "reasoning_content": "",
            "tool_calls": [],
        }));
    }
    messages.last_mut().expect("assistant was inserted")
}

fn append_text(message: &mut Value, key: &str, text: &str) {
    if let Value::String(current) = &mut message[key] {
        if !current.is_empty() && !text.is_empty() {
            current.push_str("\n\n");
        }
        current.push_str(text);
    }
}

fn raw_string(raw: Option<&Value>, keys: &[&str]) -> Option<String> {
    keys.iter().find_map(|key| {
        raw?.get(*key)
            .map(|value| content_text(Some(value)))
            .filter(|text| !text.is_empty())
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::write::GzEncoder;
    use flate2::Compression;
    use parquet::data_type::{BoolType, ByteArray, ByteArrayType, DoubleType};
    use parquet::file::writer::SerializedFileWriter;
    use parquet::schema::parser::parse_message_type;
    use std::sync::Arc;
    use tempfile::{Builder, TempDir};

    fn write_temp(suffix: &str, text: &str) -> tempfile::NamedTempFile {
        let mut file = Builder::new().suffix(suffix).tempfile().unwrap();
        file.write_all(text.as_bytes()).unwrap();
        file
    }

    fn import_text(text: &str) -> (ImportReport, Vec<ParsedSession>) {
        let file = write_temp(".jsonl", text);
        import_dataset(&[file.path().display().to_string()], Some("bench")).unwrap()
    }

    #[test]
    fn failed_serialization_or_interrupted_write_discards_staging() -> Result<()> {
        let dir = TempDir::new()?;
        let output = dir.path().join("out.jsonl");
        for exists in [false, true] {
            if exists {
                fs::write(&output, "original")?;
            }
            for interrupted in [false, true] {
                let err = atomic_export(
                    &output,
                    exists,
                    |_| Ok(()),
                    |file| {
                        file.write_all(b"first row\n")?;
                        if interrupted {
                            return Err(io::Error::from(io::ErrorKind::Interrupted).into());
                        }
                        // JSON cannot serialize a tuple as an object key.
                        serde_json::to_writer(file, &HashMap::from([((0, 1), "value")]))?;
                        Ok(2)
                    },
                )
                .unwrap_err();
                assert!(if interrupted {
                    err.is::<io::Error>()
                } else {
                    err.is::<serde_json::Error>()
                });
                assert_eq!(fs::read_dir(dir.path())?.count(), usize::from(exists));
                if exists {
                    assert_eq!(fs::read_to_string(&output)?, "original");
                }
            }
        }
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn failed_sync_does_not_publish_or_leave_temporary_files() -> Result<()> {
        use std::os::{fd::OwnedFd, unix::net::UnixStream};
        let dir = TempDir::new()?;
        let output = dir.path().join("out.jsonl");
        fs::write(&output, "original")?;
        let err = atomic_export(
            &output,
            true,
            |_| Ok(()),
            |file| {
                file.write_all(b"new")?;
                // A socket cannot be synced. Substitute it only after the writes.
                *file = File::from(OwnedFd::from(UnixStream::pair()?.0));
                Ok(1)
            },
        )
        .unwrap_err();
        assert_eq!(err.to_string(), "syncing exported dataset");
        assert_eq!(fs::read_to_string(&output)?, "original");
        assert_eq!(fs::read_dir(dir.path())?.count(), 1);
        Ok(())
    }

    #[test]
    fn publication_does_not_replace_a_late_arrival_or_a_new_hard_link() -> Result<()> {
        let dir = TempDir::new()?;
        for force in [false, true] {
            let path = dir.path().join(format!("out-{force}.jsonl"));
            let result = atomic_export(
                &path,
                force,
                |_| Ok(()),
                |file| {
                    file.write_all(b"new")?;
                    fs::write(&path, "other")?;
                    Ok(1)
                },
            );
            assert!(result.is_err());
            assert_eq!(fs::read_to_string(&path)?, "other");
            let alias = path.with_extension("link");
            let result = atomic_export(
                &path,
                true,
                |_| Ok(()),
                |file| {
                    file.write_all(b"new")?;
                    fs::hard_link(&path, &alias)?;
                    Ok(1)
                },
            );
            assert!(result.is_err());
            assert_eq!(fs::read_to_string(&path)?, "other");
            assert_eq!(fs::read_to_string(&alias)?, "other");
        }
        assert_eq!(fs::read_dir(dir.path())?.count(), 4);
        Ok(())
    }

    #[test]
    fn extension_is_checked_before_open_and_link_count_on_the_open_handle() -> Result<()> {
        let dir = TempDir::new()?;
        let absent = dir.path().join("missing.csv");
        let (report, _) = import_dataset(&[absent.display().to_string()], None)?;
        assert!(report.errors[0].contains("unsupported dataset extension"));
        let path = dir.path().join("rows.jsonl");
        fs::write(&path, r#"{"messages":[{"role":"user","content":"hello"}]}"#)?;
        let checked = import_path(&path)?;
        fs::hard_link(&path, dir.path().join("alias.jsonl"))?;
        assert!(open_dataset(&checked).is_err());
        let (report, sessions) = import_dataset(&[path.display().to_string()], None)?;
        assert!(sessions.is_empty());
        assert_eq!(report.errors.len(), 1);
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn imports_do_not_follow_substituted_links_or_wait_for_fifo_writers() -> Result<()> {
        use std::{os::unix::fs::symlink, process::Command, sync::mpsc, time::Duration};
        let dir = TempDir::new()?;
        let path = dir.path().join("input.jsonl");
        let other = dir.path().join("other.jsonl");
        fs::write(
            &other,
            r#"{"messages":[{"role":"user","content":"other"}]}"#,
        )?;
        fs::write(&path, "original")?;
        let checked = import_path(&path)?;
        fs::remove_file(&path)?;
        symlink(&other, &path)?;
        assert!(import_path(&path).is_err());
        assert!(import_file(&checked, &Dataset::new("test"), &mut Import::default()).is_err());
        assert!(open_dataset(Path::new("/dev/null")).is_err());

        let mut paths = Vec::new();
        for ext in ["jsonl", "json.gz", "jsonl.zst", "parquet", "csv"] {
            let fifo = dir.path().join(format!("pipe.{ext}"));
            assert!(Command::new("mkfifo").arg(&fifo).status()?.success());
            paths.push(fifo.display().to_string());
        }
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || tx.send(import_dataset(&paths, None)).unwrap());
        let (report, sessions) = rx.recv_timeout(Duration::from_secs(3))??;
        assert!(sessions.is_empty());
        assert_eq!(report.errors.len(), 5);
        assert!(report.errors[4].contains("unsupported dataset extension"));
        Ok(())
    }

    fn serialized(session: &ParsedSession) -> String {
        serde_json::to_string(&(
            &session.summary,
            &session.events,
            &session.payloads,
            &session.edges,
        ))
        .unwrap()
    }

    #[test]
    fn all_text_formats_scrub_metadata_encoded_messages_raw_calls_and_previews() -> Result<()> {
        let key = "sk-proj-opaqueexample123";
        let args = json!({
            "cwd":key, "model":key, "prompt":key, "path":key,
            "command":"TOKEN=private-command",
            "nested":json!({"secret_access_key":"private-argument"}).to_string()
        });
        let messages = json!([
            {"role":"user","content":key,"credentialID":"private-credential"},
            {"role":"assistant","content":key,"reasoning_content":key,
             "tool_calls":[{"id":key,"function":{"name":"agent","arguments":args.to_string()}}]},
            {"role":"tool","tool_call_id":key,"content":format!("password=private-output {}", "z".repeat(5000)),
             "diff":"TOKEN=private-diff"},
            {"from":"function_call","value":json!({"name":key,"arguments":args}).to_string()}
        ]);
        for suffix in [
            ".json",
            ".json.gz",
            ".json.zst",
            ".jsonl",
            ".jsonl.gz",
            ".jsonl.zst",
        ] {
            let row = json!({"instance_id":key,"session_id":key,"model":key,"repo":key,"split":key,
                "messages":if suffix.starts_with(".jsonl") {messages.clone()} else {Value::String(messages.to_string())}});
            let source = if suffix.starts_with(".jsonl") {
                row.to_string()
            } else {
                json!([row]).to_string()
            };
            let mut file = Builder::new().suffix(suffix).tempfile()?;
            if suffix.ends_with(".gz") {
                let mut encoder = GzEncoder::new(&mut file, Compression::fast());
                encoder.write_all(source.as_bytes())?;
                encoder.finish()?;
            } else if suffix.ends_with(".zst") {
                zstd::stream::copy_encode(source.as_bytes(), &mut file, 1)?;
            } else {
                file.write_all(source.as_bytes())?;
            }
            let (report, sessions) =
                import_dataset(&[file.path().display().to_string()], Some(key))?;
            assert!(report.errors.is_empty(), "{suffix} {:?}", report.errors);
            assert_eq!(report.dataset_name, "[REDACTED]");
            assert_eq!(sessions.len(), 1);
            let session = &sessions[0];
            assert_eq!(session.summary.tool_call_count, 2);
            assert_eq!(session.summary.reasoning_step_count, 1);
            assert_eq!(session.events.len(), session.payloads.len());
            let stored = serialized(session);
            for secret in [key, "private-"] {
                assert!(!stored.contains(secret), "{suffix} leaked {secret}");
                assert!(!export_session(session).to_string().contains(secret));
            }
            let arguments: Value =
                serde_json::from_str(session.payloads[3].arguments.as_ref().unwrap())?;
            assert_eq!(arguments["command"], "TOKEN=[REDACTED]");
            let nested: Value = serde_json::from_str(arguments["nested"].as_str().unwrap())?;
            assert_eq!(nested["secret_access_key"], "[REDACTED]");
            assert!(session.payloads[4].output.as_ref().unwrap().len() > PREVIEW_LIMIT);
        }
        Ok(())
    }

    #[test]
    fn scrub_legacy_parsed_session_refreshes_references_and_previews() -> Result<()> {
        let (_, mut sessions) = import_text(
            r#"{"id":"legacy","messages":[{"role":"assistant","tool_calls":[{"name":"bash"}]},{"role":"tool","content":"done"}]}"#,
        );
        let session = &mut sessions[0];
        let key = "sk-legacysecret1234";
        session.summary.dataset_name = Some("test:v1".into());
        session.summary.model = Some(key.into());
        session.summary.started_at_ms = i64::MIN;
        set_native_id(session, format!("test:v1:{key}"));
        session.payloads[0].arguments =
            Some(json!({"secret_access_key":"opaque-value"}).to_string());
        session.payloads[0].raw = Some(json!({"password":key,"timestamp":i64::MAX}));
        session.payloads[1].output = Some(format!("TOKEN={key}"));
        if let EventKind::ToolCall {
            arguments_preview, ..
        } = &mut session.events[0].kind
        {
            *arguments_preview = "opaque-value…".into();
        }
        redact::parsed_session(session)?;
        let once = serialized(session);
        assert!(!once.contains(key) && !once.contains("opaque-value"));
        assert!(!once.contains(&i64::MAX.to_string()));
        assert_eq!(session.summary.started_at_ms, 0);
        assert!(session.summary.id.starts_with("hf:v2."));
        assert!(!session.summary.id.contains("[REDACTED]"));
        assert_eq!(
            versioned_owner(&session.summary.native_id),
            Some(Dataset::new("test:v1").owner.as_str())
        );
        assert!(session
            .payloads
            .iter()
            .all(|p| p.session_id == session.summary.id));
        assert!(session
            .events
            .iter()
            .all(|e| e.id.starts_with(&session.summary.id)));
        redact::parsed_session(session)?;
        assert_eq!(serialized(session), once);
        Ok(())
    }

    #[test]
    fn invalid_timestamps_never_reach_summary_or_events() {
        let (_, epoch) = import_text(
            r#"{"started_at_ms":0,"messages":[{"timestamp_ms":123,"content":"test"}]}"#,
        );
        assert_eq!(epoch[0].summary.started_at_ms, 0);
        assert_eq!(epoch[0].summary.duration_ms, Some(123));
        for invalid in [
            i64::MIN,
            -MAX_DATE_MS - 1,
            MAX_DATE_MS + 1,
            9_000_000_000_000_000,
            i64::MAX,
        ] {
            let row = json!({"started_at_ms":invalid,"timestamp_ms":invalid.to_string(),"timestamp":invalid,
                "messages":[{"role":"user","content":"text","timestamp":invalid},
                            {"role":"assistant","content":"ok","timestamp_ms":invalid.to_string()}]});
            let (_, sessions) = import_text(&row.to_string());
            let session = &sessions[0];
            assert_eq!(session.summary.started_at_ms, 0);
            assert_eq!(session.summary.ended_at_ms, None);
            assert_eq!(session.summary.duration_ms, None);
            assert!(session.events.iter().all(|e| e.timestamp_ms.is_none()));
            assert!(!serialized(session).contains(&invalid.to_string()));
        }
        let row = json!({"started_at_ms":-MAX_DATE_MS,
            "messages":[{"role":"user","content":"text","timestamp":-2_208_988_800_i64},
                        {"role":"assistant","content":"ok","timestamp":MAX_DATE_MS}]});
        let (_, sessions) = import_text(&row.to_string());
        assert_eq!(sessions[0].summary.started_at_ms, -MAX_DATE_MS);
        assert_eq!(sessions[0].events[0].timestamp_ms, Some(-2_208_988_800_000));
        assert_eq!(sessions[0].summary.ended_at_ms, Some(MAX_DATE_MS));
        assert_eq!(sessions[0].summary.duration_ms, Some(2 * MAX_DATE_MS));
    }

    #[test]
    fn large_fanout_and_duplicate_ids_have_linear_storage() {
        let calls = vec![json!({"name":"bash","arguments":{"command":"ls"}}); 4096];
        let input =
            json!({"id":"fanout","messages":[{"role":"assistant","tool_calls":calls}]}).to_string();
        let start = std::time::Instant::now();
        let (_, sessions) = import_text(&input);
        let elapsed = start.elapsed();
        let raw_bytes: usize = sessions[0]
            .payloads
            .iter()
            .map(|p| p.raw.as_ref().unwrap().to_string().len())
            .sum();
        assert_eq!(sessions[0].events.len(), 4096);
        assert!(raw_bytes <= input.len());
        eprintln!(
            "HF 4096 calls: {elapsed:?}, {} input bytes, {raw_bytes} raw bytes",
            input.len()
        );

        let repeated = "{\"id\":\"same\",\"messages\":[{\"role\":\"user\",\"content\":\"ok\"}]}\n"
            .repeat(10_000);
        let start = std::time::Instant::now();
        let (report, sessions) = import_text(&repeated);
        eprintln!("HF 10000 duplicate IDs: {:?}", start.elapsed());
        assert!(report.errors.is_empty());
        assert_eq!(sessions.len(), 10_000);
        assert_eq!(sessions[0].summary.id, "hf:bench:same");
        assert!(sessions[9999].summary.id.ends_with(".duplicate-10000"));
        assert!(versioned_owner(&sessions[9999].summary.native_id).is_some());
        assert_eq!(
            sessions[9999].payloads[0].session_id,
            sessions[9999].summary.id
        );
    }

    #[test]
    fn oversized_compressed_records_stop_before_full_expansion_and_errors_are_bounded() -> Result<()>
    {
        let start = std::time::Instant::now();
        let mut file = Builder::new().suffix(".jsonl.zst").tempfile()?;
        zstd::stream::copy_encode(
            std::io::repeat(b'x').take((MAX_RECORD_BYTES * 2) as u64),
            &mut file,
            1,
        )?;
        let err = import_dataset(&[file.path().display().to_string()], None).unwrap_err();
        assert!(err.to_string().contains("record byte"));
        eprintln!(
            "HF oversized zstd record: {:?}, {} compressed bytes",
            start.elapsed(),
            file.as_file().metadata()?.len()
        );

        let (report, sessions) = import_text(
            &("bad\n".repeat(MAX_ERRORS * 20) + r#"{"messages":[{"content":"valid"}]}"#),
        );
        assert_eq!(report.errors.len(), MAX_ERRORS);
        assert!(report.errors.last().unwrap().contains("limit"));
        assert_eq!(sessions.len(), 1);
        let mut import = Import {
            decoded: MAX_DECODED_BYTES - 1,
            records: MAX_RECORDS,
            events: MAX_EVENTS,
            ..Default::default()
        };
        assert!(import.charge(2).is_err());
        assert!(import.record().is_err());
        assert!(import
            .row(
                json!({"messages":[{"content":"x"}]}),
                1,
                Path::new("row.json"),
                &Dataset::new("x")
            )
            .is_err());
        Ok(())
    }

    #[test]
    fn limits_span_files_and_invalid_json_does_not_reserve_ids() -> Result<()> {
        let row = r#"{"id":"one","messages":[{"content":"hello"}]}"#;
        let invalid = write_temp(".json", &format!("[{row},"));
        let valid = write_temp(".jsonl", row);
        let (report, sessions) = import_dataset(
            &[
                invalid.path().display().to_string(),
                valid.path().display().to_string(),
            ],
            Some("bench"),
        )?;
        assert_eq!(report.errors.len(), 1);
        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0].summary.id, "hf:bench:one");
        let mut import = Import {
            decoded: MAX_DECODED_BYTES - row.len(),
            ..Default::default()
        };
        import_file(valid.path(), &Dataset::new("one"), &mut import)?;
        let err = import_file(valid.path(), &Dataset::new("two"), &mut import).unwrap_err();
        assert!(err.to_string().contains("decoded byte"));
        let mut retained = PayloadBudget(MAX_RETAINED_BYTES);
        assert!(retained.add(&sessions[0].payloads).is_err());
        assert!(!fits_json_budget("{}".repeat(180_000).as_bytes()));
        assert!(fits_json_budget(
            json!("\"{}".repeat(180_000)).to_string().as_bytes()
        ));
        Ok(())
    }

    #[test]
    fn dataset_qualification_handles_legacy_exports_and_reserved_suffixes() -> Result<()> {
        let row = json!({"instance_id":"test:v1:result","session_id":"hf:test:v1:result",
            "dataset_name":"test:v1","harness":"hf_dataset","messages":[{"content":"test"}]});
        let file = write_temp(".json", &row.to_string());
        let (_, sessions) = import_dataset(&[file.path().display().to_string()], Some("test:v1"))?;
        let dataset = Dataset::new("test:v1");
        assert_eq!(
            sessions[0].summary.native_id,
            dataset.single("result", "result")
        );
        assert_eq!(
            versioned_owner(&sessions[0].summary.native_id),
            Some(dataset.owner.as_str())
        );

        let row = r#"{"id":"same","messages":[{"content":"x"}]}"#;
        let attempt =
            r#"{"instance_id":"same","session_id":"duplicate-2","messages":[{"content":"y"}]}"#;
        let (_, sessions) = import_text(&format!("{row}\n{row}\n{attempt}"));
        assert!(sessions[1].summary.id.ends_with(".duplicate-2"));
        assert_ne!(sessions[2].summary.id, sessions[1].summary.id);
        assert_eq!(sessions[2].summary.title, "same:duplicate-2");
        let exported = sessions
            .iter()
            .map(|s| export_session(s).to_string())
            .collect::<Vec<_>>()
            .join("\n");
        let (_, again) = import_text(&exported);
        assert_eq!(again.len(), sessions.len());
        assert!(sessions
            .iter()
            .zip(&again)
            .all(|(a, b)| a.summary.id == b.summary.id));
        Ok(())
    }

    #[test]
    fn legacy_cleanup_keeps_distinct_owners_and_matches_single_source_imports() -> Result<()> {
        let secret_a = "sk-privatename11111";
        let secret_b = "sk-privatename22222";
        let mut destinations = std::collections::HashSet::new();
        for (dataset, source) in [
            ("bench", "plain"),
            ("bench", "a:b"),
            ("bench", "a%3Ab"),
            ("test:v1", "result"),
            ("test%3Av1", "result"),
            (secret_a, "same"),
            (secret_b, "same"),
            ("[REDACTED]", "same"),
            ("bench", secret_a),
            ("bench", secret_b),
            ("bench", "[REDACTED]"),
        ] {
            let mut session = ParsedSession::new(SessionSummary::new(
                HarnessKind::HfDataset,
                format!("{dataset}:{source}"),
                "legacy.jsonl",
            ));
            session.summary.dataset_name = Some(dataset.to_owned());
            session.summary.title = source.into();
            redact::parsed_session(&mut session)?;
            let canonical = &session.summary.id;
            assert!(destinations.insert(canonical.clone()));
            assert!(!canonical.contains("[REDACTED]"));
            let once = serialized(&session);
            assert!(!once.contains(secret_a) && !once.contains(secret_b));
            let file = write_temp(
                ".jsonl",
                &json!({"instance_id":source,"messages":[{"content":"ok"}]}).to_string(),
            );
            let (_, fresh) = import_dataset(&[file.path().display().to_string()], Some(dataset))?;
            assert_eq!(canonical, &fresh[0].summary.id);
            redact::parsed_session(&mut session)?;
            assert_eq!(serialized(&session), once);
        }
        // Nonstandard legacy records still need distinct destinations even
        // when neither has enough metadata to determine its original owner.
        for source in [secret_a, secret_b] {
            let mut session = ParsedSession::new(SessionSummary::new(
                HarnessKind::HfDataset,
                source,
                "legacy.jsonl",
            ));
            redact::parsed_session(&mut session)?;
            assert!(destinations.insert(session.summary.id.clone()));
            assert!(!serialized(&session).contains(source));
            let once = serialized(&session);
            redact::parsed_session(&mut session)?;
            assert_eq!(serialized(&session), once);
        }
        Ok(())
    }

    #[test]
    fn qualified_ids_require_an_exact_export_pair_and_matching_owner() -> Result<()> {
        let plain = json!({"id":"a:b","messages":[{"content":"test"}]});
        let legacy = json!({"harness":"hf_dataset","dataset_name":"bench","instance_id":"bench:a:b",
            "session_id":"hf:bench:a:b","messages":[{"content":"test"}]});
        let (_, plain) = import_text(&plain.to_string());
        let (_, qualified) = import_text(&legacy.to_string());
        assert_eq!(plain[0].summary.id, qualified[0].summary.id);
        for (key, value) in [
            ("harness", "pi"),
            ("dataset_name", "other"),
            ("session_id", "hf:bench:a:c"),
        ] {
            let mut changed = legacy.clone();
            changed[key] = json!(value);
            let (_, sessions) = import_text(&changed.to_string());
            assert_ne!(sessions[0].summary.id, qualified[0].summary.id);
        }
        let own = export_session(&plain[0]);
        let mut raw = own.clone();
        raw.as_object_mut().unwrap().remove("harness");
        let (_, sessions) = import_text(&raw.to_string());
        assert_ne!(sessions[0].summary.id, plain[0].summary.id);
        let mut foreign = own.clone();
        foreign["dataset_name"] = json!("other");
        let file = write_temp(".json", &foreign.to_string());
        let (_, sessions) = import_dataset(&[file.path().display().to_string()], Some("other"))?;
        assert_ne!(sessions[0].summary.id, plain[0].summary.id);
        assert_eq!(
            versioned_owner(&sessions[0].summary.native_id),
            Some(Dataset::new("other").owner.as_str())
        );
        Ok(())
    }

    #[test]
    fn expands_only_a_leading_home_component() {
        assert_eq!(
            dataset_path(Path::new("~/Downloads/traces.jsonl")).unwrap(),
            stratum_types::home_dir()
                .unwrap()
                .join("Downloads/traces.jsonl")
        );
        assert!(dataset_path(Path::new("~/.env.local")).is_err());
        for path in ["~other/file", "out/~/file", "./file", "/tmp/file"] {
            assert_eq!(dataset_path(Path::new(path)).unwrap(), Path::new(path));
        }
    }

    #[test]
    fn sample_is_embedded_even_without_a_checkout() {
        let mut bytes = Vec::new();
        open_text(Path::new(SAMPLE_PATH), "sample_swe_traces.jsonl")
            .unwrap()
            .read_to_end(&mut bytes)
            .unwrap();
        assert_eq!(
            bytes,
            include_bytes!("../../../fixtures/hf/sample_swe_traces.jsonl")
        );
    }

    #[test]
    fn bundled_swe_dataset_is_rich_and_valid() {
        let path =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/hf/sample_swe_traces.jsonl");
        let (report, sessions) =
            import_dataset(&[path.display().to_string()], Some("swe-smith-sample")).unwrap();
        assert_eq!(report.imported, 10, "errors: {:?}", report.errors);
        assert!(report.errors.is_empty());
        assert_eq!(
            sessions
                .iter()
                .filter(|session| session.summary.resolved == Some(true))
                .count(),
            6
        );
        assert_eq!(
            sessions
                .iter()
                .filter(|session| session.summary.resolved == Some(false))
                .count(),
            4
        );
        assert_eq!(
            sessions
                .iter()
                .map(|session| session.summary.subagent_count)
                .sum::<u32>(),
            2
        );
        assert!(sessions.iter().all(|session| session.events.len() >= 7));
        assert!(sessions
            .iter()
            .all(|session| session.summary.reasoning_step_count >= 1));
        assert!(sessions
            .iter()
            .all(|session| session.summary.id.starts_with("hf:swe-smith-sample:")));
        assert_eq!(sessions[2].summary.tool_call_count, 4);
        assert_eq!(sessions[2].summary.error_count, 3);
        assert_eq!(
            sessions[0].summary.tags,
            ["repo:django/django", "split:train"]
        );
        assert!(sessions[0].events.iter().any(|event| matches!(
            &event.kind,
            EventKind::ToolResult {
                diff_preview: Some(_),
                ..
            }
        )));
    }

    #[test]
    fn hf_chat_import_preserves_reasoning_tools_usage_and_full_payloads() {
        let long_output = "ok\n".repeat(3000);
        let row = json!({
            "instance_id": "repo-42",
            "repo": "acme/project",
            "split": "train",
            "model": "test-model",
            "score": 0.75,
            "resolved": true,
            "messages": [
                {"role": "user", "content": "Fix it"},
                {"role": "assistant", "content": "Done", "reasoning_content": "Inspect first", "tool_calls": [
                    {"id": "call-a", "type": "function", "function": {"name": "Bash", "arguments": {"command": "cargo test"}}}
                ], "usage": {"prompt_tokens": 10, "completion_tokens": 7, "output_tokens_details": {"reasoning_tokens": 3}, "cost": {"total": 0.25}}},
                {"role": "tool", "tool_call_id": "call-a", "content": long_output, "exit_code": 0}
            ]
        });
        let (report, sessions) = import_text(&serde_json::to_string(&row).unwrap());
        assert!(report.errors.is_empty());
        let session = &sessions[0];
        assert_eq!(session.summary.id, "hf:bench:repo-42");
        assert_eq!(session.summary.reward, Some(0.75));
        assert_eq!(session.summary.status, SessionStatus::Completed);
        assert_eq!(session.summary.token_usage.input_tokens, 10);
        assert_eq!(session.summary.token_usage.output_tokens, 7);
        assert_eq!(session.summary.token_usage.reasoning_tokens, 3);
        assert_eq!(session.summary.token_usage.cost_usd, Some(0.25));
        assert_eq!(session.summary.step_count, 5);
        assert!(session.events.iter().any(|event| matches!(
            event.kind,
            EventKind::ToolCall {
                category: ToolCategory::Shell,
                ..
            }
        )));
        let result = session
            .events
            .iter()
            .find_map(|event| match &event.kind {
                EventKind::ToolResult {
                    output_preview,
                    has_more,
                    output_byte_len,
                    ..
                } => Some((output_preview, has_more, output_byte_len)),
                _ => None,
            })
            .unwrap();
        assert!(*result.1);
        assert_eq!(*result.2, long_output.len());
        assert!(result.0.len() <= PREVIEW_LIMIT);
        let payload = session
            .payloads
            .iter()
            .find(|payload| payload.event_index == 4)
            .unwrap();
        assert_eq!(payload.output.as_deref(), Some(long_output.as_str()));
        assert!(payload.raw.is_some());
    }

    #[test]
    fn sharegpt_hermes_history_and_trajectory_are_supported() {
        let rows = json!([
            {"instance_id": "sharegpt", "conversations": [
                {"from": "system", "value": "Be careful"},
                {"from": "human", "value": "Repair the parser"},
                {"from": "thought", "value": "Read the grammar"},
                {"from": "function_call", "value": "{\"name\":\"Read\",\"arguments\":{\"path\":\"parser.py\"}}"},
                {"from": "observation", "value": "grammar source"},
                {"from": "gpt", "value": "Patched"}
            ]},
            {"instance_id": "hermes", "conversations": [
                {"from": "human", "value": "Run tests"},
                {"from": "gpt", "thought": "Use the focused suite", "function_call": {"name": "Bash", "arguments": {"command": "pytest -q"}}},
                {"from": "observation", "value": "12 passed"}
            ]},
            {"instance_id": "history", "history": [
                {"role": "user", "content": "Investigate"},
                {"action": "Bash", "args": {"command": "git status"}, "id": "h-call"},
                {"observation": "clean", "tool_call_id": "h-call", "name": "Bash"}
            ]},
            {"instance_id": "trajectory", "trajectory": [
                {"role": "assistant", "reasoning_content": "Check tests", "tool_calls": [{"id": "t-call", "function": {"name": "Bash", "arguments": "{\"command\":\"pytest\"}"}}]},
                {"role": "tool", "tool_call_id": "t-call", "content": "passed"}
            ]}
        ]);
        let file = write_temp(".json", &serde_json::to_string(&rows).unwrap());
        let (report, sessions) =
            import_dataset(&[file.path().display().to_string()], Some("mixed")).unwrap();
        assert!(report.errors.is_empty(), "{:?}", report.errors);
        assert_eq!(sessions.len(), 4);
        assert_eq!(sessions[0].summary.tool_call_count, 1);
        assert!(sessions[0]
            .events
            .iter()
            .any(|event| matches!(event.kind, EventKind::Reasoning { .. })));
        assert_eq!(sessions[1].summary.tool_call_count, 1);
        assert!(sessions[1].events.iter().any(|event| matches!(&event.kind, EventKind::ToolCall { tool_name, .. } if tool_name == "Bash")));
        assert_eq!(sessions[2].summary.tool_call_count, 1);
        assert!(sessions[2].events.iter().any(|event| matches!(&event.kind, EventKind::ToolResult { output_preview, .. } if output_preview == "clean")));
        assert_eq!(sessions[3].summary.tool_call_count, 1);
    }

    #[test]
    fn attempt_ids_are_unique_deterministic_and_stable_on_reimport() {
        let rows = [
            json!({"instance_id": "issue-7", "session_id": "attempt-a", "messages": [{"role": "user", "content": "first"}]}),
            json!({"instance_id": "issue-7", "session_id": "attempt-b", "messages": [{"role": "user", "content": "second"}]}),
            json!({"instance_id": "issue-7", "session_id": "attempt-a", "messages": [{"role": "user", "content": "retry"}]}),
        ];
        let text = rows
            .iter()
            .map(Value::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        let (report, sessions) = import_text(&text);
        assert!(report.errors.is_empty(), "{:?}", report.errors);
        let ids = sessions
            .iter()
            .map(|session| session.summary.id.as_str())
            .collect::<Vec<_>>();
        assert_eq!(ids.len(), 3);
        assert!(ids.iter().all(|id| id.starts_with("hf:v2.")));
        assert_ne!(ids[0], ids[1]);
        assert!(ids[2].ends_with(".duplicate-2"));
        assert_eq!(sessions[0].summary.title, "issue-7:attempt-a");
        for session in &sessions {
            assert!(session
                .events
                .iter()
                .all(|event| event.id.starts_with(&session.summary.id)));
            assert!(session
                .payloads
                .iter()
                .all(|payload| payload.session_id == session.summary.id));
        }

        let directory = TempDir::new().unwrap();
        let output = directory.path().join("attempts.jsonl");
        export_dataset(&sessions, &output, false).unwrap();
        let (reimport_report, reimported) =
            import_dataset(&[output.display().to_string()], Some("bench")).unwrap();
        assert!(reimport_report.errors.is_empty());
        assert_eq!(
            reimported
                .iter()
                .map(|session| session.summary.id.as_str())
                .collect::<Vec<_>>(),
            ids
        );
    }

    #[test]
    fn swe_thought_and_command_round_trip_and_null_fields_are_ignored() {
        let rows = [
            json!({"instance_id": "swe", "history": [{"thought": "inspect", "action": "ls", "observation": "files"}]}),
            json!({"instance_id": "nullable", "messages": [
                {"role": "user", "content": "hello", "action": null},
                {"role": "assistant", "content": "done", "action": null, "function_call": null}
            ]}),
        ];
        let text = rows
            .iter()
            .map(Value::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        let (report, sessions) = import_text(&text);
        assert!(report.errors.is_empty(), "{:?}", report.errors);
        assert_eq!(sessions[0].summary.reasoning_step_count, 1);
        assert_eq!(sessions[0].summary.tool_call_count, 1);
        assert!(sessions[0].events.iter().any(|event| matches!(
            &event.kind,
            EventKind::Reasoning { content, .. } if content == "inspect"
        )));
        assert!(sessions[0].events.iter().any(|event| matches!(
            &event.kind,
            EventKind::ToolCall { tool_name, command: Some(command), .. }
                if tool_name == "Bash" && command == "ls"
        )));
        assert_eq!(sessions[1].events.len(), 2);
        assert_eq!(sessions[1].summary.tool_call_count, 0);
        assert!(matches!(
            sessions[1].events[0].kind,
            EventKind::UserPrompt { .. }
        ));

        let directory = TempDir::new().unwrap();
        let output = directory.path().join("swe.jsonl");
        export_dataset(&sessions[..1], &output, false).unwrap();
        let exported: Value =
            serde_json::from_str(&std::fs::read_to_string(output).unwrap()).unwrap();
        assert_eq!(exported["messages"][0]["reasoning_content"], "inspect");
        let arguments = exported["messages"][0]["tool_calls"][0]["function"]["arguments"]
            .as_str()
            .unwrap();
        let arguments: Value = serde_json::from_str(arguments).unwrap();
        assert_eq!(arguments, json!({"command": "ls"}));
        assert_eq!(exported["messages"][1]["content"], "files");
    }

    #[test]
    fn malformed_utf8_and_empty_messages_are_isolated_by_row() {
        let mut file = Builder::new().suffix(".jsonl").tempfile().unwrap();
        file.write_all(b"{\"instance_id\":\"before\",\"messages\":[{\"role\":\"user\",\"content\":\"one\"}]}\n").unwrap();
        file.write_all(&[0xff, 0xfe, b'\n']).unwrap();
        file.write_all(b"{\"instance_id\":\"empty\",\"messages\":[{}]}\n")
            .unwrap();
        file.write_all(
            b"{\"instance_id\":\"after\",\"messages\":[{\"role\":\"user\",\"content\":\"two\"}]}\n",
        )
        .unwrap();

        let (report, sessions) =
            import_dataset(&[file.path().display().to_string()], Some("recovery")).unwrap();
        assert_eq!(report.imported, 2);
        assert_eq!(sessions.len(), 2);
        assert_eq!(sessions[0].summary.id, "hf:recovery:before");
        assert_eq!(sessions[1].summary.id, "hf:recovery:after");
        assert_eq!(report.errors.len(), 2);
        assert!(report.errors[0].contains("row 2"), "{:?}", report.errors);
        assert!(report.errors[1].contains("row 3"), "{:?}", report.errors);
        assert!(
            report.errors[1].contains("no importable"),
            "{:?}",
            report.errors
        );
    }

    #[cfg(unix)]
    #[test]
    fn directories_fail_before_reading_and_later_files_still_import() {
        let directory = TempDir::new().unwrap();
        let unreadable = directory.path().join("bad.jsonl");
        std::fs::create_dir(&unreadable).unwrap();
        let valid = write_temp(
            ".jsonl",
            "{\"instance_id\":\"valid\",\"messages\":[{\"role\":\"user\",\"content\":\"hello\"}]}\n",
        );

        let (report, sessions) = import_dataset(
            &[
                unreadable.display().to_string(),
                valid.path().display().to_string(),
            ],
            Some("read-errors"),
        )
        .unwrap();

        assert_eq!(report.imported, 1);
        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0].summary.id, "hf:read-errors:valid");
        assert_eq!(report.errors.len(), 1, "{:?}", report.errors);
        assert!(
            report.errors[0].contains("opening dataset"),
            "{:?}",
            report.errors
        );
    }

    #[test]
    fn compressed_jsonl_and_invalid_rows_do_not_abort_import() {
        let source = concat!(
            "{\"instance_id\":\"ok\",\"messages\":[{\"role\":\"user\",\"content\":\"hello\"}]}\n",
            "not-json\n",
            "{\"instance_id\":\"bad\",\"messages\":\"wrong\"}\n"
        );
        let mut gzip = Builder::new().suffix(".jsonl.gz").tempfile().unwrap();
        let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
        encoder.write_all(source.as_bytes()).unwrap();
        gzip.write_all(&encoder.finish().unwrap()).unwrap();
        let mut zstd_file = Builder::new().suffix(".jsonl.zst").tempfile().unwrap();
        zstd::stream::copy_encode(source.as_bytes(), &mut zstd_file, 3).unwrap();

        for file in [gzip, zstd_file] {
            let (report, sessions) =
                import_dataset(&[file.path().display().to_string()], Some("compressed")).unwrap();
            assert_eq!(sessions.len(), 1);
            assert_eq!(report.imported, 1);
            assert_eq!(report.errors.len(), 2);
        }
    }

    #[test]
    fn parquet_rows_import_without_arrow() {
        let file = Builder::new().suffix(".parquet").tempfile().unwrap();
        let schema = Arc::new(
            parse_message_type(
                "message schema {
                REQUIRED BINARY instance_id (UTF8);
                OPTIONAL GROUP messages (LIST) {
                    REPEATED GROUP list {
                        REQUIRED GROUP element {
                            REQUIRED BINARY role (UTF8);
                            OPTIONAL BINARY content (UTF8);
                            OPTIONAL BINARY reasoning_content (UTF8);
                            OPTIONAL BINARY action (UTF8);
                            OPTIONAL GROUP function_call {
                                OPTIONAL BINARY name (UTF8);
                                OPTIONAL BINARY arguments (UTF8);
                            }
                        }
                    }
                }
                REQUIRED BOOLEAN resolved;
                REQUIRED DOUBLE reward;
            }",
            )
            .unwrap(),
        );
        let mut writer =
            SerializedFileWriter::new(file.as_file(), schema, Default::default()).unwrap();
        let mut group = writer.next_row_group().unwrap();
        let mut column = group.next_column().unwrap().unwrap();
        column
            .typed::<ByteArrayType>()
            .write_batch(&[ByteArray::from("pq-1")], None, None)
            .unwrap();
        column.close().unwrap();
        let roles = ["user", "assistant", "assistant"].map(ByteArray::from);
        let mut column = group.next_column().unwrap().unwrap();
        column
            .typed::<ByteArrayType>()
            .write_batch(&roles, Some(&[2, 2, 2]), Some(&[0, 1, 1]))
            .unwrap();
        column.close().unwrap();
        let contents = [
            "Fix a bug sk-parquetexample",
            "",
            "Fixed password=parquet-output",
        ]
        .map(ByteArray::from);
        let mut column = group.next_column().unwrap().unwrap();
        column
            .typed::<ByteArrayType>()
            .write_batch(&contents, Some(&[3, 3, 3]), Some(&[0, 1, 1]))
            .unwrap();
        column.close().unwrap();
        let mut column = group.next_column().unwrap().unwrap();
        column
            .typed::<ByteArrayType>()
            .write_batch(
                &[ByteArray::from("Inspect first TOKEN=parquet-reasoning")],
                Some(&[2, 3, 2]),
                Some(&[0, 1, 1]),
            )
            .unwrap();
        column.close().unwrap();
        for _ in 0..3 {
            let mut column = group.next_column().unwrap().unwrap();
            column
                .typed::<ByteArrayType>()
                .write_batch(&[], Some(&[2, 2, 2]), Some(&[0, 1, 1]))
                .unwrap();
            column.close().unwrap();
        }
        let mut column = group.next_column().unwrap().unwrap();
        column
            .typed::<BoolType>()
            .write_batch(&[true], None, None)
            .unwrap();
        column.close().unwrap();
        let mut column = group.next_column().unwrap().unwrap();
        column
            .typed::<DoubleType>()
            .write_batch(&[1.0], None, None)
            .unwrap();
        column.close().unwrap();
        group.close().unwrap();
        writer.close().unwrap();

        let (report, sessions) =
            import_dataset(&[file.path().display().to_string()], Some("parquet-bench")).unwrap();
        assert!(report.errors.is_empty(), "{:?}", report.errors);
        assert_eq!(sessions.len(), 1);
        let stored = serialized(&sessions[0]);
        for secret in ["sk-parquetexample", "parquet-output", "parquet-reasoning"] {
            assert!(!stored.contains(secret));
        }
        assert!(stored.contains("[REDACTED]"));
        assert_eq!(sessions[0].summary.id, "hf:parquet-bench:pq-1");
        assert_eq!(sessions[0].summary.resolved, Some(true));
        assert_eq!(sessions[0].summary.reasoning_step_count, 1);
        assert_eq!(sessions[0].summary.tool_call_count, 0);
        assert_eq!(sessions[0].events.len(), 3);
        assert!(matches!(
            sessions[0].events[0].kind,
            EventKind::UserPrompt { .. }
        ));
    }

    #[test]
    fn export_uses_full_payloads_and_round_trips() {
        let long_output = "x".repeat(5000);
        let row = json!({
            "instance_id": "round-trip",
            "repo": "acme/repo",
            "split": "test",
            "model": "model-a",
            "resolved": true,
            "reward": 1.0,
            "token_usage": {"input_tokens": 100, "output_tokens": 50, "reasoning_tokens": 20, "cached_tokens": 10, "cost_usd": 0.5},
            "messages": [
                {"role": "user", "content": "Fix"},
                {"role": "assistant", "reasoning_content": "Plan", "tool_calls": [{"id": "c1", "function": {"name": "Edit", "arguments": {"path": "a.rs", "replacement": "new"}}}]},
                {"role": "tool", "tool_call_id": "c1", "content": long_output, "diff": "+new"}
            ]
        });
        let (_, sessions) = import_text(&serde_json::to_string(&row).unwrap());
        let directory = TempDir::new().unwrap();
        let output = directory.path().join("nested/export.jsonl");
        let report = export_dataset(&sessions, &output, false).unwrap();
        assert_eq!(report.exported, 1);
        let exported = std::fs::read_to_string(&output).unwrap();
        let value: Value = serde_json::from_str(exported.trim()).unwrap();
        assert_eq!(value["session_id"], "hf:bench:round-trip");
        assert_eq!(value["harness"], "hf_dataset");
        assert_eq!(value["token_usage"]["cached_tokens"], 10);
        assert_eq!(value["repo"], "acme/repo");
        assert_eq!(value["messages"][1]["reasoning_content"], "Plan");
        assert!(
            value["messages"][1]["tool_calls"][0]["function"]["arguments"]
                .as_str()
                .unwrap()
                .contains("replacement")
        );
        assert_eq!(
            value["messages"][2]["content"].as_str().unwrap().len(),
            5000
        );
        assert_eq!(value["messages"][2]["diff"], "+new");

        let (second_report, reimported) =
            import_dataset(&[output.display().to_string()], Some("bench")).unwrap();
        assert!(
            second_report.errors.is_empty(),
            "{:?}",
            second_report.errors
        );
        assert_eq!(reimported[0].summary.id, sessions[0].summary.id);
        assert_eq!(
            reimported[0].summary.token_usage,
            sessions[0].summary.token_usage
        );
        assert_eq!(reimported[0].events.len(), sessions[0].events.len());
    }

    #[test]
    fn imports_always_redact_secrets_and_export_option_hides_home_paths() {
        let row = json!({
            "instance_id": "private",
            "messages": [
                {"role": "user", "content": "Read /Users/alice/project and C:\\Users\\alice\\secret.txt"},
                {"role": "assistant", "content": "Using sk-proj-abcdefghijklmnop", "tool_calls": [{"id": "c1", "function": {"name": "Bash", "arguments": serde_json::to_string(&json!({
                    "command": "API_KEY=abcdef",
                    "env": "HF_TOKEN=opaquevalue hf_abcdefghijklmnop",
                    "path": "C:\\Users\\alice\\secret.txt"
                })).unwrap()}}]},
                {"role": "tool", "tool_call_id": "c1", "content": "Authorization: Bearer abcdefghijklmnop\npassword=hunter2hunter"}
            ]
        });
        let (_, sessions) = import_text(&serde_json::to_string(&row).unwrap());
        let directory = TempDir::new().unwrap();
        let raw_path = directory.path().join("raw.jsonl");
        let redacted_path = directory.path().join("redacted.jsonl");
        export_dataset(&sessions, &raw_path, false).unwrap();
        export_dataset(&sessions, &redacted_path, true).unwrap();
        let raw = std::fs::read_to_string(raw_path).unwrap();
        assert!(!raw.contains("sk-proj-abcdefghijklmnop"));
        assert!(raw.contains("/Users/alice/project"));

        let redacted = std::fs::read_to_string(redacted_path).unwrap();
        for secret in [
            "sk-proj-abcdefghijklmnop",
            "abcdefghijklmnop",
            "abcdef",
            "opaquevalue",
            "hf_abcdefghijklmnop",
            "hunter2hunter",
            "/Users/alice",
            "C:\\Users\\alice",
        ] {
            assert!(!redacted.contains(secret), "leaked {secret}: {redacted}");
            if !secret.contains("Users") {
                assert!(!raw.contains(secret), "leaked {secret}: {raw}");
            }
        }
        assert!(redacted.contains("~/project"));
        assert!(redacted.contains("[REDACTED]"));
        let reparsed: Value = serde_json::from_str(redacted.trim()).unwrap();
        assert_eq!(reparsed["messages"][0]["role"], "user");
        let arguments = reparsed["messages"][1]["tool_calls"][0]["function"]["arguments"]
            .as_str()
            .unwrap();
        let arguments: Value = serde_json::from_str(arguments).unwrap();
        assert_eq!(arguments["command"], "API_KEY=[REDACTED]");
        assert_eq!(arguments["env"], "HF_TOKEN=[REDACTED] [REDACTED]");
        assert_eq!(arguments["path"], "~\\secret.txt");
    }

    #[test]
    fn preview_limit_is_utf8_safe_and_import_errors_are_reported() {
        let text = "é".repeat(3000);
        let (preview, has_more) = preview(&text);
        assert!(has_more);
        assert!(preview.len() <= PREVIEW_LIMIT);
        assert!(std::str::from_utf8(preview.as_bytes()).is_ok());

        let directory = TempDir::new().unwrap();
        let unsupported = directory.path().join("rows.csv");
        std::fs::write(&unsupported, "a,b\n").unwrap();
        let (report, sessions) =
            import_dataset(&[unsupported.display().to_string()], None).unwrap();
        assert!(sessions.is_empty());
        assert_eq!(report.errors.len(), 1);
        assert!(report.errors[0].contains("unsupported dataset extension"));
    }
}
