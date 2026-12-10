//! The resource and instrumentation scope around OTLP data, encoded once.
//!
//! Every OTLP export request for traces, logs or metrics has the same shape:
//! a list of resource entries (field 1), each holding a `Resource` (field 1)
//! and scope entries (field 2), each holding an `InstrumentationScope`
//! (field 1) and the data items (field 2). [`Envelope`] encodes the resource
//! and scope once and copies them into every request, and
//! [`merge_requests`] avoids repeating matching resource and scope wrappers
//! in consecutive requests.

use std::cell::RefCell;

use crate::metrics::snapshot::MetricSnapshot;
use crate::otlp_log::{encode_log_record, LogData};
use crate::otlp_metrics::encode_metric;
use crate::otlp_trace::{encode_resource, encode_scope, encode_span, KeyValue, SpanData};
use crate::proto::{
    encode_bytes_field, encode_length_delimited_header, encode_message_field_in_place,
    length_delimited_field_len,
};

/// The `Resource` and `InstrumentationScope` fields of a request, encoded.
#[derive(Debug, Clone)]
pub struct Envelope {
    /// The `Resource` field, or empty when the resource has no attributes.
    resource: Vec<u8>,
    /// The `InstrumentationScope` field, or empty for an unnamed scope.
    scope: Vec<u8>,
}

impl Envelope {
    pub fn new(resource_attrs: &[KeyValue], scope_name: &str, scope_version: &str) -> Self {
        let mut resource = Vec::new();
        encode_message_field_in_place(&mut resource, 1, |buf| {
            encode_resource(buf, resource_attrs);
        });
        let mut scope = Vec::new();
        encode_message_field_in_place(&mut scope, 1, |buf| {
            encode_scope(buf, scope_name, scope_version);
        });
        Self { resource, scope }
    }

    /// An `ExportTraceServiceRequest` holding `spans`.
    pub fn traces(&self, spans: &[SpanData]) -> Vec<u8> {
        self.request(spans, encode_span)
    }

    /// An `ExportLogsServiceRequest` holding `logs`.
    pub fn logs(&self, logs: &[LogData]) -> Vec<u8> {
        self.request(logs, encode_log_record)
    }

    /// An `ExportMetricsServiceRequest` holding `snapshots`.
    pub fn metrics(
        &self,
        snapshots: &[MetricSnapshot],
        start_time_unix_nano: u64,
        time_unix_nano: u64,
    ) -> Vec<u8> {
        self.request(snapshots, |buf, snapshot| {
            encode_metric(buf, snapshot, start_time_unix_nano, time_unix_nano);
        })
    }

    /// Encode into this thread's scratch buffer, then copy out exactly the
    /// bytes written: one allocation of the final size, instead of a buffer
    /// that grows several times and is later shrunk to fit.
    fn request<T>(&self, items: &[T], encode: impl Fn(&mut Vec<u8>, &T)) -> Vec<u8> {
        let write = |buf: &mut Vec<u8>| {
            encode_message_field_in_place(buf, 1, |buf| {
                buf.extend_from_slice(&self.resource);
                encode_message_field_in_place(buf, 2, |buf| {
                    buf.extend_from_slice(&self.scope);
                    for item in items {
                        encode_message_field_in_place(buf, 2, |buf| encode(buf, item));
                    }
                });
            });
        };
        let scratch = SCRATCH.try_with(|scratch| {
            let mut buf = scratch.try_borrow_mut().ok()?;
            buf.clear();
            write(&mut buf);
            // A buffer this large is not kept, so hand it over instead.
            Some(if buf.capacity() > MAX_SCRATCH_BYTES {
                std::mem::take(&mut *buf)
            } else {
                buf.to_vec()
            })
        });
        match scratch {
            Ok(Some(request)) => request,
            // Thread-local storage is being torn down, or the buffer is in
            // use further up this thread's stack.
            _ => {
                let mut buf = Vec::new();
                write(&mut buf);
                buf
            }
        }
    }
}

