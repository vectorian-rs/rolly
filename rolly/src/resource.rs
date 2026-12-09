//! Resource attributes shared by all three OTLP signals.

use crate::constants::resource::DEPLOYMENT_ENVIRONMENT_NAME;
use crate::otlp_trace::{AnyValue, KeyValue};

pub(crate) fn resource_attributes(
    service_name: &str,
    service_version: &str,
    environment: &str,
    custom: &[(String, String)],
) -> Vec<KeyValue> {
    fn attribute(key: &str, value: &str) -> KeyValue {
        KeyValue {
            key: key.to_owned(),
            value: AnyValue::String(value.to_owned()),
        }
    }

    let mut attrs = Vec::with_capacity(3 + custom.len());
    attrs.push(attribute("service.name", service_name));
    attrs.push(attribute("service.version", service_version));
    attrs.push(attribute(DEPLOYMENT_ENVIRONMENT_NAME, environment));
    // An explicit custom value overrides a built-in value. For duplicate
    // custom keys, retain the last value without emitting a duplicate key.
    for (key, value) in custom {
        if let Some(existing) = attrs.iter_mut().find(|attr| attr.key == *key) {
            existing.value = AnyValue::String(value.clone());
        } else {
            attrs.push(attribute(key, value));
        }
    }
    attrs
}
