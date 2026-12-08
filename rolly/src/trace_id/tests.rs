use super::*;

#[test]
fn deterministic_for_same_request_id() {
    let id1 = generate_trace_id(Some("abc123"));
    let id2 = generate_trace_id(Some("abc123"));
    assert_eq!(id1, id2);
}

#[test]
fn different_request_ids_produce_different_trace_ids() {
    let id1 = generate_trace_id(Some("abc123"));
    let id2 = generate_trace_id(Some("xyz789"));
    assert_ne!(id1, id2);
}

#[test]
fn fallback_ids_keep_uuid_v4_version_and_variant() {
    for request_id in [None, Some(""), Some("-")] {
        let id = generate_trace_id(request_id).unwrap();
        assert_eq!(id[6] >> 4, 4);
        assert_eq!(id[8] >> 6, 0b10);
        assert_ne!(Some(id), generate_trace_id(request_id));
    }
}

#[test]
fn dash_treated_as_none() {
    let id1 = generate_trace_id(Some("-"));
    let id2 = generate_trace_id(Some("-"));
    assert_ne!(id1, id2);
}

#[test]
fn empty_string_treated_as_none() {
    let id1 = generate_trace_id(Some(""));
    let id2 = generate_trace_id(Some(""));
    assert_ne!(id1, id2);
}

#[test]
fn span_id_is_nonzero() {
    let id = generate_span_id().unwrap();
    assert_ne!(id, [0u8; 8]);
}

#[test]
fn span_ids_are_unique() {
    let id1 = generate_span_id();
    let id2 = generate_span_id();
    assert_ne!(id1, id2);
}

#[test]
fn hex_encode_works() {
    assert_eq!(hex_encode(&[0x0A, 0xFF, 0x00]), "0aff00");
    assert_eq!(hex_encode(&[]), "");
}
