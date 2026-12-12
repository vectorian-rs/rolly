//! Compile-time benchmark controls; all three paths write the same Row
//! visited by the real registry's collector. No timed Arc clone.
use super::*;

/// A pre-admitted row for separating lookup work from the counter update.
pub struct WarmRow<'a> {
    store: &'a Striped,
    pinned: Arc<Bucket>,
    row: Arc<Row>,
}

impl<'a> WarmRow<'a> {
    pub(in crate::metrics) fn new(store: &'a Striped, attrs: &[(&str, &str)]) -> Self {
        let mut stack = [("", ""); STACK_ATTRS];
        let attrs = unique_attrs(attrs, &mut stack);
        let key = attrs_hash_unordered(&attrs);
        let pinned = store.slot(key).load_full().unwrap();
        let row = find(&pinned, key, &attrs).unwrap().clone();
        Self { store, pinned, row }
    }

    /// Normalize, hash and check attributes; optionally skip loading the live bucket.
    pub fn lookup<const PIN: bool>(&self, attrs: &[(&str, &str)], value: u64) {
        let mut stack = [("", ""); STACK_ATTRS];
        let attrs = unique_attrs(attrs, &mut stack);
        let key = attrs_hash_unordered(&attrs);
        let guard;
        let bucket = if PIN {
            &self.pinned
        } else {
            guard = self.store.slot(key).load();
            guard.as_deref().unwrap()
        };
        let row = find(bucket, key, &attrs).unwrap();
        row.add(i64::try_from(value).unwrap_or(i64::MAX), None);
    }

    /// Separate diagnostic only. Count reevaluations of the saturating
    /// atomic update closure locally; a retry isn't a hardware cache miss.
    pub fn counted_bound(&self, n: i64) -> (usize, u64) {
        STRIPE.with(|&i| {
            let mut attempts = 0;
            self.row.cells()[i].0.update(Relaxed, Relaxed, |v| {
                attempts += 1;
                v.saturating_add(n)
            });
            (i, attempts - 1)
        })
    }

    /// Increment the same row without looking it up.
    pub fn bound(&self, value: u64) {
        self.row.add(i64::try_from(value).unwrap_or(i64::MAX), None);
    }
}
