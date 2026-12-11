use super::TelemetryGuard;

#[test]
fn a_guard_without_an_exporter_has_no_stats() {
    let guard = TelemetryGuard::new(None, vec![], None);
    assert!(guard.exporter_stats().is_none());
}
