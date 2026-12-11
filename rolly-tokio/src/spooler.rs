//! Opt-in disk spool for batches the collector could not take.
//!
//! Disk I/O runs on Tokio's blocking pool, one operation at a time, each
//! bounded by the export deadline from when it starts. An I/O error or a
//! stuck disk turns the spool off with one warning; the exporter then works
//! as if no disk was configured. Data deleted to stay within the size or age
//! limit counts as dropped.

use std::io;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use bytes::Bytes;
use rolly::spool::{Chunk, Discards, Spool, SpoolConfig};
use tokio::sync::Semaphore;
use tokio::task::spawn_blocking;
use tokio::time::timeout;

use crate::buffer::lock;
use crate::exporter::SIGNALS;

/// Why a batch goes to the spool.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Spill {
    /// Its upload failed. Losing it now is a failed delivery, not a drop.
    UploadFailed,
    /// Held back from an unavailable endpoint and never sent. Losing it is a
    /// drop.
    HeldBack,
}

/// Counts payloads if their job is cancelled before ownership is transferred.
pub(crate) struct PendingLoss(pub(crate) u64);

impl PendingLoss {
    pub(crate) fn disarm(&mut self) {
        self.0 = 0;
    }
}

impl Drop for PendingLoss {
    fn drop(&mut self) {
        if self.0 != 0 {
            rolly::__private::add_dropped_total(self.0);
        }
    }
}

pub(crate) struct Spooler {
    /// `None` once an I/O error has turned the spool off.
    spool: Mutex<Option<Spool>>,
    /// Cleared when an I/O error or a stuck disk turns the spool off.
    on: AtomicBool,
    /// One permit, so disk operations run one at a time and each one's
    /// deadline starts when it gets the disk. Closed when the spool turns
    /// off, which fails operations still waiting.
    turn: Arc<Semaphore>,
    /// Per signal: the spool holds data to replay.
    has_data: [AtomicBool; SIGNALS.len()],
    /// Longest time one disk operation may take.
    timeout: Duration,
    /// Per discard reason in [`Spooler::report`]: already warned about.
    warned: [AtomicBool; 4],
}

impl Spooler {
    pub(crate) async fn open(config: SpoolConfig, limit: Duration) -> Option<Arc<Self>> {
        let spool = match timeout(limit, spawn_blocking(move || Spool::open(config))).await {
            Ok(Ok(Ok(spool))) => spool,
            Ok(Ok(Err(error))) => {
                tracing::warn!(target: crate::DIAGNOSTICS, error_kind = ?error.kind(),
                    "Disk buffer disabled: could not open spool");
                return None;
            }
            Ok(Err(error)) => {
                tracing::warn!(target: crate::DIAGNOSTICS, cancelled = error.is_cancelled(),
                    "Disk buffer disabled: spool open task failed");
                return None;
            }
            Err(_) => {
                tracing::warn!(target: crate::DIAGNOSTICS, "Disk buffer disabled: spool open timed out");
                return None;
            }
        };
        let skipped = spool.skipped_segments();
        if skipped > 0 {
            tracing::warn!(target: crate::DIAGNOSTICS, skipped_segments = skipped,
                "Ignoring unsafe or duplicate spool segments; fix or rename them and restart to replay them"
            );
        }
        Some(Arc::new(Self {
            has_data: std::array::from_fn(|signal| {
                AtomicBool::new(spool.has_data(SIGNALS[signal]))
            }),
            spool: Mutex::new(Some(spool)),
            on: AtomicBool::new(true),
            turn: Arc::new(Semaphore::new(1)),
            timeout: limit,
            warned: Default::default(),
        }))
    }

    /// Whether the spool is on and holds data of `signal` to replay.
    pub(crate) fn has_data(&self, signal: usize) -> bool {
        self.on.load(Ordering::Relaxed) && self.has_data[signal].load(Ordering::Relaxed)
    }

    /// Append one batch of `payloads` payloads whose upload failed, or was
    /// not tried. Returns whether it was stored.
    ///
    /// A batch larger than the spool's `max_bytes` counts as dropped, once
    /// per payload. So does a batch that was never sent and cannot be
    /// written; after a failed upload, a failed write is a failed delivery
    /// instead. A write that outlasts its deadline counts once it ends.
    pub(crate) async fn append(
        self: &Arc<Self>,
        signal: usize,
        body: Bytes,
        payloads: usize,
        spill: Spill,
    ) -> bool {
        // Resolve the slot here, not under the spool lock on the blocking pool.
        let signal = SIGNALS[signal];
        let items = u32::try_from(payloads).unwrap_or(u32::MAX);
        let lost = match spill {
            Spill::HeldBack => payloads as u64,
            Spill::UploadFailed => 0,
        };
        self.blocking(lost, move |spool| {
            let discards = spool.append(signal, &body, items)?;
            Ok((discards.oversized == 0, discards))
        })
        .await
        .unwrap_or(false)
    }

