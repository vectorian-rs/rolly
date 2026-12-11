//! HTTP headers for OTLP requests.

use std::fmt;

/// Headers the exporter sets itself; a configured value would corrupt the request.
const RESERVED: [&str; 6] = [
    "connection",
    "content-encoding",
    "content-length",
    "content-type",
    "host",
    "transfer-encoding",
];

/// HTTP headers sent with every OTLP request, such as an API key for a
/// hosted backend.
///
/// Build it from `(name, value)` pairs:
///
/// ```
/// use rolly::OtlpHeaders;
///
/// let headers: OtlpHeaders = [("x-api-key", "secret")].into();
/// assert!(headers.validate().is_ok());
/// assert_eq!(format!("{headers:?}"), r#"{"x-api-key": "<redacted>"}"#);
/// ```
///
/// `Debug` shows header names only: values often hold credentials.
/// Exporters call [`OtlpHeaders::validate`] when they start.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct OtlpHeaders(Vec<(String, String)>);

/// Invalid OTLP request headers. Neither names nor values are included in diagnostics.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InvalidOtlpHeaders(&'static str);

impl InvalidOtlpHeaders {
    /// A diagnostic that is safe to log.
    pub fn as_str(&self) -> &'static str {
        self.0
    }
}

impl fmt::Display for InvalidOtlpHeaders {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.0)
    }
}

impl std::error::Error for InvalidOtlpHeaders {}

impl OtlpHeaders {
    /// No headers.
    pub fn new() -> Self {
        Self::default()
    }

    /// Add a header. A name may repeat; each value is sent.
    pub fn append(&mut self, name: impl Into<String>, value: impl Into<String>) {
        self.0.push((name.into(), value.into()));
    }

    /// The headers in the order they were added.
    pub fn iter(&self) -> impl Iterator<Item = (&str, &str)> {
        self.0
            .iter()
            .map(|(name, value)| (name.as_str(), value.as_str()))
    }

    /// Whether there are no headers.
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Check that every name is an HTTP token other than `Connection`,
    /// `Content-Encoding`, `Content-Length`, `Content-Type`, `Host` and
    /// `Transfer-Encoding`, which the exporter sets itself, and that no value
    /// contains control characters other than tab. The error never includes
    /// a value.
    pub fn validate(&self) -> Result<(), InvalidOtlpHeaders> {
        let token = |b: u8| b.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&b);
        for (name, value) in &self.0 {
            if name.is_empty() || !name.bytes().all(token) {
                return Err(InvalidOtlpHeaders("OTLP header names must be HTTP tokens"));
            }
            if RESERVED
                .iter()
                .any(|reserved| name.eq_ignore_ascii_case(reserved))
            {
                return Err(InvalidOtlpHeaders(
                    "OTLP headers cannot set connection, content or host headers",
                ));
            }
            if !value
                .bytes()
                .all(|b| b == b'\t' || (b >= 0x20 && b != 0x7f))
            {
                return Err(InvalidOtlpHeaders(
                    "OTLP header values must not contain control characters",
                ));
            }
        }
        Ok(())
    }
}

impl fmt::Debug for OtlpHeaders {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_map()
            .entries(self.0.iter().map(|(name, _)| (name, "<redacted>")))
            .finish()
    }
}

impl From<Vec<(String, String)>> for OtlpHeaders {
    fn from(headers: Vec<(String, String)>) -> Self {
        Self(headers)
    }
}

impl<K: Into<String>, V: Into<String>, const N: usize> From<[(K, V); N]> for OtlpHeaders {
    fn from(headers: [(K, V); N]) -> Self {
        headers.into_iter().collect()
    }
}

impl<K: Into<String>, V: Into<String>> FromIterator<(K, V)> for OtlpHeaders {
    fn from_iter<I: IntoIterator<Item = (K, V)>>(headers: I) -> Self {
        Self(
            headers
                .into_iter()
                .map(|(name, value)| (name.into(), value.into()))
                .collect(),
        )
    }
}

#[cfg(test)]
mod tests;
