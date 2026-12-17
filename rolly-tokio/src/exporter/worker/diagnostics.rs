//! Worker-side warnings and recovery reports. Producers only set drop bits.

use std::sync::atomic::Ordering;
use std::time::Duration;

use tokio::time::Instant;

use crate::exporter::shared::Drops;
use crate::exporter::stats::HealthChange;

use super::{Attempt, AttemptKind, Worker, SIGNALS};

/// Failed exports are warned about at once for each endpoint, then at most
/// once per [`FAILURE_LOG_INTERVAL`], with the number not reported between.
/// An outage would otherwise print one warning per batch.
#[derive(Default)]
pub(super) struct FailureLog {
    last: [Option<Instant>; SIGNALS.len()],
    suppressed: [u64; SIGNALS.len()],
}

const FAILURE_LOG_INTERVAL: Duration = Duration::from_secs(60);

impl FailureLog {
    /// Whether to warn about a failure now; if so, how many earlier failures
    /// were not reported.
    pub(super) fn allow(&mut self, endpoint: usize, now: Instant) -> Option<u64> {
        let recent = self.last[endpoint]
            .is_some_and(|last| now.saturating_duration_since(last) < FAILURE_LOG_INTERVAL);
        if recent {
            self.suppressed[endpoint] += 1;
            return None;
        }
        self.last[endpoint] = Some(now);
        Some(std::mem::take(&mut self.suppressed[endpoint]))
    }

    /// The endpoint answered again: report its next failure at once.
    /// Returns the failures not reported so far.
    pub(super) fn reset(&mut self, endpoint: usize) -> u64 {
        self.last[endpoint] = None;
        std::mem::take(&mut self.suppressed[endpoint])
    }

    pub(super) fn report(
        &mut self,
        endpoint: usize,
        change: Option<HealthChange>,
        attempt: Option<&Attempt>,
        now: Instant,
    ) {
        let signal = SIGNALS[endpoint].directory_name();
        match change {
            Some(HealthChange::Down) => tracing::warn!(target: crate::DIAGNOSTICS,
                signal, "Collector endpoint is down"),
            Some(HealthChange::Back(duration)) => {
                let not_reported = self.reset(endpoint);
                tracing::info!(target: crate::DIAGNOSTICS,
                    signal, outage_seconds = duration.as_secs_f64(), failures_not_reported = not_reported,
                    "Collector endpoint is back");
            }
            None => {}
        }
        if let Some(attempt) = attempt.filter(|a| a.outcome.needs_diagnostic()) {
            if let Some(not_reported) = self.allow(endpoint, now) {
                // Outcome's Display omits request URLs and untrusted collector text.
                let (outcome, kept_on_disk) = (&attempt.outcome, attempt.kept_on_disk);
                match attempt.kind {
                    AttemptKind::Export => tracing::warn!(target: crate::DIAGNOSTICS,
                        signal, outcome = %outcome, kept_on_disk, not_reported,
                        "Collector export did not complete cleanly"),
                    AttemptKind::Replay { retrying_smaller } => {
                        tracing::warn!(target: crate::DIAGNOSTICS,
                        signal, outcome = %outcome, retrying_smaller, kept_on_disk, not_reported,
                        "Collector replay did not complete cleanly")
                    }
                }
            }
        }
    }

    pub(super) fn report_suppressed(&mut self) {
        for (endpoint, signal) in SIGNALS.iter().enumerate() {
            let not_reported = self.reset(endpoint);
            if not_reported > 0 {
                tracing::warn!(target: crate::DIAGNOSTICS, signal = signal.directory_name(),
                    not_reported, "Collector exports failed since the last warning");
            }
        }
    }
}

impl Worker {
    /// Warn once about each reason producers have dropped telemetry for.
    /// Producers only set a bit: writing a warning could block them.
    pub(super) fn warn_about_drops(&mut self) {
        let new = self.shared.drops.load(Ordering::Relaxed) & !self.warned;
        self.warned |= new;
        for (bit, message) in Drops::MESSAGES {
            if new & bit != 0 {
                tracing::warn!(target: crate::DIAGNOSTICS, "{message} (counted by telemetry_dropped_total)");
            }
        }
    }
}
