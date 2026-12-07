//! Filesystem policy, locking, and segment names for the spool.

use std::ffi::OsStr;
use std::fs::{self, File, OpenOptions, TryLockError};
use std::io;
#[cfg(unix)]
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
#[cfg(windows)]
use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::time::Duration;

#[cfg(unix)]
use super::SpoolConfig;
use super::SIGNALS;

pub(super) const LOCK_FILE: &str = ".lock";
/// How often, and how far apart, `open` tries a lock that looks held.
const LOCK_RETRIES: u32 = 20;
const LOCK_RETRY_DELAY: Duration = Duration::from_millis(5);
/// File extensions of closed and active segments.
pub(super) const CLOSED: &str = "seg";
pub(super) const ACTIVE: &str = "tmp";

/// Walk from the root down so an untrusted ancestor cannot redirect checks
/// or directory creation. Use the checked absolute path throughout.
pub(super) fn prepare_spool_dir(path: &Path) -> io::Result<PathBuf> {
    if path
        .components()
        .any(|c| c == std::path::Component::ParentDir)
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "spool path must not contain '..'",
        ));
    }
    // Strip trailing separators and dots: metadata for `link/` or
    // `link/.` can describe the target rather than the link itself.
    let path: PathBuf = std::path::absolute(path)?.components().collect();
    let ancestors: Vec<_> = path.ancestors().skip(1).collect();
    for ancestor in ancestors.into_iter().rev() {
        ensure_dir(ancestor, Rule::Ancestor)?;
    }
    ensure_dir(&path, Rule::Listed)?;
    Ok(path)
}

/// Close a segment without replacing a file that recovery skipped (or
/// any other existing destination, including a dangling symlink).
pub(super) fn close_segment(from: &Path, to: &Path) -> io::Result<()> {
    // All spool writers hold the directory lock, and on Unix the
    // validated directories prevent untrusted users replacing entries.
    match fs::symlink_metadata(to) {
        Ok(_) => Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            format!("spool segment {} already exists", to.display()),
        )),
        Err(error) if error.kind() == io::ErrorKind::NotFound => fs::rename(from, to),
        Err(error) => Err(error),
    }
}

pub(super) fn ensure_private_dir(path: &Path) -> io::Result<()> {
    ensure_dir(path, Rule::Private)
}

/// Check each entry without following links. Create only this directory,
/// never missing parents through an unchecked path.
fn ensure_dir(path: &Path, rule: Rule) -> io::Result<()> {
    let meta = match fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            let builder = fs::DirBuilder::new();
            #[cfg(unix)]
            let builder = {
                let mut builder = builder;
                builder.mode(0o700);
                builder
            };
            match builder.create(path) {
                Ok(()) => {}
                Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
                Err(err) => return Err(err),
            }
            fs::symlink_metadata(path)?
        }
        Err(err) => return Err(err),
    };
    reject_link(path, &meta)?;
    if !meta.is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::NotADirectory,
            format!("spool path {} must be a directory", path.display()),
        ));
    }
    #[cfg(unix)]
    require_safe(path, &meta, rule)?;
    #[cfg(not(unix))]
    let _ = rule;
    Ok(())
}

fn is_link(meta: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
        meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
    }
    #[cfg(not(windows))]
    {
        meta.file_type().is_symlink()
    }
}

fn reject_link(path: &Path, meta: &fs::Metadata) -> io::Result<()> {
    if is_link(meta) {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!(
                "spool path {} must not be a symlink or reparse point",
                path.display()
            ),
        ));
    }
    Ok(())
}

/// Whether a segment file breaks the rules on [`SpoolConfig::dir`], from
/// metadata that does not follow symlinks. Directories named like segments
/// are left to `recover`.
#[cfg(unix)]
pub(super) fn is_exposed(meta: &fs::Metadata) -> bool {
    !meta.is_dir() && !is_safe(meta, Rule::Private)
}

#[cfg(not(unix))]
pub(super) fn is_exposed(meta: &fs::Metadata) -> bool {
    is_link(meta)
}

