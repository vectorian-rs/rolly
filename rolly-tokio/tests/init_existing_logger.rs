//! Isolated process: neither the logger nor the subscriber can be uninstalled.
use rolly_tokio::{init, InitError, TelemetryConfig};

struct Logger;
impl log::Log for Logger {
    fn enabled(&self, _: &log::Metadata<'_>) -> bool {
        true
    }
    fn log(&self, _: &log::Record<'_>) {}
    fn flush(&self) {}
}

#[tokio::test]
async fn existing_logger_is_preserved_and_successful_install_returns_a_guard() {
    static LOGGER: Logger = Logger;
    log::set_logger(&LOGGER).unwrap();
    let logger = log::logger();
    let mut config = TelemetryConfig::default();
    config.log_to_stderr = false;
    let guard = init(config.clone()).await.unwrap();
    assert!(std::ptr::eq(logger, log::logger()));
    assert!(matches!(
        init(config).await,
        Err(InitError::SubscriberAlreadySet(_))
    ));
    guard.shutdown().await;
}
