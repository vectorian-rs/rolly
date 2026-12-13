//! OTLP attribute values, resource and instrumentation scope encoding shared by all signals.

use std::borrow::Cow;

use crate::proto::{
    encode_bytes_field_always, encode_fixed64_field_always, encode_message_field_in_place,
    encode_string_field, encode_varint_field_always,
};

/// Scalar OTLP attribute or log body.
#[derive(Debug, Clone)]
pub enum AnyValue {
    /// UTF-8 text.
    String(String),
    /// Signed 64-bit integer.
    Int(i64),
    /// Boolean flag.
    Bool(bool),
    /// Double-precision floating-point number.
    Double(f64),
    /// Opaque byte sequence.
    Bytes(Vec<u8>),
}

/// Named OTLP attribute.
#[derive(Debug, Clone)]
pub struct KeyValue {
    /// Usually a `tracing` field name, which is static.
    pub key: Cow<'static, str>,
    /// Attribute value.
    pub value: AnyValue,
}

/// Select AnyValue.string_value even for an empty string. Used by metric
/// labels as well as general OTLP attributes and log bodies.
pub(crate) fn encode_string_value(buf: &mut Vec<u8>, value: &str) {
    encode_bytes_field_always(buf, 1, value.as_bytes());
}

/// Encode an AnyValue into a protobuf AnyValue message.
/// AnyValue proto: oneof value { string_value=1, bool_value=2, int_value=3, double_value=4, bytes_value=7 }
///
/// Uses `_always` variants because zero/false/0.0 are valid attribute values
/// that must be encoded (they're inside a oneof, not default scalars).
pub(crate) fn encode_any_value(buf: &mut Vec<u8>, val: &AnyValue) {
    match val {
        AnyValue::String(s) => encode_string_value(buf, s),
        AnyValue::Bool(b) => encode_varint_field_always(buf, 2, *b as u64),
        AnyValue::Int(i) => encode_varint_field_always(buf, 3, i.cast_unsigned()),
        AnyValue::Double(d) => encode_fixed64_field_always(buf, 4, d.to_bits()),
        AnyValue::Bytes(b) => encode_bytes_field_always(buf, 7, b),
    }
}

/// Encode a KeyValue: field 1 = key (string), field 2 = AnyValue (message).
pub fn encode_key_value(buf: &mut Vec<u8>, kv: &KeyValue) {
    encode_string_field(buf, 1, &kv.key);
    encode_message_field_in_place(buf, 2, |buf| {
        encode_any_value(buf, &kv.value);
    });
}

/// Encode a Resource: field 1 = repeated KeyValue (attributes).
pub fn encode_resource(buf: &mut Vec<u8>, attrs: &[KeyValue]) {
    for kv in attrs {
        encode_message_field_in_place(buf, 1, |buf| {
            encode_key_value(buf, kv);
        });
    }
}

/// Encode an InstrumentationScope: field 1 = name, field 2 = version.
pub(crate) fn encode_scope(buf: &mut Vec<u8>, name: &str, version: &str) {
    encode_string_field(buf, 1, name);
    encode_string_field(buf, 2, version);
}

#[cfg(test)]
mod tests;
