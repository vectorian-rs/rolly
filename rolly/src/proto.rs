//! Protobuf wire primitives used by the OTLP encoders.

/// Wire types per protobuf spec.
const WIRE_TYPE_VARINT: u8 = 0;
const WIRE_TYPE_FIXED64: u8 = 1;
const WIRE_TYPE_LENGTH_DELIMITED: u8 = 2;

/// Encode a varint (LEB128) into the buffer.
fn encode_varint(buf: &mut Vec<u8>, mut val: u64) {
    while val >= 0x80 {
        buf.push((val as u8) | 0x80);
        val >>= 7;
    }
    buf.push(val as u8);
}

/// Encode a field tag (field number + wire type).
fn encode_tag(buf: &mut Vec<u8>, field_number: u32, wire_type: u8) {
    encode_varint(buf, ((field_number as u64) << 3) | wire_type as u64);
}

/// Encode a varint field (tag + varint value).
/// Follows proto3 convention: skips the field if val == 0.
pub(crate) fn encode_varint_field(buf: &mut Vec<u8>, field: u32, val: u64) {
    if val == 0 {
        return;
    }
    encode_tag(buf, field, WIRE_TYPE_VARINT);
    encode_varint(buf, val);
}

/// Encode a varint field unconditionally, even if val == 0.
/// Use for fields where zero is a meaningful value (e.g. bool false, int 0).
pub(crate) fn encode_varint_field_always(buf: &mut Vec<u8>, field: u32, val: u64) {
    encode_tag(buf, field, WIRE_TYPE_VARINT);
    encode_varint(buf, val);
}

/// Encode a string field (tag + length + UTF-8 bytes).
/// Skips the field if the string is empty (proto3 default).
pub(crate) fn encode_string_field(buf: &mut Vec<u8>, field: u32, s: &str) {
    if s.is_empty() {
        return;
    }
    encode_bytes_field(buf, field, s.as_bytes());
}

/// Encode a bytes field (tag + length + raw bytes).
/// Skips the field if the slice is empty (proto3 default).
pub(crate) fn encode_bytes_field(buf: &mut Vec<u8>, field: u32, data: &[u8]) {
    if data.is_empty() {
        return;
    }
    encode_tag(buf, field, WIRE_TYPE_LENGTH_DELIMITED);
    encode_varint(buf, data.len() as u64);
    buf.extend_from_slice(data);
}

/// Encode a fixed64 field (tag + 8 bytes little-endian).
/// Skips the field if val == 0 (proto3 default).
pub(crate) fn encode_fixed64_field(buf: &mut Vec<u8>, field: u32, val: u64) {
    if val == 0 {
        return;
    }
    encode_tag(buf, field, WIRE_TYPE_FIXED64);
    buf.extend_from_slice(&val.to_le_bytes());
}

/// Encode a fixed64 field unconditionally, even if val == 0.
pub(crate) fn encode_fixed64_field_always(buf: &mut Vec<u8>, field: u32, val: u64) {
    encode_tag(buf, field, WIRE_TYPE_FIXED64);
    buf.extend_from_slice(&val.to_le_bytes());
}

/// Encode a packed repeated fixed64 field (tag + length + concatenated 8-byte LE values).
/// Skips the field if the slice is empty.
pub(crate) fn encode_packed_fixed64_field(buf: &mut Vec<u8>, field: u32, values: &[u64]) {
    if values.is_empty() {
        return;
    }
    encode_tag(buf, field, WIRE_TYPE_LENGTH_DELIMITED);
    encode_varint(buf, (values.len() * 8) as u64);
    for &v in values {
        buf.extend_from_slice(&v.to_le_bytes());
    }
}

