use super::*;

fn read_vars(vars: &[(&str, &str)]) -> (TelemetryConfig, Vec<String>) {
    read(|name| {
        vars.iter()
            .find(|(key, _)| *key == name)
            .map(|(_, value)| value.to_string())
    })
}

fn pairs(list: &[(&str, &str)]) -> Vec<(String, String)> {
    list.iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
}

#[test]
fn no_variables_gives_the_defaults_with_export_off() {
    let (config, warnings) = read_vars(&[]);
    assert!(warnings.is_empty());
    assert_eq!(config.service_name, TelemetryConfig::default().service_name);
    assert_eq!(config.otlp_traces_endpoint, None);
    assert_eq!(config.otlp_logs_endpoint, None);
    assert_eq!(config.otlp_metrics_endpoint, None);
    assert!(config.otlp_headers.is_empty());
    assert_eq!(config.otlp_compression, Compression::None);
}

#[test]
fn empty_variables_count_as_unset() {
    let (config, warnings) = read_vars(&[
        ("OTEL_SERVICE_NAME", ""),
        ("OTEL_EXPORTER_OTLP_ENDPOINT", "  "),
        ("OTEL_EXPORTER_OTLP_COMPRESSION", ""),
    ]);
    assert!(warnings.is_empty());
    assert_eq!(config.service_name, TelemetryConfig::default().service_name);
    assert_eq!(config.otlp_traces_endpoint, None);
}

#[test]
fn generic_endpoint_appends_signal_paths_before_the_query() {
    let (config, warnings) = read_vars(&[(
        "OTEL_EXPORTER_OTLP_ENDPOINT",
        "https://otlp.example:4318/base/?tenant=abc",
    )]);
    assert!(warnings.is_empty());
    for (endpoint, path) in [
        (config.otlp_traces_endpoint, "/v1/traces"),
        (config.otlp_logs_endpoint, "/v1/logs"),
        (config.otlp_metrics_endpoint, "/v1/metrics"),
    ] {
        assert_eq!(
            endpoint.unwrap().resolve(path),
            format!("https://otlp.example:4318/base{path}?tenant=abc")
        );
    }
}

#[test]
fn signal_endpoints_override_generic_with_complete_urls() {
    let (config, warnings) = read_vars(&[
        ("OTEL_EXPORTER_OTLP_ENDPOINT", "http://collector:4318"),
        (
            "OTEL_EXPORTER_OTLP_TRACES_ENDPOINT",
            "https://traces.example/custom/?tenant=one",
        ),
        ("OTEL_EXPORTER_OTLP_LOGS_ENDPOINT", "https://logs.example"),
    ]);
    // Used as-is, with a warning because it has no path.
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert!(warnings[0].starts_with("OTEL_EXPORTER_OTLP_LOGS_ENDPOINT has no path"));
    assert_eq!(
        config.otlp_traces_endpoint.unwrap().resolve("/v1/traces"),
        "https://traces.example/custom/?tenant=one"
    );
    assert_eq!(
        config.otlp_logs_endpoint.unwrap().resolve("/v1/logs"),
        "https://logs.example"
    );
    assert_eq!(
        config.otlp_metrics_endpoint.unwrap().resolve("/v1/metrics"),
        "http://collector:4318/v1/metrics"
    );
}

#[test]
fn signal_endpoint_alone_enables_only_that_signal() {
    let url = "http://[::1]:4318/v1/metrics?tenant=example";
    let (config, warnings) = read_vars(&[("OTEL_EXPORTER_OTLP_METRICS_ENDPOINT", url)]);
    assert!(warnings.is_empty());
    assert_eq!(config.otlp_metrics_endpoint, Some(OtlpEndpoint::full(url)));
    assert_eq!(config.otlp_traces_endpoint, None);
    assert_eq!(config.otlp_logs_endpoint, None);
}

#[test]
fn headers_are_split_trimmed_and_percent_decoded() {
    let (config, warnings) = read_vars(&[(
        "OTEL_EXPORTER_OTLP_HEADERS",
        " x-honeycomb-team = abc123 ,Authorization=Basic%20dXNlcjpwYXNz,, x-empty=",
    )]);
    assert!(warnings.is_empty());
    assert_eq!(
        config.otlp_headers,
        OtlpHeaders::from([
            ("x-honeycomb-team", "abc123"),
            ("Authorization", "Basic dXNlcjpwYXNz"),
            ("x-empty", ""),
        ])
    );
}

