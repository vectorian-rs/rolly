//! Reads the standard OpenTelemetry environment variables into a
//! [`TelemetryConfig`]. See [`TelemetryConfig::from_env`].

use super::{Compression, TelemetryConfig};

/// Headers the exporter sets itself; a configured value would corrupt the request.
const RESERVED_HEADERS: [&str; 6] = [
    "connection",
    "content-encoding",
    "content-length",
    "content-type",
    "host",
    "transfer-encoding",
];

/// Signal-specific endpoint variables and the path their URL must end with.
const SIGNAL_ENDPOINTS: [(&str, &str); 3] = [
    ("OTEL_EXPORTER_OTLP_TRACES_ENDPOINT", "/v1/traces"),
    ("OTEL_EXPORTER_OTLP_LOGS_ENDPOINT", "/v1/logs"),
    ("OTEL_EXPORTER_OTLP_METRICS_ENDPOINT", "/v1/metrics"),
];

/// Variables rolly reads no value from, and what to use instead.
const UNSUPPORTED: [(&str, &str); 10] = [
    (
        "OTEL_EXPORTER_OTLP_TRACES_HEADERS",
        "set OTEL_EXPORTER_OTLP_HEADERS",
    ),
    (
        "OTEL_EXPORTER_OTLP_LOGS_HEADERS",
        "set OTEL_EXPORTER_OTLP_HEADERS",
    ),
    (
        "OTEL_EXPORTER_OTLP_METRICS_HEADERS",
        "set OTEL_EXPORTER_OTLP_HEADERS",
    ),
    (
        "OTEL_EXPORTER_OTLP_TRACES_COMPRESSION",
        "set OTEL_EXPORTER_OTLP_COMPRESSION",
    ),
    (
        "OTEL_EXPORTER_OTLP_LOGS_COMPRESSION",
        "set OTEL_EXPORTER_OTLP_COMPRESSION",
    ),
    (
        "OTEL_EXPORTER_OTLP_METRICS_COMPRESSION",
        "set OTEL_EXPORTER_OTLP_COMPRESSION",
    ),
    (
        "OTEL_EXPORTER_OTLP_TIMEOUT",
        "set the exporter's export_timeout in code",
    ),
    (
        "OTEL_EXPORTER_OTLP_TRACES_TIMEOUT",
        "set the exporter's export_timeout in code",
    ),
    (
        "OTEL_EXPORTER_OTLP_LOGS_TIMEOUT",
        "set the exporter's export_timeout in code",
    ),
    (
        "OTEL_EXPORTER_OTLP_METRICS_TIMEOUT",
        "set the exporter's export_timeout in code",
    ),
];

const PROTOCOLS: [&str; 4] = [
    "OTEL_EXPORTER_OTLP_PROTOCOL",
    "OTEL_EXPORTER_OTLP_TRACES_PROTOCOL",
    "OTEL_EXPORTER_OTLP_LOGS_PROTOCOL",
    "OTEL_EXPORTER_OTLP_METRICS_PROTOCOL",
];

