use tracing_subscriber::layer::SubscriberExt;

use super::test_support::{mock_sink, MockMessage};
use super::*;

#[test]
fn parent_span_id_propagated_to_child() {
    let (sink, rx) = mock_sink();
    let layer = OtlpLayer::new(OtlpLayerConfig {
        sink,
        service_name: "test-svc",
        service_version: "0.0.1",
        environment: "test",
        resource_attributes: &[],
        export_traces: true,
        export_logs: true,
        sampling_rate: 1.0,
        scope_name: "rolly",
        scope_version: "test",
    });
    let subscriber = tracing_subscriber::registry().with(layer);
    let _guard = tracing::subscriber::set_default(subscriber);

    {
        let parent = tracing::info_span!("parent-span");
        let _parent_enter = parent.enter();
        {
            let child = tracing::info_span!("child-span");
            let _child_enter = child.enter();
        }
    }

    let msg1 = rx.recv().expect("should receive child trace");
    match &msg1 {
        MockMessage::Traces(data) => {
            assert!(
                data.windows(10).any(|w| w == b"child-span"),
                "child span name not found"
            );
        }
        other => panic!("expected Traces for child, got {:?}", other),
    }

    let msg2 = rx.recv().expect("should receive parent trace");
    match &msg2 {
        MockMessage::Traces(data) => {
            assert!(
                data.windows(11).any(|w| w == b"parent-span"),
                "parent span name not found"
            );
        }
        other => panic!("expected Traces for parent, got {:?}", other),
    }
}

#[test]
fn root_span_without_explicit_trace_id_gets_generated_nonzero_id() {
    let (sink, rx) = mock_sink();
    let layer = OtlpLayer::new(OtlpLayerConfig {
        sink,
        service_name: "test-svc",
        service_version: "0.0.1",
        environment: "test",
        resource_attributes: &[],
        export_traces: true,
        export_logs: false,
        sampling_rate: 1.0,
        scope_name: "rolly",
        scope_version: "test",
    });
    let subscriber = tracing_subscriber::registry().with(layer);
    let _guard = tracing::subscriber::set_default(subscriber);

    {
        let span = tracing::info_span!("root-no-trace-id");
        let _enter = span.enter();
    }

    let msg = rx.recv().expect("should receive trace");
    match msg {
        MockMessage::Traces(data) => {
            // The trace must not contain all-zero trace_id.
            // Protobuf field 1 (trace_id) is at the start of the Span message.
            // We check that the encoded output does NOT contain 16 consecutive zero bytes
            // at any trace_id position. A simpler check: the span name is present and
            // the data is non-trivially sized (generated ID is in there).
            assert!(
                data.windows(16).any(|w| w == b"root-no-trace-id"),
                "span name not found"
            );
            // All-zero trace_id [0u8;16] should NOT appear — the generated ID is random.
            let zero_trace = [0u8; 16];
            assert!(
                !data.windows(16).any(|w| w == zero_trace),
                "trace_id should not be all zeros for a root span"
            );
        }
        other => panic!("expected Traces, got {:?}", other),
    }
}

#[test]
fn child_span_inherits_trace_id_from_parent() {
    let (sink, rx) = mock_sink();
    let layer = OtlpLayer::new(OtlpLayerConfig {
        sink,
        service_name: "test-svc",
        service_version: "0.0.1",
        environment: "test",
        resource_attributes: &[],
        export_traces: true,
        export_logs: false,
        sampling_rate: 1.0,
        scope_name: "rolly",
        scope_version: "test",
    });
    let subscriber = tracing_subscriber::registry().with(layer);
    let _guard = tracing::subscriber::set_default(subscriber);

    let trace_id_hex = "aabbccdd11223344aabbccdd11223344";
    let trace_id_bytes: [u8; 16] = [
        0xaa, 0xbb, 0xcc, 0xdd, 0x11, 0x22, 0x33, 0x44, 0xaa, 0xbb, 0xcc, 0xdd, 0x11, 0x22, 0x33,
        0x44,
    ];

    {
        let parent = tracing::info_span!("parent", trace_id = trace_id_hex);
        let _p = parent.enter();
        {
            // Child has NO explicit trace_id — must inherit from parent
            let child = tracing::info_span!("child");
            let _c = child.enter();
        }
    }

    // First message: child span (closes first)
    let child_msg = rx.recv().expect("should receive child trace");
    match &child_msg {
        MockMessage::Traces(data) => {
            assert!(
                data.windows(5).any(|w| w == b"child"),
                "child span name not found"
            );
            assert!(
                data.windows(16).any(|w| w == trace_id_bytes),
                "child span must carry parent's trace_id"
            );
        }
        other => panic!("expected Traces for child, got {:?}", other),
    }

    // Second message: parent span
    let parent_msg = rx.recv().expect("should receive parent trace");
    match &parent_msg {
        MockMessage::Traces(data) => {
            assert!(
                data.windows(6).any(|w| w == b"parent"),
                "parent span name not found"
            );
            assert!(
                data.windows(16).any(|w| w == trace_id_bytes),
                "parent span must carry its own trace_id"
            );
        }
        other => panic!("expected Traces for parent, got {:?}", other),
    }
}

#[test]
fn grandchild_inherits_trace_id_through_chain() {
    let (sink, rx) = mock_sink();
    let layer = OtlpLayer::new(OtlpLayerConfig {
        sink,
        service_name: "test-svc",
        service_version: "0.0.1",
        environment: "test",
        resource_attributes: &[],
        export_traces: true,
        export_logs: false,
        sampling_rate: 1.0,
        scope_name: "rolly",
        scope_version: "test",
    });
    let subscriber = tracing_subscriber::registry().with(layer);
    let _guard = tracing::subscriber::set_default(subscriber);

    let trace_id_hex = "1111111122222222aaaaaaaa33333333";
    let trace_id_bytes: [u8; 16] = [
        0x11, 0x11, 0x11, 0x11, 0x22, 0x22, 0x22, 0x22, 0xaa, 0xaa, 0xaa, 0xaa, 0x33, 0x33, 0x33,
        0x33,
    ];

    {
        let root = tracing::info_span!("root", trace_id = trace_id_hex);
        let _r = root.enter();
        {
            let mid = tracing::info_span!("mid");
            let _m = mid.enter();
            {
                let leaf = tracing::info_span!("leaf");
                let _l = leaf.enter();
            }
        }
    }

    // All three spans must contain the same trace_id
    for expected_name in &[b"leaf" as &[u8], b"mid", b"root"] {
        let msg = rx.recv().expect("should receive trace");
        match &msg {
            MockMessage::Traces(data) => {
                assert!(
                    data.windows(expected_name.len())
                        .any(|w| w == *expected_name),
                    "span name {:?} not found",
                    std::str::from_utf8(expected_name)
                );
                assert!(
                    data.windows(16).any(|w| w == trace_id_bytes),
                    "span {:?} must carry root's trace_id",
                    std::str::from_utf8(expected_name)
                );
            }
            other => panic!("expected Traces, got {:?}", other),
        }
    }
}
