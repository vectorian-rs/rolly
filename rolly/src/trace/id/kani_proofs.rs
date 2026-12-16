use super::*;

#[kani::proof]
#[kani::unwind(6)]
fn hex_encode_output_length() {
    let len: usize = kani::any();
    kani::assume(len <= 4);
    let input: [u8; 4] = kani::any();
    let result = hex_encode(&input[..len]);
    assert!(result.len() == 2 * len);
}

#[kani::proof]
fn should_sample_boundary() {
    let trace_id: [u8; 16] = kani::any();
    // rate >= 1.0 → always true
    assert!(should_sample(trace_id, 1.0));
    // rate <= 0.0 → always false
    assert!(!should_sample(trace_id, 0.0));
    // rate 0.5 → exercises the hash path; no panics
    let _ = should_sample(trace_id, 0.5);
}

#[kani::proof]
fn hex_nibble_all_bytes() {
    let b: u8 = kani::any();
    let result = hex_nibble(b);
    if (b >= b'0' && b <= b'9') || (b >= b'a' && b <= b'f') || (b >= b'A' && b <= b'F') {
        assert!(result.is_some());
        assert!(result.unwrap() < 16);
    } else {
        assert!(result.is_none());
    }
}

#[kani::proof]
#[kani::unwind(2)]
fn hex_to_bytes_16_length_check() {
    let len: usize = kani::any();
    kani::assume(len <= 34);
    kani::assume(len != 32);
    let buf: [u8; 34] = [b'0'; 34];
    // SAFETY: all bytes are 0x30 ('0'), valid UTF-8
    let s = unsafe { core::str::from_utf8_unchecked(&buf[..len]) };
    assert!(hex_to_bytes_16(s).is_none());
}
