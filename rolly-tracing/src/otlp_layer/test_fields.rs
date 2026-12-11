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

#[test]
fn long_values_are_cut_at_a_character_boundary() {
    use opentelemetry_proto::tonic::collector::logs::v1::ExportLogsServiceRequest;
    use opentelemetry_proto::tonic::collector::trace::v1::ExportTraceServiceRequest;
    use opentelemetry_proto::tonic::common::v1::any_value::Value;
    use prost::Message;

    let (sink, rx) = mock_sink();
    // 5 bytes: "héllo" would need 6, so "é" (2 bytes) must not be split.
    let layer = OtlpLayer::new(test_config(sink)).with_max_value_bytes(5);
    // Control fields are parsed whole, whatever the limit.
    let subscriber = tracing_subscriber::registry().with(layer);
    tracing::subscriber::with_default(subscriber, || {
        let span = tracing::info_span!(
            "limits",
            text = "héllo world",
            debug = ?"abcdefgh",
            count = 123456789_u64,
            otel.status_code = %"error",
            otel.kind = %"consumer",
            otel.status_message = "status message",
        );
        let _enter = span.enter();
        tracing::info!(detail = "log attribute", "a long log message");
    });

    let string = |value: &Option<opentelemetry_proto::tonic::common::v1::AnyValue>| match value
        .as_ref()
        .and_then(|v| v.value.as_ref())
    {
        Some(Value::StringValue(s)) => s.clone(),
        Some(Value::IntValue(i)) => i.to_string(),
        other => panic!("unexpected value {other:?}"),
    };
    let (mut logs, mut traces) = (Vec::new(), Vec::new());
    for message in rx.try_iter() {
        match message {
            MockMessage::Logs(data) => logs.push(data),
            MockMessage::Traces(data) => traces.push(data),
            MockMessage::Metrics(_) => {}
        }
    }

    let log = ExportLogsServiceRequest::decode(logs[0].as_slice()).unwrap();
    let record = &log.resource_logs[0].scope_logs[0].log_records[0];
    assert_eq!(string(&record.body), "a lon");
    assert_eq!(string(&record.attributes[0].value), "log a");

    let trace = ExportTraceServiceRequest::decode(traces[0].as_slice()).unwrap();
    let span = &trace.resource_spans[0].scope_spans[0].spans[0];
    let attrs: Vec<_> = span
        .attributes
        .iter()
        .map(|kv| (kv.key.as_str(), string(&kv.value)))
        .collect();
    assert_eq!(
        attrs,
        [
            ("text", "héll".to_string()),
            // Cut before its closing quote, so its opening one stays.
            ("debug", "\"abcd".to_string()),
            // Numbers are not strings and are never cut.
            ("count", "123456789".to_string()),
        ]
    );
    let status = span.status.as_ref().unwrap();
    assert_eq!((status.code, status.message.as_str()), (2, "statu"));
    // SPAN_KIND_CONSUMER.
    assert_eq!(span.kind, 5);
    assert_eq!(span.events[0].name, "a lon");
    assert_eq!(string(&span.events[0].attributes[0].value), "log a");
}

#[test]
fn wide_span_updates_preserve_order_and_replace_values() {
    use opentelemetry_proto::tonic::collector::trace::v1::ExportTraceServiceRequest;
    use opentelemetry_proto::tonic::common::v1::any_value::Value;
    use prost::Message;

    let (sink, rx) = mock_sink();
    let subscriber = tracing_subscriber::registry().with(OtlpLayer::new(test_config(sink)));
    tracing::subscriber::with_default(subscriber, || {
        let span = tracing::info_span!(
            "wide",
            a = 0,
            b = 1,
            c = 2,
            d = 3,
            e = 4,
            f = 5,
            g = 6,
            h = 7,
            i = 8,
            j = 9,
            k = 10,
            l = 11,
            m = 12,
            n = 13,
            o = 14,
            late = tracing::field::Empty,
            last = tracing::field::Empty
        );
        span.record("late", 15);
        span.record("a", 17);
        span.record("last", 16);
        span.record("late", 18);
    });
    let MockMessage::Traces(bytes) = rx.try_recv().unwrap() else {
        panic!("expected trace")
    };
    let trace = ExportTraceServiceRequest::decode(bytes.as_slice()).unwrap();
    let attrs = &trace.resource_spans[0].scope_spans[0].spans[0].attributes;
    assert_eq!(attrs.len(), 17);
    for (i, key, num) in [
        (0, "a", 17),
        (14, "o", 14),
        (15, "late", 18),
        (16, "last", 16),
    ] {
        assert_eq!(attrs[i].key, key);
        assert_eq!(
            attrs[i].value.as_ref().unwrap().value,
            Some(Value::IntValue(num))
        );
    }
}

#[test]
fn debug_formatting_stops_at_the_limit() {
    // Writes until the formatter refuses: unbounded formatting never ends.
    struct Endless;
    impl std::fmt::Debug for Endless {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            loop {
                f.write_str("xé")?;
            }
        }
    }
    assert_eq!(debug_string(&Endless, 4), "xéx");
    // Quotes come off complete strings only: a cut value loses nothing.
    assert_eq!(debug_string(&"server", 16), "server");
    assert_eq!(debug_string(&"server", 3), "\"se");
    assert_eq!(debug_string(&42, 16), "42");
}
