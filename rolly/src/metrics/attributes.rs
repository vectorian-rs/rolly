//! Attribute ownership, hashing, and collision checks for metric series.

use std::borrow::Cow;
use std::hash::{BuildHasherDefault, Hasher};
use std::sync::Arc;

/// Pass-through hasher for pre-hashed u64 keys. Avoids double-hashing in
/// `HashMap<u64, ..>` where keys are already well-distributed FNV-1a hashes.
#[derive(Default)]
pub(super) struct IdentityHasher(u64);

impl Hasher for IdentityHasher {
    fn finish(&self) -> u64 {
        self.0
    }
    fn write(&mut self, _bytes: &[u8]) {
        unreachable!("IdentityHasher only supports write_u64");
    }
    fn write_u64(&mut self, n: u64) {
        self.0 = n;
    }
}

pub(super) type IdentityBuildHasher = BuildHasherDefault<IdentityHasher>;

/// Normalize duplicate keys before using attributes as a series identity.
/// The last value for a key wins. Sorted and small unique inputs borrow the
/// original slice; large unsorted inputs sort once rather than scan quadratically.
pub(super) fn unique_attrs<'a, 'b>(
    attrs: &'a [(&'b str, &'b str)],
) -> Cow<'a, [(&'b str, &'b str)]> {
    if attrs.windows(2).all(|pair| pair[0].0 < pair[1].0)
        || (attrs.len() <= 8
            && attrs
                .iter()
                .enumerate()
                .all(|(i, (key, _))| !attrs[..i].iter().any(|(earlier, _)| earlier == key)))
    {
        return Cow::Borrowed(attrs);
    }

    let mut sorted = attrs.to_vec();
    // Stable sort preserves the input order for equal keys.
    sorted.sort_by_key(|&(key, _)| key);
    sorted.dedup_by(|later, earlier| {
        if later.0 == earlier.0 {
            *earlier = *later;
            true
        } else {
            false
        }
    });
    Cow::Owned(sorted)
}

/// Order-independent hash of attribute pairs using commutative wrapping-add of
/// per-pair FNV-1a hashes. Single pass, zero allocations.
pub(super) fn attrs_hash_unordered(attrs: &[(&str, &str)]) -> u64 {
    const FNV_OFFSET: u64 = 0xcbf29ce484222325;
    const FNV_PRIME: u64 = 0x100000001b3;

    let mut combined: u64 = 0;
    for &(k, v) in attrs {
        let mut h: u64 = FNV_OFFSET;
        for byte in k.as_bytes() {
            h ^= *byte as u64;
            h = h.wrapping_mul(FNV_PRIME);
        }
        // separator so ("ab","c") != ("a","bc")
        h ^= 0xff;
        h = h.wrapping_mul(FNV_PRIME);
        for byte in v.as_bytes() {
            h ^= *byte as u64;
            h = h.wrapping_mul(FNV_PRIME);
        }
        combined = combined.wrapping_add(h);
    }
    combined
}

/// Sort and own attribute pairs, wrapped in Arc for zero-copy snapshots.
pub(super) fn owned_attrs(attrs: &[(&str, &str)]) -> Arc<Vec<(String, String)>> {
    let mut owned: Vec<(String, String)> = attrs
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
    owned.sort();
    Arc::new(owned)
}

/// Check whether stored attrs match incoming attrs (order-independent).
/// Returns false on hash collision (different attr sets with same hash).
///
/// Fast path: if incoming is already sorted (common case when callers
/// are consistent), comparison is O(n) with zero allocation.
pub(super) fn attrs_match(stored: &[(String, String)], incoming: &[(&str, &str)]) -> bool {
    if stored.len() != incoming.len() {
        return false;
    }
    // Try direct comparison first (zero-alloc if incoming is already sorted)
    let direct_match = stored
        .iter()
        .zip(incoming.iter())
        .all(|((sk, sv), (ik, iv))| sk.as_str() == *ik && sv.as_str() == *iv);
    if direct_match {
        return true;
    }
    // Fallback: sort incoming for order-independent comparison
    let mut incoming_sorted: Vec<(&str, &str)> = incoming.to_vec();
    incoming_sorted.sort();
    stored
        .iter()
        .zip(incoming_sorted.iter())
        .all(|((sk, sv), (ik, iv))| sk.as_str() == *ik && sv.as_str() == *iv)
}
