use std::ffi::OsStr;
use std::fs;
use std::io::Write;
use std::path::Path;

use super::fs::LOCK_FILE;
use super::record::{crc32c, COUNT_BUFFER};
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
        Self(std::env::temp_dir().canonicalize().unwrap().join(name))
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
    // Keep all three records in one segment.
    spool.segment_bytes = SEGMENT_BYTES;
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
        let indexed: u64 = spool.segments.values().map(|info| info.unconsumed).sum();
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

#[test]
fn a_corrupt_header_does_not_inflate_the_item_count() {
    let dir = TestDir::new("corrupt_items");
    let mut spool = Spool::open(dir.config()).unwrap();
    spool.append(TRACES, b"aaaa", 1).unwrap();
    spool.append(TRACES, b"bbbb", 1).unwrap();
    drop(spool);

    // Turn the second record's item count into u32::MAX; its CRC no
    // longer matches.
    let path = dir.files(TRACES).remove(0);
    let mut data = fs::read(&path).unwrap();
    let items = HEADER_LEN + 4 + 4;
    data[items..items + 4].copy_from_slice(&u32::MAX.to_le_bytes());
    fs::write(path, data).unwrap();

    let mut spool = Spool::open(dir.config()).unwrap();
    let indexed: u64 = spool.segments.values().map(|info| info.unconsumed).sum();
    assert_eq!(indexed, 1);
    // Deleting the segment reports only the intact record.
    let seq = *spool.segments.keys().next().unwrap();
    assert_eq!(spool.delete(seq).unwrap(), 1);
}

#[test]
fn open_checks_records_larger_than_its_read_buffer() {
    // Three buffers and a bit, so the payload streams through several reads.
    let large = vec![7u8; 3 * COUNT_BUFFER + 5];
    for corrupt in [false, true] {
        let dir = TestDir::new(&format!("large_record_{corrupt}"));
        let mut spool = Spool::open(dir.config()).unwrap();
        spool.append(TRACES, &large, 3).unwrap();
        spool.append(TRACES, b"small", 1).unwrap();
        drop(spool);

        let path = dir.files(TRACES).remove(0);
        let size = fs::metadata(&path).unwrap().len();
        if corrupt {
            // Past the first read, so only a streamed checksum notices.
            let mut data = fs::read(&path).unwrap();
            data[HEADER_LEN + 2 * COUNT_BUFFER] ^= 0xFF;
            fs::write(&path, data).unwrap();
        }
        let expected = if corrupt { 0 } else { 4 };
        assert_eq!(count_items(&path, size), expected, "corrupt: {corrupt}");
    }
}

