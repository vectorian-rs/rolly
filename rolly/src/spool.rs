//! Layout under [`SpoolConfig::dir`](crate::spool::SpoolConfig::dir):
//!
//! ```text
//! .lock                                exclusive lock, held while a Spool is open
//! traces/00000000000000000007.seg      closed segment
//! traces/00000000000000000012.tmp      active segment (at most one per signal)
//! logs/...
//! metrics/...
//! ```
//!
//! A segment is a run of records, each framed as
//! `[u32 LE payload length][u32 LE items][u32 LE CRC-32C][payload]`, where
//! the CRC covers the items field and the payload. `items` is how many
//! telemetry items the record holds, as the caller counts them; discards
//! are reported in items. Segment numbers (seq) come from one counter shared
//! by all signals, so ordering by seq is age order, across signals too.
//!
//! Guarantees and limits:
//! - Delivery is at-least-once. Records are marked sent only when the
//!   caller calls [`Spool::consume`](crate::spool::Spool::consume), and only
//!   in memory, so after a crash or restart a partly sent segment is
//!   replayed from its start.
//! - Durability is best effort: nothing is fsynced, like other telemetry
//!   spools. A torn or corrupt tail is detected by the framing, never
//!   returned, and reported in
//!   [`Discards::corrupt`](crate::spool::Discards::corrupt).
//! - The sum of segment file sizes stays within `max_bytes`; the oldest
//!   segments are deleted to make room. Segments older than `max_age` are
//!   deleted too.
//! - One `Spool` per directory at a time, enforced with a file lock.
//! - After an I/O error the index may be out of step with the files: drop
//!   the `Spool` and open it again, which recovers what is on disk.
//!
//! The spool does blocking file I/O and has no runtime of its own; the
//! runtime crates decide where to run it.

use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::fs::{self, File, OpenOptions, TryLockError};
use std::io::{self, BufReader, Read, Seek, SeekFrom, Write};
use std::ops::AddAssign;
#[cfg(unix)]
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
#[cfg(windows)]
use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

/// Signal directory names. A signal is identified by its index here.
pub const SIGNALS: [&str; 3] = ["traces", "logs", "metrics"];
/// Index of traces in [`SIGNALS`].
pub const TRACES: usize = 0;
/// Index of logs in [`SIGNALS`].
pub const LOGS: usize = 1;
/// Index of metrics in [`SIGNALS`].
pub const METRICS: usize = 2;

/// An active segment is closed once it reaches this size, or an eighth of
/// `max_bytes` if smaller, so a full spool deletes little at a time.
const SEGMENT_BYTES: u64 = 4 * 1024 * 1024;
/// An active segment older than this is closed on the next append to it.
const SEGMENT_AGE: Duration = Duration::from_secs(30);

const DEFAULT_MAX_BYTES: u64 = 64 * 1024 * 1024;
const DEFAULT_MAX_AGE: Duration = Duration::from_secs(24 * 60 * 60);

/// Framing before each payload: u32 length, u32 items, u32 CRC-32C.
const HEADER_LEN: usize = 12;
const LOCK_FILE: &str = ".lock";
/// How often, and how far apart, `open` tries a lock that looks held.
const LOCK_RETRIES: u32 = 20;
const LOCK_RETRY_DELAY: Duration = Duration::from_millis(5);
/// How many root-owned symlinks the spool path may pass through.
const MAX_LINKS: u32 = 40;
/// File extensions of closed and active segments.
const CLOSED: &str = "seg";
const ACTIVE: &str = "tmp";

// ── Public types ────────────────────────────────────────────────────────

