//! An application formatter can record an exemplar on the same span. A separate
//! test process bounds the regression even if the recording thread never returns.
use std::{
    fmt,
    sync::{mpsc, Arc},
    time::Duration,
};
use tracing_subscriber::layer::SubscriberExt;

struct Measure(rolly::Gauge);
impl fmt::Debug for Measure {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.set(1.0, &[]);
        out.write_str("measured")
    }
}

#[test]
fn recording_may_read_current_span_from_a_formatter() {
    let (done, rx) = mpsc::channel();
    let worker = std::thread::spawn(move || {
        for stderr in [false, true] {
            let mut config = rolly_tracing::LayerConfig::default();
            config.log_to_stderr = stderr;
            let layer = rolly_tracing::build_layer(&config, Arc::new(rolly::NullSink));
            let registry = rolly::MetricsRegistry::with_exemplars();
            tracing::subscriber::with_default(tracing_subscriber::registry().with(layer), || {
                let span = tracing::info_span!("request", updated = tracing::field::Empty);
                span.in_scope(|| {
                    span.record(
                        "updated",
                        tracing::field::debug(Measure(registry.gauge("updates", ""))),
                    )
                });
            });
            assert!(rolly::collect_and_encode_registry(
                &registry,
                &rolly::MetricsExportConfig::new("test")
            )
            .is_some());
        }
        done.send(()).unwrap();
    });
    rx.recv_timeout(Duration::from_secs(5))
        .expect("span.record did not complete");
    worker.join().unwrap();
}
