use super::*;
use proptest::prelude::*;

#[test]
fn varint_zero() {
    let mut buf = Vec::new();
    encode_varint(&mut buf, 0);
    assert_eq!(buf, vec![0x00]);
}

#[test]
fn varint_one() {
    let mut buf = Vec::new();
    encode_varint(&mut buf, 1);
    assert_eq!(buf, vec![0x01]);
}

#[test]
fn varint_127() {
    let mut buf = Vec::new();
    encode_varint(&mut buf, 127);
    assert_eq!(buf, vec![0x7F]);
}

#[test]
fn varint_128() {
    let mut buf = Vec::new();
    encode_varint(&mut buf, 128);
    assert_eq!(buf, vec![0x80, 0x01]);
}

#[test]
fn varint_300() {
    let mut buf = Vec::new();
    encode_varint(&mut buf, 300);
    assert_eq!(buf, vec![0xAC, 0x02]);
}

#[test]
fn string_field_encoding() {
    let mut buf = Vec::new();
    encode_string_field(&mut buf, 1, "hi");
    assert_eq!(buf, vec![0x0A, 0x02, b'h', b'i']);
}

#[test]
fn string_field_empty_is_skipped() {
    let mut buf = Vec::new();
    encode_string_field(&mut buf, 1, "");
    assert!(buf.is_empty());
}

#[test]
fn fixed64_encoding() {
    let mut buf = Vec::new();
    encode_fixed64_field(&mut buf, 1, 0x0102030405060708);
    assert_eq!(
        buf,
        vec![0x09, 0x08, 0x07, 0x06, 0x05, 0x04, 0x03, 0x02, 0x01]
    );
}

#[test]
fn fixed64_zero_is_skipped() {
    let mut buf = Vec::new();
    encode_fixed64_field(&mut buf, 1, 0);
    assert!(buf.is_empty());
}

#[test]
fn fixed64_always_encodes_zero() {
    let mut buf = Vec::new();
    encode_fixed64_field_always(&mut buf, 1, 0);
    assert_eq!(buf, vec![0x09, 0, 0, 0, 0, 0, 0, 0, 0]);
}

#[test]
fn varint_always_encodes_zero() {
    let mut buf = Vec::new();
    encode_varint_field_always(&mut buf, 2, 0);
    // tag = (2<<3)|0 = 0x10, value = 0x00
    assert_eq!(buf, vec![0x10, 0x00]);
}

#[test]
fn nested_message_encoding() {
    let mut inner = Vec::new();
    encode_string_field(&mut inner, 1, "ab");

    let mut buf = Vec::new();
    encode_message_field(&mut buf, 2, &inner);

    assert_eq!(buf, vec![0x12, 0x04, 0x0A, 0x02, b'a', b'b']);
}

#[test]
fn varint_field_encoding() {
    let mut buf = Vec::new();
    encode_varint_field(&mut buf, 3, 150);
    assert_eq!(buf, vec![0x18, 0x96, 0x01]);
}

#[test]
fn varint_field_zero_is_skipped() {
    let mut buf = Vec::new();
    encode_varint_field(&mut buf, 3, 0);
    assert!(buf.is_empty());
}

#[test]
fn bytes_field_encoding() {
    let mut buf = Vec::new();
    encode_bytes_field(&mut buf, 1, &[0xDE, 0xAD]);
    assert_eq!(buf, vec![0x0A, 0x02, 0xDE, 0xAD]);
}

#[test]
fn packed_fixed64_encoding() {
    let mut buf = Vec::new();
    encode_packed_fixed64_field(&mut buf, 6, &[1, 2, 3]);
    // tag = (6<<3)|2 = 0x32, length = 24 = 0x18
    assert_eq!(buf[0], 0x32);
    assert_eq!(buf[1], 0x18);
    assert_eq!(buf.len(), 2 + 24);
    // First value: 1 as LE fixed64
    assert_eq!(&buf[2..10], &1u64.to_le_bytes());
    assert_eq!(&buf[10..18], &2u64.to_le_bytes());
    assert_eq!(&buf[18..26], &3u64.to_le_bytes());
}

