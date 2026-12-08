use super::*;

#[test]
fn debug_shows_header_names_but_not_values() {
    let config = TelemetryConfig {
        otlp_headers: vec![("x-api-key".into(), "secret-token".into())],
        ..Default::default()
    };
    let debug = format!("{config:?}");
    assert!(debug.contains("x-api-key"), "{debug}");
    assert!(debug.contains("<redacted>"), "{debug}");
    assert!(!debug.contains("secret-token"), "{debug}");
}
