//! The desktop owns its data directory. A standalone Store only owns its
//! database and sidecars, never the permissions of an arbitrary caller's cwd.
use anyhow::{ensure, Context, Result};
use rusqlite::{Connection, OpenFlags};
use std::{
    fs::{self, File, OpenOptions},
    io::ErrorKind,
    path::{Path, PathBuf},
};

fn sibling(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(suffix);
    name.into()
}

/// Secure the dedicated desktop directory and lock the instance before any
/// index access. Keep the handle until process exit. Never unlink the lock
/// file, which would let a second process lock a different inode.
pub fn lock_index(path: &Path) -> Result<File> {
    let directory = path.parent().context("Missing app data directory")?;
    let mut builder = fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.recursive(true).create(directory)?;
    platform::secure_directory(directory)?;
    let lock = platform::open_private(&sibling(path, ".lock"), false)
        .context("Cannot open private Stratum instance lock")?;
    lock.try_lock()
        .context("Cannot lock the index. Close other Stratum instances and retry")?;
    Ok(lock)
}

pub(super) fn connect(path: &Path, reader: bool) -> Result<Connection> {
    if path == Path::new(":memory:") || path.as_os_str().is_empty() {
        return Ok(Connection::open(path)?);
    }
    // Resolve platform aliases such as macOS /var, never the index leaf.
    let parent = path.parent().context("Missing index directory")?;
    let path = if parent.as_os_str().is_empty() {
        std::env::current_dir()?
    } else {
        parent.canonicalize()?
    }
    .join(path.file_name().context("Missing index filename")?);

    // Validate crash remnants before even reading user_version: recovery may
    // touch the journal or either WAL sidecar. SQLite creates subsequent
    // sidecars with the mode of the main database on Unix.
    for suffix in ["-wal", "-shm", "-journal"] {
        platform::check_existing(&sibling(&path, suffix), reader)?;
    }
    if !platform::check_existing(&path, reader)? {
        ensure!(!reader, "Missing Stratum index");
        platform::open_private(&path, true)?;
    }
    // No URI interpretation or SQLite CREATE fallback after private creation.
    let access = if reader {
        OpenFlags::SQLITE_OPEN_READ_ONLY
    } else {
        OpenFlags::SQLITE_OPEN_READ_WRITE
    };
    Ok(Connection::open_with_flags(
        path,
        access | OpenFlags::SQLITE_OPEN_NOFOLLOW | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?)
}

#[cfg(unix)]
mod platform {
    use super::*;
    use std::os::unix::{
        ffi::OsStrExt,
        fs::{MetadataExt, OpenOptionsExt, PermissionsExt},
    };

    fn check_owner(meta: &fs::Metadata) -> Result<()> {
        // SAFETY: geteuid has no arguments or preconditions.
        ensure!(
            meta.uid() == unsafe { libc::geteuid() },
            "Foreign index owner"
        );
        Ok(())
    }

    pub(super) fn secure_directory(path: &Path) -> Result<()> {
        let dir = File::options()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
            .open(path)
            .context("Invalid Stratum app data directory")?;
        let meta = dir.metadata()?;
        check_owner(&meta)?;
        if meta.mode() & 0o7777 != 0o700 {
            dir.set_permissions(fs::Permissions::from_mode(0o700))?;
        }
        ensure!(
            dir.metadata()?.mode() & 0o7777 == 0o700,
            "Expected private 0700 app directory"
        );
        Ok(())
    }

    fn check_file(meta: &fs::Metadata) -> Result<()> {
        ensure!(
            meta.is_file() && meta.nlink() == 1,
            "Expected a regular index file without links"
        );
        check_owner(meta)
    }

    pub(super) fn open_private(path: &Path, exclusive: bool) -> Result<File> {
        if !exclusive {
            // Avoid even opening a pre-existing device or FIFO at the lock path.
            check_existing(path, false)?;
        }
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .create_new(exclusive)
            .truncate(false)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_NOCTTY)
            .open(path)?;
        let meta = file.metadata()?;
        check_file(&meta)?;
        if meta.mode() & 0o7777 != 0o600 {
            file.set_permissions(fs::Permissions::from_mode(0o600))?;
        }
        ensure!(
            file.metadata()?.mode() & 0o7777 == 0o600,
            "Expected private 0600 index file"
        );
        Ok(file)
    }

    pub(super) fn check_existing(path: &Path, reader: bool) -> Result<bool> {
        let meta = match path.symlink_metadata() {
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(false),
            result => result?,
        };
        check_file(&meta)?;
        if meta.mode() & 0o7777 != 0o600 {
            ensure!(
                !reader,
                "Open the index for a private permission upgrade first"
            );
            // Opening and closing another descriptor can release this process's
            // SQLite POSIX locks. Upgrade in place without following a symlink.
            let name = std::ffi::CString::new(path.as_os_str().as_bytes())?;
            // SAFETY: name is a live, NUL-terminated filesystem path.
            if unsafe {
                libc::fchmodat(
                    libc::AT_FDCWD,
                    name.as_ptr(),
                    0o600,
                    libc::AT_SYMLINK_NOFOLLOW,
                )
            } != 0
            {
                return Err(std::io::Error::last_os_error().into());
            }
            let secured = path.symlink_metadata()?;
            check_file(&secured)?;
            ensure!(
                secured.mode() & 0o7777 == 0o600
                    && (meta.dev(), meta.ino()) == (secured.dev(), secured.ino()),
                "Index file changed during permission upgrade"
            );
        }
        Ok(true)
    }
}

