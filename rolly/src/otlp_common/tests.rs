use super::*;

#[test]
fn encode_key_value_string() {
    let kv = KeyValue {
        key: "k".into(),
        value: AnyValue::String("v".to_string()),
    };
    let mut buf = Vec::new();
    encode_key_value(&mut buf, &kv);

    assert_eq!(&buf[0..3], &[0x0A, 0x01, b'k']);
    assert_eq!(&buf[3..], &[0x12, 0x03, 0x0A, 0x01, b'v']);
}

#[test]
fn encode_any_value_bool_true() {
    let mut buf = Vec::new();
    encode_any_value(&mut buf, &AnyValue::Bool(true));
    assert_eq!(buf, vec![0x10, 0x01]);
}

#[test]
fn encode_any_value_bool_false_is_preserved() {
    let mut buf = Vec::new();
    encode_any_value(&mut buf, &AnyValue::Bool(false));
    // Must encode: tag=0x10, value=0x00
    assert_eq!(buf, vec![0x10, 0x00]);
}

#[test]
fn encode_any_value_int_zero_is_preserved() {
    let mut buf = Vec::new();
    encode_any_value(&mut buf, &AnyValue::Int(0));
    // Must encode: tag=0x18, value=0x00
    assert_eq!(buf, vec![0x18, 0x00]);
}

#[test]
fn encode_any_value_double_zero_is_preserved() {
    let mut buf = Vec::new();
    encode_any_value(&mut buf, &AnyValue::Double(0.0));
    // Must encode: tag=0x21 (field 4, wire type 1), then 8 zero bytes
    assert_eq!(buf, vec![0x21, 0, 0, 0, 0, 0, 0, 0, 0]);
}

#[test]
fn encode_any_value_int() {
    let mut buf = Vec::new();
    encode_any_value(&mut buf, &AnyValue::Int(42));
    assert_eq!(buf, vec![0x18, 0x2A]);
}

#[test]
fn encode_any_value_double_pi() {
    let mut buf = Vec::new();
    encode_any_value(&mut buf, &AnyValue::Double(std::f64::consts::PI));
    // field 4, wire type 1 (fixed64) → tag = 0x21
    assert_eq!(buf[0], 0x21);
    let bits = u64::from_le_bytes(buf[1..9].try_into().unwrap());
    assert_eq!(f64::from_bits(bits), std::f64::consts::PI);
}

#[test]
fn encode_any_value_bytes() {
    let data = vec![0xDE, 0xAD, 0xBE, 0xEF];
    let mut buf = Vec::new();
    encode_any_value(&mut buf, &AnyValue::Bytes(data.clone()));
    // field 7, wire type 2 → tag = (7 << 3) | 2 = 0x3A
    assert_eq!(buf[0], 0x3A);
    assert_eq!(buf[1], 4);
    assert_eq!(&buf[2..6], &data);
}
