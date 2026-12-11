use super::*;

#[test]
fn debug_shows_names_but_not_values() {
    let headers: OtlpHeaders = [("x-api-key", "secret-token"), ("x-team", "a")].into();
    let debug = format!("{headers:?}");
    assert!(
        debug.contains("x-api-key") && debug.contains("x-team"),
        "{debug}"
    );
    assert!(!debug.contains("secret-token"), "{debug}");
}

#[test]
fn builds_from_pairs_in_order_and_allows_repeated_names() {
    let mut headers = OtlpHeaders::new();
    assert!(headers.is_empty());
    headers.append("x-multi", "1");
    headers.append("x-multi", String::from("2"));
    assert_eq!(
        headers.iter().collect::<Vec<_>>(),
        [("x-multi", "1"), ("x-multi", "2")]
    );
    assert_eq!(
        headers,
        OtlpHeaders::from(vec![
            ("x-multi".into(), "1".into()),
            ("x-multi".into(), "2".into())
        ])
    );
    assert!(headers.validate().is_ok());
}

#[test]
fn validate_accepts_tokens_and_visible_values() {
    let headers: OtlpHeaders = [
        ("X-Api-Key", "secret-token"),
        ("authorization", "Bearer a\tb"),
        ("x-empty", ""),
        ("x-utf8", "caf\u{e9}"),
    ]
    .into();
    assert_eq!(headers.validate(), Ok(()));
}

#[test]
fn validate_rejects_bad_names_reserved_names_and_control_characters() {
    for (name, value) in [
        ("", "secret-token"),
        ("bad name", "secret-token"),
        ("bad:name", "secret-token"),
        ("Content-Type", "text/plain"),
        ("content-encoding", "br"),
        ("HOST", "example"),
        ("Transfer-Encoding", "chunked"),
        ("x-api-key", "secret\r\ntoken"),
        ("x-api-key", "secret\u{7f}token"),
    ] {
        let error = OtlpHeaders::from([(name, value)]).validate().unwrap_err();
        assert!(!format!("{error} {error:?}").contains("secret"), "{error}");
    }
}