/// Where the spool lives and how much it may keep.
#[derive(Debug, Clone)]
pub struct SpoolConfig {
    /// Spool directory. Created if missing, as are its signal directories.
    ///
    /// The spool path and its ancestors must not be symlinks (or Windows
    /// reparse points, including junctions), with one exception on Unix: an
    /// ancestor symlink owned by root, in a directory owned by root, such as
    /// `/tmp` and `/var` on macOS, is followed, and the path through its
    /// target is checked instead. The path must not contain `..`.
    ///
    /// On Unix:
    /// - The spool directory must belong to the effective user or root, and
    ///   must not be writable by group or other users; others may list it.
    /// - Directories above the spool must belong to the effective
    ///   user or root, and must not be writable by group or other users
    ///   unless sticky.
    /// - Signal directories, segment files and the lock file are created
    ///   owner-only (0700 and 0600), and must stay owned by the effective
    ///   user and closed to everyone else.
    pub dir: PathBuf,
    /// Upper bound for the sum of segment file sizes. When an append would
    /// exceed it, the oldest segments are deleted to make room.
    pub max_bytes: u64,
    /// Segments whose newest record is older than this are deleted.
    pub max_age: Duration,
}

impl SpoolConfig {
    /// Config for `dir` with the defaults: 64 MiB and 24 hours.
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        Self {
            dir: dir.into(),
            max_bytes: DEFAULT_MAX_BYTES,
            max_age: DEFAULT_MAX_AGE,
        }
    }
}

/// Items the spool threw away, by reason.
///
/// Corrupt tails are the exception: how many items one held is unknown, so
/// each counts as one.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Discards {
    /// Deleted to stay within `max_bytes`.
    pub full: u64,
    /// Not stored because the record alone is larger than `max_bytes`.
    pub oversized: u64,
    /// Deleted because they were older than `max_age`.
    pub expired: u64,
    /// Torn or corrupt segment tails found while reading, and the items of
    /// segment files that were deleted by something else.
    pub corrupt: u64,
}

impl AddAssign for Discards {
    fn add_assign(&mut self, other: Self) {
        self.full += other.full;
        self.oversized += other.oversized;
        self.expired += other.expired;
        self.corrupt += other.corrupt;
    }
}

/// Consecutive records of one segment, as returned by [`Spool::read`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Chunk {
    /// Index into [`SIGNALS`].
    pub signal: usize,
    /// The record payloads in write order, concatenated. Concatenated OTLP
    /// export requests of one signal form one valid request.
    pub body: Vec<u8>,
    /// How many items the records hold.
    pub items: u64,
    /// How many records were combined.
    pub records: usize,
    /// Seq of the segment the records came from.
    seq: u64,
    /// Byte range of the records in the segment file.
    start: u64,
    end: u64,
}

// ── Spool ───────────────────────────────────────────────────────────────

/// Index entry for one segment file. Its seq is the map key.
#[derive(Debug, Clone, Copy)]
struct SegmentInfo {
    signal: usize,
    /// File size.
    bytes: u64,
    /// Items in complete, intact records not consumed yet.
    unconsumed: u64,
    /// Bytes already consumed, from the start of the file.
    offset: u64,
    /// Time of the newest write.
    modified: SystemTime,
}

/// The segment a signal is currently appending to.
#[derive(Debug)]
struct Active {
    seq: u64,
    file: File,
    opened: Instant,
}

/// A size- and age-bounded on-disk queue of encoded telemetry records.
///
/// ```no_run
/// use rolly::spool::{Spool, SpoolConfig, TRACES};
/// # fn send(_signal: usize, _record: &[u8]) -> std::io::Result<()> { Ok(()) }
/// # fn main() -> std::io::Result<()> {
/// # let request: Vec<u8> = Vec::new();
/// let mut spool = Spool::open(SpoolConfig::new("/var/spool/my-service"))?;
///
/// // Collector unreachable: keep the export request, which holds one item.
/// let _discards = spool.append(TRACES, &request, 1)?;
///
/// // Collector back: replay oldest first, in requests of up to 1 MiB.
/// while let (Some(chunk), _discards) = spool.read(TRACES, 1024 * 1024)? {
///     send(chunk.signal, &chunk.body)?;
///     spool.consume(&chunk)?;
/// }
/// # Ok(())
/// # }
/// ```
#[derive(Debug)]
pub struct Spool {
    config: SpoolConfig,
    /// Holds the directory lock; the OS releases it when the file closes.
    _lock: File,
    /// Every tracked segment, keyed and so ordered by seq: oldest first.
    segments: BTreeMap<u64, SegmentInfo>,
    /// Sum of `bytes` over `segments`.
    bytes: u64,
    /// The active segment of each signal, if any. Also in `segments`.
    active: [Option<Active>; SIGNALS.len()],
    /// Seq of the next new segment.
    next_seq: u64,
    /// `SEGMENT_BYTES` and `SEGMENT_AGE`, as fields so tests can shrink them.
    segment_bytes: u64,
    segment_age: Duration,
    /// Segment files `open` left unread; see [`Spool::skipped_segments`].
    skipped: usize,
}

