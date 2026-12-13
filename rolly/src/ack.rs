//! Decoder for the OTLP/HTTP success response body.
//!
//! Traces, logs and metrics responses share one envelope:
//!
//! ```text
//! message Export*ServiceResponse { Export*PartialSuccess partial_success = 1; }
//! message Export*PartialSuccess  { int64 rejected_* = 1; string error_message = 2; }
//! ```
//!
//! Only those fields are read, from a borrowed slice. Unknown fields with wire
//! types 0, 1, 2 and 5 are skipped. Groups (wire types 3 and 4) cannot appear
//! in proto3 and are rejected. Repeated fields follow protobuf rules: repeated
//! messages merge and the last scalar wins.

/// Maximum size of an OTLP success response body read by either transport.
pub const MAX_RESPONSE_BYTES: usize = 64 * 1024;

/// What the collector acknowledged in an HTTP 200 response.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ack {
    /// Empty or clean acknowledgment: the whole batch was accepted.
    Accepted,
    /// The whole batch was accepted, with a warning. The text is not kept.
    Warning,
    /// The collector rejected this many items and accepted the rest.
    PartialRejection(i64),
    /// Malformed, including a negative rejected count.
    Invalid,
}

/// Decode an OTLP success response without retaining collector messages.
pub fn parse(body: &[u8]) -> Ack {
    let mut rejected = 0;
    let mut warning = false;
    let parsed = fields(body, |field, value| match (field, value) {
        (1, Value::Bytes(partial_success)) => {
            fields(partial_success, |field, value| match (field, value) {
                (1, Value::Varint(count)) => {
                    rejected = count.cast_signed();
                    Some(())
                }
                (2, Value::Bytes(message)) => {
                    // Protobuf strings must be UTF-8; checking does not copy.
                    warning = !std::str::from_utf8(message).ok()?.is_empty();
                    Some(())
                }
                (1 | 2, _) => None,
                _ => Some(()),
            })
        }
        (1, _) => None,
        _ => Some(()),
    });
    match parsed {
        Some(()) => classify(rejected, warning),
        None => Ack::Invalid,
    }
}

fn classify(rejected: i64, warning: bool) -> Ack {
    match rejected {
        1.. => Ack::PartialRejection(rejected),
        ..0 => Ack::Invalid,
        0 if warning => Ack::Warning,
        0 => Ack::Accepted,
    }
}

enum Value<'a> {
    Varint(u64),
    Bytes(&'a [u8]),
    Fixed,
}

/// Visit each field of a message. `None` if the encoding is malformed or the
/// visitor rejects a field.
fn fields<'a>(
    mut buf: &'a [u8],
    mut visit: impl FnMut(u64, Value<'a>) -> Option<()>,
) -> Option<()> {
    while !buf.is_empty() {
        let key = varint(&mut buf)?;
        let field = key >> 3;
        if field == 0 || key > u64::from(u32::MAX) {
            return None;
        }
        let value = match key & 7 {
            0 => Value::Varint(varint(&mut buf)?),
            1 => {
                buf = buf.get(8..)?;
                Value::Fixed
            }
            2 => {
                let len = usize::try_from(varint(&mut buf)?).ok()?;
                let (bytes, rest) = buf.split_at_checked(len)?;
                buf = rest;
                Value::Bytes(bytes)
            }
            5 => {
                buf = buf.get(4..)?;
                Value::Fixed
            }
            _ => return None,
        };
        visit(field, value)?;
    }
    Some(())
}

/// Decode a varint of at most 10 bytes that fits in a u64.
fn varint(buf: &mut &[u8]) -> Option<u64> {
    let mut value = 0;
    for shift in (0..64).step_by(7) {
        let (&byte, rest) = buf.split_first()?;
        *buf = rest;
        // The tenth byte can only hold the top bit of a u64.
        if shift == 63 && byte > 1 {
            return None;
        }
        value |= u64::from(byte & 0x7f) << shift;
        if byte < 0x80 {
            return Some(value);
        }
    }
    None
}

#[cfg(test)]
mod tests;
