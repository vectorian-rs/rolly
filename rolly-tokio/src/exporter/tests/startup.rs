use super::support::test_config;
use crate::exporter::*;
use crate::ExporterLimits;

#[test]
fn exporter_debug_omits_urls_and_header_values() {
    let mut config = ExporterConfig::default();
    let url =
        Some("https://secret-user:secret-password@example.com/v1?token=secret-query".to_owned());
    config.traces_url = url.clone();
    config.logs_url = url.clone();
    config.metrics_url = url;
    config.headers = [("authorization", "secret-header")].into();
    let debug = format!("{config:?}");
    assert!(!debug.contains("secret-"));
    assert!(debug.contains("traces_enabled: true") && debug.contains("authorization"));
}

#[test]
fn http_client_start_error_preserves_the_transport_cause() {
    use std::error::Error;

    let cause = reqwest::Client::builder()
        .user_agent("\n")
        .build()
        .unwrap_err();
    let error = StartError::HttpClient(HttpClientError(cause));
    let wrapper = error
        .source()
        .unwrap()
        .downcast_ref::<HttpClientError>()
        .unwrap();
    assert!(wrapper.source().unwrap().is::<reqwest::Error>());

    // Each layer adds its own text; no message repeats another.
    let mut chain = vec![error.to_string()];
    let mut next = error.source();
    while let Some(layer) = next {
        chain.push(layer.to_string());
        next = layer.source();
    }
    assert_eq!(
        chain[..2],
        [
            "failed to build HTTP client",
            "HTTP transport initialization failed"
        ]
    );
    let distinct: std::collections::BTreeSet<_> = chain.iter().collect();
    assert_eq!(distinct.len(), chain.len(), "{chain:?}");
}

#[test]
fn exporter_config_with_batch_settings() {
    let config = ExporterConfig {
        traces_url: None,
        logs_url: None,
        metrics_url: None,
        batch_size: 100,
        flush_interval: Duration::from_millis(500),
        max_concurrent_exports: 2,
        ..ExporterConfig::default()
    };
    assert_eq!(config.batch_size, 100);
    assert_eq!(config.flush_interval, Duration::from_millis(500));
    assert_eq!(config.max_concurrent_exports, 2);
}

#[tokio::test]
async fn invalid_headers_fail_start_without_echoing_values() {
    let result = Exporter::start_unchecked(
        ExporterConfig {
            headers: [("x-api-key", "secret\ntoken")].into(),
            ..test_config(Some("http://127.0.0.1:1/v1/traces".into()), None)
        },
        ExporterLimits::default(),
    );
    let Err(error @ StartError::InvalidConfig(_)) = result else {
        panic!("expected InvalidConfig");
    };
    assert!(!error.to_string().contains("secret"), "{error}");
}
