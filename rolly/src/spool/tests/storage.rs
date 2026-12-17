use super::support::{body, drain, framed, has_ext, TestDir};
use crate::spool::*;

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
        (Signal::Traces, "t1"),
        (Signal::Logs, "l1"),
        (Signal::Traces, "t2"),
        (Signal::Metrics, "m1"),
        (Signal::Logs, "l2"),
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
            (Signal::Traces, body(&["t1", "t2"])),
            (Signal::Logs, body(&["l1", "l2"])),
            (Signal::Metrics, body(&["m1"])),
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
        spool.append(Signal::Traces, record, 1).unwrap();
    }
    assert_eq!(dir.files(Signal::Traces).len(), 4);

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
        spool.append(Signal::Logs, record.as_bytes(), 1).unwrap();
    }
    assert_eq!(dir.files(Signal::Logs).len(), 3);
    assert_eq!(
        drain(&mut spool),
        vec![
            (Signal::Logs, body(&["a"])),
            (Signal::Logs, body(&["b"])),
            (Signal::Logs, body(&["c"])),
        ]
    );
}

#[test]
fn a_chunk_only_acknowledges_records_from_the_open_spool_that_read_it() {
    let dir = TestDir::new("reopen");
    let other = TestDir::new("foreign");
    let mut original = Spool::open(dir.config()).unwrap();
    original.append(Signal::Traces, b"old", 1).unwrap();
    let old = original.read(Signal::Traces, 0).unwrap().0.unwrap();
    assert_eq!(old, old.clone());
    drop(original);

    // Reopening the exact same bytes produces a distinct acknowledgment token.
    let mut reopened = Spool::open(dir.config()).unwrap();
    let current = reopened.read(Signal::Traces, 0).unwrap().0.unwrap();
    assert_ne!(old, current);
    reopened.consume(&current).unwrap();
    drop(reopened);

    // All three new segments reuse the old sequence, offset and length.
    for (target, signal) in [
        (&dir, Signal::Traces),
        (&dir, Signal::Logs),
        (&other, Signal::Traces),
    ] {
        let mut spool = Spool::open(target.config()).unwrap();
        spool.append(signal, b"new", 1).unwrap();
        spool.consume(&old).unwrap();
        let fresh = spool.read(signal, 0).unwrap().0.unwrap();
        assert_eq!(fresh.body, b"new");
        let mut wrong_signal = fresh.clone();
        wrong_signal.signal = Signal::Metrics;
        spool.consume(&wrong_signal).unwrap();
        assert!(spool.has_data(signal));
        spool.consume(&fresh).unwrap();
        assert!(!spool.has_data(signal));
    }
}

#[test]
fn read_limits_chunks_and_resumes_after_consume() {
    let dir = TestDir::new("chunks");
    let mut spool = Spool::open(dir.config()).unwrap();
    for record in ["aa", "bb", "cc"] {
        spool.append(Signal::Traces, record.as_bytes(), 1).unwrap();
    }

    let (first, _) = spool.read(Signal::Traces, 4).unwrap();
    let first = first.unwrap();
    assert_eq!((first.body.as_slice(), first.items), (&b"aabb"[..], 2));
    // Not consumed yet, so the same records come back.
    assert_eq!(
        spool.read(Signal::Traces, 4).unwrap().0.as_ref(),
        Some(&first)
    );

    spool.consume(&first).unwrap();
    // At least one record, even if it is larger than the limit.
    let (rest, _) = spool.read(Signal::Traces, 1).unwrap();
    let rest = rest.unwrap();
    assert_eq!((rest.body.as_slice(), rest.items), (&b"cc"[..], 1));

    // Consuming a stale chunk changes nothing.
    spool.consume(&first).unwrap();
    assert_eq!(
        spool.read(Signal::Traces, 1).unwrap().0.as_ref(),
        Some(&rest)
    );

    // The fully consumed segment is deleted.
    spool.consume(&rest).unwrap();
    assert!(spool.segments.is_empty());
    assert!(dir.files(Signal::Traces).is_empty());
}

#[test]
fn zero_byte_limit_reads_only_one_record_even_when_empty() {
    let dir = TestDir::new("read_one_empty");
    let mut spool = Spool::open(dir.config()).unwrap();
    spool.append(Signal::Traces, b"", 1).unwrap();
    spool.append(Signal::Traces, b"", 1).unwrap();
    let chunk = spool.read(Signal::Traces, 0).unwrap().0.unwrap();
    assert_eq!(chunk.records, 1);
    assert_eq!(chunk.items, 1);
    spool.consume(&chunk).unwrap();
    assert_eq!(spool.read(Signal::Traces, 0).unwrap().0.unwrap().items, 1);
}