/// Build a config from the defaults and the variables `lookup` returns.
/// Returns the warnings to print; none of them include a header value.
pub(super) fn read(lookup: impl Fn(&str) -> Option<String>) -> (TelemetryConfig, Vec<String>) {
    // An empty variable counts as unset.
    let get = |name: &str| {
        lookup(name)
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty())
    };
    let mut config = TelemetryConfig::default();
    let mut warnings = Vec::new();

    if let Some(value) = get("OTEL_RESOURCE_ATTRIBUTES") {
        match parse_list(&value) {
            Some(attributes) => {
                for (key, value) in attributes {
                    match key.as_str() {
                        "service.name" => config.service_name = value,
                        "service.version" => config.service_version = value,
                        "deployment.environment.name" | "deployment.environment" => {
                            config.environment = value
                        }
                        _ => config.resource_attributes.push((key, value)),
                    }
                }
            }
            None => warnings.push(invalid_list("OTEL_RESOURCE_ATTRIBUTES")),
        }
    }
    if let Some(name) = get("OTEL_SERVICE_NAME") {
        config.service_name = name;
    }

    let endpoints = [
        &mut config.otlp_traces_endpoint,
        &mut config.otlp_logs_endpoint,
        &mut config.otlp_metrics_endpoint,
    ];
    let generic =
        get("OTEL_EXPORTER_OTLP_ENDPOINT").map(|url| url.trim_end_matches('/').to_string());
    for (endpoint, (variable, path)) in endpoints.into_iter().zip(SIGNAL_ENDPOINTS) {
        *endpoint = generic.clone();
        if let Some(url) = get(variable) {
            // rolly appends the signal path to a base URL.
            match url.strip_suffix(path) {
                Some(base) => *endpoint = Some(base.to_string()),
                None => warnings.push(format!("ignoring {variable}: the URL must end with {path}")),
            }
        }
    }

    if let Some(value) = get("OTEL_EXPORTER_OTLP_HEADERS") {
        match parse_list(&value).filter(|headers| headers.iter().all(valid_header)) {
            Some(headers) => config.otlp_headers = headers,
            None => warnings.push(format!(
                "{} (header names must be HTTP tokens other than {}, and values must not contain control characters)",
                invalid_list("OTEL_EXPORTER_OTLP_HEADERS"),
                RESERVED_HEADERS.join(", "),
            )),
        }
    }

    if let Some(value) = get("OTEL_EXPORTER_OTLP_COMPRESSION") {
        if value.eq_ignore_ascii_case("gzip") {
            config.otlp_compression = Compression::Gzip;
        } else if value.eq_ignore_ascii_case("none") {
            config.otlp_compression = Compression::None;
        } else {
            warnings.push(format!(
                "ignoring OTEL_EXPORTER_OTLP_COMPRESSION={value:?}: expected gzip or none"
            ));
        }
    }

    for variable in PROTOCOLS {
        if let Some(value) = get(variable) {
            if value != "http/protobuf" {
                warnings.push(format!(
                    "ignoring {variable}={value:?}: rolly only sends http/protobuf"
                ));
            }
        }
    }
    for (variable, instead) in UNSUPPORTED {
        if get(variable).is_some() {
            warnings.push(format!("ignoring {variable}: not supported; {instead}"));
        }
    }

    (config, warnings)
}

/// Never echo the value: it may hold credentials.
fn invalid_list(variable: &str) -> String {
    format!("ignoring {variable}: expected key=value pairs separated by commas, with percent-encoded values")
}

/// Parse `key1=value1,key2=value2` with percent-encoded keys and values.
/// Returns `None` if any entry is invalid: the whole list is discarded.
fn parse_list(value: &str) -> Option<Vec<(String, String)>> {
    value
        .split(',')
        .map(str::trim)
        .filter(|entry| !entry.is_empty())
        .map(|entry| {
            let (key, value) = entry.split_once('=')?;
            let key = percent_decode(key.trim())?;
            let value = percent_decode(value.trim())?;
            (!key.is_empty()).then_some((key, value))
        })
        .collect()
}

fn percent_decode(text: &str) -> Option<String> {
    let bytes = text.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            let hex = bytes.get(i + 1..i + 3)?;
            if !hex.iter().all(u8::is_ascii_hexdigit) {
                return None;
            }
            decoded.push(u8::from_str_radix(std::str::from_utf8(hex).ok()?, 16).ok()?);
            i += 3;
        } else {
            decoded.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(decoded).ok()
}

/// The rules the HTTP client enforces, checked here so that a bad variable
/// is ignored instead of failing exporter start.
fn valid_header((name, value): &(String, String)) -> bool {
    let token = |b: &u8| b.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(b);
    !name.is_empty()
        && name.bytes().all(|b| token(&b))
        && !RESERVED_HEADERS.contains(&name.to_ascii_lowercase().as_str())
        && value
            .bytes()
            .all(|b| b == b'\t' || (b >= 0x20 && b != 0x7f))
}

#[cfg(test)]
mod tests;
