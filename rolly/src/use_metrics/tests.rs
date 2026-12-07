use super::*;

#[test]
fn poll_once_does_not_panic() {
    let mut state = UseMetricsState::default();
    poll_once(&mut state);
}

#[cfg(target_os = "linux")]
#[test]
fn read_cpu_ticks_returns_values() {
    // A fresh process may not have accumulated a full CPU tick yet.
    assert!(
        read_cpu_ticks().is_some(),
        "CPU tick fields in /proc/self/stat should be readable and parseable on Linux"
    );
}

#[cfg(target_os = "linux")]
#[test]
fn read_rss_pages_returns_nonzero() {
    let result = read_rss_pages();
    assert!(
        result.is_some(),
        "/proc/self/statm should be readable on Linux"
    );
    assert!(
        result.unwrap() > 0,
        "RSS should be > 0 for a running process"
    );
}

#[cfg(target_os = "linux")]
#[test]
fn page_size_is_reasonable() {
    let ps = page_size_bytes();
    assert!(ps.is_some(), "sysconf should succeed");
    assert!(ps.unwrap() >= 4096, "page size should be at least 4096");
}

#[cfg(target_os = "linux")]
#[test]
fn clock_ticks_is_reasonable() {
    let ct = clock_ticks_per_sec();
    assert!(ct.is_some(), "sysconf should succeed");
    assert!(ct.unwrap() >= 100, "clock ticks should be at least 100");
}
