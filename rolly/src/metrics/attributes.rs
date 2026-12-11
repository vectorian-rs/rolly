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

pub(super) const STACK_ATTRS: usize = 16;
type Pair<'a> = (&'a str, &'a str);

/// Normalize to sorted, unique keys, retaining the last value for each key.
pub(super) fn unique_attrs<'a, 'b>(
    attrs: &'a [Pair<'b>],
    stack: &'a mut [Pair<'b>; STACK_ATTRS],
) -> Cow<'a, [Pair<'b>]> {
    if attrs.windows(2).all(|pair| pair[0].0 < pair[1].0) {
        return Cow::Borrowed(attrs);
    }

    if attrs.len() <= stack.len() {
        let stack = &mut stack[..attrs.len()];
        stack.copy_from_slice(attrs);
        // Stable insertion sort; bounded by STACK_ATTRS and never allocates.
        for i in 1..stack.len() {
            let item = stack[i];
            let mut j = i;
            while j > 0 && stack[j - 1].0 > item.0 {
                stack[j] = stack[j - 1];
                j -= 1;
            }
            stack[j] = item;
        }
        let len = keep_last(stack);
        return Cow::Borrowed(&stack[..len]);
    }

    let mut sorted = attrs.to_vec();
    sorted.sort_by_key(|&(key, _)| key);
    let len = keep_last(&mut sorted);
    sorted.truncate(len);
    Cow::Owned(sorted)
}

fn keep_last(pairs: &mut [Pair<'_>]) -> usize {
    let mut unique = 0;
    for i in 0..pairs.len() {
        if unique > 0 && pairs[unique - 1].0 == pairs[i].0 {
            pairs[unique - 1] = pairs[i];
        } else {
            pairs[unique] = pairs[i];
            unique += 1;
        }
    }
    unique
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

/// Own attribute pairs already normalized by [`unique_attrs`], wrapped in Arc
/// for zero-copy snapshots.
pub(super) fn owned_attrs(attrs: &[(&str, &str)]) -> Arc<Vec<(String, String)>> {
    debug_assert!(attrs.windows(2).all(|pair| pair[0].0 < pair[1].0));
    Arc::new(
        attrs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect(),
    )
}

/// Compare canonical attribute sets, distinguishing real hash collisions.
pub(super) fn attrs_match(stored: &[(String, String)], incoming: &[(&str, &str)]) -> bool {
    stored.len() == incoming.len()
        && stored
            .iter()
            .zip(incoming)
            .all(|((sk, sv), (ik, iv))| sk == ik && sv == iv)
}
