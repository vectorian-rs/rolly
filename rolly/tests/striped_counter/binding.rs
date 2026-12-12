use super::*;
use rolly::metrics::{BindError, RowStorage};

pub(super) const MODES: [RowStorage; 3] =
    [RowStorage::Mutex, RowStorage::Atomic, RowStorage::Striped];

#[test]
fn bound_and_dynamic_paths_share_canonical_identity_and_global_limit() {
    for mode in MODES {
        let r = MetricsRegistry::new();
        let options = InstrumentOptions::default().with_max_cardinality(2);
        let c = r.bindable_counter("requests_total", "", options, mode);
        let a = c.bind(A).unwrap();
        assert_eq!(a.storage(), mode);
        assert_eq!(count(&points(&r)[0]), 0);
        // The second series has the same full hash (not the same identity).
        let b = c.bind_with_storage(B, RowStorage::Striped).unwrap();
        a.add(1);
        b.add(4);
        let again = c
            .bind_with_storage(
                &[("e", "e"), ("a", "ignored"), ("a", "d")],
                RowStorage::Striped,
            )
            .unwrap();
        assert_eq!(again.storage(), mode);
        again.add(2);
        c.add(4, B);
        assert!(matches!(c.bind(&[]), Err(BindError::CardinalityLimit)));
        c.add(100, &[]);
        let mut totals: Vec<_> = points(&r).iter().map(count).collect();
        totals.sort();
        assert_eq!(totals, [3, 8]);
        drop((c, again));
        // Handles are shared, own their row and stay valid across thread exit.
        let h = a.clone();
        thread::scope(|s| {
            s.spawn(move || h.add(u64::MAX));
        });
        a.add(1);
        b.add(u64::MAX);
        assert!(points(&r).iter().all(|p| count(p) == i64::MAX));
    }
}

#[test]
fn first_registration_and_first_row_admission_win() {
    let r = MetricsRegistry::new();
    r.counter("requests_total", "");
    let c = r.bindable_counter("requests_total", "", Default::default(), RowStorage::Atomic);
    assert!(matches!(c.bind(A), Err(BindError::OrdinaryCounter)));

    let r = MetricsRegistry::new();
    let c = r.bindable_counter("requests_total", "", Default::default(), RowStorage::Atomic);
    c.add(3, A); // no silent migration even if bound later with a different policy
    let h = r
        .bindable_counter(
            "requests_total",
            "",
            Default::default(),
            RowStorage::Striped,
        )
        .bind_with_storage(A, RowStorage::Striped)
        .unwrap();
    assert_eq!(h.storage(), RowStorage::Atomic);
    h.add(1);
    assert_eq!(count(&points(&r)[0]), 4);
}

#[test]
fn concurrent_bind_and_dynamic_add_publish_exactly_one_row() {
    let r = MetricsRegistry::new();
    let c = r.bindable_counter(
        "requests_total",
        "",
        InstrumentOptions::default().with_max_cardinality(1),
        RowStorage::Atomic,
    );
    let start = Barrier::new(17);
    thread::scope(|s| {
        let handles: Vec<_> = (0..16)
            .map(|id| {
                let (c, b) = (&c, &start);
                s.spawn(move || {
                    b.wait();
                    if id % 2 == 0 {
                        c.add(1, A);
                    }
                    let h = c.bind_with_storage(A, MODES[id % 3]).unwrap();
                    for _ in 0..4000 {
                        h.add(1);
                    }
                    h.storage()
                })
            })
            .collect();
        start.wait();
        let mut prev = 0;
        while handles.iter().any(|h| !h.is_finished()) {
            let p = points(&r);
            if let [point] = p.as_slice() {
                let v = count(point);
                assert!(v >= prev);
                prev = v;
            } else {
                assert!(p.is_empty() && prev == 0);
            }
        }
        let storage = c.bind(A).unwrap().storage();
        for h in handles {
            assert_eq!(h.join().unwrap(), storage);
        }
    });
    let p = points(&r);
    assert_eq!(p.len(), 1);
    assert_eq!(count(&p[0]), 16 * 4000 + 8);
}

#[test]
fn zero_cardinality_fails_without_emitting_a_point() {
    let r = MetricsRegistry::with_max_cardinality(0);
    let c = r.bindable_counter(
        "requests_total",
        "",
        Default::default(),
        RowStorage::Striped,
    );
    assert!(matches!(c.bind(A), Err(BindError::CardinalityLimit)));
    assert!(points(&r).is_empty());
}
