//! W3C Trace Context. Keep HTTP carrier and trust policy in the application.

use std::{fmt, sync::Arc};

/// Validated W3C identifiers, sampling decision and optional vendor state.
///
/// Only accept remote context from peers you trust to influence sampling.
/// This is correlation data, not authentication. See the [W3C specification](https://www.w3.org/TR/trace-context/).
#[derive(Clone, PartialEq, Eq)]
pub struct TraceContext {
    trace_id: [u8; 16],
    span_id: [u8; 8],
    sampled: bool,
    state: Option<Arc<str>>,
}

impl fmt::Debug for TraceContext {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TraceContext")
            .field("sampled", &self.sampled)
            .finish_non_exhaustive()
    }
}

impl TraceContext {
    /// Parse one `traceparent` and optional comma-joined `tracestate`. Reject
    /// duplicate parent headers in the carrier. Invalid parents start no context;
    /// malformed state alone is discarded. Bound each header to 512 bytes.
    /// Valid state is forwarded and included on every exported span. Never
    /// include secrets. Pass `None` for state to skip both without losing
    /// parentage or sampling.
    pub fn extract(traceparent: &str, tracestate: Option<&str>) -> Option<Self> {
        let p = traceparent.as_bytes();
        if !(55..=512).contains(&p.len()) || p[2] != b'-' || p[35] != b'-' || p[52] != b'-' {
            return None;
        }
        let [version] = hex(&p[..2])?;
        if version == 0xff || !valid_suffix(version, &p[55..]) {
            return None;
        }
        let trace_id = hex(&p[3..35])?;
        let span_id = hex(&p[36..52])?;
        let [flags] = hex(&p[53..55])?;
        if trace_id == [0; 16] || span_id == [0; 8] {
            return None;
        }
        Some(Self {
            trace_id,
            span_id,
            sampled: flags & 1 != 0,
            state: tracestate.and_then(parse_state),
        })
    }

    /// Identifier shared by all spans in the trace.
    pub fn trace_id(&self) -> [u8; 16] {
        self.trace_id
    }

    /// Span to use as the parent of the next hop.
    pub fn span_id(&self) -> [u8; 8] {
        self.span_id
    }

    /// Whether the W3C sampled bit is set.
    pub fn is_sampled(&self) -> bool {
        self.sampled
    }

    /// Ordered vendor state for `tracestate`, if valid and nonempty.
    pub fn tracestate(&self) -> Option<&str> {
        self.state.as_deref()
    }

    /// Format the outbound version 00 `traceparent`. Only the sampled bit is emitted.
    pub fn traceparent(&self) -> String {
        self.with_traceparent(str::to_owned)
    }

    fn with_traceparent<T>(&self, f: impl FnOnce(&str) -> T) -> T {
        fn encode(bytes: &[u8], dest: &mut [u8]) {
            const HEX: &[u8; 16] = b"0123456789abcdef";
            for (&byte, pair) in bytes.iter().zip(dest.chunks_exact_mut(2)) {
                pair[0] = HEX[usize::from(byte >> 4)];
                pair[1] = HEX[usize::from(byte & 15)];
            }
        }
        let mut header = *b"00-00000000000000000000000000000000-0000000000000000-00";
        encode(&self.trace_id, &mut header[3..35]);
        encode(&self.span_id, &mut header[36..52]);
        header[54] += u8::from(self.sampled);
        f(str::from_utf8(&header).expect("ASCII traceparent"))
    }

    /// Set propagation headers on a fresh carrier. If reusing a request,
    /// remove any old `traceparent` and `tracestate` before calling this.
    pub fn inject(&self, mut set: impl FnMut(&'static str, &str)) {
        self.with_traceparent(|header| set("traceparent", header));
        if let Some(state) = self.tracestate() {
            set("tracestate", state);
        }
    }
}

/// Construct a local span from the layer's nonzero IDs and sampling decision.
pub fn local_context(
    trace_id: [u8; 16],
    span_id: [u8; 8],
    sampled: bool,
    state: Option<Arc<str>>,
) -> TraceContext {
    TraceContext {
        trace_id,
        span_id,
        sampled,
        state,
    }
}

/// Move validated vendor state into the layer without copying the string.
pub fn into_tracestate(cx: TraceContext) -> Option<Arc<str>> {
    cx.state
}

// Version 00 ends at the flags. Future versions may have opaque extensions.
fn valid_suffix(version: u8, suffix: &[u8]) -> bool {
    match suffix {
        [] => true,
        [b'-', rest @ ..] if version != 0 => {
            rest.iter().all(|c| c.is_ascii_graphic() && *c != b',')
        }
        _ => false,
    }
}

fn hex<const N: usize>(bytes: &[u8]) -> Option<[u8; N]> {
    fn digit(c: u8) -> Option<u8> {
        match c {
            b'0'..=b'9' => Some(c - b'0'),
            b'a'..=b'f' => Some(c - b'a' + 10),
            _ => None,
        }
    }
    if bytes.len() != 2 * N {
        return None;
    }
    let mut result = [0; N];
    for (out, pair) in result.iter_mut().zip(bytes.as_chunks::<2>().0) {
        *out = digit(pair[0])? << 4 | digit(pair[1])?;
    }
    Some(result)
}

fn valid_key(key: &str) -> bool {
    fn part(s: &str, max: usize, allow_digit: bool) -> bool {
        let Some(&first) = s.as_bytes().first() else {
            return false;
        };
        s.len() <= max
            && (first.is_ascii_lowercase() || (allow_digit && first.is_ascii_digit()))
            && s.bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"_-*/".contains(&b))
    }
    match key.split_once('@') {
        None => part(key, 256, false),
        Some((tenant, system)) => part(tenant, 241, true) && part(system, 14, false),
    }
}

fn parse_state(raw: &str) -> Option<Arc<str>> {
    if raw.len() > 512 {
        return None;
    }
    let mut keys = [""; 32];
    let mut count = 0;
    let mut canonical_len = 0;
    let members = || {
        raw.split(',')
            .map(|s| s.trim_matches([' ', '\t']))
            .filter(|s| !s.is_empty())
    };
    for member in members() {
        let (key, value) = member.split_once('=')?;
        if count == keys.len()
            || !valid_key(key)
            || keys[..count].contains(&key)
            || !(1..=256).contains(&value.len())
            || !value
                .bytes()
                .all(|c| (0x20..=0x7e).contains(&c) && c != b'=')
        {
            return None;
        }
        keys[count] = key;
        count += 1;
        canonical_len += member.len() + usize::from(count > 1);
    }
    if count == 0 {
        return None;
    }
    // Normalization only removes bytes. The common canonical case needs
    // just the final shared allocation; invalid input never allocates.
    if canonical_len == raw.len() {
        return Some(Arc::from(raw));
    }
    let mut normalized = [0; 512];
    let mut len = 0;
    for member in members() {
        if len != 0 {
            normalized[len] = b',';
            len += 1;
        }
        normalized[len..len + member.len()].copy_from_slice(member.as_bytes());
        len += member.len();
    }
    Some(Arc::from(str::from_utf8(&normalized[..len]).ok()?))
}

#[cfg(test)]
mod tests;