#[test]
fn signals_are_read_independently() {
    let dir = TestDir::new("independent");
    let mut spool = Spool::open(dir.config()).unwrap();
    spool.append(Signal::Traces, b"t1", 1).unwrap();
    spool.append(Signal::Logs, b"l1", 1).unwrap();
    assert!(spool.has_data(Signal::Traces) && spool.has_data(Signal::Logs));
    assert!(!spool.has_data(Signal::Metrics));

    // Unsent older traces do not hold logs back.
    let logs = spool.read(Signal::Logs, usize::MAX).unwrap().0.unwrap();
    assert_eq!(logs.body, b"l1");
    spool.consume(&logs).unwrap();
    assert!(!spool.has_data(Signal::Logs));
    assert_eq!(drain(&mut spool), vec![(Signal::Traces, body(&["t1"]))]);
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
        let discards = spool.append(Signal::Traces, &record(i), 1).unwrap();
        assert_eq!(discards, Discards::default());
    }
    assert_eq!(spool.bytes, 600);

    // Full: the oldest segment (records 0 and 1) makes room.
    let discards = spool.append(Signal::Logs, &record(6), 1).unwrap();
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
    let discards = spool
        .append(Signal::Traces, &[0; 601 - HEADER_LEN], 3)
        .unwrap();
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
            (Signal::Traces, [record(2), record(3)].concat()),
            (Signal::Traces, [record(4), record(5)].concat()),
            (Signal::Logs, record(6)),
        ]
    );

    // A record of exactly max_bytes fits, evicting everything else,
    // including the active segments of other signals.
    spool.append(Signal::Traces, &record(7), 1).unwrap();
    spool.append(Signal::Logs, &record(8), 1).unwrap();
    let discards = spool
        .append(Signal::Metrics, &[9; 600 - HEADER_LEN], 1)
        .unwrap();
    assert_eq!(discards.full, 2);
    assert_eq!(spool.bytes, 600);
    assert_eq!(dir.disk_bytes(), 600);

    // The next append evicts the full-size record; Signal::Logs starts afresh.
    let discards = spool.append(Signal::Logs, &record(10), 1).unwrap();
    assert_eq!(discards.full, 1);
    assert_eq!(drain(&mut spool), vec![(Signal::Logs, record(10))]);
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
        spool.append(Signal::Traces, record.as_bytes(), 10).unwrap();
    }
    let (chunk, _) = spool.read(Signal::Traces, 2).unwrap();
    spool.consume(&chunk.unwrap()).unwrap();

    let discards = spool.append(Signal::Logs, b"l1", 1).unwrap();
    assert_eq!(discards.full, 20);
    assert_eq!(drain(&mut spool), vec![(Signal::Logs, body(&["l1"]))]);
}

/// Write two traces records and one logs record, then backdate the
/// traces segment by two hours. `max_age` is one hour.
fn spool_with_old_traces(dir: &TestDir) -> Spool {
    let mut config = dir.config();
    config.max_age = Duration::from_secs(3600);
    let mut spool = Spool::open(config.clone()).unwrap();
    spool.append(Signal::Traces, b"old1", 1).unwrap();
    spool.append(Signal::Traces, b"old2", 1).unwrap();
    spool.append(Signal::Logs, b"fresh", 1).unwrap();
    drop(spool);

    let traces = dir.files(Signal::Traces).remove(0);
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

    let (chunk, discards) = spool.read(Signal::Logs, usize::MAX).unwrap();
    assert_eq!(
        discards,
        Discards {
            expired: 2,
            ..Discards::default()
        }
    );
    assert!(dir.files(Signal::Traces).is_empty());
    assert_eq!(chunk.unwrap().body, b"fresh");
}

#[test]
fn active_expiry_uses_latest_write_even_without_rotation() {
    let dir = TestDir::new("active_expiry");
    let mut spool = Spool::open(dir.config()).unwrap();
    spool.append(Signal::Logs, b"old", 2).unwrap();
    spool.append(Signal::Traces, b"kept", 1).unwrap();
    // Age both active segments without sleeping. Refresh only the traces.
    for info in spool.segments.values_mut() {
        info.modified = SystemTime::now() - Duration::from_secs(3600);
    }
    spool.append(Signal::Traces, b"fresh", 1).unwrap();
    spool.config.max_age = Duration::from_secs(60);
    let (chunk, discards) = spool.read(Signal::Traces, usize::MAX).unwrap();
    assert_eq!(discards.expired, 2);
    assert!(!spool.has_data(Signal::Logs));
    assert_eq!(chunk.unwrap().body, b"keptfresh");
}

#[test]
fn segment_that_failed_to_close_still_expires() {
    let dir = TestDir::new("close_failure_expiry");
    let mut spool = Spool::open(dir.config()).unwrap();
    spool.append(Signal::Traces, b"stuck", 3).unwrap();
    let seq = spool.active[Signal::Traces.index()].as_ref().unwrap().seq;
    // A foreign file at the closed name makes the rename fail.
    let foreign = segment_path(&dir.0, Signal::Traces, seq, CLOSED);
    std_fs::write(&foreign, b"foreign").unwrap();
    assert!(spool.read(Signal::Traces, usize::MAX).is_err());

    spool.config.max_age = Duration::ZERO;
    std::thread::sleep(Duration::from_millis(2));
    let (_, discards) = spool.read(Signal::Logs, usize::MAX).unwrap();
    assert_eq!(discards.expired, 3);
    assert!(spool.segments.is_empty());
    assert!(!segment_path(&dir.0, Signal::Traces, seq, ACTIVE).exists());
    assert_eq!(std_fs::read(foreign).unwrap(), b"foreign");
}