impl Spool {
    /// Open (or create) the spool in `config.dir`.
    ///
    /// Fails if another `Spool`, in this or another process, has the
    /// directory open. Active segments left by a crash are closed and kept,
    /// empty segments are deleted, and unknown files are ignored.
    ///
    /// Fails if the spool directory, a signal directory or the lock file is
    /// a symlink, or if the path breaks the symlink or Unix permission rules
    /// on [`SpoolConfig::dir`]. Unsafe segment entries, and segment files whose
    /// seq another segment file already uses, are skipped and counted by
    /// [`Spool::skipped_segments`]. Existing files and permissions are never
    /// changed.
    pub fn open(mut config: SpoolConfig) -> io::Result<Spool> {
        // Use the same absolute path for validation, locking and later I/O.
        config.dir = prepare_spool_dir(&config.dir)?;
        let lock = lock_dir(&config.dir)?;

        // (seq, active, signal) of every segment file; anything else is ignored.
        let mut found = Vec::new();
        // Segment files others could have read or changed are never read.
        let mut skipped = 0;
        // Highest seq of any segment file, so new segments never reuse a name.
        let mut last_seq = None;
        for (signal, name) in SIGNALS.iter().enumerate() {
            let dir = config.dir.join(name);
            ensure_private_dir(&dir)?;
            for entry in fs::read_dir(&dir)?.flatten() {
                if let Some((seq, active)) = parse_segment_name(&entry.file_name()) {
                    last_seq = last_seq.max(Some(seq));
                    match entry.metadata() {
                        Ok(meta) if !is_exposed(&meta) => found.push((seq, active, signal)),
                        // Deleted since it was listed.
                        Err(err) if err.kind() == io::ErrorKind::NotFound => {}
                        _ => skipped += 1,
                    }
                }
            }
        }
        // Sorting puts a closed segment before an active one with the same
        // seq (false < true), so a duplicate seq, which only foreign files
        // can cause, never makes `recover` rename over a closed segment.
        found.sort_unstable();
        let next_seq = match last_seq {
            None => 0,
            Some(max) => max.checked_add(1).ok_or_else(seq_exhausted)?,
        };

        let segment_bytes = SEGMENT_BYTES.min(config.max_bytes / 8);
        let mut spool = Spool {
            config,
            _lock: lock,
            segments: BTreeMap::new(),
            bytes: 0,
            active: Default::default(),
            next_seq,
            segment_bytes,
            segment_age: SEGMENT_AGE,
            skipped,
        };
        for (seq, active, signal) in found {
            // A seq already taken leaves both files as they are.
            if spool.segments.contains_key(&seq) || !spool.recover(seq, signal, active) {
                spool.skipped += 1;
            }
        }
        Ok(spool)
    }

