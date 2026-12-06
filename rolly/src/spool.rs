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
//! `[u32 LE payload length][u32 LE CRC-32C of payload][payload]`.
//! Segment numbers (seq) come from one counter shared by all signals, so
//! ordering by seq is global age order.
//!
//! Guarantees and limits:
//! - Delivery is at-least-once. A segment is deleted only when the caller
//!   calls [`Spool::remove`](crate::spool::Spool::remove), so a crash
//!   before that replays it again.
//! - Durability is best effort: nothing is fsynced, like other telemetry
//!   spools. A torn or corrupt tail is detected by the framing, never
//!   returned, and reported in
//!   [`Discards::corrupt`](crate::spool::Discards::corrupt).
//! - The sum of segment file sizes stays within `max_bytes`; the oldest
//!   segments are deleted to make room. Segments older than `max_age` are
//!   deleted too.
//! - One `Spool` per directory at a time, enforced with a file lock.
//!
//! The spool does blocking file I/O and has no runtime of its own; the
//! runtime crates decide where to run it.

use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::fs::{self, File, OpenOptions, TryLockError};
use std::io::{self, BufReader, Read, Write};
use std::ops::AddAssign;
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
pub const SEGMENT_BYTES: u64 = 4 * 1024 * 1024;
/// An active segment older than this is closed on the next append to it.
pub const SEGMENT_AGE: Duration = Duration::from_secs(30);

const DEFAULT_MAX_BYTES: u64 = 64 * 1024 * 1024;
const DEFAULT_MAX_AGE: Duration = Duration::from_secs(24 * 60 * 60);

/// Framing before each payload: u32 length + u32 CRC-32C.
const HEADER_LEN: usize = 8;
const LOCK_FILE: &str = ".lock";
/// File extensions of closed and active segments.
const CLOSED: &str = "seg";
const ACTIVE: &str = "tmp";

// ── Public types ────────────────────────────────────────────────────────

/// Where the spool lives and how much it may keep.
#[derive(Debug, Clone)]
pub struct SpoolConfig {
    /// Spool directory. Created if missing.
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

/// Records the spool threw away, by reason.
///
/// Counts records, except for corrupt tails: how many records a corrupt
/// tail held is unknown, so each counts as one.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Discards {
    /// Deleted to stay within `max_bytes`, or too large to ever fit.
    pub full: u64,
    /// Deleted because they were older than `max_age`.
    pub expired: u64,
    /// Torn or corrupt segment tails found while reading.
    pub corrupt: u64,
}

impl Discards {
    pub fn total(&self) -> u64 {
        self.full + self.expired + self.corrupt
    }

    pub fn is_empty(&self) -> bool {
        self.total() == 0
    }
}

impl AddAssign for Discards {
    fn add_assign(&mut self, other: Self) {
        self.full += other.full;
        self.expired += other.expired;
        self.corrupt += other.corrupt;
    }
}

/// The records of one segment, as returned by [`Spool::next_segment`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Segment {
    /// Pass to [`Spool::remove`] once every record is sent or given up.
    pub id: u64,
    /// Index into [`SIGNALS`].
    pub signal: usize,
    /// Record payloads in write order.
    pub records: Vec<Vec<u8>>,
}

// ── Spool ───────────────────────────────────────────────────────────────

/// Index entry for one segment file. Its seq is the map key.
#[derive(Debug, Clone, Copy)]
struct SegmentInfo {
    signal: usize,
    /// File size.
    bytes: u64,
    /// Complete records. CRCs are only checked when the segment is read.
    records: u64,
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
/// // Collector unreachable: keep the export request.
/// let _discards = spool.append(TRACES, &request)?;
///
/// // Collector back: drop stale data, then replay oldest first.
/// spool.expire()?;
/// while let Some((segment, _discards)) = spool.next_segment()? {
///     for record in &segment.records {
///         send(segment.signal, record)?;
///     }
///     spool.remove(segment.id)?;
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
}

