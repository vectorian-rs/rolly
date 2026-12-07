/// Generate a 128-bit trace ID.
///
/// If a request ID is provided (e.g. CloudFront `x-amz-cf-id`, or any
/// `x-request-id` / `x-amzn-trace-id` header), derive deterministically
/// via BLAKE3. This lets multiple services that see the same request ID
/// produce the same trace ID without coordination.
///
/// If `None`, empty, or `"-"`, falls back to a random UUID v4.
pub fn generate_trace_id(request_id: Option<&str>) -> [u8; 16] {
    match request_id {
        Some(id) if !id.is_empty() && id != "-" => {
            let hash = blake3::hash(id.as_bytes());
            let mut trace_id = [0u8; 16];
            trace_id.copy_from_slice(&hash.as_bytes()[..16]);
            trace_id
        }
        _ => {
            use rand::{rngs::OsRng, TryRngCore};

            let mut trace_id = [0; 16];
            OsRng
                .try_fill_bytes(&mut trace_id)
                .expect("failed to obtain randomness for trace ID");
            // Preserve the UUID v4 version and RFC variant in network byte order.
            trace_id[6] = (trace_id[6] & 0x0f) | 0x40;
            trace_id[8] = (trace_id[8] & 0x3f) | 0x80;
            trace_id
        }
    }
}

/// Generate a random 64-bit span ID.
pub fn generate_span_id() -> [u8; 8] {
    let mut span_id = [0u8; 8];
    rand::fill(&mut span_id);
    span_id
}

/// Encode bytes as lowercase hex. Used for trace_id/span_id display.
pub fn hex_encode(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut s = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        s.push(HEX[(b >> 4) as usize] as char);
        s.push(HEX[(b & 0x0f) as usize] as char);
    }
    s
}

#[cfg(test)]
mod tests;

#[cfg(kani)]
mod kani_proofs {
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
}
