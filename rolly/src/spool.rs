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
//! - Bounded, best-effort buffering, not a delivery guarantee. Retention
//!   limits can discard unsent records. [`Spool::consume`](crate::spool::Spool::consume)
//!   tracks progress within a segment in memory, so after a restart a partly
//!   consumed segment is replayed from its start and can duplicate records.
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

mod fs;
mod record;

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self as std_fs, File};
use std::io::{self, BufReader, Seek, SeekFrom};
use std::ops::AddAssign;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use self::fs::{
    close_segment, ensure_private_dir, is_exposed, lock_dir, parse_segment_name, prepare_spool_dir,
    private_file_options, segment_path, ACTIVE, CLOSED,
};
use self::record::{count_items, read_records, HEADER_LEN};

/// The telemetry signal a spooled record belongs to.
///
/// Ordered as declared: traces, logs, metrics.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[non_exhaustive]
pub enum Signal {
    /// Trace spans.
    Traces,
    /// Log records.
    Logs,
    /// Metric data.
    Metrics,
}

impl Signal {
    /// Every signal, in order. New signals may be added; iterate over this
    /// instead of listing the variants, so a drain covers all of them.
    pub const ALL: &'static [Signal] = &SIGNALS;

    /// The lowercase name of this signal's directory in the spool.
    pub const fn directory_name(self) -> &'static str {
        match self {
            Self::Traces => "traces",
            Self::Logs => "logs",
            Self::Metrics => "metrics",
        }
    }

    const fn index(self) -> usize {
        self as usize
    }
}

const SIGNALS: [Signal; 3] = [Signal::Traces, Signal::Logs, Signal::Metrics];

/// An active segment is closed once it reaches this size, or an eighth of
/// `max_bytes` if smaller, so a full spool deletes little at a time.
const SEGMENT_BYTES: u64 = 4 * 1024 * 1024;
/// An active segment older than this is closed on the next append to it.
const SEGMENT_AGE: Duration = Duration::from_secs(30);

const DEFAULT_MAX_BYTES: u64 = 64 * 1024 * 1024;
const DEFAULT_MAX_AGE: Duration = Duration::from_secs(24 * 60 * 60);

// ── Public types ────────────────────────────────────────────────────────

