use std::sync::Arc;

use crate::metrics_export::MetricsFlushState;
use crate::TokioExporter;

/// Guard for pending telemetry and its background tasks.
///
/// Dropping it inside a Tokio runtime starts a best-effort drain without
/// waiting for exports to finish. Call [`TelemetryGuard::shutdown`] while
/// the exporter runtime is still running to wait for the drain.
/// Created by [`crate::init_global_once`] or [`crate::start_metrics`], or manually.
pub struct TelemetryGuard {
    exporter: Option<TokioExporter>,
    task_handles: Vec<tokio::task::JoinHandle<()>>,
    /// Stored so we can do one final metrics collect on shutdown.
    metrics_flush: Option<Arc<MetricsFlushState>>,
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

    #[cfg(test)]
    pub(super) fn metrics_flush(&self) -> Option<&Arc<MetricsFlushState>> {
        self.metrics_flush.as_ref()
    }

    /// Flush pending telemetry and stop background tasks.
    ///
    /// Call this before stopping the exporter runtime to wait for pending
    /// export attempts. It does not guarantee delivery.
    pub async fn shutdown(mut self) {
        self.abort_tasks();
        self.final_metrics_flush();
        if let Some(exporter) = self.exporter.take() {
            exporter.shutdown().await;
        }
    }

    fn abort_tasks(&mut self) {
        for handle in self.task_handles.drain(..) {
            handle.abort();
        }
    }

    /// Collect any metrics still in the registry and send them through
    /// the sink, so the last interval is not lost on shutdown.
    fn final_metrics_flush(&self) {
        if let Some(state) = &self.metrics_flush {
            state.collect(true);
        }
    }
}

impl Drop for TelemetryGuard {
    fn drop(&mut self) {
        self.abort_tasks();
        self.final_metrics_flush();
        let Some(exporter) = self.exporter.take() else {
            return;
        };
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            // Even a multi-thread runtime can disallow blocking here (for
            // example, inside a LocalSet). Let the runtime drive the drain.
            handle.spawn(async move {
                exporter.shutdown().await;
            });
        } else {
            // Preserve synchronous draining for callers outside Tokio while
            // the runtime that owns the exporter is still running elsewhere.
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build();
            if let Ok(rt) = rt {
                rt.block_on(exporter.shutdown());
            }
        }
    }
}
