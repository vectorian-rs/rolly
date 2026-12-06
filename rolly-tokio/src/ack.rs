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

/// What the collector acknowledged in an HTTP 200 response.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Ack {
    /// Empty or clean acknowledgment: the whole batch was accepted.
    Accepted,
    /// The whole batch was accepted, with a warning. The text is not kept.
    Warning,
    /// The collector rejected this many items and accepted the rest.
    PartialRejection(i64),
    /// Malformed, including a negative rejected count.
    Invalid,
}

pub(crate) fn parse(body: &[u8]) -> Ack {
    let mut rejected = 0;
    let mut warning = false;
    let parsed = fields(body, |field, value| match (field, value) {
        (1, Value::Bytes(partial_success)) => {
            fields(partial_success, |field, value| match (field, value) {
                (1, Value::Varint(count)) => {
                    rejected = count as i64;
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
mod tests {
    use super::*;
    use opentelemetry_proto::tonic::collector::metrics::v1::{
        ExportMetricsPartialSuccess, ExportMetricsServiceResponse,
    };
    use prost::Message;

    /// prost decoding of the generated OTLP type, classified the same way.
    fn reference(body: &[u8]) -> Ack {
        match ExportMetricsServiceResponse::decode(body) {
            Ok(response) => response.partial_success.map_or(Ack::Accepted, |partial| {
                classify(
                    partial.rejected_data_points,
                    !partial.error_message.is_empty(),
                )
            }),
            Err(_) => Ack::Invalid,
        }
    }

    fn encode(rejected: i64, message: &str) -> Vec<u8> {
        ExportMetricsServiceResponse {
            partial_success: Some(ExportMetricsPartialSuccess {
                rejected_data_points: rejected,
                error_message: message.into(),
            }),
        }
        .encode_to_vec()
    }

    #[test]
    fn matches_prost_on_valid_and_malformed_acknowledgments() {
        let ten_byte_varint = [0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x01];
        let overflowing_varint = [0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x02];
        let cases: Vec<(&str, Vec<u8>, Ack)> = vec![
            ("empty body", vec![], Ack::Accepted),
            ("empty partial_success", vec![0x0a, 0x00], Ack::Accepted),
            ("warning", encode(0, "careful"), Ack::Warning),
            ("partial", encode(3, ""), Ack::PartialRejection(3)),
            (
                "partial with warning",
                encode(3, "x"),
                Ack::PartialRejection(3),
            ),
            ("negative rejected", encode(-1, ""), Ack::Invalid),
            ("malformed key", vec![0xff], Ack::Invalid),
            ("truncated length", vec![0x0a, 0x05, 0x08], Ack::Invalid),
            (
                "truncated varint",
                vec![0x0a, 0x02, 0x08, 0x80],
                Ack::Invalid,
            ),
            (
                "ten-byte varint in unknown field",
                [&[0x10][..], &ten_byte_varint].concat(),
                Ack::Accepted,
            ),
            (
                "overflowing varint",
                [&[0x10][..], &overflowing_varint].concat(),
                Ack::Invalid,
            ),
            (
                "unknown fields of every wire type at both levels",
                [
                    &[0x10, 0x07][..],               // field 2, varint
                    &[0x19, 1, 2, 3, 4, 5, 6, 7, 8], // field 3, fixed64
                    &[0x22, 0x02, 0xaa, 0xbb],       // field 4, bytes
                    &[0x2d, 1, 2, 3, 4],             // field 5, fixed32
                    &[0x0a, 0x0d],                   // partial_success, 13 bytes:
                    &[0x18, 0x01],                   //   field 3, varint
                    &[0x08, 0x02],                   //   rejected = 2
                    &[0x21, 1, 2, 3, 4, 5, 6, 7, 8], //   field 4, fixed64
                ]
                .concat(),
                Ack::PartialRejection(2),
            ),
            (
                "repeated partial_success merges",
                [encode(3, ""), encode(0, "later warning")].concat(),
                Ack::PartialRejection(3),
            ),
            (
                "repeated rejected keeps the last value",
                vec![0x0a, 0x04, 0x08, 0x05, 0x08, 0x00],
                Ack::Accepted,
            ),
            (
                "repeated message keeps the last value",
                vec![0x0a, 0x05, 0x12, 0x01, b'w', 0x12, 0x00],
                Ack::Accepted,
            ),
            (
                "invalid UTF-8 warning",
                vec![0x0a, 0x03, 0x12, 0x01, 0xff],
                Ack::Invalid,
            ),
            ("field number zero", vec![0x00, 0x00], Ack::Invalid),
            (
                "key above u32",
                vec![0x80, 0x80, 0x80, 0x80, 0x10],
                Ack::Invalid,
            ),
            ("partial_success as varint", vec![0x08, 0x01], Ack::Invalid),
            (
                "rejected as fixed32",
                vec![0x0a, 0x05, 0x0d, 0, 0, 0, 0],
                Ack::Invalid,
            ),
            ("reserved wire type", vec![0x16, 0x00], Ack::Invalid),
        ];
        for (name, body, expected) in cases {
            assert_eq!(parse(&body), expected, "{name}");
            assert_eq!(reference(&body), expected, "prost reference: {name}");
        }
    }

    #[test]
    fn every_truncation_matches_prost() {
        let full = [encode(7, "warning text"), vec![0x10, 0x96, 0x01]].concat();
        for len in 0..=full.len() {
            assert_eq!(parse(&full[..len]), reference(&full[..len]), "length {len}");
        }
    }

    #[test]
    fn rejects_groups_that_proto3_cannot_contain() {
        // prost skips unknown groups; OTLP is proto3, so we treat them as malformed.
        let group = [0x13, 0x08, 0x01, 0x14]; // field 2: start group, varint, end group
        assert_eq!(parse(&group), Ack::Invalid);
    }
}
