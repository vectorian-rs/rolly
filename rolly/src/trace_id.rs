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
pub(crate) fn random_bytes(bytes: &mut [u8]) -> Option<()> {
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
pub fn generate_trace_id(request_id: Option<&str>) -> Option<[u8; 16]> {
    if let Some(id) = request_id.filter(|id| !id.is_empty() && *id != "-") {
        let hash = blake3::hash(id.as_bytes());
        let mut trace_id = [0; 16];
        trace_id.copy_from_slice(&hash.as_bytes()[..16]);
        return (trace_id != [0; 16]).then_some(trace_id);
    }
    random_trace_id(random_bytes)
}

pub(crate) fn random_trace_id(fill: fn(&mut [u8]) -> Option<()>) -> Option<[u8; 16]> {
    let mut trace_id = [0; 16];
    fill(&mut trace_id)?;
    trace_id[6] = (trace_id[6] & 0x0f) | 0x40;
    trace_id[8] = (trace_id[8] & 0x3f) | 0x80;
    Some(trace_id)
}

/// A random, nonzero 64-bit span ID, or `None` when one cannot be generated.
pub fn generate_span_id() -> Option<[u8; 8]> {
    random_span_id(random_bytes)
}

pub(crate) fn random_span_id(fill: fn(&mut [u8]) -> Option<()>) -> Option<[u8; 8]> {
    let mut span_id = [0; 8];
    fill(&mut span_id)?;
    (span_id != [0; 8]).then_some(span_id)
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
