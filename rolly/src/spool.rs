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

/// An active segment is closed once it reaches this size.
const SEGMENT_BYTES: u64 = 4 * 1024 * 1024;
/// An active segment older than this is closed on the next append to it.
const SEGMENT_AGE: Duration = Duration::from_secs(30);

const DEFAULT_MAX_BYTES: u64 = 64 * 1024 * 1024;
const DEFAULT_MAX_AGE: Duration = Duration::from_secs(24 * 60 * 60);

/// Framing before each payload: u32 length, u32 items, u32 CRC-32C.
const HEADER_LEN: usize = 12;
const LOCK_FILE: &str = ".lock";
/// File extensions of closed and active segments.
const CLOSED: &str = "seg";
const ACTIVE: &str = "tmp";

// ── Public types ────────────────────────────────────────────────────────

/// Where the spool lives and how much it may keep.
#[derive(Debug, Clone)]
pub struct SpoolConfig {
    /// Spool directory. Created if missing, as are its signal directories.
    ///
    /// On Unix, every spool path must belong to the effective user or root.
    /// The spool directory may be a symlink and may be listed by others, but
    /// not written by group or other users. Signal directories and segment
    /// files are created owner-only (0700 and 0600) and must stay that way.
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
    /// Torn or corrupt segment tails found while reading.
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
    /// Items in complete records. CRCs are only checked when the segment
    /// is read.
    items: u64,
    /// Bytes and items already consumed, from the start of the file.
    offset: u64,
    consumed: u64,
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
    /// Segment files `open` left unread; see [`Spool::exposed_segments`].
    exposed: usize,
}