#[test]
fn failed_close_retries_without_reading_collision() {
    let dir = TestDir::new("close_collision_retry");
    let mut spool = Spool::open(dir.config()).unwrap();
    let signal = Signal::Logs;
    spool.append(signal, b"first", 1).unwrap();
    spool.append(signal, b"second", 1).unwrap();
    let seq = spool.active[signal.index()].as_ref().unwrap().seq;
    let closed = segment_path(&dir.0, signal, seq, CLOSED);
    std_fs::write(&closed, b"foreign").unwrap();
    for _ in 0..2 {
        assert!(
            matches!(spool.read(signal, usize::MAX), Err(e) if e.kind() == io::ErrorKind::AlreadyExists)
        );
    }
    assert_eq!(std_fs::read(&closed).unwrap(), b"foreign");
    std_fs::remove_file(closed).unwrap();
    let chunk = spool.read(signal, usize::MAX).unwrap().0.unwrap();
    assert_eq!(chunk.body, b"firstsecond");
    spool.consume(&chunk).unwrap();
    assert!(spool.read(signal, usize::MAX).unwrap().0.is_none());
}

#[test]
fn recovery_expires_newer_sequence_first_and_updates_signal_index() {
    let dir = TestDir::new("expiry_order");
    let mut config = dir.config();
    config.max_age = Duration::from_secs(3600);
    let mut spool = Spool::open(config.clone()).unwrap();
    spool.append(Signal::Logs, b"keep", 1).unwrap();
    spool.append(Signal::Traces, b"expire", 2).unwrap();
    drop(spool);

    File::options()
        .write(true)
        .open(&dir.files(Signal::Traces)[0])
        .unwrap()
        .set_modified(SystemTime::now() - Duration::from_secs(7200))
        .unwrap();
    let mut spool = Spool::open(config).unwrap();
    assert!(spool.has_data(Signal::Traces));
    assert_eq!(spool.append(Signal::Metrics, b"new", 1).unwrap().expired, 2);
    assert!(!spool.has_data(Signal::Traces));
    assert_eq!(
        drain(&mut spool),
        vec![
            (Signal::Logs, b"keep".to_vec()),
            (Signal::Metrics, b"new".to_vec())
        ]
    );
}

#[test]
fn append_expires_old_segments() {
    let dir = TestDir::new("append_expire");
    let mut spool = spool_with_old_traces(&dir);

    let discards = spool.append(Signal::Metrics, b"new", 1).unwrap();
    assert_eq!(discards.expired, 2);
    assert_eq!(
        drain(&mut spool),
        vec![
            (Signal::Logs, body(&["fresh"])),
            (Signal::Metrics, body(&["new"]))
        ]
    );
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

#[test]
fn read_closes_the_active_segment() {
    let dir = TestDir::new("read_closes");
    let mut spool = Spool::open(dir.config()).unwrap();
    spool.append(Signal::Traces, b"first", 1).unwrap();

    let first = spool.read(Signal::Traces, usize::MAX).unwrap().0.unwrap();
    assert_eq!(first.body, b"first");
    assert!(has_ext(&dir.files(Signal::Traces)[0], CLOSED));

    spool.append(Signal::Traces, b"second", 1).unwrap();
    assert_eq!(dir.files(Signal::Traces).len(), 2);

    spool.consume(&first).unwrap();
    let second = spool.read(Signal::Traces, usize::MAX).unwrap().0.unwrap();
    assert!(second.seq > first.seq);
    assert_eq!(second.body, b"second");
}

#[test]
fn typed_signals_keep_their_directories_and_recover_separately() {
    let dir = TestDir::new("signal-directories");
    let signals = [
        (Signal::Traces, "traces"),
        (Signal::Logs, "logs"),
        (Signal::Metrics, "metrics"),
    ];
    let mut spool = Spool::open(dir.config()).unwrap();
    for (signal, name) in signals {
        spool.append(signal, name.as_bytes(), 1).unwrap();
        assert_eq!(std_fs::read_dir(dir.0.join(name)).unwrap().count(), 1);
    }
    drop(spool);

    let mut spool = Spool::open(dir.config()).unwrap();
    for (signal, name) in signals {
        assert!(spool.has_data(signal));
        let (chunk, discards) = spool.read(signal, usize::MAX).unwrap();
        assert_eq!(discards, Discards::default());
        let chunk = chunk.unwrap();
        assert_eq!(chunk.signal, signal);
        assert_eq!(chunk.body, name.as_bytes());
        spool.consume(&chunk).unwrap();
        assert!(!spool.has_data(signal));
    }
}

#[test]
fn all_lists_every_signal_in_order_with_its_directory() {
    assert_eq!(Signal::ALL, [Signal::Traces, Signal::Logs, Signal::Metrics]);
    assert!(Signal::ALL.is_sorted());
    let names: Vec<_> = Signal::ALL.iter().map(|s| s.directory_name()).collect();
    assert_eq!(names, ["traces", "logs", "metrics"]);
}
