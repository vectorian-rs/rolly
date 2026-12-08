//! Reads the standard OpenTelemetry environment variables into a
//! [`TelemetryConfig`]. See [`TelemetryConfig::from_env`].

use super::{Compression, TelemetryConfig};
use crate::OtlpHeaders;

/// Signal-specific endpoint variables and the path their URL must end with.
const SIGNAL_ENDPOINTS: [(&str, &str); 3] = [
    ("OTEL_EXPORTER_OTLP_TRACES_ENDPOINT", "/v1/traces"),
    ("OTEL_EXPORTER_OTLP_LOGS_ENDPOINT", "/v1/logs"),
    ("OTEL_EXPORTER_OTLP_METRICS_ENDPOINT", "/v1/metrics"),
];

/// Variables rolly reads no value from, and what to use instead.
const UNSUPPORTED: [(&[&str], &str); 3] = [
    (
        &[
            "OTEL_EXPORTER_OTLP_TRACES_HEADERS",
            "OTEL_EXPORTER_OTLP_LOGS_HEADERS",
            "OTEL_EXPORTER_OTLP_METRICS_HEADERS",
        ],
        "set OTEL_EXPORTER_OTLP_HEADERS",
    ),
    (
        &[
            "OTEL_EXPORTER_OTLP_TRACES_COMPRESSION",
            "OTEL_EXPORTER_OTLP_LOGS_COMPRESSION",
            "OTEL_EXPORTER_OTLP_METRICS_COMPRESSION",
        ],
        "set OTEL_EXPORTER_OTLP_COMPRESSION",
    ),
    (
        &[
            "OTEL_EXPORTER_OTLP_TIMEOUT",
            "OTEL_EXPORTER_OTLP_TRACES_TIMEOUT",
            "OTEL_EXPORTER_OTLP_LOGS_TIMEOUT",
            "OTEL_EXPORTER_OTLP_METRICS_TIMEOUT",
        ],
        "set the exporter's export_timeout in code",
    ),
];

const PROTOCOLS: [&str; 4] = [
    "OTEL_EXPORTER_OTLP_PROTOCOL",
    "OTEL_EXPORTER_OTLP_TRACES_PROTOCOL",
    "OTEL_EXPORTER_OTLP_LOGS_PROTOCOL",
    "OTEL_EXPORTER_OTLP_METRICS_PROTOCOL",
];

const URL_RULES: &str = "an http:// or https:// URL with a host, an optional port, \
                         and no query, fragment or whitespace";

/// Build a config from the defaults and the variables `lookup` returns.
/// Returns the warnings to print; none of them include a header value or a
/// URL, which may carry credentials.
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
                        crate::constants::resource::DEPLOYMENT_ENVIRONMENT_NAME => {
                            config.environment = value
                        }
                        // The legacy key also sets the environment, and is
                        // sent as written so queries on it keep working.
                        "deployment.environment" => {
                            config.environment = value.clone();
                            config.resource_attributes.push((key, value));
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

    let generic = get("OTEL_EXPORTER_OTLP_ENDPOINT").and_then(|url| {
        if valid_url(&url) {
            Some(url.trim_end_matches('/').to_string())
        } else {
            warnings.push(format!(
                "ignoring OTEL_EXPORTER_OTLP_ENDPOINT: expected {URL_RULES}"
            ));
            None
        }
    });
    let endpoints = [
        &mut config.otlp_traces_endpoint,
        &mut config.otlp_logs_endpoint,
        &mut config.otlp_metrics_endpoint,
    ];
    for (endpoint, (variable, signal_path)) in endpoints.into_iter().zip(SIGNAL_ENDPOINTS) {
        *endpoint = generic.clone();
        if let Some(url) = get(variable) {
            // rolly appends the signal path to a base URL, so only a URL whose
            // path ends with it can be expressed. With no query or fragment,
            // the URL's suffix is its path's suffix.
            match url.strip_suffix(signal_path).filter(|_| valid_url(&url)) {
                Some(base) => *endpoint = Some(base.to_string()),
                None => warnings.push(format!(
                    "ignoring {variable}: expected {URL_RULES}, and a path ending in {signal_path}"
                )),
            }
        }
    }

    if let Some(value) = get("OTEL_EXPORTER_OTLP_HEADERS") {
        let headers = parse_list(&value).map(OtlpHeaders::from);
        match headers.filter(|headers| headers.validate().is_ok()) {
            Some(headers) => config.otlp_headers = headers,
            None => warnings.push(format!(
                "{} (see OtlpHeaders::validate for the rules)",
                invalid_list("OTEL_EXPORTER_OTLP_HEADERS")
            )),
        }
    }

    if let Some(value) = get("OTEL_EXPORTER_OTLP_COMPRESSION") {
        match value.to_ascii_lowercase().as_str() {
            "gzip" => config.otlp_compression = Compression::Gzip,
            "none" => config.otlp_compression = Compression::None,
            _ => warnings.push(format!(
                "ignoring OTEL_EXPORTER_OTLP_COMPRESSION={value:?}: expected gzip or none"
            )),
        }
    }

    for variable in PROTOCOLS {
        if let Some(value) = get(variable).filter(|value| value != "http/protobuf") {
            warnings.push(format!(
                "ignoring {variable}={value:?}: rolly only sends http/protobuf"
            ));
        }
    }
    for (variables, instead) in UNSUPPORTED {
        for variable in variables {
            if get(variable).is_some() {
                warnings.push(format!("ignoring {variable}: not supported; {instead}"));
            }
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

/// Whether `url` follows [`URL_RULES`]: an http(s) scheme, optional
/// userinfo, a host (or bracketed IPv6 literal), an optional nonzero port,
/// and an optional path. rolly appends the signal path, so a query or
/// fragment would end up before it.
fn valid_url(url: &str) -> bool {
    if url.contains(|c: char| c.is_whitespace() || c.is_control() || c == '?' || c == '#') {
        return false;
    }
    let Some((scheme, rest)) = url.split_once("://") else {
        return false;
    };
    if !scheme.eq_ignore_ascii_case("http") && !scheme.eq_ignore_ascii_case("https") {
        return false;
    }
    let authority = rest.split('/').next().unwrap_or_default();
    let host_port = authority
        .rsplit_once('@')
        .map_or(authority, |(_, host)| host);
    let (host_ok, port) = match host_port.strip_prefix('[') {
        // An IPv6 literal.
        Some(bracketed) => match bracketed.split_once(']') {
            Some((host, port)) => (
                !host.is_empty()
                    && host
                        .bytes()
                        .all(|b| b.is_ascii_hexdigit() || b == b':' || b == b'.'),
                port,
            ),
            None => return false,
        },
        None => {
            let (host, port) = host_port.split_at(host_port.find(':').unwrap_or(host_port.len()));
            let host_ok = !host.is_empty()
                && host
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"-._%".contains(&b));
            (host_ok, port)
        }
    };
    let port_ok = match port.strip_prefix(':') {
        Some(digits) => {
            digits.bytes().all(|b| b.is_ascii_digit()) && digits.parse::<u16>().is_ok_and(|p| p > 0)
        }
        None => port.is_empty(),
    };
    host_ok && port_ok
}

fn percent_decode(text: &str) -> Option<String> {
    let hex = |b: &u8| (*b as char).to_digit(16);
    let bytes = text.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            let high = hex(bytes.get(i + 1)?)?;
            let low = hex(bytes.get(i + 2)?)?;
            decoded.push((high * 16 + low) as u8);
            i += 3;
        } else {
            decoded.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(decoded).ok()
}

#[cfg(test)]
mod tests;