    /// Append one record of `items` items for `signal` (an index into
    /// [`SIGNALS`]).
    ///
    /// Deletes expired segments, then the oldest segments of any signal until
    /// the record fits in `max_bytes`, and reports what that discarded. A
    /// record that can never fit is discarded (`oversized`) without touching
    /// disk.
    pub fn append(&mut self, signal: usize, record: &[u8], items: u32) -> io::Result<Discards> {
        if signal >= SIGNALS.len() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("unknown spool signal {signal}"),
            ));
        }
        let mut discards = Discards::default();
        let framed = (HEADER_LEN + record.len()) as u64;
        if framed > self.config.max_bytes || u32::try_from(record.len()).is_err() {
            discards.oversized += u64::from(items);
            return Ok(discards);
        }

        discards += self.expire()?;
        // Oldest first, any signal. Terminates: `framed <= max_bytes` and an
        // empty spool holds zero bytes.
        while self.bytes + framed > self.config.max_bytes {
            let Some(&oldest) = self.segments.keys().next() else {
                break;
            };
            discards.full += self.delete(oldest)?;
        }

        self.rotate_if_due(signal)?;
        if self.active[signal].is_none() {
            self.open_active(signal)?;
        }
        self.write_record(signal, record, items)?;
        Ok(discards)
    }

    /// Read the oldest unconsumed records of `signal`, after deleting expired
    /// segments. Returns `None` if nothing is left to read.
    ///
    /// The records come from one segment and fill at most `max_bytes` of
    /// body, but at least one record is always returned. Set `max_bytes` to
    /// zero to read exactly one record, even if it is empty. Records stay
    /// unconsumed until [`Spool::consume`], so until then this returns the
    /// same records again. Reading an active segment closes it, so later
    /// appends start a new one. A torn or corrupt record ends its segment
    /// and is reported as `corrupt`.
    ///
    /// Records handed out here can still be deleted by `append` before
    /// `consume`; they are then counted in its `Discards` even though the
    /// caller holds them.
    pub fn read(
        &mut self,
        signal: usize,
        max_bytes: usize,
    ) -> io::Result<(Option<Chunk>, Discards)> {
        let mut discards = self.expire()?;
        while let Some((seq, info)) = self.oldest(signal) {
            if self.is_active(seq, signal) {
                self.close_active(signal)?;
            }
            let path = segment_path(&self.config.dir, signal, seq, CLOSED);
            let mut file = match File::open(&path) {
                Ok(file) => file,
                Err(err) if err.kind() == io::ErrorKind::NotFound => {
                    // Deleted behind the spool's back.
                    self.forget(seq);
                    discards.corrupt += info.unconsumed;
                    continue;
                }
                Err(err) => return Err(err),
            };
            file.seek(SeekFrom::Start(info.offset))?;
            let mut chunk = Chunk {
                signal,
                // The rest of the segment, up to `max_bytes`; `read_records`
                // grows it for a first record larger than that.
                body: Vec::with_capacity(
                    info.bytes.saturating_sub(info.offset).min(max_bytes as u64) as usize,
                ),
                items: 0,
                records: 0,
                seq,
                start: info.offset,
                end: info.offset,
            };
            let corrupt =
                read_records(&mut BufReader::new(file), info.bytes, &mut chunk, max_bytes)?;
            if chunk.end > chunk.start {
                return Ok((Some(chunk), discards));
            }
            // Nothing readable is left in this segment.
            discards.corrupt += u64::from(corrupt);
            self.delete(seq)?;
        }
        Ok((None, discards))
    }

    /// Mark the records of a chunk returned by [`Spool::read`] as sent, and
    /// delete their segment once all of it is. Ignored if the records were
    /// deleted or consumed in the meantime.
    pub fn consume(&mut self, chunk: &Chunk) -> io::Result<()> {
        let Some(info) = self.segments.get_mut(&chunk.seq) else {
            return Ok(());
        };
        if info.offset != chunk.start {
            return Ok(());
        }
        info.offset = chunk.end;
        // An undercount at `open` (unreadable file) must not underflow.
        info.unconsumed = info.unconsumed.saturating_sub(chunk.items);
        if info.offset >= info.bytes {
            self.delete(chunk.seq)?;
        }
        Ok(())
    }

    /// True when `signal` has records waiting to be read.
    pub fn has_data(&self, signal: usize) -> bool {
        self.oldest(signal).is_some()
    }

    /// Segment files [`Spool::open`] left unread: they break the rules on
    /// [`SpoolConfig::dir`], another segment file already uses their seq, or
    /// they could not be inspected or closed. They are left untouched and do
    /// not count toward `max_bytes`. After fixing or renaming them, reopen
    /// the spool.
    pub fn skipped_segments(&self) -> usize {
        self.skipped
    }

    // ── Internals ───────────────────────────────────────────────────────

    /// Delete every segment whose newest record is older than `max_age`.
    fn expire(&mut self) -> io::Result<Discards> {
        let now = SystemTime::now();
        let max_age = self.config.max_age;
        let expired: Vec<u64> = self
            .segments
            .iter()
            .filter(|(_, info)| {
                // A modified time in the future (clock change) is not expired.
                now.duration_since(info.modified)
                    .is_ok_and(|age| age > max_age)
            })
            .map(|(&seq, _)| seq)
            .collect();

        let mut discards = Discards::default();
        for seq in expired {
            discards.expired += self.delete(seq)?;
        }
        Ok(discards)
    }

    /// Index a segment found by `open`. A leftover active segment is closed
    /// (crash recovery) and an empty one is deleted. Returns false for one
    /// that cannot be inspected or closed, which is left alone and not
    /// indexed.
    fn recover(&mut self, seq: u64, signal: usize, active: bool) -> bool {
        let ext = if active { ACTIVE } else { CLOSED };
        let mut path = segment_path(&self.config.dir, signal, seq, ext);
        let Ok(meta) = fs::metadata(&path) else {
            return false;
        };
        if !meta.is_file() {
            return false;
        }
        if meta.len() == 0 {
            let _ = fs::remove_file(&path);
            return true;
        }
        if active {
            let closed = segment_path(&self.config.dir, signal, seq, CLOSED);
            if close_segment(&path, &closed).is_err() {
                return false;
            }
            path = closed;
        }
        let info = SegmentInfo {
            signal,
            bytes: meta.len(),
            unconsumed: count_items(&path, meta.len()),
            offset: 0,
            modified: meta.modified().unwrap_or_else(|_| SystemTime::now()),
        };
        self.bytes += info.bytes;
        self.segments.insert(seq, info);
        true
    }

    /// The oldest segment of `signal`.
    fn oldest(&self, signal: usize) -> Option<(u64, SegmentInfo)> {
        let mut segments = self.segments.iter();
        let (&seq, &info) = segments.find(|(_, info)| info.signal == signal)?;
        Some((seq, info))
    }

    fn is_active(&self, seq: u64, signal: usize) -> bool {
        self.active[signal].as_ref().is_some_and(|a| a.seq == seq)
    }

    /// Start a new active segment for `signal`.
    fn open_active(&mut self, signal: usize) -> io::Result<()> {
        let seq = self.next_seq;
        self.next_seq = seq.checked_add(1).ok_or_else(seq_exhausted)?;
        let path = segment_path(&self.config.dir, signal, seq, ACTIVE);
        // Recreate the signal directory in case something cleaned it up.
        if let Some(parent) = path.parent() {
            ensure_private_dir(parent)?;
        }
        // `create_new`: never append to a file this spool did not create.
        let file = private_file_options()
            .append(true)
            .create_new(true)
            .open(&path)?;
        let info = SegmentInfo {
            signal,
            bytes: 0,
            unconsumed: 0,
            offset: 0,
            modified: SystemTime::now(),
        };
        self.segments.insert(seq, info);
        self.active[signal] = Some(Active {
            seq,
            file,
            opened: Instant::now(),
        });
        Ok(())
    }

    fn rotate_if_due(&mut self, signal: usize) -> io::Result<()> {
        let Some(active) = &self.active[signal] else {
            return Ok(());
        };
        let bytes = self.segments.get(&active.seq).map_or(0, |info| info.bytes);
        if bytes >= self.segment_bytes || active.opened.elapsed() >= self.segment_age {
            self.close_active(signal)?;
        }
        Ok(())
    }

    /// Close the active segment of `signal` (rename `.tmp` to `.seg`).
    fn close_active(&mut self, signal: usize) -> io::Result<()> {
        let Some(active) = self.active[signal].take() else {
            return Ok(());
        };
        drop(active.file);
        let from = segment_path(&self.config.dir, signal, active.seq, ACTIVE);
        let to = segment_path(&self.config.dir, signal, active.seq, CLOSED);
        close_segment(&from, &to)
    }

    /// Write one framed record to the active segment of `signal`.
    fn write_record(&mut self, signal: usize, record: &[u8], items: u32) -> io::Result<()> {
        let Some(active) = self.active[signal].as_mut() else {
            return Err(io::Error::other("spool lost track of its active segment"));
        };
        let Some(info) = self.segments.get_mut(&active.seq) else {
            return Err(io::Error::other("spool lost track of its active segment"));
        };
        // `append` checked that the length fits in a u32. A failed write may
        // leave a torn record, which readers report as corrupt.
        let mut header = [0; HEADER_LEN];
        header[..4].copy_from_slice(&(record.len() as u32).to_le_bytes());
        header[4..8].copy_from_slice(&items.to_le_bytes());
        let crc = crc32c(&[&header[4..8], record]);
        header[8..].copy_from_slice(&crc.to_le_bytes());
        active.file.write_all(&header)?;
        active.file.write_all(record)?;
        let framed = (HEADER_LEN + record.len()) as u64;
        info.bytes += framed;
        info.unconsumed += u64::from(items);
        info.modified = SystemTime::now();
        self.bytes += framed;
        Ok(())
    }

    /// Stop tracking a segment (closing its file if active). Returns its
    /// index entry and current path; the file itself is left alone.
    fn forget(&mut self, seq: u64) -> Option<(SegmentInfo, PathBuf)> {
        let info = self.segments.remove(&seq)?;
        self.bytes -= info.bytes;
        let was_active = self.active[info.signal]
            .take_if(|active| active.seq == seq)
            .is_some();
        let ext = if was_active { ACTIVE } else { CLOSED };
        Some((info, segment_path(&self.config.dir, info.signal, seq, ext)))
    }

    /// Stop tracking a segment and delete its file. Returns how many of its
    /// items were not consumed yet.
    fn delete(&mut self, seq: u64) -> io::Result<u64> {
        let Some((info, path)) = self.forget(seq) else {
            return Ok(0);
        };
        match fs::remove_file(path) {
            Err(err) if err.kind() != io::ErrorKind::NotFound => Err(err),
            _ => Ok(info.unconsumed),
        }
    }
}

