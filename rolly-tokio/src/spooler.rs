//! Opt-in disk spool for batches the collector could not take.
//!
//! Disk I/O runs on Tokio's blocking pool, each operation bounded by the
//! export deadline. An I/O error or a stuck disk turns the spool off with one
//! warning; the exporter then works as if no disk was configured. Data
//! deleted to stay within the size or age limit counts as dropped.

use std::io;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use bytes::Bytes;
use rolly::spool::{Chunk, Discards, Spool, SpoolConfig};
use tokio::task::spawn_blocking;
use tokio::time::timeout;

use crate::buffer::lock;

/// Why a batch goes to the spool.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Spill {
    /// Its upload failed. Losing it now is a failed delivery, not a drop.
    UploadFailed,
    /// Held back from an unavailable endpoint and never sent. Losing it is a
    /// drop.
    HeldBack,
}

pub(crate) struct Spooler {
    /// `None` once an I/O error has turned the spool off.
    spool: Mutex<Option<Spool>>,
    /// Cleared when an I/O error or a stuck disk turns the spool off.
    on: AtomicBool,
    /// Per signal: the spool holds data to replay.
    has_data: [AtomicBool; 3],
    /// Longest wait for one disk operation.
    timeout: Duration,
    warned: [AtomicBool; 3],
    warned_oversized: AtomicBool,
}

impl Spooler {
    pub(crate) async fn open(config: SpoolConfig, limit: Duration) -> Option<Arc<Self>> {
        match timeout(limit, spawn_blocking(move || Spool::open(config))).await {
            Ok(Ok(Ok(spool))) => {
                let skipped = spool.skipped_segments();
                if skipped > 0 {
                    eprintln!(
                        "rolly-tokio: disk buffer: ignoring {skipped} segment file(s) that are not \
                         regular files owned by this user with mode 0600, or whose sequence number \
                         another segment file already uses; fix or rename them and restart to \
                         replay them"
                    );
                }
                Some(Arc::new(Self {
                    has_data: std::array::from_fn(|signal| AtomicBool::new(spool.has_data(signal))),
                    spool: Mutex::new(Some(spool)),
                    on: AtomicBool::new(true),
                    timeout: limit,
                    warned: Default::default(),
                    warned_oversized: AtomicBool::new(false),
                }))
            }
            Ok(Ok(Err(error))) => {
                eprintln!("rolly-tokio: disk buffer disabled: {error}");
                None
            }
            Ok(Err(_)) => None,
            Err(_) => {
                eprintln!("rolly-tokio: disk buffer disabled: opening it timed out");
                None
            }
        }
    }

    /// Whether the spool is on and holds data of `signal` to replay.
    pub(crate) fn has_data(&self, signal: usize) -> bool {
        self.on.load(Ordering::Relaxed) && self.has_data[signal].load(Ordering::Relaxed)
    }

    /// Append one batch of `payloads` payloads whose upload failed, or was
    /// not tried. Returns whether it was stored.
    ///
    /// A batch larger than the spool's `max_bytes` counts as dropped, once
    /// per payload. So does a failed write of a batch that was never sent;
    /// after a failed upload, a failed write is a failed delivery instead.
    pub(crate) async fn append(
        self: &Arc<Self>,
        signal: usize,
        body: Bytes,
        payloads: usize,
        spill: Spill,
    ) -> bool {
        let items = u32::try_from(payloads).unwrap_or(u32::MAX);
        let oversized = self
            .blocking(move |spool| {
                let mut discards = spool.append(signal, &body, items)?;
                // Count the incoming batch below, not in the blocking task,
                // which may still finish after a timeout.
                Ok((std::mem::take(&mut discards.oversized) > 0, discards))
            })
            .await;
        match oversized {
            Some(false) => return true,
            Some(true) => {
                if !self.warned_oversized.swap(true, Ordering::Relaxed) {
                    eprintln!(
                        "rolly-tokio: a batch is larger than the disk buffer's max_bytes; \
                         dropping it (counted by telemetry_dropped_total)"
                    );
                }
            }
            // The write failed or the spool is off.
            None if spill == Spill::UploadFailed => return false,
            None => {}
        }
        rolly::add_dropped_total(payloads as u64);
        false
    }

    /// The oldest spooled batches of `signal` within the age limit, merged
    /// up to `max_bytes` (zero: exactly one), if any.
    pub(crate) async fn read(self: &Arc<Self>, signal: usize, max_bytes: usize) -> Option<Chunk> {
        self.blocking(move |spool| spool.read(signal, max_bytes))
            .await
            .flatten()
    }

    /// Mark a chunk from [`Spooler::read`] as sent.
    pub(crate) async fn consume(self: &Arc<Self>, chunk: Chunk) {
        self.blocking(move |spool| Ok((spool.consume(&chunk)?, Discards::default())))
            .await;
    }

    /// Run a spool operation on the blocking pool. Returns `None` if the
    /// spool is off or the operation failed or timed out, which turns it off.
    async fn blocking<T: Send + 'static>(
        self: &Arc<Self>,
        op: impl FnOnce(&mut Spool) -> io::Result<(T, Discards)> + Send + 'static,
    ) -> Option<T> {
        if !self.on.load(Ordering::Relaxed) {
            return None;
        }
        let spooler = self.clone();
        let task = spawn_blocking(move || {
            let mut guard = lock(&spooler.spool);
            let spool = guard.as_mut()?;
            match op(spool) {
                Ok((value, discards)) => {
                    for (signal, flag) in spooler.has_data.iter().enumerate() {
                        flag.store(spool.has_data(signal), Ordering::Relaxed);
                    }
                    drop(guard);
                    spooler.report(discards);
                    Some(value)
                }
                Err(error) => {
                    // Release the directory; the next start recovers the files.
                    *guard = None;
                    spooler.turn_off(&format!("an I/O error: {}", error.kind()));
                    None
                }
            }
        });
        match timeout(self.timeout, task).await {
            Ok(result) => result.ok().flatten(),
            Err(_) => {
                self.turn_off("a disk operation timed out");
                None
            }
        }
    }

    fn turn_off(&self, reason: &str) {
        if self.on.swap(false, Ordering::Relaxed) {
            eprintln!("rolly-tokio: disk buffer disabled after {reason}");
        }
    }

    fn report(&self, discards: Discards) {
        let reasons = [
            (
                discards.full,
                "disk buffer full; deleting the oldest spooled telemetry",
            ),
            (
                discards.expired,
                "deleting spooled telemetry older than the disk buffer's max age",
            ),
            (
                discards.corrupt,
                "skipping a corrupt or incomplete disk buffer segment",
            ),
        ];
        for ((count, message), warned) in reasons.into_iter().zip(&self.warned) {
            if count == 0 {
                continue;
            }
            if !warned.swap(true, Ordering::Relaxed) {
                eprintln!("rolly-tokio: {message} (counted by telemetry_dropped_total)");
            }
            rolly::add_dropped_total(count);
        }
    }
}
