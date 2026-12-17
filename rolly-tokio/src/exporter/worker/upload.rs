//! Live upload jobs and the handoff of failed or held-back batches to the spool.

use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use rolly::Compression;
use tokio::time::Instant;

use crate::buffer::Reservation;
use crate::delivery::{self, Outcome, Verdict};
use crate::exporter::shared::SnapshotHold;
use crate::exporter::METRICS;
use crate::spooler::Spill;

use super::{Attempt, AttemptKind, Collector, Report, Worker, SIGNALS, SNAPSHOT};

/// Sends request bodies to the configured endpoints.
#[derive(Clone)]
pub(super) struct Uploader {
    pub(super) client: reqwest::Client,
    pub(super) urls: Arc<[Option<String>; SIGNALS.len()]>,
    pub(super) compression: Compression,
    pub(super) timeout: Duration,
}

impl Uploader {
    /// Send `body` to the endpoint of `signal`, which must be configured.
    pub(super) async fn upload(&self, signal: usize, body: Bytes) -> (Outcome, Option<Instant>) {
        let url = self.urls[signal].as_deref().unwrap();
        delivery::upload(&self.client, url, body, self.compression, self.timeout).await
    }
}

impl Worker {
    /// Keep the batch reservation or snapshot hold alive until the job ends.
    pub(super) fn spawn_upload(
        &mut self,
        signal: usize,
        body: Bytes,
        payloads: usize,
        reservation: Option<Reservation>,
        snapshot: Option<SnapshotHold>,
    ) {
        // Snapshots share the metrics endpoint but are never spooled: the
        // next one supersedes them.
        let endpoint = signal.min(METRICS);
        let disk = self.disk.as_ref().filter(|_| signal != SNAPSHOT);

        let mut pending = crate::loss::PendingLoss(payloads as u64);
        if let Some(disk) = disk.filter(|disk| disk.holds_back(endpoint)) {
            // The endpoint looks unavailable: spool without trying it.
            let spool = disk.spool.clone();
            self.jobs.spawn(async move {
                let _reservation = reservation;
                pending.disarm(); // The spool owns drop accounting from here.
                spool.append(signal, body, payloads, Spill::HeldBack).await;
                Report::new(signal, Collector::Unknown)
            });
            return;
        }

        let spool = disk.map(|disk| disk.spool.clone());
        let uploader = self.uploader.clone();
        self.jobs.spawn(async move {
            // Budgets are released when the job ends, even on panic.
            let _held: (Option<Reservation>, Option<SnapshotHold>) = (reservation, snapshot);
            let (outcome, retry_at) = uploader.upload(endpoint, body.clone()).await;
            pending.disarm(); // Completed uploads are reported, even on failure.
            let verdict = outcome.verdict();
            let kept = match spool {
                Some(spool) if verdict.spillable() => {
                    spool
                        .append(signal, body, payloads, Spill::UploadFailed)
                        .await
                }
                _ => false,
            };
            let collector = match verdict {
                Verdict::Taken | Verdict::Refused => Collector::Answered,
                Verdict::Unanswered | Verdict::Down => Collector::Down(retry_at),
                // Not retried and not spooled, per the delivery rules.
                Verdict::Failed => Collector::Unknown,
            };
            Report {
                attempt: Some(Attempt {
                    outcome,
                    kept_on_disk: kept,
                    kind: AttemptKind::Export,
                }),
                ..Report::new(endpoint, collector)
            }
        });
    }
}
