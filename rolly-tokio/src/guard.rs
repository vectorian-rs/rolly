use std::sync::Arc;

use tokio::runtime::{Handle, RuntimeFlavor};

use crate::metrics_export::MetricsFlushState;
use crate::TokioExporter;

/// Guard for pending telemetry and its background tasks.
///
/// Call [`TelemetryGuard::shutdown`] while the exporter's runtime is still
/// running to wait for pending export attempts. Dropping the guard also
/// drains, waiting at most one export deadline plus a second: on a
/// multi-thread runtime (including inside a `LocalSet`), and outside Tokio
/// while the exporter's runtime still runs elsewhere. On a current-thread
/// runtime, `Drop` cannot wait, because the exporter needs that thread; it
/// only starts the drain, which is lost if the runtime stops first.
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
        match Handle::try_current() {
            // The exporter runs on this very thread: waiting would block it.
            Ok(handle) if handle.runtime_flavor() == RuntimeFlavor::CurrentThread => {
                handle.spawn(async move { exporter.shutdown().await });
            }
            runtime => drain_and_wait(exporter, runtime.ok()),
        }
    }
}

/// Drive `exporter.shutdown()` on a short-lived thread and wait for it, at
/// most [`TokioExporter::drop_wait`]. Unlike `block_in_place`, this works
/// where a runtime forbids blocking a worker, such as inside a `LocalSet`,
/// and it never panics. The exporter itself keeps running on its own
/// runtime. If this thread is a runtime's only worker, the exporter cannot
/// make progress until the wait ends.
fn drain_and_wait(exporter: TokioExporter, runtime: Option<Handle>) {
    let wait = exporter.drop_wait();
    let fallback = exporter.clone();
    let drain = std::thread::Builder::new()
        .name("rolly-drop".into())
        .spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_time()
                .build();
            if let Ok(runtime) = runtime {
                // Build the timeout inside the runtime: it needs its timer.
                runtime.block_on(async {
                    let _ = tokio::time::timeout(wait, exporter.shutdown()).await;
                });
            }
        });
    match drain {
        Ok(drain) => {
            let _ = drain.join();
        }
        // No thread to wait on: start the drain without waiting, if we can.
        Err(_) => {
            if let Some(runtime) = runtime {
                runtime.spawn(async move { fallback.shutdown().await });
            }
        }
    }
}
