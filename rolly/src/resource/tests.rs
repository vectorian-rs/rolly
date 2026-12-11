use super::*;

#[test]
fn wide_resource_keeps_first_position_and_last_value() {
    let mut custom: Vec<_> = (0..32)
        .map(|i| (format!("key{i}"), format!("v{i}")))
        .collect();
    custom.push(("key1".into(), "latest".into()));
    custom.push(("service.name".into(), "override".into()));
    let attrs = resource_attributes("original", "1", "test", &custom);
    assert_eq!(attrs.len(), 35);
    assert!(matches!(&attrs[0].value, AnyValue::String(s) if s == "override"));
    for (i, attr) in attrs[3..].iter().enumerate() {
        assert_eq!(attr.key, format!("key{i}"));
    }
    assert!(matches!(&attrs[4].value, AnyValue::String(s) if s == "latest"));
}