/// Encode a packed repeated double field (tag + length + concatenated 8-byte LE values).
/// Skips the field if the slice is empty.
pub(crate) fn encode_packed_double_field(buf: &mut Vec<u8>, field: u32, values: &[f64]) {
    if values.is_empty() {
        return;
    }
    encode_tag(buf, field, WIRE_TYPE_LENGTH_DELIMITED);
    encode_varint(buf, (values.len() * 8) as u64);
    for &v in values {
        buf.extend_from_slice(&v.to_bits().to_le_bytes());
    }
}

/// Encode a nested message field (tag + length + message bytes).
/// Skips the field if the message is empty.
#[cfg(any(test, feature = "_bench"))]
pub fn encode_message_field(buf: &mut Vec<u8>, field: u32, msg: &[u8]) {
    if msg.is_empty() {
        return;
    }
    encode_tag(buf, field, WIRE_TYPE_LENGTH_DELIMITED);
    encode_varint(buf, msg.len() as u64);
    buf.extend_from_slice(msg);
}

/// Encode a nested message field in-place using a closure.
///
/// Instead of allocating a temporary `Vec<u8>` for the message body,
/// this writes the tag, reserves space for the length, lets the closure
/// write the body directly into `buf`, then patches the length.
///
/// Skips the field entirely if the closure produces an empty body.
pub fn encode_message_field_in_place<F>(buf: &mut Vec<u8>, field: u32, f: F)
where
    F: FnOnce(&mut Vec<u8>),
{
    // Write tag
    encode_tag(buf, field, WIRE_TYPE_LENGTH_DELIMITED);
    let tag_end = buf.len();

    // Reserve 5 bytes for the length (max varint32 size)
    const MAX_LEN_BYTES: usize = 5;
    buf.extend_from_slice(&[0u8; MAX_LEN_BYTES]);
    let body_start = buf.len();

    // Let the closure write the body
    f(buf);

    let body_len = buf.len() - body_start;

    if body_len == 0 {
        // Empty body — remove the tag + reserved length bytes
        buf.truncate(tag_end - varint_tag_len(field));
        return;
    }

    // Encode the actual length as a varint into a small stack buffer
    let mut len_buf = [0u8; MAX_LEN_BYTES];
    let varint_len = encode_varint_to_slice(&mut len_buf, body_len as u64);

    if varint_len < MAX_LEN_BYTES {
        debug_assert!(
            tag_end + varint_len <= body_start,
            "varint overwrites body: tag_end={}, varint_len={}, body_start={}",
            tag_end,
            varint_len,
            body_start
        );
        buf.copy_within(body_start..body_start + body_len, tag_end + varint_len);
        buf[tag_end..tag_end + varint_len].copy_from_slice(&len_buf[..varint_len]);
        buf.truncate(tag_end + varint_len + body_len);
    } else {
        // Exactly 5 bytes — just overwrite in place
        buf[tag_end..tag_end + MAX_LEN_BYTES].copy_from_slice(&len_buf);
    }
}

/// Encode a varint into a fixed-size slice, returning the number of bytes written.
fn encode_varint_to_slice(out: &mut [u8; 5], mut val: u64) -> usize {
    let mut i = 0;
    while val >= 0x80 {
        out[i] = (val as u8) | 0x80;
        val >>= 7;
        i += 1;
    }
    out[i] = val as u8;
    i + 1
}

/// Return the number of bytes a varint-encoded tag occupies.
fn varint_tag_len(field: u32) -> usize {
    varint_len((field as u64) << 3 | WIRE_TYPE_LENGTH_DELIMITED as u64)
}

/// Number of bytes `val` takes as a varint.
fn varint_len(val: u64) -> usize {
    (64 - (val | 1).leading_zeros() as usize).div_ceil(7)
}

/// Encoded size of a length-delimited field with a body of `len` bytes, or
/// 0 for an empty body, which is skipped.
pub(crate) fn length_delimited_field_len(field: u32, len: usize) -> usize {
    match len {
        0 => 0,
        len => varint_tag_len(field) + varint_len(len as u64) + len,
    }
}

