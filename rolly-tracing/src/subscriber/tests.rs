use super::*;
use tracing::Level;

#[test]
fn missing_or_empty_stderr_filter_defaults_to_info() {
    for spec in [None, Some(""), Some(" , ")] {
        let filter = stderr_filter(spec).unwrap();
        assert!(filter.would_enable("app", &Level::INFO));
        assert!(!filter.would_enable("app", &Level::DEBUG));
    }
}

#[test]
fn unsupported_stderr_filter_is_rejected() {
    for spec in [
        "app=invalid",
        "[request]=debug",
        "warn,[request{tenant_id=42}]=debug",
    ] {
        assert!(stderr_filter(Some(spec)).is_err(), "{spec:?}");
    }
}

#[test]
fn stderr_filter_accepts_levels_and_target_prefixes() {
    assert!(!stderr_filter(Some("off"))
        .unwrap()
        .would_enable("app", &Level::ERROR));
    for spec in ["warn,app=debug", " warn , app=debug ", "warn,,app=debug,"] {
        let filter = stderr_filter(Some(spec)).unwrap();
        assert!(filter.would_enable("app::db", &Level::DEBUG), "{spec:?}");
        assert!(filter.would_enable("other", &Level::WARN), "{spec:?}");
        assert!(!filter.would_enable("other", &Level::INFO), "{spec:?}");
    }
    assert!(stderr_filter(Some("info,"))
        .unwrap()
        .would_enable("app", &Level::INFO));
    assert!(!stderr_filter(Some("app=debug"))
        .unwrap()
        .would_enable("other", &Level::ERROR));
}