impl Spool {
    /// Open (or create) the spool in `config.dir`.
    ///
    /// Fails if another `Spool`, in this or another process, has the
    /// directory open. Active segments left by a crash are closed and kept,
    /// empty segments are deleted, and unknown files are ignored.
    ///
    /// On Unix, fails with `PermissionDenied` if the spool or a signal
    /// directory breaks the rules on [`SpoolConfig::dir`]. A segment file
    /// that breaks them is left unread instead and counted by
    /// [`Spool::exposed_segments`]. Existing permissions are never changed.
    pub fn open(config: SpoolConfig) -> io::Result<Spool> {
        ensure_spool_dir(&config.dir)?;
        let lock = lock_dir(&config.dir)?;

        // (seq, active, signal) of every segment file; anything else is ignored.
        let mut found = Vec::new();
        // Seqs of segment files others could have read or changed. They are
        // never read, and new segments must not reuse their names.
        let mut exposed = Vec::new();
        for (signal, name) in SIGNALS.iter().enumerate() {
            let dir = config.dir.join(name);
            ensure_private_dir(&dir)?;
            for entry in fs::read_dir(&dir)?.flatten() {
                if let Some((seq, active)) = parse_segment_name(&entry.file_name()) {
                    if is_exposed(&entry.path())? {
                        exposed.push(seq);
                    } else {
                        found.push((seq, active, signal));
                    }
                }
            }
        }
        // Sorting puts a closed segment before an active one with the same
        // seq (false < true), so a duplicate seq, which only foreign files
        // can cause, never makes `recover` rename over a closed segment.
        found.sort_unstable();
        let last_seq = found
            .iter()
            .map(|&(seq, _, _)| seq)
            .chain(exposed.iter().copied())
            .max();
        let next_seq = match last_seq {
            None => 0,
            Some(max) => max.checked_add(1).ok_or_else(seq_exhausted)?,
        };

        let mut spool = Spool {
            config,
            _lock: lock,
            segments: BTreeMap::new(),
            bytes: 0,
            active: Default::default(),
            next_seq,
            segment_bytes: SEGMENT_BYTES,
            segment_age: SEGMENT_AGE,
            exposed: exposed.len(),
        };
        for (seq, active, signal) in found {
            if !spool.segments.contains_key(&seq) {
                spool.recover(seq, signal, active);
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
                    continue;
                }
                Err(err) => return Err(err),
            };
            file.seek(SeekFrom::Start(info.offset))?;
            let mut chunk = Chunk {
                signal,
                body: Vec::new(),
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
        info.consumed += chunk.items;
        if info.offset >= info.bytes {
            self.delete(chunk.seq)?;
        }
        Ok(())
    }

    /// True when `signal` has records waiting to be read.
    pub fn has_data(&self, signal: usize) -> bool {
        self.oldest(signal).is_some()
    }

    /// Segment files [`Spool::open`] left unread because they break the
    /// rules on [`SpoolConfig::dir`] (Unix only). They stay on disk, outside
    /// `max_bytes`, until an operator fixes their permissions and the spool
    /// is opened again.
    pub fn exposed_segments(&self) -> usize {
        self.exposed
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
    /// (crash recovery), an empty one is deleted, and one that cannot be
    /// inspected or renamed is left alone and not indexed.
    fn recover(&mut self, seq: u64, signal: usize, active: bool) {
        let ext = if active { ACTIVE } else { CLOSED };
        let mut path = segment_path(&self.config.dir, signal, seq, ext);
        let Ok(meta) = fs::metadata(&path) else {
            return;
        };
        if !meta.is_file() {
            return;
        }
        if meta.len() == 0 {
            let _ = fs::remove_file(&path);
            return;
        }
        if active {
            let closed = segment_path(&self.config.dir, signal, seq, CLOSED);
            if fs::rename(&path, &closed).is_err() {
                return;
            }
            path = closed;
        }
        let info = SegmentInfo {
            signal,
            bytes: meta.len(),
            items: count_items(&path, meta.len()),
            offset: 0,
            consumed: 0,
            modified: meta.modified().unwrap_or_else(|_| SystemTime::now()),
        };
        self.bytes += info.bytes;
        self.segments.insert(seq, info);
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
            items: 0,
            offset: 0,
            consumed: 0,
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
        fs::rename(from, to)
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
        info.items += u64::from(items);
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
            // An undercount at `open` (unreadable file) must not underflow.
            _ => Ok(info.items.saturating_sub(info.consumed)),
        }
    }
}

// ── Files ───────────────────────────────────────────────────────────────

/// Group and other permission bits a spool directory must not have.
#[cfg(unix)]
const SHARED_WRITE: u32 = 0o022;
/// Group and other permission bits signal directories and segments must not have.
#[cfg(unix)]
const SHARED_ANY: u32 = 0o077;

/// Create the spool directory if missing and check it on Unix. It holds
/// only the private signal directories and the lock file, so others may
/// list it, and it may be a symlink.
fn ensure_spool_dir(path: &Path) -> io::Result<()> {
    create_dir(path)?;
    #[cfg(unix)]
    require_safe(path, &fs::metadata(path)?, SHARED_WRITE)?;
    Ok(())
}

/// Create a signal directory if missing and check it is private on Unix.
fn ensure_private_dir(path: &Path) -> io::Result<()> {
    create_dir(path)?;
    #[cfg(unix)]
    require_safe(path, &fs::symlink_metadata(path)?, SHARED_ANY)?;
    Ok(())
}

fn create_dir(path: &Path) -> io::Result<()> {
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    builder.mode(0o700);
    builder.create(path)
}

/// Whether a segment file breaks the rules on [`SpoolConfig::dir`].
/// Directories named like segments are left to `recover`.
#[cfg(unix)]
fn is_exposed(path: &Path) -> io::Result<bool> {
    let meta = fs::symlink_metadata(path)?;
    Ok(!meta.is_dir() && !is_safe(&meta, SHARED_ANY))
}

#[cfg(not(unix))]
fn is_exposed(_path: &Path) -> io::Result<bool> {
    Ok(false)
}

#[cfg(unix)]
fn require_safe(path: &Path, meta: &fs::Metadata, forbidden: u32) -> io::Result<()> {
    if is_safe(meta, forbidden) {
        return Ok(());
    }
    let access = if forbidden == SHARED_WRITE {
        "writable"
    } else {
        "accessible"
    };
    Err(io::Error::new(
        io::ErrorKind::PermissionDenied,
        format!(
            "spool path {} must belong to this user or root, must not be a symlink, \
             and must not be {access} by group or other users",
            path.display()
        ),
    ))
}

/// Not a symlink, owned by the effective user or root, and without any of
/// the `forbidden` permission bits.
#[cfg(unix)]
fn is_safe(meta: &fs::Metadata, forbidden: u32) -> bool {
    // SAFETY: geteuid has no preconditions and cannot fail.
    let user = unsafe { libc::geteuid() };
    !meta.file_type().is_symlink()
        && (meta.uid() == user || meta.uid() == 0)
        && meta.mode() & forbidden == 0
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
    #[cfg(unix)]
    if fs::symlink_metadata(dir.join(LOCK_FILE)).is_ok_and(|meta| meta.file_type().is_symlink()) {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "spool lock must not be a symlink",
        ));
    }
    let file = private_file_options()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(dir.join(LOCK_FILE))?;
    match file.try_lock() {
        Ok(()) => Ok(file),
        Err(TryLockError::WouldBlock) => Err(io::Error::new(
            io::ErrorKind::ResourceBusy,
            format!(
                "spool directory {} is in use by another Spool",
                dir.display()
            ),
        )),
        Err(TryLockError::Error(err)) => Err(err),
    }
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