    /// The oldest spooled batches of `signal` within the age limit, merged
    /// up to `max_bytes` (zero: exactly one), if any.
    pub(crate) async fn read(self: &Arc<Self>, signal: usize, max_bytes: usize) -> Option<Chunk> {
        let signal = SIGNALS[signal];
        self.blocking(0, move |spool| spool.read(signal, max_bytes))
            .await
            .flatten()
    }

    /// Mark a chunk from [`Spooler::read`] as sent.
    pub(crate) async fn consume(self: &Arc<Self>, chunk: Chunk) {
        self.blocking(0, move |spool| {
            Ok((spool.consume(&chunk)?, Discards::default()))
        })
        .await;
    }

    /// Run a spool operation on the blocking pool once the disk is free.
    /// Returns `None` if the spool is off, or the operation failed or timed
    /// out, which turns it off. `lost` payloads count as dropped unless the
    /// operation succeeds, including when it finishes after its deadline.
    async fn blocking<T: Send + 'static>(
        self: &Arc<Self>,
        lost: u64,
        op: impl FnOnce(&mut Spool) -> io::Result<(T, Discards)> + Send + 'static,
    ) -> Option<T> {
        let mut pending = PendingLoss(lost);
        let Ok(permit) = self.turn.clone().acquire_owned().await else {
            return None;
        };
        // Move the loss guard with the I/O: a timed-out caller no longer
        // owns it, and an operation cancelled before it starts still counts.
        let spooler = self.clone();
        let task = spawn_blocking(move || {
            let _permit = permit;
            let value = spooler.run(op);
            if value.is_some() {
                pending.disarm();
            }
            value
        });
        match timeout(self.timeout, task).await {
            Ok(Ok(value)) => value,
            Ok(Err(_)) => None,
            Err(_) => {
                self.turn_off("disk operation timed out", None);
                None
            }
        }
    }

    /// Run `op` on the spool, if it is still open. An I/O error closes the
    /// spool and turns it off.
    fn run<T>(&self, op: impl FnOnce(&mut Spool) -> io::Result<(T, Discards)>) -> Option<T> {
        let mut guard = lock(&self.spool);
        let spool = guard.as_mut()?;
        match op(spool) {
            Ok((value, discards)) => {
                for (signal, flag) in self.has_data.iter().enumerate() {
                    flag.store(spool.has_data(SIGNALS[signal]), Ordering::Relaxed);
                }
                drop(guard);
                self.report(discards);
                Some(value)
            }
            Err(error) => {
                // Release the directory; the next start recovers the files.
                *guard = None;
                drop(guard);
                self.turn_off("disk I/O error", Some(error.kind()));
                None
            }
        }
    }

    fn turn_off(&self, reason: &'static str, error_kind: Option<io::ErrorKind>) {
        self.turn.close();
        if self.on.swap(false, Ordering::Relaxed) {
            tracing::warn!(target: crate::DIAGNOSTICS, reason, ?error_kind, "Disk buffer disabled");
        }
    }

    fn report(&self, discards: Discards) {
        let reasons = [
            (
                discards.full,
                "disk buffer full; deleting the oldest spooled telemetry",
            ),
            (
                discards.oversized,
                "a batch is larger than the disk buffer's max_bytes; dropping it",
            ),
            (
                discards.expired,
                "deleting spooled telemetry older than the disk buffer's max age",
            ),
            (
                discards.corrupt,
                "skipping corrupt, incomplete or missing disk buffer data",
            ),
        ];
        for ((count, message), warned) in reasons.into_iter().zip(&self.warned) {
            if count == 0 {
                continue;
            }
            if !warned.swap(true, Ordering::Relaxed) {
                tracing::warn!(target: crate::DIAGNOSTICS, dropped_payloads = count,
                    "{message} (counted by telemetry_dropped_total)");
            }
            rolly::__private::add_dropped_total(count);
        }
    }
}

#[cfg(test)]
mod tests;
