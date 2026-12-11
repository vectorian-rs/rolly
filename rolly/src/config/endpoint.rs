use std::fmt;

/// An OTLP/HTTP base URL or a complete URL for one signal.
///
/// Converting a string with `.into()` uses it as a base URL, matching the
/// programmatic config's default convention. Use [`Self::full`] for a URL
/// whose path must not be changed.
#[derive(Clone, PartialEq, Eq)]
pub struct OtlpEndpoint {
    url: String,
    full: bool,
}

/// An endpoint was not an absolute HTTP(S) URL. The URL is never included.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InvalidOtlpEndpoint;

impl fmt::Display for InvalidOtlpEndpoint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("expected an absolute HTTP(S) URL without a fragment")
    }
}

impl std::error::Error for InvalidOtlpEndpoint {}

impl OtlpEndpoint {
    /// Validate and construct a base URL from application settings.
    pub fn try_base(url: impl Into<String>) -> Result<Self, InvalidOtlpEndpoint> {
        let endpoint = Self::base(url);
        Self::validate_url(endpoint.url())?;
        Ok(endpoint)
    }

    /// Validate and construct a complete signal URL from application settings.
    pub fn try_full(url: impl Into<String>) -> Result<Self, InvalidOtlpEndpoint> {
        let endpoint = Self::full(url);
        Self::validate_url(endpoint.url())?;
        Ok(endpoint)
    }

    /// Check a raw endpoint without changing it or exposing it on error.
    pub fn validate_url(url: &str) -> Result<(), InvalidOtlpEndpoint> {
        if url.contains(|c: char| c.is_whitespace() || c.is_control() || c == '\\') {
            return Err(InvalidOtlpEndpoint);
        }
        let (_, rest) = url.split_once("://").ok_or(InvalidOtlpEndpoint)?;
        if rest.split(['/', '?', '#']).next().is_none_or(str::is_empty) {
            return Err(InvalidOtlpEndpoint);
        }
        url::Url::parse(url)
            .ok()
            .filter(|parsed| {
                matches!(parsed.scheme(), "http" | "https")
                    && parsed.has_host()
                    && parsed.port() != Some(0)
                    && parsed.fragment().is_none()
            })
            .map(|_| ())
            .ok_or(InvalidOtlpEndpoint)
    }

    /// A shared base URL. The exporter appends the signal's standard path.
    pub fn base(url: impl Into<String>) -> Self {
        Self {
            url: url.into(),
            full: false,
        }
    }

    /// A complete per-signal URL, used as-is rather than appending a path.
    pub fn full(url: impl Into<String>) -> Self {
        Self {
            url: url.into(),
            full: true,
        }
    }

    /// The configured URL, as given. It may contain credentials; do not log it.
    ///
    /// ```
    /// use rolly::OtlpEndpoint;
    ///
    /// let endpoint = OtlpEndpoint::full("http://collector:4318/v1/traces");
    /// assert_eq!(endpoint.url(), "http://collector:4318/v1/traces");
    /// assert!(endpoint.is_full());
    /// assert!(!OtlpEndpoint::from("http://collector:4318").is_full());
    /// ```
    pub fn url(&self) -> &str {
        &self.url
    }

    /// Whether the URL is used as-is ([`Self::full`]) rather than as a base
    /// URL the exporter appends the signal's path to ([`Self::base`]).
    pub fn is_full(&self) -> bool {
        self.full
    }

    /// Resolve the URL for a standard OTLP path such as `/v1/traces`.
    /// For base URLs, append the path before any query, keeping the query
    /// intact, with exactly one `/` between them.
    ///
    /// ```
    /// use rolly::OtlpEndpoint;
    ///
    /// let base = OtlpEndpoint::base("http://collector:4318/?tenant=a");
    /// assert_eq!(base.resolve("/v1/traces"), "http://collector:4318/v1/traces?tenant=a");
    /// assert_eq!(base.resolve("v1/traces"), "http://collector:4318/v1/traces?tenant=a");
    /// ```
    pub fn resolve(&self, signal_path: &str) -> String {
        if self.full {
            return self.url.clone();
        }
        let split = self.url.find(['?', '#']).unwrap_or(self.url.len());
        let (base, suffix) = self.url.split_at(split);
        let path = signal_path.trim_start_matches('/');
        format!("{}/{path}{suffix}", base.trim_end_matches('/'))
    }
}

impl From<String> for OtlpEndpoint {
    /// Treat the string as a base URL, without validating it.
    fn from(url: String) -> Self {
        Self::base(url)
    }
}

impl From<&str> for OtlpEndpoint {
    /// Treat the string as a base URL, without validating it.
    fn from(url: &str) -> Self {
        Self::base(url)
    }
}

impl fmt::Debug for OtlpEndpoint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // URLs may contain credentials, including in their query strings.
        f.debug_struct("OtlpEndpoint")
            .field("full", &self.full)
            .finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checked_constructors_and_debug_do_not_expose_secrets() {
        let invalid = "https://user:SECRET@localhost:99999/?token=SECRET";
        for error in [
            OtlpEndpoint::try_base(invalid).unwrap_err(),
            OtlpEndpoint::try_full(invalid).unwrap_err(),
        ] {
            assert!(!format!("{error} {error:?}").contains("SECRET"));
        }
        let url = "https://user:SECRET@localhost/custom?token=SECRET";
        let full = OtlpEndpoint::try_full(url).unwrap();
        assert_eq!(full.url(), url);
        assert!(full.is_full());
        assert!(!format!("{full:?}").contains("SECRET"));
        let base = OtlpEndpoint::try_base(url).unwrap();
        assert!(!base.is_full());
        assert_eq!(
            base.resolve("/v1/traces"),
            "https://user:SECRET@localhost/custom/v1/traces?token=SECRET"
        );
    }
}