/// Encode the tag and length of a length-delimited field whose `len`-byte
/// body the caller writes next.
pub(crate) fn encode_length_delimited_header(buf: &mut Vec<u8>, field: u32, len: usize) {
    encode_tag(buf, field, WIRE_TYPE_LENGTH_DELIMITED);
    encode_varint(buf, len as u64);
}

#[cfg(test)]
mod tests;

#[cfg(kani)]
mod kani_proofs {
    use super::*;

    #[kani::proof]
    #[kani::unwind(11)]
    fn encode_varint_no_panic() {
        let val: u64 = kani::any();
        let mut buf = Vec::new();
        encode_varint(&mut buf, val);
    }

    #[kani::proof]
    #[kani::unwind(11)]
    fn encode_varint_max_len() {
        let val: u64 = kani::any();
        let mut buf = Vec::new();
        encode_varint(&mut buf, val);
        assert!(buf.len() <= 10);
    }

    #[kani::proof]
    #[kani::unwind(7)]
    fn encode_tag_no_panic() {
        let field_number: u32 = kani::any();
        let wire_type: u8 = kani::any();
        let mut buf = Vec::new();
        encode_tag(&mut buf, field_number, wire_type);
    }

    #[kani::proof]
    fn encode_varint_field_zero_empty() {
        let field: u32 = kani::any();
        let mut buf = Vec::new();
        encode_varint_field(&mut buf, field, 0);
        assert!(buf.is_empty());
    }

    #[kani::proof]
    #[kani::unwind(7)]
    fn encode_varint_field_always_zero_nonempty() {
        let field: u32 = kani::any();
        let mut buf = Vec::new();
        encode_varint_field_always(&mut buf, field, 0);
        assert!(!buf.is_empty());
    }

    #[kani::proof]
    fn encode_bytes_field_empty_noop() {
        let field: u32 = kani::any();
        let mut buf = Vec::new();
        encode_bytes_field(&mut buf, field, &[]);
        assert!(buf.is_empty());
    }

    #[kani::proof]
    #[kani::unwind(7)]
    fn encode_fixed64_field_size() {
        let field: u32 = kani::any();
        let val: u64 = kani::any();
        kani::assume(val != 0);
        let mut buf = Vec::new();
        encode_fixed64_field(&mut buf, field, val);
        // Compute expected tag varint length
        let tag_val = ((field as u64) << 3) | WIRE_TYPE_FIXED64 as u64;
        let mut v = tag_val;
        let mut tag_len: usize = 1;
        while v >= 0x80 {
            v >>= 7;
            tag_len += 1;
        }
        assert!(buf.len() == tag_len + 8);
    }

    #[kani::proof]
    #[kani::unwind(6)]
    fn encode_varint_to_slice_no_panic() {
        let val: u64 = kani::any();
        kani::assume(val <= u32::MAX as u64);
        let mut out = [0u8; 5];
        let n = encode_varint_to_slice(&mut out, val);
        assert!(n >= 1 && n <= 5);
    }

    #[kani::proof]
    fn encode_packed_fixed64_empty_noop() {
        let field: u32 = kani::any();
        let mut buf = Vec::new();
        encode_packed_fixed64_field(&mut buf, field, &[]);
        assert!(buf.is_empty());
    }

    #[kani::proof]
    fn encode_packed_double_empty_noop() {
        let field: u32 = kani::any();
        let mut buf = Vec::new();
        encode_packed_double_field(&mut buf, field, &[]);
        assert!(buf.is_empty());
    }

    #[kani::proof]
    #[kani::unwind(8)]
    fn encode_message_field_in_place_no_panic() {
        let field: u32 = kani::any();
        kani::assume(field > 0 && field <= 100);
        let body: [u8; 4] = kani::any();
        let len: usize = kani::any();
        kani::assume(len <= 4);
        let mut buf = Vec::new();
        encode_message_field_in_place(&mut buf, field, |buf| {
            buf.extend_from_slice(&body[..len]);
        });
    }
}