#[cfg(any(windows, test))]
mod windows_acl;

#[cfg(windows)]
mod platform {
    use super::windows_acl::check_acl;
    use super::*;
    use std::os::windows::{fs::OpenOptionsExt, io::AsRawHandle};
    use std::ptr::null_mut;
    use windows_sys::Win32::{
        Storage::FileSystem::*, System::SystemServices::FILE_PERSISTENT_ACLS,
    };

    // The desktop uses current-user LocalAppData. Keep its inherited ACL,
    // rejecting volumes that silently discard it and junctions/reparse points.
    pub(super) fn secure_directory(path: &Path) -> Result<()> {
        let dir = File::options()
            .read(true)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
            .open(path)?;
        let info = winapi_util::file::information(&dir)?;
        ensure!(
            dir.metadata()?.is_dir()
                && info.file_attributes() & u64::from(FILE_ATTRIBUTE_REPARSE_POINT) == 0,
            "Invalid Stratum app data directory"
        );
        let mut flags = 0;
        // SAFETY: dir owns the handle, flags is writable, unused outputs are null.
        let ok = unsafe {
            GetVolumeInformationByHandleW(
                dir.as_raw_handle(),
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
            "Stratum requires a private LocalAppData directory with persistent ACLs"
        );
        check_acl(&dir)
    }

    fn check_file(file: &File) -> Result<()> {
        let info = winapi_util::file::information(file)?;
        ensure!(
            file.metadata()?.is_file()
                && info.file_attributes() & u64::from(FILE_ATTRIBUTE_REPARSE_POINT) == 0
                && info.number_of_links() == 1,
            "Expected a regular index file without links"
        );
        check_acl(file)
    }

    pub(super) fn open_private(path: &Path, exclusive: bool) -> Result<File> {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .create_new(exclusive)
            .truncate(false)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .open(path)?;
        check_file(&file)?;
        Ok(file)
    }

    pub(super) fn check_existing(path: &Path, _reader: bool) -> Result<bool> {
        match File::options()
            .access_mode(READ_CONTROL | FILE_READ_ATTRIBUTES)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .open(path)
        {
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(false),
            result => {
                check_file(&result?)?;
                Ok(true)
            }
        }
    }
}