#[test]
fn packed_fixed64_empty_is_skipped() {
    let mut buf = Vec::new();
    encode_packed_fixed64_field(&mut buf, 6, &[]);
    assert!(buf.is_empty());
}

#[test]
fn packed_double_encoding() {
    let mut buf = Vec::new();
    encode_packed_double_field(&mut buf, 7, &[1.0, 2.5]);
    // tag = (7<<3)|2 = 0x3A, length = 16 = 0x10
    assert_eq!(buf[0], 0x3A);
    assert_eq!(buf[1], 0x10);
    assert_eq!(buf.len(), 2 + 16);
    assert_eq!(&buf[2..10], &1.0f64.to_bits().to_le_bytes());
    assert_eq!(&buf[10..18], &2.5f64.to_bits().to_le_bytes());
}

#[test]
fn packed_double_empty_is_skipped() {
    let mut buf = Vec::new();
    encode_packed_double_field(&mut buf, 7, &[]);
    assert!(buf.is_empty());
}

#[test]
fn encode_message_field_in_place_matches_original() {
    // Build with original approach
    let mut inner = Vec::new();
    encode_string_field(&mut inner, 1, "ab");
    let mut expected = Vec::new();
    encode_message_field(&mut expected, 2, &inner);

    // Build with in-place approach
    let mut actual = Vec::new();
    encode_message_field_in_place(&mut actual, 2, |buf| {
        encode_string_field(buf, 1, "ab");
    });

    assert_eq!(actual, expected);
}

#[test]
fn encode_message_field_in_place_empty_body_is_skipped() {
    let mut buf = Vec::new();
    encode_message_field_in_place(&mut buf, 2, |_buf| {
        // write nothing
    });
    assert!(buf.is_empty());
}

#[test]
fn encode_message_field_in_place_nested() {
    // Nested in-place: outer message containing inner message
    let mut expected_inner = Vec::new();
    encode_string_field(&mut expected_inner, 1, "hello");
    let mut expected_mid = Vec::new();
    encode_message_field(&mut expected_mid, 1, &expected_inner);
    let mut expected = Vec::new();
    encode_message_field(&mut expected, 2, &expected_mid);

    let mut actual = Vec::new();
    encode_message_field_in_place(&mut actual, 2, |buf| {
        encode_message_field_in_place(buf, 1, |buf| {
            encode_string_field(buf, 1, "hello");
        });
    });

    assert_eq!(actual, expected);
}

#[test]
fn encode_message_field_in_place_large_body() {
    // Body > 127 bytes requires multi-byte varint length
    let large_data = vec![0x42u8; 200];

    let mut expected = Vec::new();
    encode_message_field(&mut expected, 1, &large_data);

    let mut actual = Vec::new();
    encode_message_field_in_place(&mut actual, 1, |buf| {
        buf.extend_from_slice(&large_data);
    });

    assert_eq!(actual, expected);
}

#[test]
fn a_header_and_body_take_the_predicted_length_and_match_in_place_encoding() {
    for field in [1, 2, 15, 16, 2047, 2048] {
        for len in [0, 1, 127, 128, 16_383, 16_384, 2_097_152] {
            let body = vec![7u8; len];
            let mut in_place = Vec::new();
            encode_message_field_in_place(&mut in_place, field, |buf| buf.extend_from_slice(&body));
            let mut direct = Vec::new();
            if len > 0 {
                encode_length_delimited_header(&mut direct, field, len);
                direct.extend_from_slice(&body);
            }
            assert_eq!(direct, in_place, "field {field}, len {len}");
            assert_eq!(length_delimited_field_len(field, len), in_place.len());
        }
    }
}

/// Decode a varint from a byte slice, returning (value, bytes_consumed).
fn decode_varint(buf: &[u8]) -> (u64, usize) {
    let mut val: u64 = 0;
    let mut shift = 0;
    for (i, &b) in buf.iter().enumerate() {
        val |= ((b & 0x7F) as u64) << shift;
        if b & 0x80 == 0 {
            return (val, i + 1);
        }
        shift += 7;
    }
    panic!("unterminated varint");
}

