#![cfg(feature = "_bench")]

//! Verifies that sampled-out spans still produce logs, but no trace
//! uploads, under concurrent recording.

use std::sync::{Arc, Barrier};

use rolly_tokio::bench::{ExportMessage, Exporter, OtlpLayer, OtlpLayerConfig};
use tracing_subscriber::layer::SubscriberExt;

#[test]
fn sampled_out_produces_only_logs_under_concurrency() {
    const THREADS: usize = 8;
    const EVENTS_PER_THREAD: usize = 500;
    let before = rolly_tokio::telemetry_dropped_total();
    let (exporter, mut rx) = Exporter::start_test_with_capacity(
        THREADS * EVENTS_PER_THREAD,
        rolly_tokio::bench::BackpressureStrategy::Drop,
    );
    let layer = OtlpLayer::new(OtlpLayerConfig {
        sink: std::sync::Arc::new(exporter),
        service_name: "sample-test",
        service_version: "0.0.1",
        environment: "test",
        resource_attributes: &[],
        export_traces: true,
        export_logs: true,
        sampling_rate: 0.0,
        scope_name: "rolly",
        scope_version: "test",
    });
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

    let mut logs = 0;
    while let Ok(message) = rx.try_recv() {
        assert!(
            matches!(message, ExportMessage::Logs(_)),
            "unexpected {message:?}"
        );
        logs += 1;
    }
    assert_eq!(logs, THREADS * EVENTS_PER_THREAD);
    assert_eq!(rolly_tokio::telemetry_dropped_total(), before);
}
