//! Resource attributes shared by all three OTLP signals.

use crate::constants::resource::DEPLOYMENT_ENVIRONMENT_NAME;
use crate::otlp_trace::{AnyValue, KeyValue};

const IDENTITY_KEYS: [&str; 3] = [
    "service.name",
    "service.version",
    DEPLOYMENT_ENVIRONMENT_NAME,
];

/// Return the effective service name, version and environment after applying overrides.
pub fn identity<'a>(defaults: [&'a str; 3], custom: &'a [(String, String)]) -> [&'a str; 3] {
    std::array::from_fn(|i| {
        custom
            .iter()
            .rev()
            .find(|(key, _)| key == IDENTITY_KEYS[i])
            .map_or(defaults[i], |(_, value)| value.as_str())
    })
}

/// Build a resource with one value per key, keeping the last configured value.
pub fn resource_attributes(
    service_name: &str,
    service_version: &str,
    environment: &str,
    custom: &[(String, String)],
) -> Vec<KeyValue> {
    fn attribute(key: &str, value: &str) -> KeyValue {
        KeyValue {
            key: key.to_owned().into(),
            value: AnyValue::String(value.to_owned()),
        }
    }

    let mut attrs = Vec::with_capacity(3 + custom.len());
    let effective = identity([service_name, service_version, environment], custom);
    attrs.extend(
        IDENTITY_KEYS
            .into_iter()
            .zip(effective)
            .map(|(key, value)| attribute(key, value)),
    );
    // An explicit custom value overrides a built-in value. For duplicate
    // custom keys, retain the last value without emitting a duplicate key.
    // For ordinary small configurations a bounded scan costs no extra allocation.
    let mut positions = (custom.len() > 16)
        .then(|| std::collections::HashMap::<&str, usize>::with_capacity(custom.len()));
    for (key, value) in custom {
        if IDENTITY_KEYS.contains(&key.as_str()) {
            continue;
        }
        let idx = match &mut positions {
            Some(map) => *map.entry(key).or_insert(attrs.len()),
            None => attrs
                .iter()
                .position(|attr| attr.key == *key)
                .unwrap_or(attrs.len()),
        };
        if let Some(existing) = attrs.get_mut(idx) {
            existing.value = AnyValue::String(value.clone());
        } else {
            attrs.push(attribute(key, value));
        }
    }
    attrs
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wide_resource_keeps_first_position_and_last_value() {
        let mut custom: Vec<_> = (0..32)
            .map(|i| (format!("key{i}"), format!("v{i}")))
            .collect();
        custom.push(("key1".into(), "latest".into()));
        custom.push(("service.name".into(), "override".into()));
        let attrs = resource_attributes("original", "1", "test", &custom);
        assert_eq!(attrs.len(), 35);
        assert!(matches!(&attrs[0].value, AnyValue::String(s) if s == "override"));
        for (i, attr) in attrs[3..].iter().enumerate() {
            assert_eq!(attr.key, format!("key{i}"));
        }
        assert!(matches!(&attrs[4].value, AnyValue::String(s) if s == "latest"));
    }
}
