use std::fs;
use std::io::Write;

#[cfg(unix)]
use super::support::set_mode;
use super::support::{body, drain, framed, has_ext, TestDir};
use crate::spool::record::{crc32c, COUNT_BUFFER};
use crate::spool::*;

#[test]
fn crc32c_matches_check_value() {
    assert_eq!(crc32c(&[b"123456789"]), 0xE306_9283);
    assert_eq!(crc32c(&[b"1234", b"", b"56789"]), 0xE306_9283);
    assert_eq!(crc32c(&[b""]), 0);
}

#[test]
fn reopen_recovers_active_segment() {
    let dir = TestDir::new("reopen");
    let mut spool = Spool::open(dir.config()).unwrap();
    spool.append(Signal::Traces, b"a", 1).unwrap();
    spool.append(Signal::Traces, b"b", 1).unwrap();
    drop(spool); // without closing the active segment, like a crash
    assert!(has_ext(&dir.files(Signal::Traces)[0], ACTIVE));

    let mut spool = Spool::open(dir.config()).unwrap();
    assert!(has_ext(&dir.files(Signal::Traces)[0], CLOSED));
    assert_eq!(spool.bytes, 2 * framed(1));

    // New records go to a new segment after the recovered one.
    spool.append(Signal::Traces, b"c", 1).unwrap();
    assert_eq!(
        drain(&mut spool),
        vec![
            (Signal::Traces, body(&["a", "b"])),
            (Signal::Traces, body(&["c"]))
        ]
    );
}

/// Read the first chunk, consume it, and return it with what the next
/// read finds.
fn read_past_corruption(spool: &mut Spool) -> (Chunk, Option<Chunk>, Discards) {
    let (chunk, discards) = spool.read(Signal::Traces, usize::MAX).unwrap();
    assert_eq!(discards, Discards::default());
    let chunk = chunk.unwrap();
    spool.consume(&chunk).unwrap();
    let (next, discards) = spool.read(Signal::Traces, usize::MAX).unwrap();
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
        spool.append(Signal::Traces, b"one", 1).unwrap();
        spool.append(Signal::Traces, b"two", 1).unwrap();
        drop(spool);

        let path = dir.files(Signal::Traces).remove(0);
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
        spool.append(Signal::Traces, record.as_bytes(), 1).unwrap();
    }
    drop(spool);

    // Flip the first payload byte of the second record.
    let path = dir.files(Signal::Traces).remove(0);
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
    spool.append(Signal::Traces, b"aaaa", 1).unwrap();
    spool.append(Signal::Traces, b"bbbb", 1).unwrap();
    drop(spool);

    // Turn the second record's item count into u32::MAX; its CRC no
    // longer matches.
    let path = dir.files(Signal::Traces).remove(0);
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
        spool.append(Signal::Traces, &large, 3).unwrap();
        spool.append(Signal::Traces, b"small", 1).unwrap();
        drop(spool);

        let path = dir.files(Signal::Traces).remove(0);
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

#[cfg(unix)]
#[test]
fn recovery_never_overwrites_a_skipped_segment() {
    let dir = TestDir::new("recovery-destination");
    let mut spool = Spool::open(dir.config()).unwrap();
    spool.append(Signal::Traces, b"active", 1).unwrap();
    drop(spool);

    let active = dir.files(Signal::Traces).remove(0);
    let closed = active.with_extension(CLOSED);
    fs::write(&closed, b"leave alone").unwrap();
    set_mode(&closed, 0o644);

    let mut spool = Spool::open(dir.config()).unwrap();
    // The exposed closed segment, and the active one that cannot be
    // closed onto it.
    assert_eq!(spool.skipped_segments(), 2);
    assert_eq!(fs::read(&closed).unwrap(), b"leave alone");
    assert_eq!(&fs::read(&active).unwrap()[HEADER_LEN..], b"active");
    spool.append(Signal::Traces, b"new", 1).unwrap();
    assert_eq!(
        spool
            .read(Signal::Traces, usize::MAX)
            .unwrap()
            .0
            .unwrap()
            .body,
        b"new"
    );
}

#[test]
fn a_segment_whose_seq_is_taken_is_kept_and_skipped() {
    let dir = TestDir::new("duplicate-seq");
    let mut spool = Spool::open(dir.config()).unwrap();
    spool.append(Signal::Traces, b"closed", 1).unwrap();
    spool.read(Signal::Traces, usize::MAX).unwrap(); // close the segment without consuming it
    drop(spool);
    let closed = dir.files(Signal::Traces).remove(0);
    let active = closed.with_extension(ACTIVE);
    fs::copy(&closed, &active).unwrap();

    let mut spool = Spool::open(dir.config()).unwrap();
    assert_eq!(spool.skipped_segments(), 1);
    assert_eq!(dir.files(Signal::Traces), [closed, active]);
    let chunk = spool.read(Signal::Traces, usize::MAX).unwrap().0.unwrap();
    assert_eq!(chunk.body, b"closed");
    spool.consume(&chunk).unwrap();
    assert!(!spool.has_data(Signal::Traces));
}

#[test]
fn vanished_segment_is_dropped_from_index() {
    let dir = TestDir::new("vanished");
    let mut spool = Spool::open(dir.config()).unwrap();
    spool.append(Signal::Traces, b"gone", 1).unwrap();
    spool.append(Signal::Logs, b"kept", 1).unwrap();

    let traces = spool.read(Signal::Traces, usize::MAX).unwrap().0.unwrap();
    fs::remove_file(&dir.files(Signal::Traces)[0]).unwrap();

    // Its unsent item counts as lost.
    let discards = Discards {
        corrupt: 1,
        ..Discards::default()
    };
    assert_eq!(
        spool.read(Signal::Traces, usize::MAX).unwrap(),
        (None, discards)
    );
    assert!(!spool.has_data(Signal::Traces));
    assert_eq!(spool.bytes, framed(4));
    let logs = spool.read(Signal::Logs, usize::MAX).unwrap().0.unwrap();
    assert!(logs.seq > traces.seq);
    assert_eq!(logs.body, b"kept");
}

#[test]
fn open_skips_foreign_files_and_deletes_empty_segments() {
    let dir = TestDir::new("foreign");
    drop(Spool::open(dir.config()).unwrap());
    let traces = dir.0.join(Signal::Traces.directory_name());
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
    spool.append(Signal::Traces, b"x", 1).unwrap();
    assert_eq!(
        spool
            .read(Signal::Traces, usize::MAX)
            .unwrap()
            .0
            .unwrap()
            .seq,
        8
    );
}