impl Spool {
    /// Open (or create) the spool in `config.dir`.
    ///
    /// Fails if another `Spool`, in this or another process, has the
    /// directory open. Active segments left by a crash are closed and kept,
    /// empty segments are deleted, and unknown files are ignored.
    pub fn open(config: SpoolConfig) -> io::Result<Spool> {
        fs::create_dir_all(&config.dir)?;
        let lock = lock_dir(&config.dir)?;

        // (seq, active, signal) of every segment file; anything else is ignored.
        let mut found = Vec::new();
        for (signal, name) in SIGNALS.iter().enumerate() {
            let dir = config.dir.join(name);
            fs::create_dir_all(&dir)?;
            for entry in fs::read_dir(&dir)?.flatten() {
                if let Some((seq, active)) = parse_segment_name(&entry.file_name()) {
                    found.push((seq, active, signal));
                }
            }
        }
        // Sorting puts a closed segment before an active one with the same
        // seq (false < true), so a duplicate seq, which only foreign files
        // can cause, never makes `recover` rename over a closed segment.
        found.sort_unstable();
        let next_seq = match found.last() {
            None => 0,
            Some(&(max, _, _)) => max.checked_add(1).ok_or_else(seq_exhausted)?,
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
        };
        for (seq, active, signal) in found {
            if !spool.segments.contains_key(&seq) {
                spool.recover(seq, signal, active);
            }
        }
        Ok(spool)
    }

    /// Append one record for `signal` (an index into [`SIGNALS`]).
    ///
    /// Deletes expired segments, then the oldest segments until the record
    /// fits in `max_bytes`, and reports what that discarded. A record that
    /// can never fit is discarded (`full`) without touching disk.
    pub fn append(&mut self, signal: usize, record: &[u8]) -> io::Result<Discards> {
        if signal >= SIGNALS.len() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("unknown spool signal {signal}"),
            ));
        }
        let mut discards = Discards::default();
        let framed = (HEADER_LEN + record.len()) as u64;
        if framed > self.config.max_bytes || u32::try_from(record.len()).is_err() {
            discards.full += 1;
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
        let seq = match &self.active[signal] {
            Some(active) => active.seq,
            None => self.open_active(signal)?,
        };
        self.write_record(signal, seq, record)?;
        Ok(discards)
    }

    /// Read the oldest segment of any signal, or `None` if the spool is empty.
    ///
    /// An active segment is closed first, so later appends start a new one.
    /// The segment stays on disk until [`Spool::remove`]; until then this
    /// may return the same segment again. Reading stops at the first torn
    /// or corrupt record, reported as `corrupt`. Expired segments are not
    /// skipped here; call [`Spool::expire`] first for that.
    ///
    /// A segment handed out here can still be deleted by `append` or
    /// `expire` before `remove`; its records are then counted in their
    /// `Discards` even though the caller holds them.
    pub fn next_segment(&mut self) -> io::Result<Option<(Segment, Discards)>> {
        while let Some((&seq, &info)) = self.segments.first_key_value() {
            if self.is_active(seq, info.signal) {
                self.close_active(info.signal)?;
            }
            let path = segment_path(&self.config.dir, info.signal, seq, CLOSED);
            let Ok(data) = fs::read(&path) else {
                // Gone or unreadable: stop tracking it instead of failing on
                // every call. If the file is still there, `open` finds it again.
                self.forget(seq);
                continue;
            };
            let (records, corrupt) = decode_records(&data);
            let discards = Discards {
                corrupt: u64::from(corrupt),
                ..Discards::default()
            };
            let segment = Segment {
                id: seq,
                signal: info.signal,
                records,
            };
            return Ok(Some((segment, discards)));
        }
        Ok(None)
    }

    /// Delete every segment whose newest record is older than `max_age`.
    pub fn expire(&mut self) -> io::Result<Discards> {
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

    /// Delete a segment returned by [`Spool::next_segment`]. Unknown ids
    /// (for example a segment already deleted to make room) are ignored.
    pub fn remove(&mut self, id: u64) -> io::Result<()> {
        self.delete(id)?;
        Ok(())
    }

    /// True when no segment is waiting to be read.
    pub fn is_empty(&self) -> bool {
        self.segments.is_empty()
    }

    /// Sum of segment file sizes.
    pub fn bytes(&self) -> u64 {
        self.bytes
    }

    // ── Internals ───────────────────────────────────────────────────────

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
            records: count_records(&path, meta.len()),
            modified: meta.modified().unwrap_or_else(|_| SystemTime::now()),
        };
        self.bytes += info.bytes;
        self.segments.insert(seq, info);
    }

    fn is_active(&self, seq: u64, signal: usize) -> bool {
        self.active[signal].as_ref().is_some_and(|a| a.seq == seq)
    }

    /// Start a new active segment for `signal` and return its seq.
    fn open_active(&mut self, signal: usize) -> io::Result<u64> {
        let seq = self.next_seq;
        self.next_seq = seq.checked_add(1).ok_or_else(seq_exhausted)?;
        let path = segment_path(&self.config.dir, signal, seq, ACTIVE);
        // Recreate the signal directory in case something cleaned it up.
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        // `create_new`: never append to a file this spool did not create.
        let file = OpenOptions::new()
            .append(true)
            .create_new(true)
            .open(&path)?;
        let info = SegmentInfo {
            signal,
            bytes: 0,
            records: 0,
            modified: SystemTime::now(),
        };
        self.segments.insert(seq, info);
        self.active[signal] = Some(Active {
            seq,
            file,
            opened: Instant::now(),
        });
        Ok(seq)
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
        if let Err(err) = fs::rename(&from, &to) {
            // Stop tracking it instead of failing on every call. If the file
            // is still there, the next `open` recovers it.
            self.forget(active.seq);
            return Err(err);
        }
        Ok(())
    }

    /// Write one framed record to the active segment `seq` of `signal`.
    fn write_record(&mut self, signal: usize, seq: u64, record: &[u8]) -> io::Result<()> {
        let (Some(active), Some(info)) =
            (self.active[signal].as_mut(), self.segments.get_mut(&seq))
        else {
            return Err(io::Error::other("spool lost track of its active segment"));
        };

        let mut frame = Vec::with_capacity(HEADER_LEN + record.len());
        // `append` checked that the length fits in a u32.
        frame.extend_from_slice(&(record.len() as u32).to_le_bytes());
        frame.extend_from_slice(&crc32c(record).to_le_bytes());
        frame.extend_from_slice(record);
        let framed = frame.len() as u64;

        if let Err(err) = active.file.write_all(&frame) {
            // A failed write can leave a torn record at the tail. Cut it off;
            // if that fails too, close the segment so no later record lands
            // behind the torn one (readers then report it as corrupt).
            if active.file.set_len(info.bytes).is_err() {
                let size = active
                    .file
                    .metadata()
                    .map_or(info.bytes + framed, |meta| meta.len());
                self.bytes = self.bytes - info.bytes + size;
                info.bytes = size;
                let _ = self.close_active(signal);
            }
            return Err(err);
        }
        info.bytes += framed;
        info.records += 1;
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

    /// Stop tracking a segment and delete its file. Returns its record count.
    ///
    /// The segment is forgotten even if deleting fails, so a stuck file
    /// cannot wedge the spool; the error is still returned.
    fn delete(&mut self, seq: u64) -> io::Result<u64> {
        let Some((info, path)) = self.forget(seq) else {
            return Ok(0);
        };
        match fs::remove_file(path) {
            Err(err) if err.kind() != io::ErrorKind::NotFound => Err(err),
            _ => Ok(info.records),
        }
    }
}