#[test]
fn segments_shrink_with_a_small_spool() {
    let dir = TestDir::new("small_segments");
    let spool = Spool::open(SpoolConfig {
        max_bytes: 800,
        ..dir.config()
    })
    .unwrap();
    assert_eq!(spool.segment_bytes, 100);
    drop(spool);
    assert_eq!(
        Spool::open(dir.config()).unwrap().segment_bytes,
        SEGMENT_BYTES
    );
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
fn refuses_a_lock_file_others_can_open() {
    let dir = TestDir::new("exposed-lock");
    drop(Spool::open(dir.config()).unwrap());
    // Others may list the spool directory, so a readable lock is one they
    // could open and hold.
    set_mode(&dir.0, 0o755);
    let lock = dir.0.join(LOCK_FILE);
    set_mode(&lock, 0o644);
    assert_eq!(
        Spool::open(dir.config()).unwrap_err().kind(),
        io::ErrorKind::PermissionDenied
    );
    assert_eq!(mode(&lock), 0o644);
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
    assert_eq!(spool.skipped_segments(), 1);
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

/// Point `link` at the directory `target`: a symlink on Unix, a junction
/// on Windows, which needs no privileges.
#[cfg(any(unix, windows))]
fn link_dir(target: &Path, link: &Path) {
    #[cfg(unix)]
    std::os::unix::fs::symlink(target, link).unwrap();
    #[cfg(windows)]
    assert!(std::process::Command::new("cmd")
        .args(["/C", "mklink", "/J"])
        .args([link, target])
        .status()
        .unwrap()
        .success());
}

#[cfg(any(unix, windows))]
#[test]
fn refuses_a_symlinked_spool_directory() {
    let dir = TestDir::new("symlinked-root");
    fs::create_dir(&dir.0).unwrap();
    let target = dir.0.join("target");
    let link = dir.0.join("link");
    fs::create_dir(&target).unwrap();
    link_dir(&target, &link);

    for path in [link.clone(), link.join(""), link.join(".")] {
        assert_eq!(
            Spool::open(SpoolConfig::new(path)).unwrap_err().kind(),
            io::ErrorKind::PermissionDenied
        );
    }
    assert_eq!(fs::read_dir(&target).unwrap().count(), 0);
}

/// On macOS the temp dir is under `/var`, a symlink to `/private/var`
/// that root owns. System links are refused like any other; use the
/// direct path. Elsewhere this has nothing to check.
#[cfg(unix)]
#[test]
fn refuses_symlinked_system_ancestors() {
    let temp = std::env::temp_dir();
    let real = temp.canonicalize().unwrap();
    if temp == real {
        return;
    }
    let dir = TestDir::new("root-link");
    let through_link = temp.join(dir.0.strip_prefix(&real).unwrap());
    assert_eq!(
        Spool::open(SpoolConfig::new(through_link))
            .unwrap_err()
            .kind(),
        io::ErrorKind::PermissionDenied
    );
    assert!(!dir.0.exists());
}

#[cfg(any(unix, windows))]
#[test]
fn refuses_a_symlinked_ancestor_before_creating_directories() {
    let dir = TestDir::new("symlinked-ancestor");
    fs::create_dir(&dir.0).unwrap();
    let target = dir.0.join("target");
    let link = dir.0.join("link");
    fs::create_dir(&target).unwrap();
    link_dir(&target, &link);

    assert_eq!(
        Spool::open(SpoolConfig::new(link.join("missing").join("spool")))
            .unwrap_err()
            .kind(),
        io::ErrorKind::PermissionDenied
    );
    assert_eq!(fs::read_dir(&target).unwrap().count(), 0);
}

#[cfg(unix)]
#[test]
fn shared_writable_ancestors_must_be_sticky() {
    let parent = TestDir::new("shared-parent");
    fs::create_dir(&parent.0).unwrap();
    let config = SpoolConfig::new(parent.0.join("spool"));
    set_mode(&parent.0, 0o777);
    assert_eq!(
        Spool::open(config.clone()).unwrap_err().kind(),
        io::ErrorKind::PermissionDenied
    );
    assert!(!config.dir.exists());
    set_mode(&parent.0, 0o1777);
    assert!(Spool::open(config).is_ok());
}

#[cfg(unix)]
#[test]
fn recovery_never_overwrites_a_skipped_segment() {
    let dir = TestDir::new("recovery-destination");
    let mut spool = Spool::open(dir.config()).unwrap();
    spool.append(TRACES, b"active", 1).unwrap();
    drop(spool);

    let active = dir.files(TRACES).remove(0);
    let closed = active.with_extension(CLOSED);
    fs::write(&closed, b"leave alone").unwrap();
    set_mode(&closed, 0o644);

    let mut spool = Spool::open(dir.config()).unwrap();
    // The exposed closed segment, and the active one that cannot be
    // closed onto it.
    assert_eq!(spool.skipped_segments(), 2);
    assert_eq!(fs::read(&closed).unwrap(), b"leave alone");
    assert_eq!(&fs::read(&active).unwrap()[HEADER_LEN..], b"active");
    spool.append(TRACES, b"new", 1).unwrap();
    assert_eq!(
        spool.read(TRACES, usize::MAX).unwrap().0.unwrap().body,
        b"new"
    );
}

#[test]
fn a_segment_whose_seq_is_taken_is_kept_and_skipped() {
    let dir = TestDir::new("duplicate-seq");
    let mut spool = Spool::open(dir.config()).unwrap();
    spool.append(TRACES, b"closed", 1).unwrap();
    spool.read(TRACES, usize::MAX).unwrap(); // close the segment without consuming it
    drop(spool);
    let closed = dir.files(TRACES).remove(0);
    let active = closed.with_extension(ACTIVE);
    fs::copy(&closed, &active).unwrap();

    let mut spool = Spool::open(dir.config()).unwrap();
    assert_eq!(spool.skipped_segments(), 1);
    assert_eq!(dir.files(TRACES), [closed, active]);
    let chunk = spool.read(TRACES, usize::MAX).unwrap().0.unwrap();
    assert_eq!(chunk.body, b"closed");
    spool.consume(&chunk).unwrap();
    assert!(!spool.has_data(TRACES));
}

#[cfg(unix)]
#[test]
fn skips_a_symlinked_segment_without_touching_its_target() {
    let dir = TestDir::new("symlinked-segment");
    drop(Spool::open(dir.config()).unwrap());
    let target = dir.0.join("target");
    fs::write(&target, b"leave alone").unwrap();
    set_mode(&target, 0o600);
    let link = segment_path(&dir.0, TRACES, 0, CLOSED);
    std::os::unix::fs::symlink(&target, &link).unwrap();

    let mut spool = Spool::open(dir.config()).unwrap();
    assert_eq!(spool.skipped_segments(), 1);
    assert!(spool.read(TRACES, usize::MAX).unwrap().0.is_none());
    assert_eq!(fs::read_link(link).unwrap(), target);
    assert_eq!(fs::read(target).unwrap(), b"leave alone");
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

#[cfg(unix)]
#[test]
fn refuses_a_writable_or_symlinked_lock_file() {
    let dir = TestDir::new("unsafe-lock");
    drop(Spool::open(dir.config()).unwrap());
    let lock = dir.0.join(LOCK_FILE);
    set_mode(&lock, 0o666);
    assert_eq!(
        Spool::open(dir.config()).unwrap_err().kind(),
        io::ErrorKind::PermissionDenied
    );

    let target = dir.0.join("other-lock");
    set_mode(&lock, 0o600);
    fs::rename(&lock, &target).unwrap();
    std::os::unix::fs::symlink(&target, &lock).unwrap();
    assert!(Spool::open(dir.config()).is_err());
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
fn open_waits_briefly_for_a_lock_being_released() {
    let dir = TestDir::new("lock-release");
    drop(Spool::open(dir.config()).unwrap());
    // Stands in for a child process that shares the lock while it starts.
    let holder = File::open(dir.0.join(LOCK_FILE)).unwrap();
    holder.try_lock().unwrap();
    let release = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(20));
        drop(holder);
    });
    Spool::open(dir.config()).unwrap();
    release.join().unwrap();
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

    // Its unsent item counts as lost.
    let discards = Discards {
        corrupt: 1,
        ..Discards::default()
    };
    assert_eq!(spool.read(TRACES, usize::MAX).unwrap(), (None, discards));
    assert!(!spool.has_data(TRACES));
    assert_eq!(spool.bytes, framed(4));
    let logs = spool.read(LOGS, usize::MAX).unwrap().0.unwrap();
    assert!(logs.seq > traces.seq);
    assert_eq!(logs.body, b"kept");
}

#[test]
fn open_skips_foreign_files_and_deletes_empty_segments() {
    let dir = TestDir::new("foreign");
    drop(Spool::open(dir.config()).unwrap());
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