// ── Files ───────────────────────────────────────────────────────────────

/// Walk from the root down so an untrusted ancestor cannot redirect checks
/// or directory creation. Use the checked absolute path throughout.
fn prepare_spool_dir(path: &Path) -> io::Result<PathBuf> {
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
    let mut path: PathBuf = std::path::absolute(path)?.components().collect();
    let mut links = 0;
    'walk: loop {
        let ancestors: Vec<PathBuf> = path.ancestors().skip(1).map(Path::to_owned).collect();
        for ancestor in ancestors.into_iter().rev() {
            if let Some(target) = root_link(&ancestor)? {
                links += 1;
                if links > MAX_LINKS {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "spool path has too many levels of symlinks",
                    ));
                }
                // Check the path again from the root, through the target.
                let rest = path.strip_prefix(&ancestor).map_err(io::Error::other)?;
                path = link_target(&ancestor, &target).join(rest);
                continue 'walk;
            }
            ensure_dir(&ancestor, Rule::Ancestor)?;
        }
        ensure_dir(&path, Rule::Listed)?;
        return Ok(path);
    }
}

/// The target of a symlink that only root can change: owned by root, in a
/// directory owned by root that the walk already checked. Such system
/// links, like `/var` and `/tmp` on macOS, are followed; others are refused.
#[cfg(unix)]
fn root_link(path: &Path) -> io::Result<Option<PathBuf>> {
    let meta = match fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err),
    };
    let Some(parent) = path.parent() else {
        return Ok(None);
    };
    if !meta.file_type().is_symlink() || meta.uid() != 0 || fs::symlink_metadata(parent)?.uid() != 0
    {
        return Ok(None);
    }
    fs::read_link(path).map(Some)
}

