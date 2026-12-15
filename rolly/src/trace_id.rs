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
        let rng = slot.as_mut()?;
        // Any 8-byte request, including span IDs, can use one uniform
        // generator word instead of the bulk fill path.
        if bytes.len() == 8 {
            bytes.copy_from_slice(&rng.next_u64().to_le_bytes());
        } else {
            rng.fill_bytes(bytes);
        }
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
#[inline]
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
#[inline]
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
    decode_hex::<16, false>(s.as_bytes())
}

// Look up both nibbles without a data-dependent branch for every random
// digit. Only the W3C wire format requires lowercase; local fields accept both.
const fn digits(lowercase_only: bool) -> [u8; 256] {
    let mut table = [u8::MAX; 256];
    let mut i = 0;
    while i < table.len() {
        let c = i as u8;
        if !(lowercase_only && c.is_ascii_uppercase()) {
            if let Some(value) = hex_nibble(c) {
                table[i] = value;
            }
        }
        i += 1;
    }
    table
}

pub(crate) fn decode_hex<const N: usize, const LOWERCASE_ONLY: bool>(
    bytes: &[u8],
) -> Option<[u8; N]> {
    if bytes.len() != 2 * N {
        return None;
    }
    let table = const { &digits(LOWERCASE_ONLY) };
    let mut result = [0; N];
    let mut seen = 0;
    for (out, &[hi, lo]) in result.iter_mut().zip(bytes.as_chunks::<2>().0) {
        let hi = table[usize::from(hi)];
        let lo = table[usize::from(lo)];
        seen |= hi | lo;
        *out = hi << 4 | lo;
    }
    // Check both digits before shifting could discard an invalid high bit.
    (seen < 16).then_some(result)
}

const fn hex_nibble(b: u8) -> Option<u8> {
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
#[inline]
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
mod kani_proofs;
