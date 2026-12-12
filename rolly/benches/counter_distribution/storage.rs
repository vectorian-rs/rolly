//! Warmed, two-label counter fixtures. Only the baseline is a public Rolly
//! counter. No prototype supports series insertion while writers are running.

#[path = "../../src/metrics/attributes.rs"]
mod attributes;
use attributes::{
    attrs_hash_unordered, attrs_match, owned_attrs, unique_attrs, IdentityBuildHasher, STACK_ATTRS,
};
use rolly::bench::{collect_metrics, Attrs, CounterDataPoint, MetricSnapshot};
use rolly::{Counter, MetricsRegistry};
use std::collections::HashMap;
use std::sync::atomic::{AtomicI64, Ordering::Relaxed};
use std::sync::Mutex;

const NAME: &str = "requests_total";
pub const KINDS: [&str; 4] = ["mutex", "labels8", "stripes8", "frozen1"];
type Labels<'a> = [(&'a str, &'a str); 2];
type Map<P> = HashMap<u64, (Attrs, P), IdentityBuildHasher>;
pub fn labels(route: &str) -> Labels<'_> {
    [("route", route), ("status", "200")]
}
pub fn routes(n: usize) -> Vec<String> {
    (0..n).map(|id| format!("/route/{id:03}")).collect()
}

pub trait Store: Sync {
    fn add(&self, writer: usize, delta: u64, labels: &Labels<'_>);
    fn snapshot(&self) -> Vec<MetricSnapshot>;
}

struct Current(MetricsRegistry, Counter);
impl Store for Current {
    fn add(&self, _: usize, delta: u64, attrs: &Labels<'_>) {
        self.1.add(delta, attrs);
    }
    fn snapshot(&self) -> Vec<MetricSnapshot> {
        collect_metrics(&self.0)
    }
}

fn snapshot(points: Vec<CounterDataPoint>) -> Vec<MetricSnapshot> {
    vec![MetricSnapshot::Counter {
        name: NAME.into(),
        description: String::new(),
        unit: String::new(),
        data_points: points,
    }]
}

fn with_key<R>(attrs: &Labels<'_>, f: impl FnOnce(u64, &[(&str, &str)]) -> R) -> R {
    let mut stack = [("", ""); STACK_ATTRS];
    let attrs = unique_attrs(attrs, &mut stack);
    f(attrs_hash_unordered(&attrs), &attrs)
}

fn insert<P: Default>(map: &mut Map<P>, key: u64, attrs: &[(&str, &str)]) {
    // Refuse the fixture, rather than silently merging a full-hash collision.
    assert!(map
        .insert(key, (owned_attrs(attrs), P::default()))
        .is_none());
}

#[repr(align(128))]
#[derive(Default)]
struct Padded<T>(T);
#[derive(Default)]
struct Shards([Padded<Mutex<Map<i64>>>; 8]);
impl Store for Shards {
    fn add(&self, _: usize, delta: u64, attrs: &Labels<'_>) {
        with_key(attrs, |key, attrs| {
            let mut map = self.0[key as usize % 8].0.lock().unwrap();
            let (stored, count) = map.get_mut(&key).unwrap();
            assert!(attrs_match(stored, attrs));
            *count = count.saturating_add(clamp(delta));
        });
    }
    fn snapshot(&self) -> Vec<MetricSnapshot> {
        let mut points = Vec::new();
        for shard in &self.0 {
            let map = shard.0.lock().unwrap();
            points.extend(map.values().map(|(attrs, n)| (attrs.clone(), *n, None)));
        }
        snapshot(points)
    }
}

// Both atomic variants use the SAME immutable directory and label check.
// frozen1 isolates removing directory locks from spreading writes across cells.
struct Frozen<const N: usize>(Map<Box<[Padded<AtomicI64>; N]>>);
impl<const N: usize> Store for Frozen<N> {
    fn add(&self, writer: usize, delta: u64, attrs: &Labels<'_>) {
        with_key(attrs, |key, attrs| {
            let (stored, cells) = self.0.get(&key).unwrap();
            assert!(attrs_match(stored, attrs));
            cells[writer % N]
                .0
                .update(Relaxed, Relaxed, |n| n.saturating_add(clamp(delta)));
        });
    }
    fn snapshot(&self) -> Vec<MetricSnapshot> {
        snapshot(
            self.0
                .values()
                .map(|(attrs, cells)| {
                    let total = cells
                        .iter()
                        .fold(0_i64, |n, cell| n.saturating_add(cell.0.load(Relaxed)));
                    (attrs.clone(), total, None)
                })
                .collect(),
        )
    }
}
fn clamp(delta: u64) -> i64 {
    i64::try_from(delta).unwrap_or(i64::MAX)
}

pub fn build(kind: &str, routes: &[String]) -> Box<dyn Store> {
    match kind {
        "mutex" => {
            let registry = MetricsRegistry::new();
            let counter = registry.counter(NAME, "");
            for route in routes {
                counter.add(0, &labels(route));
            }
            Box::new(Current(registry, counter))
        }
        "labels8" => {
            let mut shards = Shards::default();
            for route in routes {
                with_key(&labels(route), |key, attrs| {
                    insert(shards.0[key as usize % 8].0.get_mut().unwrap(), key, attrs)
                });
            }
            Box::new(shards)
        }
        "stripes8" => Box::new(frozen::<8>(routes)),
        "frozen1" => Box::new(frozen::<1>(routes)),
        _ => unreachable!(),
    }
}
fn frozen<const N: usize>(routes: &[String]) -> Frozen<N>
where
    [Padded<AtomicI64>; N]: Default,
{
    let mut map = Map::default();
    for route in routes {
        with_key(&labels(route), |key, attrs| insert(&mut map, key, attrs));
    }
    Frozen(map)
}

// Outside measured collection: check the whole series identity, not just a
// grand total (which could hide wrong-shard or duplicate-point bugs).
pub fn values(snapshots: &[MetricSnapshot], routes: &[String]) -> Vec<i64> {
    let [MetricSnapshot::Counter {
        name, data_points, ..
    }] = snapshots
    else {
        panic!("expected exactly one counter")
    };
    assert_eq!(name, NAME);
    let mut values = vec![-1; routes.len()];
    for (attrs, n, _) in data_points {
        let id: usize = attrs[0].1.strip_prefix("/route/").unwrap().parse().unwrap();
        assert!(attrs_match(attrs, &labels(&routes[id])));
        assert_eq!(values[id], -1, "duplicate point");
        values[id] = *n;
    }
    assert!(values.iter().all(|n| *n >= 0), "missing or negative point");
    values
}
