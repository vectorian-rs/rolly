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
