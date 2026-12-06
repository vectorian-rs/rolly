//! Opt-in disk spool for batches the collector could not take.
//!
//! Disk I/O runs on Tokio's blocking pool. Any I/O error turns the spool off
//! with one warning; the exporter then works as if no disk was configured.
//! Data deleted to stay within the size or age limit counts as dropped.

use std::io;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use bytes::Bytes;
use rolly::spool::{Chunk, Discards, Spool, SpoolConfig};

use crate::buffer::lock;

/// Replay merges consecutive spooled batches of one signal into requests of
/// up to this size.
const REPLAY_BYTES: usize = 1024 * 1024;

pub(crate) struct Spooler {
    /// `None` once an I/O error has turned the spool off.
    spool: Mutex<Option<Spool>>,
    /// The spool is on and holds data to replay.
    has_data: AtomicBool,
    warned: [AtomicBool; 3],
}

impl Spooler {
    pub(crate) async fn open(config: SpoolConfig) -> Option<Arc<Self>> {
        match tokio::task::spawn_blocking(move || Spool::open(config)).await {
            Ok(Ok(spool)) => Some(Arc::new(Self {
                has_data: AtomicBool::new(!spool.is_empty()),
                spool: Mutex::new(Some(spool)),
                warned: Default::default(),
            })),
            Ok(Err(error)) => {
                eprintln!("rolly-tokio: disk buffer disabled: {error}");
                None
            }
            Err(_) => None,
        }
    }

    pub(crate) fn has_data(&self) -> bool {
        self.has_data.load(Ordering::Relaxed)
    }

    /// Append one batch. Returns false if the spool is off.
    pub(crate) async fn append(self: &Arc<Self>, signal: usize, body: Bytes) -> bool {
        self.blocking(move |spool| Ok(((), spool.append(signal, &body)?)))
            .await
            .is_some()
    }

    /// The oldest spooled batches within the age limit, if any.
    pub(crate) async fn read(self: &Arc<Self>) -> Option<Chunk> {
        self.blocking(|spool| spool.read(REPLAY_BYTES))
            .await
            .flatten()
    }

    /// Mark a chunk from [`Spooler::read`] as sent.
    pub(crate) async fn consume(self: &Arc<Self>, chunk: Chunk) {
        self.blocking(move |spool| Ok((spool.consume(&chunk)?, Discards::default())))
            .await;
    }

    /// Run a spool operation on the blocking pool. Returns `None` if the
    /// spool is off or the operation failed, which turns it off.
    async fn blocking<T: Send + 'static>(
        self: &Arc<Self>,
        op: impl FnOnce(&mut Spool) -> io::Result<(T, Discards)> + Send + 'static,
    ) -> Option<T> {
        let spooler = self.clone();
        tokio::task::spawn_blocking(move || {
            let mut guard = lock(&spooler.spool);
            let spool = guard.as_mut()?;
            let result = op(spool);
            let has_data = result.is_ok() && !spool.is_empty();
            spooler.has_data.store(has_data, Ordering::Relaxed);
            match result {
                Ok((value, discards)) => {
                    drop(guard);
                    spooler.report(discards);
                    Some(value)
                }
                Err(error) => {
                    *guard = None;
                    eprintln!(
                        "rolly-tokio: disk buffer disabled after an I/O error: {}",
                        error.kind()
                    );
                    None
                }
            }
        })
        .await
        .ok()
        .flatten()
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
