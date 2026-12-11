//! Create and parse trace context and make deterministic sampling decisions.

use std::cell::RefCell;

use rand::{
    rngs::{OsRng, StdRng},
    RngCore, SeedableRng,
};

thread_local! {
    static RNG: RefCell<Option<StdRng>> = const { RefCell::new(None) };
}

/// Seed each thread fallibly, then generate IDs without making a system call
/// per span. An unavailable seed is retried on the next span.
#[doc(hidden)]
pub fn random_bytes(bytes: &mut [u8]) -> Option<()> {
    RNG.try_with(|slot| {
        let mut slot = slot.try_borrow_mut().ok()?;
        if slot.is_none() {
            *slot = Some(StdRng::try_from_rng(&mut OsRng).ok()?);
        }
        slot.as_mut()?.fill_bytes(bytes);
        Some(())
    })
    .ok()
    .flatten()
}

/// A trace ID derived from a nonempty request ID, or a random UUID-v4-shaped
/// ID for `None`, empty input or `"-"`. Returns `None` if randomness is
/// unavailable or if the resulting deterministic ID would be all zero.
///
/// Random IDs come from a per-thread generator seeded once from the
/// operating system. After a `fork` without `exec`, parent and child
/// continue the forking thread's generator and produce the same IDs.
#[cfg(any(test, feature = "_bench"))]
pub fn generate_trace_id(request_id: Option<&str>) -> Option<[u8; 16]> {
    if let Some(id) = request_id.filter(|id| !id.is_empty() && *id != "-") {
        let hash = blake3::hash(id.as_bytes());
        let mut trace_id = [0; 16];
        trace_id.copy_from_slice(&hash.as_bytes()[..16]);
        return (trace_id != [0; 16]).then_some(trace_id);
    }
    random_trace_id(random_bytes)
}

#[doc(hidden)]
pub fn random_trace_id(fill: fn(&mut [u8]) -> Option<()>) -> Option<[u8; 16]> {
    let mut trace_id = [0; 16];
    fill(&mut trace_id)?;
    trace_id[6] = (trace_id[6] & 0x0f) | 0x40;
    trace_id[8] = (trace_id[8] & 0x3f) | 0x80;
    Some(trace_id)
}

/// A random, nonzero 64-bit span ID, or `None` when one cannot be generated.
#[cfg(any(test, feature = "_bench"))]
pub fn generate_span_id() -> Option<[u8; 8]> {
    random_span_id(random_bytes)
}

#[doc(hidden)]
pub fn random_span_id(fill: fn(&mut [u8]) -> Option<()>) -> Option<[u8; 8]> {
    let mut span_id = [0; 8];
    fill(&mut span_id)?;
    (span_id != [0; 8]).then_some(span_id)
}

/// Encode bytes as lowercase hex. Used for trace_id/span_id display.
#[cfg(any(test, kani, feature = "_bench"))]
pub fn hex_encode(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut s = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        s.push(HEX[(b >> 4) as usize] as char);
        s.push(HEX[(b & 0x0f) as usize] as char);
    }
    s
}

/// Parse a 32-character hex trace ID, as found in a `trace_id` field.
#[doc(hidden)]
pub fn hex_to_bytes_16(s: &str) -> Option<[u8; 16]> {
    if s.len() != 32 {
        return None;
    }
    let mut out = [0u8; 16];
    for (i, chunk) in s.as_bytes().chunks(2).enumerate() {
        let hi = hex_nibble(chunk[0])?;
        let lo = hex_nibble(chunk[1])?;
        out[i] = (hi << 4) | lo;
    }
    Some(out)
}

fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// Deterministic sampling decision based on trace_id.
/// Uses the first 8 bytes of trace_id as a u64, maps to [0.0, 1.0) and compares
/// against the sampling rate. The same trace_id always produces the same decision.
#[doc(hidden)]
pub fn should_sample(trace_id: [u8; 16], sampling_rate: f64) -> bool {
    if sampling_rate >= 1.0 {
        return true;
    }
    if sampling_rate <= 0.0 {
        return false;
    }
    let hash = u64::from_le_bytes(trace_id[..8].try_into().unwrap());
    let normalized = (hash as f64) / (u64::MAX as f64);
    normalized < sampling_rate
}

/// Nanoseconds since the Unix epoch, clamped to the OTLP timestamp range.
#[doc(hidden)]
pub fn now_nanos() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::SystemTime::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos()
        .try_into()
        .unwrap_or(u64::MAX)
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
}