#[cfg(not(unix))]
fn root_link(_: &Path) -> io::Result<Option<PathBuf>> {
    Ok(None)
}

/// The absolute path a symlink at `link` names. Its parents are checked
/// directories, not links, so `..` in the target is resolved by name. The
/// result is checked again in full, so a target that is itself unusual can
/// only fail those checks.
fn link_target(link: &Path, target: &Path) -> PathBuf {
    let mut path = link.parent().map(Path::to_owned).unwrap_or_default();
    for component in target.components() {
        match component {
            std::path::Component::ParentDir => {
                path.pop();
            }
            std::path::Component::CurDir => {}
            // A root or prefix replaces what came before.
            other => path.push(other),
        }
    }
    path
}

/// Close a segment without replacing a file that recovery skipped (or
/// any other existing destination, including a dangling symlink).
fn close_segment(from: &Path, to: &Path) -> io::Result<()> {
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

fn ensure_private_dir(path: &Path) -> io::Result<()> {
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
fn is_exposed(meta: &fs::Metadata) -> bool {
    !meta.is_dir() && !is_safe(meta, Rule::Private)
}

#[cfg(not(unix))]
fn is_exposed(meta: &fs::Metadata) -> bool {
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

fn private_file_options() -> OpenOptions {
    let options = OpenOptions::new();
    #[cfg(unix)]
    let options = {
        let mut options = options;
        options.mode(0o600);
        options
    };
    options
}

fn lock_dir(dir: &Path) -> io::Result<File> {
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

fn seq_exhausted() -> io::Error {
    io::Error::other("spool segment numbers exhausted")
}

/// `<dir>/<signal>/<seq>.<ext>`. 20 digits fit any u64, so file names
/// sort like their numbers.
fn segment_path(dir: &Path, signal: usize, seq: u64, ext: &str) -> PathBuf {
    dir.join(SIGNALS[signal]).join(format!("{seq:020}.{ext}"))
}

/// Parse a segment file name into (seq, active). `None` for anything else.
fn parse_segment_name(name: &OsStr) -> Option<(u64, bool)> {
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

/// Count the items of the records in a segment of `size` bytes, up to the
/// first torn or corrupt one, so a damaged header cannot inflate the count.
fn count_items(path: &Path, size: u64) -> u64 {
    let Ok(file) = File::open(path) else {
        return 0;
    };
    // Only the item count matters; the records are read and checked whole.
    let mut chunk = Chunk {
        signal: 0,
        body: Vec::new(),
        items: 0,
        records: 0,
        seq: 0,
        start: 0,
        end: 0,
    };
    let _ = read_records(&mut BufReader::new(file), size, &mut chunk, usize::MAX);
    chunk.items
}

// ── Records ─────────────────────────────────────────────────────────────

/// Split a header into (payload length, items, CRC-32C).
fn parse_header(header: &[u8; HEADER_LEN]) -> (u32, u32, u32) {
    let field =
        |i: usize| u32::from_le_bytes([header[i], header[i + 1], header[i + 2], header[i + 3]]);
    (field(0), field(4), field(8))
}

/// Add records from `reader`, positioned at `chunk.end` of a segment of
/// `size` bytes, to `chunk` until the body would exceed `max_bytes` (the
/// first record is always taken) or the segment ends. Returns true if it
/// stopped at a torn or corrupt record.
fn read_records(
    reader: &mut impl Read,
    size: u64,
    chunk: &mut Chunk,
    max_bytes: usize,
) -> io::Result<bool> {
    while chunk.end < size {
        let mut header = [0; HEADER_LEN];
        match reader.read_exact(&mut header) {
            Err(err) if err.kind() == io::ErrorKind::UnexpectedEof => return Ok(true),
            result => result?,
        }
        let (len, items, crc) = parse_header(&header);
        if chunk.records != 0 && (max_bytes == 0 || chunk.body.len() + len as usize > max_bytes) {
            break;
        }
        let start = chunk.body.len();
        // Bounded by what the segment holds, so a corrupt length cannot make
        // this allocate more.
        let left = size.saturating_sub(chunk.end + HEADER_LEN as u64);
        chunk.body.reserve(u64::from(len).min(left) as usize);
        reader
            .by_ref()
            .take(u64::from(len))
            .read_to_end(&mut chunk.body)?;
        let payload = &chunk.body[start..];
        if payload.len() != len as usize || crc32c(&[&header[4..8], payload]) != crc {
            chunk.body.truncate(start);
            return Ok(true);
        }
        chunk.items += u64::from(items);
        chunk.records += 1;
        chunk.end += (HEADER_LEN + len as usize) as u64;
    }
    Ok(false)
}

/// CRC-32C (Castagnoli) of the concatenated `parts`.
fn crc32c(parts: &[&[u8]]) -> u32 {
    parts
        .iter()
        .fold(0, |crc, part| crc32c::crc32c_append(crc, part))
}

#[cfg(test)]
mod tests;
