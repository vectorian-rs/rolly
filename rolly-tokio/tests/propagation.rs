//! An instrumented future carries its own span across scheduler yields.
#![cfg(feature = "tracing")]

use rolly_tokio::{
    build_layer, current_trace_context, with_remote_parent, LayerConfig, NullSink, TraceContext,
};
use tracing::Instrument;
use tracing_subscriber::layer::SubscriberExt;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn interleaved_requests_do_not_share_context() {
    let mut config = LayerConfig::default();
    config.log_to_stderr = false;
    let layer = build_layer(&config, std::sync::Arc::new(NullSink));
    tracing::subscriber::set_global_default(tracing_subscriber::registry().with(layer)).unwrap();
    let mut tasks = tokio::task::JoinSet::new();
    for id in 1..=32u128 {
        let parent = TraceContext::extract(
            &format!("00-{id:032x}-0000000000000001-0{}", id % 2),
            Some(&format!("app={id}")),
        )
        .unwrap();
        let server = with_remote_parent(
            Some(parent.clone()),
            || tracing::info_span!(parent: None,"server"),
        );
        tasks.spawn(
            async move {
                let active = current_trace_context().unwrap();
                assert_eq!(active.trace_id(), parent.trace_id());
                assert_eq!(active.is_sampled(), parent.is_sampled());
                assert_eq!(active.tracestate(), parent.tracestate());
                for _ in 0..16 {
                    tokio::task::yield_now().await;
                    assert_eq!(current_trace_context().as_ref(), Some(&active));
                }
            }
            .instrument(server),
        );
        assert!(current_trace_context().is_none());
    }
    while let Some(done) = tasks.join_next().await {
        done.unwrap();
    }
    assert!(current_trace_context().is_none());
}
