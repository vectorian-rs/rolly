//! One requests_total in a real registry. Fixtures are built before timing.
use rolly::metrics::{BoundCounter, RowStorage};
use rolly::{Counter, MetricsRegistry};

pub fn labels(route: &str) -> [(&str, &str); 2] {
    [("route", route), ("status", "200")]
}
pub fn routes(n: usize) -> Vec<String> {
    (0..n).map(|i| format!("/r{i:03}")).collect()
}

pub struct Fixture {
    pub registry: MetricsRegistry,
    pub counter: Counter,
    pub handles: Vec<BoundCounter>,
}
pub fn build(mode: &str, routes: &[String], capture: bool) -> Fixture {
    let registry = MetricsRegistry::with_options(256, capture);
    let default = match mode {
        "ordinary" => None,
        "bm" => Some(RowStorage::Mutex),
        "ba" | "select-all" | "select-hot" => Some(RowStorage::Atomic),
        "bs" | "lookup" | "stripe-hot" | "rebind" => Some(RowStorage::Striped),
        _ => panic!("unknown fixture"),
    };
    let counter = match default {
        None => registry.counter("requests_total", ""),
        Some(s) => registry.bindable_counter("requests_total", "", Default::default(), s),
    };
    let mut handles = vec![];
    for (i, route) in routes.iter().enumerate() {
        let a = labels(route);
        match mode {
            "bm" | "ba" | "bs" => handles.push(counter.bind(&a).unwrap()),
            "select-all" | "select-hot" | "stripe-hot" if i == 0 => {
                handles.push(counter.bind_with_storage(&a, RowStorage::Striped).unwrap())
            }
            "select-all" => handles.push(counter.bind(&a).unwrap()),
            _ => counter.add(0, &a),
        }
    }
    Fixture {
        registry,
        counter,
        handles,
    }
}
