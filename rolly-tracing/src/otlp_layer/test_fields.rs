use tracing_subscriber::layer::SubscriberExt;

use super::test_support::{mock_sink, test_config, MockMessage};
use super::*;

#[test]
fn field_collector_handles_all_types() {
    let (sink, rx) = mock_sink();
    let layer = OtlpLayer::new(test_config(sink));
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
