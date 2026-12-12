//! Verifies that sampled-out spans still produce logs, but no trace
//! uploads, under concurrent recording.

use std::sync::{Arc, Barrier};

use rolly::TelemetrySink;
use rolly_tracing::{build_layer, LayerConfig};
use std::sync::atomic::{AtomicUsize, Ordering};

#[derive(Default)]
struct Counts {
    traces: AtomicUsize,
    logs: AtomicUsize,
}
impl TelemetrySink for Counts {
    fn send_traces(&self, _: Vec<u8>) {
        self.traces.fetch_add(1, Ordering::Relaxed);
    }
    fn send_logs(&self, _: Vec<u8>) {
        self.logs.fetch_add(1, Ordering::Relaxed);
    }
    fn send_metrics(&self, _: Vec<u8>) {
        panic!("unexpected metric");
    }
}
use tracing_subscriber::layer::SubscriberExt;

#[test]
fn sampled_out_produces_only_logs_under_concurrency() {
    const THREADS: usize = 8;
    const EVENTS_PER_THREAD: usize = 500;
    let before = rolly::telemetry_dropped_total();
    let sink = Arc::new(Counts::default());
    let mut config = LayerConfig::default();
    config.log_to_stderr = false;
    config.sampling_rate = 0.0;
    let layer = build_layer(&config, sink.clone());
    let subscriber = tracing_subscriber::registry().with(layer);
    let dispatch = tracing::Dispatch::new(subscriber);

    let barrier = Arc::new(Barrier::new(THREADS));

    let handles: Vec<_> = (0..THREADS)
        .map(|_| {
            let dispatch = dispatch.clone();
            let barrier = barrier.clone();
            std::thread::spawn(move || {
                barrier.wait();
                tracing::dispatcher::with_default(&dispatch, || {
                    for _ in 0..EVENTS_PER_THREAD {
                        let span = tracing::info_span!("sampled-out");
                        let _enter = span.enter();
                        tracing::info!("sampled-out-event");
                    }
                });
            })
        })
        .collect();

    for h in handles {
        h.join().unwrap();
    }

    assert_eq!(sink.traces.load(Ordering::Relaxed), 0);
    assert_eq!(
        sink.logs.load(Ordering::Relaxed),
        THREADS * EVENTS_PER_THREAD
    );
    assert_eq!(rolly::telemetry_dropped_total(), before);
}
