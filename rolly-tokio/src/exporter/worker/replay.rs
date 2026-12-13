//! Per-endpoint spool replay: pacing, live hold-back, splitting and acknowledgment.

use super::{Attempt, AttemptKind, Collector, Report, Uploader, SIGNALS};
use crate::{delivery::Verdict, spooler::Spooler};
use bytes::Bytes;
use std::{sync::Arc, time::Duration};
use tokio::{
    task::{Id, JoinSet},
    time::Instant,
};

pub(super) struct DiskReplay {
    pub(super) spool: Arc<Spooler>,
    endpoints: [Endpoint; SIGNALS.len()],
    /// Most body bytes one replay request merges, within the request limit.
    max_replay: usize,
}

/// Replay state of one signal's endpoint.
#[derive(Clone, Copy)]
struct Endpoint {
    /// The job replaying its spooled data, if one is running. Replay jobs do
    /// not count against `concurrency`.
    replay: Option<Id>,
    /// The most body bytes one replay request merges. Halved each time the
    /// endpoint rejects a merged request as invalid or too large; reset once
    /// the signal's spool is empty.
    replay_limit: usize,
    /// Set while replay waits: the endpoint looks unavailable, or failed the
    /// last replay.
    probe: Option<Probe>,
}

impl Endpoint {
    /// Wait before the next replay, and at least until `retry_at`. A failed
    /// replay doubles the wait; uploads that fail in the same outage do not.
    fn back_off(&mut self, retry_at: Option<Instant>, replayed: bool, hold_back: bool) {
        let now = Instant::now();
        let retry_at = retry_at.unwrap_or(now);
        self.probe = Some(match self.probe {
            Some(current) if !replayed => Probe {
                at: current.at.max(retry_at),
                hold_back,
                ..current
            },
            // Start probing, or a replay failed: wait longer.
            current => {
                let delay = current.map_or(PROBE_MIN, |p| (p.delay * 2).min(PROBE_MAX));
                Probe {
                    at: (now + delay).max(retry_at),
                    delay,
                    hold_back,
                }
            }
        });
    }
}

impl Endpoint {
    fn new(replay_limit: usize) -> Self {
        Self {
            replay: None,
            replay_limit,
            probe: None,
        }
    }
}

#[derive(Clone, Copy)]
struct Probe {
    /// When to replay next.
    at: Instant,
    delay: Duration,
    /// The endpoint looks unavailable: new batches go to disk untried.
    /// Otherwise only replay waits.
    hold_back: bool,
}

/// Replay merges consecutive spooled batches of one signal into requests of
/// up to this size, or the request limit if that is smaller.
const REPLAY_BYTES: usize = 1024 * 1024;
const PROBE_MIN: Duration = Duration::from_secs(1);
const PROBE_MAX: Duration = Duration::from_secs(30);

impl DiskReplay {
    pub(super) fn new(spool: Arc<Spooler>, max_request: usize) -> Self {
        let max_replay = REPLAY_BYTES.min(max_request);
        Self {
            spool,
            endpoints: [Endpoint::new(max_replay); SIGNALS.len()],
            max_replay,
        }
    }

    pub(super) fn active(&self) -> usize {
        self.endpoints.iter().filter(|e| e.replay.is_some()).count()
    }

    pub(super) fn holds_back(&self, endpoint: usize) -> bool {
        self.endpoints[endpoint].probe.is_some_and(|p| p.hold_back)
    }

    /// Start replaying spooled data of each signal where it is due: right
    /// away while its endpoint is up, at the probe time after a failure.
    /// Returns the earliest probe time still ahead.
    pub(super) fn start_due(
        &mut self,
        uploader: &Uploader,
        jobs: &mut JoinSet<Report>,
    ) -> Option<Instant> {
        let now = Instant::now();
        let mut next_probe: Option<Instant> = None;
        for (signal, endpoint) in self.endpoints.iter_mut().enumerate() {
            // Data of signals this exporter does not send stays on disk.
            if endpoint.replay.is_some()
                || uploader.urls[signal].is_none()
                || !self.spool.has_data(signal)
            {
                continue;
            }
            match endpoint.probe {
                Some(probe) if now < probe.at => {
                    next_probe = Some(next_probe.map_or(probe.at, |at| at.min(probe.at)));
                }
                _ => {
                    let job = replay(
                        self.spool.clone(),
                        uploader.clone(),
                        signal,
                        endpoint.replay_limit,
                    );
                    endpoint.replay = Some(jobs.spawn(job).id());
                }
            }
        }
        next_probe
    }

    /// Update the replay state with what the job `id` learned, if it did not
    /// panic.
    pub(super) fn finished(&mut self, id: Id, report: Option<Report>) {
        let replayed = self.endpoints.iter().position(|e| e.replay == Some(id));
        if let Some(signal) = replayed {
            self.endpoints[signal].replay = None;
        }
        if let Some(report) = report {
            let endpoint = &mut self.endpoints[report.signal];
            if let Some(limit) = report.replay_limit {
                endpoint.replay_limit = limit;
            }
            match report.collector {
                Collector::Answered if replayed.is_some() => endpoint.probe = None,
                // A live answer ends an outage, not a replay's own backoff.
                Collector::Answered => endpoint.probe = endpoint.probe.filter(|p| !p.hold_back),
                Collector::Down(retry_at) => endpoint.back_off(retry_at, replayed.is_some(), true),
                Collector::Failed(retry_at) => endpoint.back_off(retry_at, true, false),
                Collector::Unknown => {}
            }
        }
        // Without spooled data there is nothing to probe with or split.
        for (signal, endpoint) in self.endpoints.iter_mut().enumerate() {
            if !self.spool.has_data(signal) {
                endpoint.probe = None;
                endpoint.replay_limit = self.max_replay;
            }
        }
    }
}

/// Replay the oldest records of one signal, merged up to `max_bytes`. A
/// merged request that is refused as invalid or too large, or gets no
/// answer, is retried in halves, so only a batch rejected on its own is
/// deleted. Other failures keep the data on disk.
async fn replay(
    spool: Arc<Spooler>,
    uploader: Uploader,
    signal: usize,
    max_bytes: usize,
) -> Report {
    let Some(mut chunk) = spool.read(signal, max_bytes).await else {
        return Report::new(signal, Collector::Unknown);
    };
    let len = chunk.body.len();
    let body = Bytes::from(std::mem::take(&mut chunk.body));
    let (outcome, retry_at) = uploader.upload(signal, body).await;
    let verdict = outcome.verdict();
    let split = chunk.records > 1 && matches!(verdict, Verdict::Refused | Verdict::Unanswered);
    let settled = !split && matches!(verdict, Verdict::Taken | Verdict::Refused);
    if settled {
        spool.consume(chunk).await;
    }
    let collector = match verdict {
        Verdict::Taken | Verdict::Refused => Collector::Answered,
        Verdict::Unanswered | Verdict::Down => Collector::Down(retry_at),
        Verdict::Failed => Collector::Failed(retry_at),
    };
    Report {
        signal,
        collector,
        replay_limit: split.then_some(len / 2),
        attempt: Some(Attempt {
            outcome,
            kept_on_disk: !settled,
            kind: AttemptKind::Replay {
                retrying_smaller: split,
            },
        }),
    }
}
