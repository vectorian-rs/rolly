use std::sync::Arc;

use crate::metrics_export::MetricsFlushState;
use crate::TokioExporter;

/// Guard that flushes pending telemetry on drop.
///
/// Hold this in your main function to let pending export attempts finish
/// before shutdown. On a `current_thread` Tokio runtime, `Drop` can only
/// trigger a best-effort async drain; call [`TelemetryGuard::shutdown`] to
/// wait for the drain. Created by [`crate::init_global_once`] or
/// [`crate::start_metrics`], or manually.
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
    /// Prefer this over relying on `Drop` when running on a
    /// `current_thread` tokio runtime and you need a deterministic drain.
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
        if let Some(ref exporter) = self.exporter {
            let shutdown = exporter.shutdown();
            // If we're inside a tokio runtime, use block_in_place to avoid
            // the "cannot start a runtime from within a runtime" panic.
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                // block_in_place requires a multi-thread runtime; on
                // current_thread it would deadlock. In that case, spawn
                // the work and hope the runtime lives long enough.
                if handle.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread {
                    tokio::task::block_in_place(|| {
                        handle.block_on(shutdown);
                    });
                } else {
                    // current_thread runtime: spawn the flush and let it
                    // complete on the next poll. We cannot block here.
                    let exporter = exporter.clone();
                    handle.spawn(async move {
                        exporter.shutdown().await;
                    });
                }
            } else {
                // No runtime active — create a temporary one for shutdown.
                let rt = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build();
                if let Ok(rt) = rt {
                    rt.block_on(shutdown);
                }
            }
        }
    }
}
