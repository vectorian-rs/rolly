//! Coordinate periodic tasks, final metrics collection and bounded exporter shutdown.

use std::sync::Arc;

use tokio::runtime::Handle;
use tokio::time::{timeout_at, Instant};

use crate::metrics_export::MetricsFlushState;
use crate::TokioExporter;

/// Guard for pending telemetry and its background tasks.
///
/// Call [`TelemetryGuard::shutdown`] while the exporter's runtime is still
/// running to wait for pending export attempts. Inside Tokio, dropping the
/// guard only schedules a best-effort drain; runtime teardown can cancel it.
/// Outside Tokio, the guard waits up to the configured shutdown deadline.
/// Created by [`crate::start_metrics`] or manually.
#[cfg_attr(feature = "tracing", doc = "Also returned by [`crate::init`].")]
#[must_use = "keep the guard alive until telemetry should shut down"]
pub struct TelemetryGuard {
    exporter: Option<TokioExporter>,
    task_handles: Vec<tokio::task::JoinHandle<()>>,
    /// Stored so we can do one final metrics collect on shutdown.
    metrics_flush: Option<Arc<MetricsFlushState>>,
}

impl std::fmt::Debug for TelemetryGuard {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TelemetryGuard")
            .field("exporter", &self.exporter)
            .field("background_tasks", &self.task_handles.len())
            .finish_non_exhaustive()
    }
}

impl From<TokioExporter> for TelemetryGuard {
    fn from(exporter: TokioExporter) -> Self {
        Self::new(Some(exporter), Vec::new(), None)
    }
}

impl TelemetryGuard {
    pub(super) fn new(
        exporter: Option<TokioExporter>,
        task_handles: Vec<tokio::task::JoinHandle<()>>,
        metrics_flush: Option<Arc<MetricsFlushState>>,
    ) -> Self {
        Self {
            exporter,
            task_handles,
            metrics_flush,
        }
    }

    /// Health statistics of the exporter, or `None` when no signal is
    /// exported. See [`crate::TokioExporter::stats`].
    pub fn exporter_stats(&self) -> Option<crate::ExporterStats> {
        self.exporter.as_ref().map(TokioExporter::stats)
    }

    #[cfg(test)]
    pub(super) fn metrics_flush(&self) -> Option<&Arc<MetricsFlushState>> {
        self.metrics_flush.as_ref()
    }

    /// Attempt a final metrics collection and drain within
    /// [`crate::ExporterLimits::shutdown_timeout`]. This does not guarantee delivery
    /// or bound process exit: runtime teardown may still wait for already running
    /// blocking work, such as a spool write.
    pub async fn shutdown(mut self) {
        self.abort_tasks();
        if let Some(exporter) = self.exporter.take() {
            let at = exporter.shutdown_deadline();
            drain(exporter, self.metrics_flush.take(), at).await;
        }
    }

    fn abort_tasks(&mut self) {
        for handle in self.task_handles.drain(..) {
            handle.abort();
        }
    }
}

async fn drain(exporter: TokioExporter, metrics: Option<Arc<MetricsFlushState>>, at: Instant) {
    if let Some(metrics) = metrics {
        let collection = tokio::task::spawn_blocking(move || metrics.collect(true));
        let _ = timeout_at(at, collection).await;
    }
    exporter.shutdown_at(at).await;
}

#[cfg(test)]
mod tests;

impl Drop for TelemetryGuard {
    fn drop(&mut self) {
        self.abort_tasks();
        let Some(exporter) = self.exporter.take() else {
            return;
        };
        let at = exporter.shutdown_deadline();
        let metrics = self.metrics_flush.take();
        if let Ok(runtime) = Handle::try_current() {
            runtime.spawn(drain(exporter, metrics, at));
            return;
        }

        // Outside Tokio no async worker is blocked by the wait. Use a timer
        // runtime on a helper thread: the exporter's runtime may be elsewhere.
        if let Ok(thread) = std::thread::Builder::new()
            .name("rolly-drop".into())
            .spawn(move || {
                if let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
                    .enable_time()
                    .build()
                {
                    runtime.block_on(drain(exporter, metrics, at));
                    // A timed-out metrics collection may still be on the blocking pool.
                    runtime.shutdown_background();
                }
            })
        {
            let _ = thread.join();
        }
    }
}
