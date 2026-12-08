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

    // Applications could already set the stable key as a custom attribute.
    // Preserve that value without emitting two attributes with the same key.
    let environment = custom
        .iter()
        .rev()
        .find(|(key, _)| key == DEPLOYMENT_ENVIRONMENT_NAME)
        .map_or(environment, |(_, value)| value.as_str());
    let mut attrs = Vec::with_capacity(3 + custom.len());
    attrs.push(attribute("service.name", service_name));
    attrs.push(attribute("service.version", service_version));
    attrs.push(attribute(DEPLOYMENT_ENVIRONMENT_NAME, environment));
    attrs.extend(
        custom
            .iter()
            .filter(|(key, _)| key != DEPLOYMENT_ENVIRONMENT_NAME)
            .map(|(key, value)| attribute(key, value)),
    );
    attrs
}