#[test]
fn any_invalid_header_discards_all_without_echoing_values() {
    for value in [
        "good=1,missing-equals",
        "good=1,bad%zz=2",
        "good=1,=no-name",
        "good=1,bad name=secret-token",
        "good=1,x-bad=secret%0Atoken",
        "good=1,content-type=text/plain",
        "good=1,Host=example",
        "good=1,x-bad=%FF",
    ] {
        let (config, warnings) = read_vars(&[("OTEL_EXPORTER_OTLP_HEADERS", value)]);
        assert!(config.otlp_headers.is_empty(), "{value}");
        assert_eq!(warnings.len(), 1, "{value}");
        assert!(warnings[0].contains("OTEL_EXPORTER_OTLP_HEADERS"));
        assert!(!warnings[0].contains("secret"), "{}", warnings[0]);
    }
}

#[test]
fn resource_attributes_fill_service_fields_and_the_rest_in_order() {
    let (config, warnings) = read_vars(&[(
        "OTEL_RESOURCE_ATTRIBUTES",
        "service.name=from-attrs,service.version=1.2.3,deployment.environment.name=prod,\
         service.instance.id=pod-7,team=a%2Cb",
    )]);
    assert!(warnings.is_empty());
    assert_eq!(config.service_name, "from-attrs");
    assert_eq!(config.service_version, "1.2.3");
    assert_eq!(config.environment, "prod");
    assert_eq!(
        config.resource_attributes,
        pairs(&[("service.instance.id", "pod-7"), ("team", "a,b")])
    );
}

#[test]
fn legacy_environment_key_sets_environment_and_is_kept() {
    let (config, _) = read_vars(&[("OTEL_RESOURCE_ATTRIBUTES", "deployment.environment=staging")]);
    assert_eq!(config.environment, "staging");
    assert_eq!(
        config.resource_attributes,
        pairs(&[("deployment.environment", "staging")])
    );
}

#[test]
fn service_name_variable_overrides_resource_attribute() {
    let (config, _) = read_vars(&[
        ("OTEL_RESOURCE_ATTRIBUTES", "service.name=from-attrs"),
        ("OTEL_SERVICE_NAME", "from-name"),
    ]);
    assert_eq!(config.service_name, "from-name");
}

#[test]
fn invalid_resource_attributes_are_discarded_whole() {
    let (config, warnings) = read_vars(&[("OTEL_RESOURCE_ATTRIBUTES", "service.name=x,broken")]);
    assert_eq!(config.service_name, TelemetryConfig::default().service_name);
    assert!(config.resource_attributes.is_empty());
    assert_eq!(warnings.len(), 1);
}

#[test]
fn compression_accepts_gzip_and_none_only() {
    let compression = |value| read_vars(&[("OTEL_EXPORTER_OTLP_COMPRESSION", value)]);
    assert_eq!(compression("gzip").0.otlp_compression, Compression::Gzip);
    assert_eq!(compression("GZIP").0.otlp_compression, Compression::Gzip);
    assert_eq!(compression("none").0.otlp_compression, Compression::None);
    let (config, warnings) = compression("zstd");
    assert_eq!(config.otlp_compression, Compression::None);
    assert_eq!(warnings.len(), 1);
}

#[test]
fn unsupported_protocols_and_variables_warn() {
    let (_, warnings) = read_vars(&[
        ("OTEL_EXPORTER_OTLP_PROTOCOL", "http/protobuf"),
        ("OTEL_EXPORTER_OTLP_TRACES_PROTOCOL", "grpc"),
        ("OTEL_EXPORTER_OTLP_LOGS_HEADERS", "api-key=secret"),
        ("OTEL_EXPORTER_OTLP_TIMEOUT", "5000"),
    ]);
    assert_eq!(warnings.len(), 3, "{warnings:?}");
    assert!(warnings
        .iter()
        .any(|w| w.contains("OTEL_EXPORTER_OTLP_TRACES_PROTOCOL")));
    assert!(warnings
        .iter()
        .any(|w| w.contains("OTEL_EXPORTER_OTLP_LOGS_HEADERS")));
    assert!(warnings
        .iter()
        .any(|w| w.contains("OTEL_EXPORTER_OTLP_TIMEOUT")));
    assert!(warnings.iter().all(|w| !w.contains("secret")));
}

