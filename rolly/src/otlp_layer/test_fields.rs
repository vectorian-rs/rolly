use tracing_subscriber::layer::SubscriberExt;

use super::test_support::{mock_sink, MockMessage};
use super::*;

#[test]
fn hex_to_bytes_16_valid() {
    let result = hex_to_bytes_16("0102030405060708090a0b0c0d0e0f10");
    assert_eq!(
        result,
        Ok([1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16])
    );
}

#[test]
fn hex_to_bytes_16_wrong_length() {
    assert!(hex_to_bytes_16("0102").is_err());
}

#[test]
fn hex_to_bytes_16_invalid_chars() {
    assert!(hex_to_bytes_16("zz02030405060708090a0b0c0d0e0f10").is_err());
}

#[test]
fn field_collector_handles_all_types() {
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
        let span = tracing::info_span!(
            "typed-span",
            str_field = "hello",
            i64_field = 42i64,
            u64_field = 100u64,
            bool_field = true,
            f64_field = 1.5f64,
        );
        let _enter = span.enter();
    }

    let msg = rx.recv().expect("should receive trace");
    match msg {
        MockMessage::Traces(data) => {
            for name in &[
                "str_field",
                "i64_field",
                "u64_field",
                "bool_field",
                "f64_field",
            ] {
                assert!(
                    data.windows(name.len()).any(|w| w == name.as_bytes()),
                    "field '{}' not found in protobuf",
                    name
                );
            }
            assert!(
                data.windows(5).any(|w| w == b"hello"),
                "string value 'hello' not found"
            );
        }
        other => panic!("expected Traces, got {:?}", other),
    }
}