/// Ownership and access requirements for spool paths on Unix.
#[derive(Clone, Copy)]
enum Rule {
    /// Signal directories, segment files and the lock file: owned by the
    /// effective user, no access for group or other users.
    Private,
    /// The spool directory: owned by the effective user or root, not
    /// writable by group or other users.
    Listed,
    /// A directory above the spool directory: as `Listed`, or sticky.
    Ancestor,
}

#[cfg(unix)]
fn require_safe(path: &Path, meta: &fs::Metadata, rule: Rule) -> io::Result<()> {
    if is_safe(meta, rule) {
        return Ok(());
    }
    let requirement = match rule {
        Rule::Private => "be owned by this user and not be accessible to group or other users",
        Rule::Listed => "belong to this user or root and not be writable by group or other users",
        Rule::Ancestor => {
            "belong to this user or root and not be writable by group or other users \
             unless sticky"
        }
    };
    Err(io::Error::new(
        io::ErrorKind::PermissionDenied,
        format!(
            "spool path {} must not be a symlink, and must {requirement}",
            path.display()
        ),
    ))
}

#[cfg(unix)]
fn is_safe(meta: &fs::Metadata, rule: Rule) -> bool {
    const STICKY: u32 = 0o1000;
    let mode = meta.mode();
    let shared_write = mode & 0o022 != 0;
    let allowed = match rule {
        Rule::Private => is_user(meta) && mode & 0o077 == 0,
        Rule::Listed => owned_by_user_or_root(meta) && !shared_write,
        Rule::Ancestor => owned_by_user_or_root(meta) && (!shared_write || mode & STICKY != 0),
    };
    allowed && !meta.file_type().is_symlink()
}

#[cfg(unix)]
fn is_user(meta: &fs::Metadata) -> bool {
    // SAFETY: geteuid has no preconditions and cannot fail.
    meta.uid() == unsafe { libc::geteuid() }
}

#[cfg(unix)]
fn owned_by_user_or_root(meta: &fs::Metadata) -> bool {
    meta.uid() == 0 || is_user(meta)
}

pub(super) fn private_file_options() -> OpenOptions {
    let options = OpenOptions::new();
    #[cfg(unix)]
    let options = {
        let mut options = options;
        options.mode(0o600);
        options
    };
    options
}

pub(super) fn lock_dir(dir: &Path) -> io::Result<File> {
    let path = dir.join(LOCK_FILE);
    let mut options = private_file_options();
    #[cfg(unix)]
    options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    #[cfg(windows)]
    options.custom_flags(0x0020_0000); // FILE_FLAG_OPEN_REPARSE_POINT
    let file = options
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&path)?;
    let meta = file.metadata()?;
    reject_link(&path, &meta)?;
    if !meta.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "spool lock must be a regular file",
        ));
    }
    // Anyone who can open the lock could hold it and keep the spool closed.
    #[cfg(unix)]
    require_safe(&path, &meta, Rule::Private)?;
    // A child process being spawned shares the lock until it starts its
    // program, so a lock just released (by a Spool that was dropped) can
    // look held for a moment. Retry briefly before giving up.
    for _ in 0..LOCK_RETRIES {
        match file.try_lock() {
            Ok(()) => return Ok(file),
            Err(TryLockError::WouldBlock) => std::thread::sleep(LOCK_RETRY_DELAY),
            Err(TryLockError::Error(err)) => return Err(err),
        }
    }
    Err(io::Error::new(
        io::ErrorKind::ResourceBusy,
        format!(
            "spool directory {} is in use by another Spool",
            dir.display()
        ),
    ))
}

/// `<dir>/<signal>/<seq>.<ext>`. 20 digits fit any u64, so file names
/// sort like their numbers.
pub(super) fn segment_path(dir: &Path, signal: usize, seq: u64, ext: &str) -> PathBuf {
    dir.join(SIGNALS[signal]).join(format!("{seq:020}.{ext}"))
}

/// Parse a segment file name into (seq, active). `None` for anything else.
pub(super) fn parse_segment_name(name: &OsStr) -> Option<(u64, bool)> {
    let (stem, ext) = name.to_str()?.split_once('.')?;
    let active = match ext {
        CLOSED => false,
        ACTIVE => true,
        _ => return None,
    };
    if stem.len() != 20 || !stem.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    Some((stem.parse().ok()?, active))
}