#[test]
fn malformed_generic_endpoints_are_ignored_with_a_warning() {
    for url in [
        "collector without a scheme",
        "collector:4318",
        "ftp://collector:4318",
        "http://",
        "http:///v1",
        "http://:4318",
        "http://collector:",
        "http://collector:0",
        "http://collector:99999",
        "http://collector:43a8",
        "http://collector/#secret",
        "http://[::1/",
        "http://[]:4318",
        "http://bad host",
    ] {
        let (config, warnings) = read_vars(&[("OTEL_EXPORTER_OTLP_ENDPOINT", url)]);
        assert_eq!(config.otlp_traces_endpoint, None, "{url}");
        assert_eq!(config.otlp_logs_endpoint, None, "{url}");
        assert_eq!(config.otlp_metrics_endpoint, None, "{url}");
        assert_eq!(warnings.len(), 1, "{url}");
        assert!(warnings[0].contains("OTEL_EXPORTER_OTLP_ENDPOINT"), "{url}");
        assert!(!warnings[0].contains("secret"), "{}", warnings[0]);
    }
}

#[test]
fn valid_generic_endpoints_keep_their_path() {
    for (url, base) in [
        ("http://collector", "http://collector"),
        (
            "HTTPS://Collector.Example:443/",
            "HTTPS://Collector.Example:443",
        ),
        (
            "https://otlp.example/base/path/",
            "https://otlp.example/base/path",
        ),
        ("http://[::1]:4318", "http://[::1]:4318"),
        ("http://127.0.0.1:4318", "http://127.0.0.1:4318"),
        (
            "https://user:pass@otlp.example",
            "https://user:pass@otlp.example",
        ),
    ] {
        let (config, warnings) = read_vars(&[("OTEL_EXPORTER_OTLP_ENDPOINT", url)]);
        assert!(warnings.is_empty(), "{url}: {warnings:?}");
        assert_eq!(
            config.otlp_traces_endpoint.unwrap().resolve("/v1/traces"),
            format!("{base}/v1/traces"),
            "{url}"
        );
    }
}

#[test]
fn invalid_full_endpoint_falls_back_to_generic_without_echoing_credentials() {
    for url in [
        "https://example.test/other#/v1/traces",
        "example.test/v1/traces",
        "https://user:pass@/v1/traces",
        "https:///v1/traces",
        "http://[123]:4318/",
    ] {
        let (config, warnings) = read_vars(&[
            ("OTEL_EXPORTER_OTLP_ENDPOINT", "http://collector/base"),
            ("OTEL_EXPORTER_OTLP_TRACES_ENDPOINT", url),
        ]);
        assert_eq!(
            config.otlp_traces_endpoint,
            Some(OtlpEndpoint::base("http://collector/base"))
        );
        assert_eq!(warnings.len(), 1, "{url}");
        assert!(warnings[0].contains("OTEL_EXPORTER_OTLP_TRACES_ENDPOINT"));
        assert!(!warnings[0].contains("pass"), "{}", warnings[0]);
    }
}

#[test]
fn endpoint_debug_does_not_expose_userinfo_or_query() {
    let endpoint = OtlpEndpoint::full("https://user:secret@example.test/ingest?token=hidden");
    let debug = format!("{endpoint:?}");
    assert!(!debug.contains("secret"));
    assert!(!debug.contains("hidden"));
}

#[test]
fn signal_endpoint_without_a_path_is_used_with_a_warning() {
    for url in [
        "http://collector:4318",
        "http://collector:4318/",
        "http://collector:4318?tenant=a",
    ] {
        let (config, warnings) = read_vars(&[("OTEL_EXPORTER_OTLP_TRACES_ENDPOINT", url)]);
        assert_eq!(
            config.otlp_traces_endpoint,
            Some(OtlpEndpoint::full(url)),
            "{url}"
        );
        assert_eq!(warnings.len(), 1, "{url}: {warnings:?}");
        assert!(warnings[0].contains("OTEL_EXPORTER_OTLP_TRACES_ENDPOINT has no path"));
        assert!(
            !warnings[0].contains("collector:4318"),
            "{url}: echoed the URL"
        );
    }
    for url in [
        "http://collector:4318/v1/traces",
        "http://collector:4318/x?a=/",
    ] {
        let (_, warnings) = read_vars(&[("OTEL_EXPORTER_OTLP_TRACES_ENDPOINT", url)]);
        assert!(warnings.is_empty(), "{url}: {warnings:?}");
    }
}
