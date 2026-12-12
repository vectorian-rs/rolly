//! An unused event must not evaluate its fields on the application thread.
use std::{cell::Cell, sync::Arc};
use tracing_subscriber::{layer::SubscriberExt, Layer};

fn emit(calls: &Cell<usize>) {
    tracing::debug!(
        detail = {
            calls.set(calls.get() + 1);
            42
        },
        "detail"
    );
}

#[test]
fn event_evaluation_follows_the_combined_interest_of_all_layers() {
    let calls = Cell::new(0);
    let mut config = rolly_tracing::LayerConfig::default();
    config.log_to_stderr = false;
    config.export_logs = false;
    config.export_traces = false;
    let base = || {
        tracing_subscriber::registry().with(rolly_tracing::build_layer(
            &config,
            Arc::new(rolly::NullSink),
        ))
    };
    tracing::subscriber::with_default(base(), || emit(&calls));
    assert_eq!(calls.get(), 0);
    let local = tracing_subscriber::fmt::layer()
        .with_writer(std::io::sink)
        .with_filter(tracing_subscriber::filter::LevelFilter::DEBUG);
    tracing::subscriber::with_default(base().with(local), || emit(&calls));
    assert_eq!(calls.get(), 1);
    let unfiltered = tracing_subscriber::fmt::layer().with_writer(std::io::sink);
    tracing::subscriber::with_default(base().with(unfiltered), || emit(&calls));
    assert_eq!(calls.get(), 2);
}
