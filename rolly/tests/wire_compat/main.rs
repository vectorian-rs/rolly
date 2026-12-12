//! Wire compatibility tests: encode with rolly's hand-rolled protobuf,
//! decode with prost / opentelemetry-proto, and assert field-level correctness.

mod logs;
mod metrics;
mod traces;

use rolly::bench::{AnyValue, KeyValue};

fn resource_attrs() -> Vec<KeyValue> {
    vec![
        KeyValue {
            key: "service.name".into(),
            value: AnyValue::String("test-svc".into()),
        },
        KeyValue {
            key: "service.version".into(),
            value: AnyValue::String("1.0.0".into()),
        },
    ]
}
