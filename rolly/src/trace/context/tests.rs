use super::*;

const HEADER: &str = "00-0af7651916cd43dd8448eb211c80319c-b7ad6b7169203331-01";

#[test]
fn hex_requires_exactly_two_digits_per_byte() {
    for wrong in ["", "aa", "aaa", "aaaaa", "aaaaaa"] {
        assert_eq!(hex::<2>(wrong.as_bytes()), None);
    }
    assert_eq!(hex::<2>(b"abcd"), Some([0xab, 0xcd]));
}

#[test]
fn wire_hex_is_lowercase_only_but_local_ids_allow_uppercase() {
    for byte in 0..=u8::MAX {
        let valid = byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase();
        assert_eq!(hex::<1>(&[byte, b'0']).is_some(), valid);
        assert_eq!(hex::<1>(&[b'0', byte]).is_some(), valid);
    }
    assert_eq!(
        crate::trace::id::hex_to_bytes_16(&"AB".repeat(16)),
        Some([0xab; 16])
    );
}

#[test]
fn canonical_round_trip() {
    let ctx = TraceContext::extract(HEADER, Some(" a=secret , , 1x@vendor=abc def\t")).unwrap();
    assert!(ctx.is_sampled());
    assert!(!format!("{ctx:?}").contains("secret"));
    let mut headers = std::collections::BTreeMap::new();
    ctx.inject(|key, value| {
        headers.insert(key, value.to_owned());
    });
    assert_eq!(headers["traceparent"], HEADER);
    assert_eq!(headers["tracestate"], "a=secret,1x@vendor=abc def");
    assert_eq!(
        TraceContext::extract(&headers["traceparent"], Some(&headers["tracestate"])),
        Some(ctx)
    );
    let future = format!("01{}-extra", &HEADER[2..]);
    assert_eq!(
        TraceContext::extract(&future, None).unwrap().traceparent(),
        HEADER
    );
    assert!(!TraceContext::extract(&HEADER.replace("-01", "-02"), None)
        .unwrap()
        .is_sampled());
}

#[test]
fn injected_header_matches_owned_format_for_every_byte() {
    for i in 0..=u8::MAX {
        let trace_id = std::array::from_fn(|j| i.wrapping_add(j as u8));
        let span_id = std::array::from_fn(|j| i.wrapping_sub(j as u8));
        let cx = local_context(trace_id, span_id, i & 1 != 0, None);
        let expected = format!(
            "00-{:032x}-{:016x}-0{}",
            u128::from_be_bytes(trace_id),
            u64::from_be_bytes(span_id),
            i & 1
        );
        assert_eq!(cx.traceparent(), expected);
        let mut calls = 0;
        cx.inject(|key, value| {
            calls += 1;
            assert_eq!(key, "traceparent");
            assert_eq!(value, expected);
            assert_eq!(TraceContext::extract(value, None).as_ref(), Some(&cx));
        });
        assert_eq!(calls, 1);
    }
}

#[test]
fn invalid_parents_fail_closed() {
    for bad in [
        HEADER.to_uppercase(),
        HEADER.replace('-', ":"),
        HEADER[..54].into(),
        format!("{HEADER}-a"),
        format!("ff{}", &HEADER[2..]),
        format!("01{}x", &HEADER[2..]),
        format!("01{}-a,b", &HEADER[2..]),
        format!("01{}-a b", &HEADER[2..]),
        format!("ff{}-extra", &HEADER[2..]),
        HEADER.replace(&HEADER[3..35], &"0".repeat(32)),
        HEADER.replace(&HEADER[36..52], &"0".repeat(16)),
        "é".repeat(28),
        format!("{HEADER},{HEADER}"),
        "a".repeat(513),
    ] {
        assert_eq!(TraceContext::extract(&bad, Some("a=b")), None, "{bad}");
    }
    for i in 0..55 {
        let mut bad = HEADER.to_owned();
        bad.replace_range(i..=i, "G");
        assert!(TraceContext::extract(&bad, None).is_none());
    }
}

#[test]
fn invalid_bytes_anywhere_in_a_long_value_discard_only_state() {
    for pos in 0..256 {
        for bad in ["=", "\x1f", "\x7f"] {
            let mut state = format!("k={}", "a".repeat(256));
            state.replace_range(pos + 2..pos + 3, bad);
            assert_eq!(
                TraceContext::extract(HEADER, Some(&state)),
                TraceContext::extract(HEADER, None)
            );
        }
    }
}

#[test]
fn state_validation_is_independent_and_bounded() {
    let members = |n| {
        (0..n)
            .map(|i| format!("a{i}=v"))
            .collect::<Vec<_>>()
            .join(",")
    };
    let max = format!("{}={}", "a".repeat(255), "b".repeat(256));
    for valid in [members(32), max.clone()] {
        assert_eq!(
            TraceContext::extract(HEADER, Some(&valid))
                .unwrap()
                .tracestate(),
            Some(valid.as_str())
        );
    }
    for bad in [
        " ,\t,, ",
        "v=x, ,v=y",
        "1=x",
        "v=x,v=y",
        "A=x",
        "a=x=y",
        "a@1=b",
        "a=x\r\nb=y",
        "a=",
        "a=é",
        "a@toolongtoolongx=y",
        &members(33),
        &format!("v={}", "a".repeat(257)),
        &format!("{max} "),
    ] {
        assert_eq!(
            TraceContext::extract(HEADER, Some(bad)),
            TraceContext::extract(HEADER, None),
            "{bad}"
        );
    }
}