/// Where the spool lives and how much it may keep.
///
/// Start with [`Self::new`] and override the byte or age limits if needed.
///
/// Struct literals, even with struct update syntax, do not compile
/// outside this crate:
///
/// ```compile_fail,E0639
/// let config = rolly::spool::SpoolConfig { max_bytes: 1, ..rolly::spool::SpoolConfig::new("spool") };
/// ```
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct SpoolConfig {
    /// Spool directory. Created if missing, as are its signal directories.
    ///
    /// The spool path and its ancestors must not be symlinks (or Windows
    /// reparse points, including junctions). The path must not contain `..`.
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
#[non_exhaustive]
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

// Compare the allocation, not the unit value inside it. Keeping a strong
// reference prevents identity reuse without retaining the directory lock.
#[derive(Debug, Clone, Default)]
struct SpoolId(Arc<()>);

impl PartialEq for SpoolId {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

impl Eq for SpoolId {}

/// Consecutive records of one segment, as returned by [`Spool::read`].
/// Equality includes the open spool that issued the chunk.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Chunk {
    /// The signal these records belong to.
    pub signal: Signal,
    /// The record payloads in write order, concatenated. Concatenated OTLP
    /// export requests of one signal form one valid request.
    pub body: Vec<u8>,
    /// How many items the records hold.
    pub items: u64,
    /// How many records were combined.
    pub records: usize,
    owner: SpoolId,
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
    signal: Signal,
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
/// use rolly::spool::{Signal, Spool, SpoolConfig};
/// # fn send(_signal: Signal, _record: &[u8]) -> std::io::Result<()> { Ok(()) }
/// # fn main() -> std::io::Result<()> {
/// # let request: Vec<u8> = Vec::new();
/// let mut spool = Spool::open(SpoolConfig::new("/var/spool/my-service"))?;
///
/// // Collector unreachable: keep the export request, which holds one item.
/// let _discards = spool.append(Signal::Traces, &request, 1)?;
///
/// // Collector back: replay oldest first, in requests of up to 1 MiB.
/// while let (Some(chunk), _discards) = spool.read(Signal::Traces, 1024 * 1024)? {
///     send(chunk.signal, &chunk.body)?;
///     spool.consume(&chunk)?;
/// }
/// # Ok(())
/// # }
/// ```
#[derive(Debug)]
pub struct Spool {
    config: SpoolConfig,
    // Segment numbers can be reused on reopen. Each open gets a distinct
    // allocation, even for an empty directory or a different path.
    identity: SpoolId,
    /// Holds the directory lock; the OS releases it when the file closes.
    _lock: File,
    /// Every tracked segment, keyed and so ordered by seq: oldest first.
    segments: BTreeMap<u64, SegmentInfo>,
    /// Seek the next record for a signal without walking unrelated segments.
    by_signal: [BTreeSet<u64>; SIGNALS.len()],
    /// Closed segments by last write, which need not follow sequence order.
    /// Active timestamps change on append; inspect those three slots separately.
    by_modified: BTreeSet<(SystemTime, u64)>,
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
    /// Fails if the spool path, a signal directory, or the lock file is
    /// a symlink, or if it breaks the Unix permission rules on
    /// [`SpoolConfig::dir`]. Unsafe segment entries, and segment files whose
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
        for signal in SIGNALS {
            let dir = config.dir.join(signal.directory_name());
            ensure_private_dir(&dir)?;
            for entry in std_fs::read_dir(&dir)?.flatten() {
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
            identity: SpoolId::default(),
            _lock: lock,
            segments: BTreeMap::new(),
            by_signal: Default::default(),
            by_modified: BTreeSet::new(),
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

    /// Append one record of `items` items for `signal`.
    ///
    /// Deletes expired segments, then the oldest segments of any signal until
    /// the record fits in `max_bytes`, and reports what that discarded. A
    /// record that can never fit is discarded (`oversized`) without touching
    /// disk.
    pub fn append(&mut self, signal: Signal, record: &[u8], items: u32) -> io::Result<Discards> {
        let mut discards = Discards::default();
        let framed = HEADER_LEN as u64 + record.len() as u64;
        if framed > self.config.max_bytes || u32::try_from(record.len()).is_err() {
            discards.oversized += u64::from(items);
            return Ok(discards);
        }

        discards += self.expire()?;
        // Oldest first, any signal. Terminates: `framed <= max_bytes` and an
        // empty spool holds zero bytes.
        while self.bytes > self.config.max_bytes - framed {
            let Some(&oldest) = self.segments.keys().next() else {
                break;
            };
            discards.full += self.delete(oldest)?;
        }

        self.rotate_if_due(signal)?;
        if self.active[signal.index()].is_none() {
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
        signal: Signal,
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
                owner: self.identity.clone(),
                signal,
                // The rest of the segment, up to `max_bytes`; `read_records`
                // grows it for a first record larger than that.
                body: Vec::with_capacity(
                    usize::try_from(info.bytes.saturating_sub(info.offset))
                        .unwrap_or(usize::MAX)
                        .min(max_bytes),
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
    /// deleted or consumed in the meantime, or the chunk came from another
    /// spool, including a previous open of this directory.
    pub fn consume(&mut self, chunk: &Chunk) -> io::Result<()> {
        if self.identity != chunk.owner {
            return Ok(());
        }
        let Some(info) = self.segments.get_mut(&chunk.seq) else {
            return Ok(());
        };
        if info.signal != chunk.signal || info.offset != chunk.start {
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
    pub fn has_data(&self, signal: Signal) -> bool {
        !self.by_signal[signal.index()].is_empty()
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
        let expired = |modified| now.duration_since(modified).is_ok_and(|age| age > max_age);
        let mut discards = Discards::default();
        let active = self.active.each_ref().map(|a| a.as_ref().map(|a| a.seq));
        for seq in active.into_iter().flatten() {
            if self.segments.get(&seq).is_some_and(|i| expired(i.modified)) {
                discards.expired += self.delete(seq)?;
            }
        }
        while let Some(&(modified, seq)) = self.by_modified.first() {
            if !expired(modified) {
                break;
            }
            // Pop before deleting so a stale entry cannot stall the loop.
            self.by_modified.pop_first();
            discards.expired += self.delete(seq)?;
        }
        Ok(discards)
    }

    /// Index a segment found by `open`. A leftover active segment is closed
    /// (crash recovery) and an empty one is deleted. Returns false for one
    /// that cannot be inspected or closed, which is left alone and not
    /// indexed.
    fn recover(&mut self, seq: u64, signal: Signal, active: bool) -> bool {
        let ext = if active { ACTIVE } else { CLOSED };
        let mut path = segment_path(&self.config.dir, signal, seq, ext);
        let Ok(meta) = std_fs::metadata(&path) else {
            return false;
        };
        if !meta.is_file() {
            return false;
        }
        if meta.len() == 0 {
            let _ = std_fs::remove_file(&path);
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
        self.by_modified.insert((info.modified, seq));
        self.track(seq, info);
        true
    }

    /// The oldest segment of `signal`.
    fn oldest(&self, signal: Signal) -> Option<(u64, SegmentInfo)> {
        let &seq = self.by_signal[signal.index()].first()?;
        Some((seq, *self.segments.get(&seq)?))
    }

    fn track(&mut self, seq: u64, info: SegmentInfo) {
        self.by_signal[info.signal.index()].insert(seq);
        self.segments.insert(seq, info);
    }

    fn is_active(&self, seq: u64, signal: Signal) -> bool {
        self.active[signal.index()]
            .as_ref()
            .is_some_and(|a| a.seq == seq)
    }

    /// Start a new active segment for `signal`.
    fn open_active(&mut self, signal: Signal) -> io::Result<()> {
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
        self.track(seq, info);
        self.active[signal.index()] = Some(Active {
            seq,
            file,
            opened: Instant::now(),
        });
        Ok(())
    }

    fn rotate_if_due(&mut self, signal: Signal) -> io::Result<()> {
        let Some(active) = &self.active[signal.index()] else {
            return Ok(());
        };
        let bytes = self.segments.get(&active.seq).map_or(0, |info| info.bytes);
        if bytes >= self.segment_bytes || active.opened.elapsed() >= self.segment_age {
            self.close_active(signal)?;
        }
        Ok(())
    }

    /// Close the active segment of `signal` (rename `.tmp` to `.seg`).
    fn close_active(&mut self, signal: Signal) -> io::Result<()> {
        let slot = &mut self.active[signal.index()];
        let Some(active) = slot.as_ref() else {
            return Ok(());
        };
        let seq = active.seq;
        let from = segment_path(&self.config.dir, signal, seq, ACTIVE);
        let to = segment_path(&self.config.dir, signal, seq, CLOSED);
        // Until rename succeeds, reads must retry and expiry must target .tmp.
        // Our OpenOptions use Rust's default delete sharing on Windows.
        close_segment(&from, &to)?;
        *slot = None;
        if let Some(info) = self.segments.get(&seq) {
            self.by_modified.insert((info.modified, seq));
        }
        Ok(())
    }

    /// Write one framed record to the active segment of `signal`.
    fn write_record(&mut self, signal: Signal, record: &[u8], items: u32) -> io::Result<()> {
        let Some(active) = self.active[signal.index()].as_mut() else {
            return Err(io::Error::other("spool lost track of its active segment"));
        };
        let Some(info) = self.segments.get_mut(&active.seq) else {
            return Err(io::Error::other("spool lost track of its active segment"));
        };
        record::write_record(&mut active.file, record, items)?;
        let framed = HEADER_LEN as u64 + record.len() as u64;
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
        self.by_signal[info.signal.index()].remove(&seq);
        self.bytes -= info.bytes;
        let was_active = self.active[info.signal.index()]
            .take_if(|active| active.seq == seq)
            .is_some();
        let ext = if was_active {
            ACTIVE
        } else {
            self.by_modified.remove(&(info.modified, seq));
            CLOSED
        };
        Some((info, segment_path(&self.config.dir, info.signal, seq, ext)))
    }

    /// Stop tracking a segment and delete its file. Returns how many of its
    /// items were not consumed yet.
    fn delete(&mut self, seq: u64) -> io::Result<u64> {
        let Some((info, path)) = self.forget(seq) else {
            return Ok(0);
        };
        match std_fs::remove_file(path) {
            Err(err) if err.kind() != io::ErrorKind::NotFound => Err(err),
            _ => Ok(info.unconsumed),
        }
    }
}

fn seq_exhausted() -> io::Error {
    io::Error::other("spool segment numbers exhausted")
}

#[cfg(test)]
mod test_filesystem;
#[cfg(test)]
mod test_recovery;
#[cfg(test)]
mod test_storage;
#[cfg(test)]
mod test_support;