/// Largest scratch buffer a thread keeps between requests. A larger request
/// is still encoded in it, and the buffer becomes the request.
const MAX_SCRATCH_BYTES: usize = 16 * 1024;

thread_local! {
    static SCRATCH: RefCell<Vec<u8>> = const { RefCell::new(Vec::new()) };
}

/// Join export requests of one signal into one request body.
///
/// Only adjacent matching resources and scopes are coalesced, including across
/// payload boundaries. A payload of another shape (for example one with a
/// schema URL) is copied verbatim and ends the run. The flattened sequence of
/// (resource, scope, item) is identical to concatenation, in no more bytes.
/// Each incoming group compares only with the last one; parsing, comparing
/// borrowed bytes, and encoding take O(total input bytes + payload count).
pub fn merge_requests<P: AsRef<[u8]>>(payloads: &[P]) -> Vec<u8> {
    enum Part<'a> {
        Resource(ResourceEntry<'a>),
        Verbatim(&'a [u8]),
    }

    let mut parts: Vec<Part<'_>> = Vec::new();
    for payload in payloads {
        let payload = payload.as_ref();
        if let Some((resource, scope, items)) = single_run(payload) {
            match parts.last_mut() {
                Some(Part::Resource(group)) if group.resource == resource => {
                    match group.scopes.last_mut() {
                        Some(last) if last.scope == scope => last.items.push(items),
                        _ => group.scopes.push(ScopeEntry {
                            scope,
                            items: vec![items],
                        }),
                    }
                }
                _ => parts.push(Part::Resource(ResourceEntry {
                    resource,
                    scopes: vec![ScopeEntry {
                        scope,
                        items: vec![items],
                    }],
                })),
            }
            continue;
        }
        let Some(entries) = parse_request(payload) else {
            parts.push(Part::Verbatim(payload));
            continue;
        };
        for entry in entries {
            match parts.last_mut() {
                Some(Part::Resource(existing)) if existing.resource == entry.resource => {
                    existing.absorb(entry);
                }
                _ => parts.push(Part::Resource(entry)),
            }
        }
    }

    let len = payloads.iter().map(|payload| payload.as_ref().len()).sum();
    let mut buf = Vec::with_capacity(len);
    for part in parts {
        match part {
            Part::Verbatim(payload) => buf.extend_from_slice(payload),
            Part::Resource(entry) => entry.encode(&mut buf),
        }
    }
    buf
}

/// One resource entry of a request: its `Resource` body and scope entries.
struct ResourceEntry<'a> {
    resource: &'a [u8],
    scopes: Vec<ScopeEntry<'a>>,
}

/// One scope entry: its `InstrumentationScope` body and its items, each a
/// complete encoded field.
struct ScopeEntry<'a> {
    scope: &'a [u8],
    items: Vec<&'a [u8]>,
}

impl<'a> ResourceEntry<'a> {
    fn absorb(&mut self, other: ResourceEntry<'a>) {
        for scope in other.scopes {
            match self.scopes.last_mut() {
                Some(existing) if existing.scope == scope.scope => {
                    existing.items.extend(scope.items)
                }
                _ => self.scopes.push(scope),
            }
        }
    }

    /// Lengths are known up front, so each byte is written once instead of
    /// being shifted into place behind a patched length.
    fn encode(&self, buf: &mut Vec<u8>) {
        let len = self.body_len();
        if len == 0 {
            return;
        }
        encode_length_delimited_header(buf, 1, len);
        encode_bytes_field(buf, 1, self.resource);
        for scope in &self.scopes {
            scope.encode(buf);
        }
    }

    fn body_len(&self) -> usize {
        let scopes: usize = self
            .scopes
            .iter()
            .map(|scope| length_delimited_field_len(2, scope.body_len()))
            .sum();
        length_delimited_field_len(1, self.resource.len()) + scopes
    }
}

