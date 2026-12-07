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