// ── Files ───────────────────────────────────────────────────────────────

fn lock_dir(dir: &Path) -> io::Result<File> {
    let file = OpenOptions::new()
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
fn count_records(path: &Path, size: u64) -> u64 {
    let Ok(file) = File::open(path) else {
        return 0;
    };
    let mut reader = BufReader::new(file);
    let mut header = [0u8; HEADER_LEN];
    let (mut pos, mut count) = (0u64, 0u64);
    while size - pos >= HEADER_LEN as u64 && reader.read_exact(&mut header).is_ok() {
        let (len, _crc) = parse_header(header);
        let end = pos + HEADER_LEN as u64 + u64::from(len);
        if end > size || reader.seek_relative(i64::from(len)).is_err() {
            break;
        }
        pos = end;
        count += 1;
    }
    count
}

// ── Records ─────────────────────────────────────────────────────────────

/// Split a header into (payload length, payload CRC-32C).
fn parse_header(header: [u8; HEADER_LEN]) -> (u32, u32) {
    let [l0, l1, l2, l3, c0, c1, c2, c3] = header;
    (
        u32::from_le_bytes([l0, l1, l2, l3]),
        u32::from_le_bytes([c0, c1, c2, c3]),
    )
}

/// Split segment bytes into record payloads. Stops at the first torn or
/// corrupt record; the flag says whether that happened.
fn decode_records(mut data: &[u8]) -> (Vec<Vec<u8>>, bool) {
    let mut records = Vec::new();
    while !data.is_empty() {
        let Some((header, rest)) = data.split_first_chunk::<HEADER_LEN>() else {
            return (records, true);
        };
        let (len, crc) = parse_header(*header);
        let Some((payload, rest)) = rest.split_at_checked(len as usize) else {
            return (records, true);
        };
        if crc32c(payload) != crc {
            return (records, true);
        }
        records.push(payload.to_vec());
        data = rest;
    }
    (records, false)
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

fn crc32c(data: &[u8]) -> u32 {
    let mut crc = !0u32;
    for &byte in data {
        crc = CRC32C_TABLE[((crc ^ byte as u32) & 0xFF) as usize] ^ (crc >> 8);
    }
    !crc
}

#[cfg(test)]
mod tests {
    use super::*;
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

    /// Read and remove every segment, oldest first.
    fn drain(spool: &mut Spool) -> Vec<(usize, Vec<Vec<u8>>)> {
        let mut out = Vec::new();
        let mut last_id = None;
        while let Some((segment, discards)) = spool.next_segment().unwrap() {
            assert!(discards.is_empty(), "{discards:?}");
            assert!(last_id < Some(segment.id), "segments out of order");
            last_id = Some(segment.id);
            spool.remove(segment.id).unwrap();
            out.push((segment.signal, segment.records));
        }
        out
    }

    fn records(items: &[&str]) -> Vec<Vec<u8>> {
        items.iter().map(|s| s.as_bytes().to_vec()).collect()
    }

    fn has_ext(path: &Path, ext: &str) -> bool {
        path.extension() == Some(OsStr::new(ext))
    }

    #[test]
    fn crc32c_matches_check_value() {
        assert_eq!(crc32c(b"123456789"), 0xE306_9283);
        assert_eq!(crc32c(b""), 0);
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
        assert!(spool.is_empty());

        let writes = [
            (TRACES, "t1"),
            (LOGS, "l1"),
            (TRACES, "t2"),
            (METRICS, "m1"),
            (LOGS, "l2"),
        ];
        for (signal, record) in writes {
            assert!(spool.append(signal, record.as_bytes()).unwrap().is_empty());
        }
        assert_eq!(spool.bytes(), 5 * (8 + 2));
        assert_eq!(dir.disk_bytes(), spool.bytes());

        assert_eq!(
            drain(&mut spool),
            vec![
                (TRACES, records(&["t1", "t2"])),
                (LOGS, records(&["l1", "l2"])),
                (METRICS, records(&["m1"])),
            ]
        );
        assert!(spool.is_empty());
        assert_eq!(spool.bytes(), 0);
        assert_eq!(dir.disk_bytes(), 0);
    }

    #[test]
    fn size_rotation_replays_in_order() {
        let dir = TestDir::new("size_rotation");
        let mut spool = Spool::open(dir.config()).unwrap();
        spool.segment_bytes = 30; // three 10-byte records per segment

        let written: Vec<Vec<u8>> = (0..10u8).map(|i| vec![i; 2]).collect();
        for record in &written {
            spool.append(TRACES, record).unwrap();
        }
        assert_eq!(dir.files(TRACES).len(), 4);

        let segments = drain(&mut spool);
        assert_eq!(segments.len(), 4);
        let replayed: Vec<Vec<u8>> = segments.into_iter().flat_map(|(_, r)| r).collect();
        assert_eq!(replayed, written);
    }

    #[test]
    fn age_rotation_starts_new_segment() {
        let dir = TestDir::new("age_rotation");
        let mut spool = Spool::open(dir.config()).unwrap();
        spool.segment_age = Duration::ZERO;

        for record in ["a", "b", "c"] {
            spool.append(LOGS, record.as_bytes()).unwrap();
        }
        assert_eq!(dir.files(LOGS).len(), 3);
        assert_eq!(
            drain(&mut spool),
            vec![
                (LOGS, records(&["a"])),
                (LOGS, records(&["b"])),
                (LOGS, records(&["c"])),
            ]
        );
    }

    #[test]
    fn byte_cap_evicts_oldest_segments() {
        let dir = TestDir::new("byte_cap");
        let mut config = dir.config();
        config.max_bytes = 600;
        let mut spool = Spool::open(config).unwrap();
        spool.segment_bytes = 200; // two 100-byte records per segment
        let record = |i: u8| vec![i; 92];

        for i in 0..6 {
            assert!(spool.append(TRACES, &record(i)).unwrap().is_empty());
        }
        assert_eq!(spool.bytes(), 600);

        // Full: the oldest segment (records 0 and 1) makes room.
        let discards = spool.append(LOGS, &record(6)).unwrap();
        assert_eq!(
            discards,
            Discards {
                full: 2,
                ..Discards::default()
            }
        );
        assert_eq!(spool.bytes(), 500);
        assert_eq!(dir.disk_bytes(), 500);

        // A record that can never fit is discarded without touching disk.
        let discards = spool.append(TRACES, &[0; 593]).unwrap();
        assert_eq!(discards.full, 1);
        assert_eq!(spool.bytes(), 500);
        assert_eq!(dir.disk_bytes(), 500);

        assert_eq!(
            drain(&mut spool),
            vec![
                (TRACES, vec![record(2), record(3)]),
                (TRACES, vec![record(4), record(5)]),
                (LOGS, vec![record(6)]),
            ]
        );

        // A record of exactly max_bytes fits, evicting everything else,
        // including the active segments of other signals.
        spool.append(TRACES, &record(7)).unwrap();
        spool.append(LOGS, &record(8)).unwrap();
        let discards = spool.append(METRICS, &[9; 592]).unwrap();
        assert_eq!(discards.full, 2);
        assert_eq!(spool.bytes(), 600);
        assert_eq!(dir.disk_bytes(), 600);

        // The next append evicts the full-size record; LOGS starts afresh.
        let discards = spool.append(LOGS, &record(10)).unwrap();
        assert_eq!(discards.full, 1);
        assert_eq!(drain(&mut spool), vec![(LOGS, vec![record(10)])]);
    }

    /// Write two traces records and one logs record, then backdate the
    /// traces segment by two hours. `max_age` is one hour.
    fn spool_with_old_traces(dir: &TestDir) -> Spool {
        let mut config = dir.config();
        config.max_age = Duration::from_secs(3600);
        let mut spool = Spool::open(config.clone()).unwrap();
        spool.append(TRACES, b"old1").unwrap();
        spool.append(TRACES, b"old2").unwrap();
        spool.append(LOGS, b"fresh").unwrap();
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
    fn expire_deletes_old_segments() {
        let dir = TestDir::new("expire");
        let mut spool = spool_with_old_traces(&dir);

        let discards = spool.expire().unwrap();
        assert_eq!(
            discards,
            Discards {
                expired: 2,
                ..Discards::default()
            }
        );
        assert!(dir.files(TRACES).is_empty());
        assert_eq!(drain(&mut spool), vec![(LOGS, records(&["fresh"]))]);
    }

    #[test]
    fn append_expires_old_segments() {
        let dir = TestDir::new("append_expire");
        let mut spool = spool_with_old_traces(&dir);

        let discards = spool.append(METRICS, b"new").unwrap();
        assert_eq!(discards.expired, 2);
        assert_eq!(
            drain(&mut spool),
            vec![(LOGS, records(&["fresh"])), (METRICS, records(&["new"]))]
        );
    }

    #[test]
    fn reopen_recovers_active_segment() {
        let dir = TestDir::new("reopen");
        let mut spool = Spool::open(dir.config()).unwrap();
        spool.append(TRACES, b"a").unwrap();
        spool.append(TRACES, b"b").unwrap();
        drop(spool); // without closing the active segment, like a crash
        assert!(has_ext(&dir.files(TRACES)[0], ACTIVE));

        let mut spool = Spool::open(dir.config()).unwrap();
        assert!(has_ext(&dir.files(TRACES)[0], CLOSED));
        assert_eq!(spool.bytes(), 2 * 9);

        // New records go to a new segment after the recovered one.
        spool.append(TRACES, b"c").unwrap();
        assert_eq!(
            drain(&mut spool),
            vec![(TRACES, records(&["a", "b"])), (TRACES, records(&["c"]))]
        );
    }

    #[test]
    fn torn_tail_is_cut_off_and_reported() {
        let mut torn_record = 100u32.to_le_bytes().to_vec(); // promises 100 bytes
        torn_record.extend_from_slice(&[0; 4 + 5]); // CRC + only 5 of them
        let partial_header = vec![1, 2, 3];

        for (case, tail) in [("record", torn_record), ("header", partial_header)] {
            let dir = TestDir::new(&format!("torn_{case}"));
            let mut spool = Spool::open(dir.config()).unwrap();
            spool.append(TRACES, b"one").unwrap();
            spool.append(TRACES, b"two").unwrap();
            drop(spool);

            let path = dir.files(TRACES).remove(0);
            let mut file = File::options().append(true).open(&path).unwrap();
            file.write_all(&tail).unwrap();
            drop(file);

            let mut spool = Spool::open(dir.config()).unwrap();
            let indexed: u64 = spool.segments.values().map(|info| info.records).sum();
            assert_eq!(indexed, 2, "{case}");

            let (segment, discards) = spool.next_segment().unwrap().unwrap();
            assert_eq!(segment.records, records(&["one", "two"]), "{case}");
            assert_eq!(
                discards,
                Discards {
                    corrupt: 1,
                    ..Discards::default()
                },
                "{case}"
            );
        }
    }

    #[test]
    fn crc_mismatch_stops_the_segment() {
        let dir = TestDir::new("crc_mismatch");
        let mut spool = Spool::open(dir.config()).unwrap();
        for record in ["aaaa", "bbbb", "cccc"] {
            spool.append(TRACES, record.as_bytes()).unwrap();
        }
        drop(spool);

        // Flip the first payload byte of the second record.
        let path = dir.files(TRACES).remove(0);
        let mut data = fs::read(&path).unwrap();
        data[(HEADER_LEN + 4) + HEADER_LEN] ^= 0xFF;
        fs::write(path, data).unwrap();

        let mut spool = Spool::open(dir.config()).unwrap();
        let (segment, discards) = spool.next_segment().unwrap().unwrap();
        assert_eq!(segment.records, records(&["aaaa"]));
        assert_eq!(discards.corrupt, 1);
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
    fn next_segment_closes_the_active_segment() {
        let dir = TestDir::new("next_closes");
        let mut spool = Spool::open(dir.config()).unwrap();
        spool.append(TRACES, b"first").unwrap();

        let (first, _) = spool.next_segment().unwrap().unwrap();
        assert_eq!(first.records, records(&["first"]));
        assert!(has_ext(&dir.files(TRACES)[0], CLOSED));

        spool.append(TRACES, b"second").unwrap();
        assert_eq!(dir.files(TRACES).len(), 2);

        // Not removed yet, so the same segment comes back.
        let (again, _) = spool.next_segment().unwrap().unwrap();
        assert_eq!(again, first);

        spool.remove(first.id).unwrap();
        let (second, _) = spool.next_segment().unwrap().unwrap();
        assert!(second.id > first.id);
        assert_eq!(second.records, records(&["second"]));
    }

    #[test]
    fn vanished_segment_is_dropped_from_index() {
        let dir = TestDir::new("vanished");
        let mut spool = Spool::open(dir.config()).unwrap();
        spool.append(TRACES, b"gone").unwrap();
        spool.append(LOGS, b"kept").unwrap();

        let (traces, _) = spool.next_segment().unwrap().unwrap();
        fs::remove_file(&dir.files(TRACES)[0]).unwrap();

        let (logs, _) = spool.next_segment().unwrap().unwrap();
        assert!(logs.id > traces.id);
        assert_eq!(logs.records, records(&["kept"]));
        assert_eq!(spool.bytes(), 8 + 4);
    }

    #[test]
    fn open_skips_foreign_files_and_deletes_empty_segments() {
        let dir = TestDir::new("foreign");
        let traces = dir.0.join(SIGNALS[TRACES]);
        fs::create_dir_all(traces.join("00000000000000000005.seg")).unwrap();
        for name in [
            "notes.txt",
            "123.seg",
            "99999999999999999999.seg", // 20 digits, but > u64::MAX
            "0000000000000000000x.seg",
            "00000000000000000003.seg.bak",
        ] {
            fs::write(traces.join(name), b"junk").unwrap();
        }
        fs::write(traces.join("00000000000000000007.seg"), b"").unwrap();

        let mut spool = Spool::open(dir.config()).unwrap();
        assert!(spool.is_empty());
        assert_eq!(spool.bytes(), 0);
        assert!(!traces.join("00000000000000000007.seg").exists());
        assert!(traces.join("notes.txt").exists());

        // Seqs continue after the highest one seen on disk.
        spool.append(TRACES, b"x").unwrap();
        let (segment, _) = spool.next_segment().unwrap().unwrap();
        assert_eq!(segment.id, 8);
    }

    #[test]
    fn unknown_signal_is_rejected() {
        let dir = TestDir::new("unknown_signal");
        let mut spool = Spool::open(dir.config()).unwrap();
        let err = spool.append(SIGNALS.len(), b"x").unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
        assert!(spool.is_empty());
    }
}
