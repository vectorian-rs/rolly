//! The SDK is a dev dependency only. Exchange both sampled and unsampled contexts.
use opentelemetry::{propagation::TextMapPropagator, trace::TraceContextExt};
use opentelemetry_sdk::propagation::TraceContextPropagator;
use rolly::TraceContext;
use std::collections::HashMap;

#[test]
fn exchange_headers_with_otel() {
    let sdk = TraceContextPropagator::new();
    for flag in [0, 1] {
        let parent = format!("00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-0{flag}");
        let original = TraceContext::extract(&parent, Some("vendor=a,other=b")).unwrap();
        let mut headers = HashMap::new();
        original.inject(|name, value| {
            headers.insert(name.to_owned(), value.to_owned());
        });
        let remote = sdk.extract(&headers);
        let span = remote.span();
        let context = span.span_context();
        assert!(context.is_remote());
        assert_eq!(context.is_sampled(), flag == 1);
        assert_eq!(context.trace_id().to_bytes(), original.trace_id());
        assert_eq!(context.span_id().to_bytes(), original.span_id());
        headers.clear();
        sdk.inject_context(&remote, &mut headers);
        assert_eq!(
            TraceContext::extract(&headers["traceparent"], Some(&headers["tracestate"])),
            Some(original)
        );
    }
}