proptest! {
    #[test]
    fn varint_field_has_valid_tag_and_value(val in 1u64..=u64::MAX) {
        // val > 0 because encode_varint_field skips zero
        let field_num = 1u32;
        let mut buf = Vec::new();
        encode_varint_field(&mut buf, field_num, val);

        // Decode the tag
        let (tag, tag_len) = decode_varint(&buf);
        let wire_type = tag & 0x07;
        let decoded_field = tag >> 3;
        prop_assert_eq!(wire_type, 0, "wire type should be VARINT (0)");
        prop_assert_eq!(decoded_field, field_num as u64);

        // Decode the value
        let (decoded_val, val_len) = decode_varint(&buf[tag_len..]);
        prop_assert_eq!(decoded_val, val);

        // Consumed all bytes
        prop_assert_eq!(tag_len + val_len, buf.len());
    }

    #[test]
    fn zero_is_skipped_for_any_field_number(field_num in 1u32..100) {
        let mut buf = Vec::new();
        encode_varint_field(&mut buf, field_num, 0);
        prop_assert!(buf.is_empty());
    }

    #[test]
    fn string_field_roundtrip(s in "\\PC{0,200}") {
        if s.is_empty() {
            // empty strings are skipped by proto3 convention
            let mut buf = Vec::new();
            encode_string_field(&mut buf, 1, &s);
            prop_assert!(buf.is_empty());
        } else {
            let mut buf = Vec::new();
            encode_string_field(&mut buf, 1, &s);

            // Decode tag
            let (tag, tag_len) = decode_varint(&buf);
            let wire_type = tag & 0x07;
            prop_assert_eq!(wire_type, 2, "wire type should be LENGTH_DELIMITED (2)");

            // Decode length prefix
            let (length, len_len) = decode_varint(&buf[tag_len..]);
            prop_assert_eq!(length as usize, s.len());

            // Verify body matches
            let body_start = tag_len + len_len;
            let body = &buf[body_start..];
            prop_assert_eq!(body, s.as_bytes());
        }
    }

    #[test]
    fn bytes_field_roundtrip(data in proptest::collection::vec(any::<u8>(), 0..300)) {
        let mut buf = Vec::new();
        encode_bytes_field(&mut buf, 1, &data);

        if data.is_empty() {
            prop_assert!(buf.is_empty());
        } else {
            // Decode tag
            let (tag, tag_len) = decode_varint(&buf);
            let wire_type = tag & 0x07;
            prop_assert_eq!(wire_type, 2);

            // Decode length prefix
            let (length, len_len) = decode_varint(&buf[tag_len..]);
            prop_assert_eq!(length as usize, data.len());

            // Verify body
            let body_start = tag_len + len_len;
            prop_assert_eq!(&buf[body_start..], &data[..]);
        }
    }

    #[test]
    fn message_field_in_place_matches_allocating(
        body in proptest::collection::vec(any::<u8>(), 0..500),
        field_num in 1u32..50
    ) {
        // Allocating approach
        let mut expected = Vec::new();
        encode_message_field(&mut expected, field_num, &body);

        // In-place approach
        let mut actual = Vec::new();
        encode_message_field_in_place(&mut actual, field_num, |buf| {
            buf.extend_from_slice(&body);
        });

        prop_assert_eq!(actual, expected);
    }

    #[test]
    fn string_field_various_field_numbers(
        field_num in 1u32..1000,
        s in "[a-z]{1,20}"
    ) {
        let mut buf = Vec::new();
        encode_string_field(&mut buf, field_num, &s);

        let (tag, tag_len) = decode_varint(&buf);
        let decoded_field = tag >> 3;
        let wire_type = tag & 0x07;
        prop_assert_eq!(decoded_field, field_num as u64);
        prop_assert_eq!(wire_type, 2);

        let (length, len_len) = decode_varint(&buf[tag_len..]);
        prop_assert_eq!(length as usize, s.len());
        prop_assert_eq!(tag_len + len_len + s.len(), buf.len());
    }
}