impl ScopeEntry<'_> {
    fn encode(&self, buf: &mut Vec<u8>) {
        let len = self.body_len();
        if len == 0 {
            return;
        }
        encode_length_delimited_header(buf, 2, len);
        encode_bytes_field(buf, 1, self.scope);
        for item in &self.items {
            buf.extend_from_slice(item);
        }
    }

    fn body_len(&self) -> usize {
        let items: usize = self.items.iter().map(|item| item.len()).sum();
        length_delimited_field_len(1, self.scope.len()) + items
    }
}

/// Recognize a single canonical resource/scope and borrow the whole run of
/// item fields. No mutation until the entire payload has been validated.
fn single_run(mut input: &[u8]) -> Option<(&[u8], &[u8], &[u8])> {
    let (1, mut resource_entry, _) = read_field(&mut input)? else {
        return None;
    };
    if !input.is_empty() {
        return None;
    }
    let (1, resource, _) = read_field(&mut resource_entry)? else {
        return None;
    };
    let (2, mut scope_entry, _) = read_field(&mut resource_entry)? else {
        return None;
    };
    if !resource_entry.is_empty() {
        return None;
    }
    let (1, scope, _) = read_field(&mut scope_entry)? else {
        return None;
    };
    let items = scope_entry;
    while !scope_entry.is_empty() {
        let (2, _, _) = read_field(&mut scope_entry)? else {
            return None;
        };
    }
    Some((resource, scope, items))
}

/// The resource entries of a request, or `None` if it holds anything else.
fn parse_request(mut input: &[u8]) -> Option<Vec<ResourceEntry<'_>>> {
    let mut entries = Vec::new();
    while !input.is_empty() {
        let (1, body, _) = read_field(&mut input)? else {
            return None;
        };
        entries.push(parse_resource_entry(body)?);
    }
    Some(entries)
}

fn parse_resource_entry(mut input: &[u8]) -> Option<ResourceEntry<'_>> {
    let mut resource = None;
    let mut scopes = Vec::new();
    while !input.is_empty() {
        match read_field(&mut input)? {
            (1, body, _) if resource.is_none() => resource = Some(body),
            (2, body, _) => scopes.push(parse_scope_entry(body)?),
            _ => return None,
        }
    }
    Some(ResourceEntry {
        resource: resource.unwrap_or_default(),
        scopes,
    })
}

fn parse_scope_entry(mut input: &[u8]) -> Option<ScopeEntry<'_>> {
    let mut scope = None;
    let mut items = Vec::new();
    while !input.is_empty() {
        match read_field(&mut input)? {
            (1, body, _) if scope.is_none() => scope = Some(body),
            (2, _, field) => items.push(field),
            _ => return None,
        }
    }
    Some(ScopeEntry {
        scope: scope.unwrap_or_default(),
        items,
    })
}

/// Split the next length-delimited field off `input`: its number, its
/// body, and the whole field. `None` for any other wire type, a malformed
/// field, or a body longer than what is left.
fn read_field<'a>(input: &mut &'a [u8]) -> Option<(u64, &'a [u8], &'a [u8])> {
    const LENGTH_DELIMITED: u64 = 2;
    let start = *input;
    let tag = read_varint(input)?;
    if tag & 7 != LENGTH_DELIMITED {
        return None;
    }
    let len = usize::try_from(read_varint(input)?).ok()?;
    if len > input.len() {
        return None;
    }
    let (body, rest) = input.split_at(len);
    *input = rest;
    let field = &start[..start.len() - rest.len()];
    Some((tag >> 3, body, field))
}

/// Decode a varint of at most 10 bytes that fits in a u64.
fn read_varint(input: &mut &[u8]) -> Option<u64> {
    let mut value = 0;
    for shift in (0..64).step_by(7) {
        let (&byte, rest) = input.split_first()?;
        *input = rest;
        // The tenth byte can only hold the top bit of a u64.
        if shift == 63 && byte > 1 {
            return None;
        }
        value |= u64::from(byte & 0x7f) << shift;
        if byte & 0x80 == 0 {
            return Some(value);
        }
    }
    None
}

#[cfg(test)]
mod tests;
