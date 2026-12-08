use tracing_subscriber::layer::SubscriberExt;

use super::test_support::{mock_sink, MockMessage};
use super::*;

#[test]
fn should_sample_rate_1_always_samples() {
    for i in 0u8..=255 {
        let mut trace_id = [0u8; 16];
        trace_id[0] = i;
        assert!(should_sample(trace_id, 1.0));
    }
}

#[test]
fn should_sample_rate_0_never_samples() {
    for i in 0u8..=255 {
        let mut trace_id = [0u8; 16];
        trace_id[0] = i;
        assert!(!should_sample(trace_id, 0.0));
    }
}

#[test]
fn should_sample_is_deterministic() {
    let trace_id = [
        0xaa, 0xbb, 0xcc, 0xdd, 0x11, 0x22, 0x33, 0x44, 0, 0, 0, 0, 0, 0, 0, 0,
    ];
    let result1 = should_sample(trace_id, 0.5);
    let result2 = should_sample(trace_id, 0.5);
    assert_eq!(result1, result2, "same trace_id must produce same decision");
}

#[test]
fn should_sample_respects_rate_approximately() {
    let mut sampled = 0u64;
    let total = 10_000u64;
    for i in 0..total {
        let hash = blake3::hash(&i.to_le_bytes());
        let mut trace_id = [0u8; 16];
        trace_id.copy_from_slice(&hash.as_bytes()[..16]);
        if should_sample(trace_id, 0.5) {
            sampled += 1;
        }
    }
    let ratio = sampled as f64 / total as f64;
    assert!(
        (0.45..=0.55).contains(&ratio),
        "expected ~50% sampled, got {:.1}%",
        ratio * 100.0
    );
}

#[test]
fn sampling_rate_zero_drops_all_traces_and_logs() {
    let (sink, rx) = mock_sink();
    let layer = OtlpLayer::new(OtlpLayerConfig {
        sink,
        service_name: "test-svc",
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
    let _guard = tracing::subscriber::set_default(subscriber);

    {
        let span = tracing::info_span!("sampled-out-span");
        let _enter = span.enter();
        tracing::info!("sampled-out-log");
    }

    assert!(
        rx.try_recv().is_err(),
        "expected no messages when sampling_rate=0.0"
    );
}

#[test]
fn sampling_rate_one_exports_all() {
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

    let trace_id_hex = "0102030405060708090a0b0c0d0e0f10";
    {
        let span = tracing::info_span!("sampled-in-span", trace_id = trace_id_hex);
        let _enter = span.enter();
        tracing::info!("sampled-in-log");
    }

    let msg1 = rx.recv().expect("should receive log");
    assert!(matches!(msg1, MockMessage::Logs(_)));

    let msg2 = rx.recv().expect("should receive trace");
    assert!(matches!(msg2, MockMessage::Traces(_)));
}

#[test]
fn child_spans_inherit_parent_sampling_decision() {
    let (sink, rx) = mock_sink();
    let layer = OtlpLayer::new(OtlpLayerConfig {
        sink,
        service_name: "test-svc",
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
    let _guard = tracing::subscriber::set_default(subscriber);

    {
        let parent = tracing::info_span!("parent");
        let _p = parent.enter();
        {
            let child = tracing::info_span!("child");
            let _c = child.enter();
            tracing::info!("child-event");
        }
    }

    assert!(
        rx.try_recv().is_err(),
        "child spans and events should inherit parent's sampled-out decision"
    );
}
