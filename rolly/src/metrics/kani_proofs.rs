use super::attributes::attrs_hash_unordered;
use super::instruments::bucket_index;

// Mask independent symbolic bytes: every ASCII string of length N is still
// possible, and setup only needs to unwind one short array at a time.
struct Ascii<const N: usize>([u8; N]);

impl<const N: usize> Ascii<N> {
    fn any() -> Self {
        Self(core::array::from_fn(|_| kani::any::<u8>() & 0x7f))
    }

    fn as_str(&self) -> &str {
        core::str::from_utf8(&self.0).unwrap()
    }

    fn prefix(&self) -> &str {
        let len: usize = kani::any();
        kani::assume(len <= N);
        &self.as_str()[..len]
    }
}

/// Hashing never panics for up to three pairs of independent 0..=3-byte ASCII strings.
#[kani::proof]
#[kani::unwind(5)]
fn attrs_hash_no_panic() {
    let count: usize = kani::any();
    kani::assume(count <= 3);
    let bytes = Ascii::<3>::any;
    let (k0, v0, k1, v1, k2, v2) = (bytes(), bytes(), bytes(), bytes(), bytes(), bytes());
    let all = [
        (k0.prefix(), v0.prefix()),
        (k1.prefix(), v1.prefix()),
        (k2.prefix(), v2.prefix()),
    ];
    let _ = attrs_hash_unordered(&all[..count]);
}

/// Swapping two attribute pairs of two-byte ASCII strings does not change the hash.
#[kani::proof]
#[kani::unwind(4)]
fn attrs_hash_order_independent() {
    let bytes = Ascii::<2>::any;
    let (k0, v0, k1, v1) = (bytes(), bytes(), bytes(), bytes());
    let a = (k0.as_str(), v0.as_str());
    let b = (k1.as_str(), v1.as_str());
    assert!(attrs_hash_unordered(&[a, b]) == attrs_hash_unordered(&[b, a]));
}

/// Empty attrs always hashes to 0.
#[kani::proof]
fn attrs_hash_empty_is_zero() {
    let empty: &[(&str, &str)] = &[];
    assert!(attrs_hash_unordered(empty) == 0);
}

/// `bucket_index` (the function `Histogram::observe` uses) never panics,
/// returns a valid bucket for any finite value and sorted finite boundaries,
/// and places the value by inclusive upper bounds: every boundary before the
/// bucket is below the value, and every boundary from the bucket on is at or
/// above it.
#[kani::proof]
#[kani::unwind(5)]
fn bucket_index_valid_and_inclusive() {
    let count: usize = kani::any();
    kani::assume(count <= 3);

    let b0: f64 = kani::any();
    let b1: f64 = kani::any();
    let b2: f64 = kani::any();

    // Boundaries must be finite and sorted ascending (as in real histogram setup)
    kani::assume(b0.is_finite() && b1.is_finite() && b2.is_finite());
    kani::assume(b0 <= b1 && b1 <= b2);

    let boundaries = [b0, b1, b2];
    let bounds = &boundaries[..count];

    let value: f64 = kani::any();
    kani::assume(value.is_finite());

    let idx = bucket_index(bounds, value);
    // bucket_counts has len = boundaries.len() + 1
    assert!(idx <= count);
    for (i, &bound) in bounds.iter().enumerate() {
        if i < idx {
            assert!(bound < value);
        } else {
            assert!(value <= bound);
        }
    }
}

/// A value exactly on a boundary stays in the bucket that boundary closes.
#[kani::proof]
#[kani::unwind(4)]
fn bucket_index_exact_boundary() {
    assert!(bucket_index(&[1.0, 5.0], 5.0) == 1);
    assert!(bucket_index(&[1.0, 5.0], 1.0) == 0);
}
