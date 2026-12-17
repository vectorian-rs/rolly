use super::*;
use proptest::{prop_assert, prop_assert_eq};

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

#[test]
fn hex_to_bytes_16_valid() {
    let result = hex_to_bytes_16("0102030405060708090a0b0c0d0e0f10");
    assert_eq!(
        result,
        Some([1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16])
    );
}

#[test]
fn hex_to_bytes_16_wrong_length() {
    assert!(hex_to_bytes_16("0102").is_none());
}

#[test]
fn hex_to_bytes_16_invalid_chars() {
    assert!(hex_to_bytes_16("zz02030405060708090a0b0c0d0e0f10").is_none());
}

#[test]
fn should_sample_rate_1_always_samples() {
    for i in 0u8..=255 {
        let mut trace_id = [0u8; 16];
        trace_id[0] = i;
        assert!(should_sample(trace_id, 1.0));
    }
}

#[test]
fn should_sample_rate_0_never_samples() {
    for i in 0u8..=255 {
        let mut trace_id = [0u8; 16];
        trace_id[0] = i;
        assert!(!should_sample(trace_id, 0.0));
    }
}

#[test]
fn should_sample_is_deterministic() {
    let trace_id = [
        0xaa, 0xbb, 0xcc, 0xdd, 0x11, 0x22, 0x33, 0x44, 0, 0, 0, 0, 0, 0, 0, 0,
    ];
    let result1 = should_sample(trace_id, 0.5);
    let result2 = should_sample(trace_id, 0.5);
    assert_eq!(result1, result2, "same trace_id must produce same decision");
}

#[test]
fn should_sample_respects_rate_approximately() {
    let mut sampled = 0u64;
    let total = 10_000u64;
    for i in 0..total {
        let hash = blake3::hash(&i.to_le_bytes());
        let mut trace_id = [0u8; 16];
        trace_id.copy_from_slice(&hash.as_bytes()[..16]);
        if should_sample(trace_id, 0.5) {
            sampled += 1;
        }
    }
    let ratio = sampled as f64 / total as f64;
    assert!(
        (0.45..=0.55).contains(&ratio),
        "expected ~50% sampled, got {:.1}%",
        ratio * 100.0
    );
}

proptest::proptest! {
    #[test]
    fn hex_to_bytes_16_roundtrip(s in "\\PC{0,64}") {
        let result = hex_to_bytes_16(&s);
        let is_valid_hex_32 = s.len() == 32 && s.chars().all(|c| c.is_ascii_hexdigit());
        if is_valid_hex_32 {
            let bytes = result.unwrap();
            let roundtrip = hex_encode(&bytes);
            prop_assert_eq!(roundtrip, s.to_ascii_lowercase());
        } else {
            prop_assert!(result.is_none());
        }
    }
}