/// Count complete records by walking the length headers, stopping at the
/// first one that runs past the end of the file. CRCs are not checked.
fn count_items(path: &Path, size: u64) -> u64 {
    let Ok(file) = File::open(path) else {
        return 0;
    };
    let mut reader = BufReader::new(file);
    let mut header = [0u8; HEADER_LEN];
    let (mut pos, mut count) = (0u64, 0u64);
    while size - pos >= HEADER_LEN as u64 && reader.read_exact(&mut header).is_ok() {
        let (len, items, _crc) = parse_header(&header);
        let end = pos + HEADER_LEN as u64 + u64::from(len);
        if end > size || reader.seek_relative(i64::from(len)).is_err() {
            break;
        }
        pos = end;
        count += u64::from(items);
    }
    count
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
        // Bounded by what the file holds, so a corrupt length cannot make
        // this allocate more.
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

/// CRC-32C (Castagnoli), reflected, as used by iSCSI, ext4 and Kafka.
const CRC32C_TABLE: [u32; 256] = crc32c_table();

const fn crc32c_table() -> [u32; 256] {
    // Reversed Castagnoli polynomial 0x1EDC6F41.
    const POLY: u32 = 0x82F6_3B78;
    let mut table = [0u32; 256];
    let mut i = 0;
    while i < 256 {
        let mut crc = i as u32;
        let mut bit = 0;
        while bit < 8 {
            crc = if crc & 1 == 1 {
                (crc >> 1) ^ POLY
            } else {
                crc >> 1
            };
            bit += 1;
        }
        table[i] = crc;
        i += 1;
    }
    table
}

/// CRC-32C of the concatenated `parts`.
fn crc32c(parts: &[&[u8]]) -> u32 {
    let mut crc = !0u32;
    for &byte in parts.iter().flat_map(|part| part.iter()) {
        crc = CRC32C_TABLE[((crc ^ byte as u32) & 0xFF) as usize] ^ (crc >> 8);
    }
    !crc
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;
    use std::time::UNIX_EPOCH;

    /// A unique scratch directory, removed on drop (also when a test fails).
    struct TestDir(PathBuf);

    impl TestDir {
        fn new(test: &str) -> Self {
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let name = format!("rolly-spool-{}-{test}-{nanos}", std::process::id());
            Self(std::env::temp_dir().join(name))
        }

        fn config(&self) -> SpoolConfig {
            SpoolConfig::new(self.0.clone())
        }

        /// Files in one signal directory, oldest first.
        fn files(&self, signal: usize) -> Vec<PathBuf> {
            let mut files: Vec<PathBuf> = fs::read_dir(self.0.join(SIGNALS[signal]))
                .unwrap()
                .map(|entry| entry.unwrap().path())
                .collect();
            files.sort();
            files
        }

        /// Sum of all segment file sizes on disk.
        fn disk_bytes(&self) -> u64 {
            (0..SIGNALS.len())
                .flat_map(|signal| self.files(signal))
                .map(|path| fs::metadata(path).unwrap().len())
                .sum()
        }
    }

    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    /// Read and consume everything, signal by signal, one whole segment at
    /// a time.
    fn drain(spool: &mut Spool) -> Vec<(usize, Vec<u8>)> {
        let mut out = Vec::new();
        for signal in 0..SIGNALS.len() {
            let mut last_seq = None;
            while let (Some(chunk), discards) = spool.read(signal, usize::MAX).unwrap() {
                assert_eq!(discards, Discards::default());
                assert!(last_seq < Some(chunk.seq), "segments out of order");
                last_seq = Some(chunk.seq);
                spool.consume(&chunk).unwrap();
                out.push((chunk.signal, chunk.body));
            }
            assert!(!spool.has_data(signal));
        }
        out
    }

    /// Bytes on disk for a record of `len` payload bytes.
    fn framed(len: usize) -> u64 {
        (HEADER_LEN + len) as u64
    }

    fn body(records: &[&str]) -> Vec<u8> {
        records.concat().into_bytes()
    }

    fn has_ext(path: &Path, ext: &str) -> bool {
        path.extension() == Some(OsStr::new(ext))
    }

    #[test]
    fn crc32c_matches_check_value() {
        assert_eq!(crc32c(&[b"123456789"]), 0xE306_9283);
        assert_eq!(crc32c(&[b"1234", b"", b"56789"]), 0xE306_9283);
        assert_eq!(crc32c(&[b""]), 0);
    }

    #[test]
    fn config_defaults() {
        let config = SpoolConfig::new("/tmp/x");
        assert_eq!(config.max_bytes, 64 * 1024 * 1024);
        assert_eq!(config.max_age, Duration::from_secs(86_400));
    }

    #[test]
    fn round_trip_across_signals() {
        let dir = TestDir::new("round_trip");
        let mut spool = Spool::open(dir.config()).unwrap();
        assert!(spool.segments.is_empty());

        let writes = [
            (TRACES, "t1"),
            (LOGS, "l1"),
            (TRACES, "t2"),
            (METRICS, "m1"),
            (LOGS, "l2"),
        ];
        for (signal, record) in writes {
            let discards = spool.append(signal, record.as_bytes(), 1).unwrap();
            assert_eq!(discards, Discards::default());
        }
        assert_eq!(spool.bytes, 5 * framed(2));
        assert_eq!(dir.disk_bytes(), spool.bytes);

        assert_eq!(
            drain(&mut spool),
            vec![
                (TRACES, body(&["t1", "t2"])),
                (LOGS, body(&["l1", "l2"])),
                (METRICS, body(&["m1"])),
            ]
        );
        assert!(spool.segments.is_empty());
        assert_eq!(spool.bytes, 0);
        assert_eq!(dir.disk_bytes(), 0);
    }

    #[test]
    fn size_rotation_replays_in_order() {
        let dir = TestDir::new("size_rotation");
        let mut spool = Spool::open(dir.config()).unwrap();
        spool.segment_bytes = 3 * framed(2); // three records per segment

        let written: Vec<Vec<u8>> = (0..10u8).map(|i| vec![i; 2]).collect();
        for record in &written {
            spool.append(TRACES, record, 1).unwrap();
        }
        assert_eq!(dir.files(TRACES).len(), 4);

        let segments = drain(&mut spool);
        assert_eq!(segments.len(), 4);
        let replayed: Vec<u8> = segments.into_iter().flat_map(|(_, body)| body).collect();
        assert_eq!(replayed, written.concat());
    }

    #[test]
    fn age_rotation_starts_new_segment() {
        let dir = TestDir::new("age_rotation");
        let mut spool = Spool::open(dir.config()).unwrap();
        spool.segment_age = Duration::ZERO;

        for record in ["a", "b", "c"] {
            spool.append(LOGS, record.as_bytes(), 1).unwrap();
        }
        assert_eq!(dir.files(LOGS).len(), 3);
        assert_eq!(
            drain(&mut spool),
            vec![
                (LOGS, body(&["a"])),
                (LOGS, body(&["b"])),
                (LOGS, body(&["c"])),
            ]
        );
    }

    #[test]
    fn read_limits_chunks_and_resumes_after_consume() {
        let dir = TestDir::new("chunks");
        let mut spool = Spool::open(dir.config()).unwrap();
        for record in ["aa", "bb", "cc"] {
            spool.append(TRACES, record.as_bytes(), 1).unwrap();
        }

        let (first, _) = spool.read(TRACES, 4).unwrap();
        let first = first.unwrap();
        assert_eq!((first.body.as_slice(), first.items), (&b"aabb"[..], 2));
        // Not consumed yet, so the same records come back.
        assert_eq!(spool.read(TRACES, 4).unwrap().0.as_ref(), Some(&first));

        spool.consume(&first).unwrap();
        // At least one record, even if it is larger than the limit.
        let (rest, _) = spool.read(TRACES, 1).unwrap();
        let rest = rest.unwrap();
        assert_eq!((rest.body.as_slice(), rest.items), (&b"cc"[..], 1));

        // Consuming a stale chunk changes nothing.
        spool.consume(&first).unwrap();
        assert_eq!(spool.read(TRACES, 1).unwrap().0.as_ref(), Some(&rest));

        // The fully consumed segment is deleted.
        spool.consume(&rest).unwrap();
        assert!(spool.segments.is_empty());
        assert!(dir.files(TRACES).is_empty());
    }

    #[test]
    fn zero_byte_limit_reads_only_one_record_even_when_empty() {
        let dir = TestDir::new("read_one_empty");
        let mut spool = Spool::open(dir.config()).unwrap();
        spool.append(TRACES, b"", 1).unwrap();
        spool.append(TRACES, b"", 1).unwrap();
        let chunk = spool.read(TRACES, 0).unwrap().0.unwrap();
        assert_eq!(chunk.records, 1);
        assert_eq!(chunk.items, 1);
        spool.consume(&chunk).unwrap();
        assert_eq!(spool.read(TRACES, 0).unwrap().0.unwrap().items, 1);
    }

    #[test]
    fn signals_are_read_independently() {
        let dir = TestDir::new("independent");
        let mut spool = Spool::open(dir.config()).unwrap();
        spool.append(TRACES, b"t1", 1).unwrap();
        spool.append(LOGS, b"l1", 1).unwrap();
        assert!(spool.has_data(TRACES) && spool.has_data(LOGS));
        assert!(!spool.has_data(METRICS));

        // Unsent older traces do not hold logs back.
        let logs = spool.read(LOGS, usize::MAX).unwrap().0.unwrap();
        assert_eq!(logs.body, b"l1");
        spool.consume(&logs).unwrap();
        assert!(!spool.has_data(LOGS));
        assert_eq!(drain(&mut spool), vec![(TRACES, body(&["t1"]))]);
    }

    #[test]
    fn byte_cap_evicts_oldest_segments() {
        let dir = TestDir::new("byte_cap");
        let mut config = dir.config();
        config.max_bytes = 600;
        let mut spool = Spool::open(config).unwrap();
        spool.segment_bytes = 200; // two 100-byte records per segment
        let record = |i: u8| vec![i; 100 - HEADER_LEN];

        for i in 0..6 {
            let discards = spool.append(TRACES, &record(i), 1).unwrap();
            assert_eq!(discards, Discards::default());
        }
        assert_eq!(spool.bytes, 600);

        // Full: the oldest segment (records 0 and 1) makes room.
        let discards = spool.append(LOGS, &record(6), 1).unwrap();
        assert_eq!(
            discards,
            Discards {
                full: 2,
                ..Discards::default()
            }
        );
        assert_eq!(spool.bytes, 500);
        assert_eq!(dir.disk_bytes(), 500);

        // A record that can never fit is discarded without touching disk.
        let discards = spool.append(TRACES, &[0; 601 - HEADER_LEN], 3).unwrap();
        assert_eq!(
            discards,
            Discards {
                oversized: 3,
                ..Discards::default()
            }
        );
        assert_eq!(spool.bytes, 500);
        assert_eq!(dir.disk_bytes(), 500);

        assert_eq!(
            drain(&mut spool),
            vec![
                (TRACES, [record(2), record(3)].concat()),
                (TRACES, [record(4), record(5)].concat()),
                (LOGS, record(6)),
            ]
        );

        // A record of exactly max_bytes fits, evicting everything else,
        // including the active segments of other signals.
        spool.append(TRACES, &record(7), 1).unwrap();
        spool.append(LOGS, &record(8), 1).unwrap();
        let discards = spool.append(METRICS, &[9; 600 - HEADER_LEN], 1).unwrap();
        assert_eq!(discards.full, 2);
        assert_eq!(spool.bytes, 600);
        assert_eq!(dir.disk_bytes(), 600);

        // The next append evicts the full-size record; LOGS starts afresh.
        let discards = spool.append(LOGS, &record(10), 1).unwrap();
        assert_eq!(discards.full, 1);
        assert_eq!(drain(&mut spool), vec![(LOGS, record(10))]);
    }

    #[test]
    fn eviction_counts_only_unconsumed_items() {
        let dir = TestDir::new("evict_consumed");
        let mut config = dir.config();
        config.max_bytes = 3 * framed(2);
        let mut spool = Spool::open(config).unwrap();
        for record in ["t1", "t2", "t3"] {
            spool.append(TRACES, record.as_bytes(), 10).unwrap();
        }
        let (chunk, _) = spool.read(TRACES, 2).unwrap();
        spool.consume(&chunk.unwrap()).unwrap();

        let discards = spool.append(LOGS, b"l1", 1).unwrap();
        assert_eq!(discards.full, 20);
        assert_eq!(drain(&mut spool), vec![(LOGS, body(&["l1"]))]);
    }

    /// Write two traces records and one logs record, then backdate the
    /// traces segment by two hours. `max_age` is one hour.
    fn spool_with_old_traces(dir: &TestDir) -> Spool {
        let mut config = dir.config();
        config.max_age = Duration::from_secs(3600);
        let mut spool = Spool::open(config.clone()).unwrap();
        spool.append(TRACES, b"old1", 1).unwrap();
        spool.append(TRACES, b"old2", 1).unwrap();
        spool.append(LOGS, b"fresh", 1).unwrap();
        drop(spool);

        let traces = dir.files(TRACES).remove(0);
        let file = File::options().append(true).open(&traces).unwrap();
        file.set_modified(SystemTime::now() - Duration::from_secs(7200))
            .unwrap();
        drop(file);

        // The index takes modified times from disk on open.
        Spool::open(config).unwrap()
    }

    #[test]
    fn read_deletes_expired_segments_first() {
        let dir = TestDir::new("expire");
        let mut spool = spool_with_old_traces(&dir);

        let (chunk, discards) = spool.read(LOGS, usize::MAX).unwrap();
        assert_eq!(
            discards,
            Discards {
                expired: 2,
                ..Discards::default()
            }
        );
        assert!(dir.files(TRACES).is_empty());
        assert_eq!(chunk.unwrap().body, b"fresh");
    }

    #[test]
    fn append_expires_old_segments() {
        let dir = TestDir::new("append_expire");
        let mut spool = spool_with_old_traces(&dir);

        let discards = spool.append(METRICS, b"new", 1).unwrap();
        assert_eq!(discards.expired, 2);
        assert_eq!(
            drain(&mut spool),
            vec![(LOGS, body(&["fresh"])), (METRICS, body(&["new"]))]
        );
    }

    #[test]
    fn reopen_recovers_active_segment() {
        let dir = TestDir::new("reopen");
        let mut spool = Spool::open(dir.config()).unwrap();
        spool.append(TRACES, b"a", 1).unwrap();
        spool.append(TRACES, b"b", 1).unwrap();
        drop(spool); // without closing the active segment, like a crash
        assert!(has_ext(&dir.files(TRACES)[0], ACTIVE));

        let mut spool = Spool::open(dir.config()).unwrap();
        assert!(has_ext(&dir.files(TRACES)[0], CLOSED));
        assert_eq!(spool.bytes, 2 * framed(1));

        // New records go to a new segment after the recovered one.
        spool.append(TRACES, b"c", 1).unwrap();
        assert_eq!(
            drain(&mut spool),
            vec![(TRACES, body(&["a", "b"])), (TRACES, body(&["c"]))]
        );
    }

    /// Read the first chunk, consume it, and return it with what the next
    /// read finds.
    fn read_past_corruption(spool: &mut Spool) -> (Chunk, Option<Chunk>, Discards) {
        let (chunk, discards) = spool.read(TRACES, usize::MAX).unwrap();
        assert_eq!(discards, Discards::default());
        let chunk = chunk.unwrap();
        spool.consume(&chunk).unwrap();
        let (next, discards) = spool.read(TRACES, usize::MAX).unwrap();
        (chunk, next, discards)
    }

    #[test]
    fn torn_tail_is_cut_off_and_reported() {
        let mut torn_record = 100u32.to_le_bytes().to_vec(); // promises 100 bytes
        torn_record.extend_from_slice(&[0; 4 + 4 + 5]); // items, CRC, only 5 bytes
        let partial_header = vec![1, 2, 3];

        for (case, tail) in [("record", torn_record), ("header", partial_header)] {
            let dir = TestDir::new(&format!("torn_{case}"));
            let mut spool = Spool::open(dir.config()).unwrap();
            spool.append(TRACES, b"one", 1).unwrap();
            spool.append(TRACES, b"two", 1).unwrap();
            drop(spool);

            let path = dir.files(TRACES).remove(0);
            let mut file = File::options().append(true).open(&path).unwrap();
            file.write_all(&tail).unwrap();
            drop(file);

            let mut spool = Spool::open(dir.config()).unwrap();
            let indexed: u64 = spool.segments.values().map(|info| info.items).sum();
            assert_eq!(indexed, 2, "{case}");

            let (chunk, next, discards) = read_past_corruption(&mut spool);
            assert_eq!(chunk.body, b"onetwo", "{case}");
            assert_eq!(next, None, "{case}");
            assert_eq!(
                discards,
                Discards {
                    corrupt: 1,
                    ..Discards::default()
                },
                "{case}"
            );
            assert!(spool.segments.is_empty(), "{case}");
        }
    }

    #[test]
    fn crc_mismatch_stops_the_segment() {
        let dir = TestDir::new("crc_mismatch");
        let mut spool = Spool::open(dir.config()).unwrap();
        for record in ["aaaa", "bbbb", "cccc"] {
            spool.append(TRACES, record.as_bytes(), 1).unwrap();
        }
        drop(spool);

        // Flip the first payload byte of the second record.
        let path = dir.files(TRACES).remove(0);
        let mut data = fs::read(&path).unwrap();
        data[(HEADER_LEN + 4) + HEADER_LEN] ^= 0xFF;
        fs::write(path, data).unwrap();

        let mut spool = Spool::open(dir.config()).unwrap();
        let (chunk, next, discards) = read_past_corruption(&mut spool);
        assert_eq!(chunk.body, b"aaaa");
        assert_eq!(next, None);
        assert_eq!(discards.corrupt, 1);
    }

    #[cfg(unix)]
    #[test]
    fn new_spool_directories_and_files_are_private() {
        let dir = TestDir::new("private");
        let mut spool = Spool::open(dir.config()).unwrap();
        spool.append(TRACES, b"private telemetry", 1).unwrap();
        for path in [
            dir.0.clone(),
            dir.0.join(SIGNALS[TRACES]),
            dir.0.join(LOCK_FILE),
            dir.files(TRACES).remove(0),
        ] {
            let mode = fs::metadata(path).unwrap().permissions().mode();
            assert_eq!(mode & 0o077, 0);
        }
    }

    #[cfg(unix)]
    fn set_mode(path: &Path, mode: u32) {
        fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
    }

    #[cfg(unix)]
    fn mode(path: &Path) -> u32 {
        fs::metadata(path).unwrap().permissions().mode() & 0o777
    }

    #[cfg(unix)]
    #[test]
    fn others_may_list_the_spool_directory_but_not_write_to_it() {
        let dir = TestDir::new("shared-root");
        let mut spool = Spool::open(dir.config()).unwrap();
        spool.append(TRACES, b"private telemetry", 1).unwrap();
        drop(spool);

        // The default for `mkdir`, systemd's StateDirectory= and most volumes.
        set_mode(&dir.0, 0o755);
        assert!(Spool::open(dir.config()).unwrap().has_data(TRACES));
        for writable in [0o775, 0o757] {
            set_mode(&dir.0, writable);
            assert_eq!(
                Spool::open(dir.config()).unwrap_err().kind(),
                io::ErrorKind::PermissionDenied
            );
            assert_eq!(mode(&dir.0), writable, "permissions are never changed");
        }
        set_mode(&dir.0, 0o700);
    }

    #[cfg(unix)]
    #[test]
    fn refuses_exposed_signal_directories() {
        let dir = TestDir::new("exposed-signal");
        drop(Spool::open(dir.config()).unwrap());
        let traces = dir.0.join(SIGNALS[TRACES]);
        set_mode(&traces, 0o750);
        assert_eq!(
            Spool::open(dir.config()).unwrap_err().kind(),
            io::ErrorKind::PermissionDenied
        );
        assert_eq!(mode(&traces), 0o750);
    }

    #[cfg(unix)]
    #[test]
    fn exposed_segments_are_left_unread_and_their_names_unused() {
        let dir = TestDir::new("exposed-segment");
        let mut spool = Spool::open(dir.config()).unwrap();
        spool.append(LOGS, b"private", 1).unwrap();
        // The newest segment, so its name is the next one to avoid.
        spool.append(TRACES, b"maybe tampered", 1).unwrap();
        drop(spool);
        let exposed = dir.files(TRACES).remove(0);
        set_mode(&exposed, 0o644);

        let mut spool = Spool::open(dir.config()).unwrap();
        assert_eq!(spool.exposed_segments(), 1);
        assert!(!spool.has_data(TRACES));
        assert!(spool.has_data(LOGS));
        spool.append(TRACES, b"new", 1).unwrap();
        let (chunk, _) = spool.read(TRACES, usize::MAX).unwrap();
        assert_eq!(chunk.unwrap().body, b"new");
        assert_eq!(
            fs::read(&exposed).unwrap()[HEADER_LEN..],
            *b"maybe tampered"
        );
        assert_eq!(mode(&exposed), 0o644);
    }

    #[cfg(unix)]
    #[test]
    fn a_symlinked_spool_directory_is_followed() {
        let dir = TestDir::new("symlinked-root");
        fs::create_dir(&dir.0).unwrap();
        let target = dir.0.join("target");
        let link = dir.0.join("link");
        drop(Spool::open(SpoolConfig::new(target.clone())).unwrap());
        std::os::unix::fs::symlink(&target, &link).unwrap();

        let mut spool = Spool::open(SpoolConfig::new(link)).unwrap();
        spool.append(TRACES, b"through the link", 1).unwrap();
        assert_eq!(
            fs::read_dir(target.join(SIGNALS[TRACES])).unwrap().count(),
            1
        );
    }

    #[cfg(unix)]
    #[test]
    fn refuses_a_symlinked_signal_directory() {
        let dir = TestDir::new("symlinked-signal");
        drop(Spool::open(dir.config()).unwrap());
        let traces = dir.0.join(SIGNALS[TRACES]);
        let elsewhere = dir.0.join("elsewhere");
        fs::rename(&traces, &elsewhere).unwrap();
        std::os::unix::fs::symlink(&elsewhere, &traces).unwrap();
        assert_eq!(
            Spool::open(dir.config()).unwrap_err().kind(),
            io::ErrorKind::PermissionDenied
        );
    }

    #[test]
    fn lock_allows_one_spool_per_directory() {
        let dir = TestDir::new("lock");
        let first = Spool::open(dir.config()).unwrap();

        let err = Spool::open(dir.config()).unwrap_err();
        assert!(err.to_string().contains("in use"), "{err}");

        drop(first);
        Spool::open(dir.config()).unwrap();
    }

    #[test]
    fn read_closes_the_active_segment() {
        let dir = TestDir::new("read_closes");
        let mut spool = Spool::open(dir.config()).unwrap();
        spool.append(TRACES, b"first", 1).unwrap();

        let first = spool.read(TRACES, usize::MAX).unwrap().0.unwrap();
        assert_eq!(first.body, b"first");
        assert!(has_ext(&dir.files(TRACES)[0], CLOSED));

        spool.append(TRACES, b"second", 1).unwrap();
        assert_eq!(dir.files(TRACES).len(), 2);

        spool.consume(&first).unwrap();
        let second = spool.read(TRACES, usize::MAX).unwrap().0.unwrap();
        assert!(second.seq > first.seq);
        assert_eq!(second.body, b"second");
    }

    #[test]
    fn vanished_segment_is_dropped_from_index() {
        let dir = TestDir::new("vanished");
        let mut spool = Spool::open(dir.config()).unwrap();
        spool.append(TRACES, b"gone", 1).unwrap();
        spool.append(LOGS, b"kept", 1).unwrap();

        let traces = spool.read(TRACES, usize::MAX).unwrap().0.unwrap();
        fs::remove_file(&dir.files(TRACES)[0]).unwrap();

        assert_eq!(
            spool.read(TRACES, usize::MAX).unwrap(),
            (None, Discards::default())
        );
        assert!(!spool.has_data(TRACES));
        assert_eq!(spool.bytes, framed(4));
        let logs = spool.read(LOGS, usize::MAX).unwrap().0.unwrap();
        assert!(logs.seq > traces.seq);
        assert_eq!(logs.body, b"kept");
    }

    #[test]
    fn open_skips_foreign_files_and_deletes_empty_segments() {
        let dir = TestDir::new("foreign");
        let traces = dir.0.join(SIGNALS[TRACES]);
        ensure_private_dir(&traces.join("00000000000000000005.seg")).unwrap();
        for name in [
            "notes.txt",
            "123.seg",
            "99999999999999999999.seg", // 20 digits, but > u64::MAX
            "0000000000000000000x.seg",
            "00000000000000000003.seg.bak",
        ] {
            fs::write(traces.join(name), b"junk").unwrap();
        }
        private_file_options()
            .write(true)
            .create_new(true)
            .open(traces.join("00000000000000000007.seg"))
            .unwrap();

        let mut spool = Spool::open(dir.config()).unwrap();
        assert!(spool.segments.is_empty());
        assert_eq!(spool.bytes, 0);
        assert!(!traces.join("00000000000000000007.seg").exists());
        assert!(traces.join("notes.txt").exists());

        // Seqs continue after the highest one seen on disk.
        spool.append(TRACES, b"x", 1).unwrap();
        assert_eq!(spool.read(TRACES, usize::MAX).unwrap().0.unwrap().seq, 8);
    }

    #[test]
    fn unknown_signal_is_rejected() {
        let dir = TestDir::new("unknown_signal");
        let mut spool = Spool::open(dir.config()).unwrap();
        let err = spool.append(SIGNALS.len(), b"x", 1).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
        assert!(spool.segments.is_empty());
    }
}
