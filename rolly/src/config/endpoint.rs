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

impl OtlpEndpoint {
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

    /// The configured URL, as given.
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
    fn from(url: String) -> Self {
        Self::base(url)
    }
}

impl From<&str> for OtlpEndpoint {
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
