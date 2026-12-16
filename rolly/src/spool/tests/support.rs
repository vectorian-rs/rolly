use std::ffi::OsStr;
use std::fs;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::spool::{Discards, Signal, Spool, SpoolConfig, HEADER_LEN, SIGNALS};

/// A unique scratch directory, removed on drop (also when a test fails).
pub(super) struct TestDir(pub(super) PathBuf);

impl TestDir {
    pub(super) fn new(test: &str) -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let name = format!("rolly-spool-{}-{test}-{nanos}", std::process::id());
        Self(std::env::temp_dir().canonicalize().unwrap().join(name))
    }

    pub(super) fn config(&self) -> SpoolConfig {
        SpoolConfig::new(self.0.clone())
    }

    /// Files in one signal directory, oldest first.
    pub(super) fn files(&self, signal: Signal) -> Vec<PathBuf> {
        let mut files: Vec<PathBuf> = fs::read_dir(self.0.join(signal.directory_name()))
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .collect();
        files.sort();
        files
    }

    /// Sum of all segment file sizes on disk.
    pub(super) fn disk_bytes(&self) -> u64 {
        SIGNALS
            .into_iter()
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
pub(super) fn drain(spool: &mut Spool) -> Vec<(Signal, Vec<u8>)> {
    let mut out = Vec::new();
    for signal in SIGNALS {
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
pub(super) fn framed(len: usize) -> u64 {
    (HEADER_LEN + len) as u64
}

pub(super) fn body(records: &[&str]) -> Vec<u8> {
    records.concat().into_bytes()
}

pub(super) fn has_ext(path: &Path, ext: &str) -> bool {
    path.extension() == Some(OsStr::new(ext))
}

#[cfg(unix)]
pub(super) fn set_mode(path: &Path, mode: u32) {
    fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
}
