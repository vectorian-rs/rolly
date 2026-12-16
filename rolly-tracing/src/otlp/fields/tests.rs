use super::debug_string;

#[test]
fn debug_formatting_stops_at_the_limit() {
    // Writes until the formatter refuses: unbounded formatting never ends.
    struct Endless;
    impl std::fmt::Debug for Endless {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            loop {
                f.write_str("xé")?;
            }
        }
    }
    assert_eq!(debug_string(&Endless, 4), "xéx");
    // Quotes come off complete strings only: a cut value loses nothing.
    assert_eq!(debug_string(&"server", 16), "server");
    assert_eq!(debug_string(&"server", 3), "\"se");
    assert_eq!(debug_string(&42, 16), "42");
}
