use std::time::Duration;

use super::{BackpressureStrategy, ExporterConfig};

pub(super) fn test_config(traces_url: Option<String>, logs_url: Option<String>) -> ExporterConfig {
    ExporterConfig {
        traces_url,
        logs_url,
        metrics_url: None,
        batch_size: 512,
        flush_interval: Duration::from_secs(60),
        max_concurrent_exports: 4,
        backpressure_strategy: BackpressureStrategy::Drop,
        ..ExporterConfig::default()
    }
}

/// Run `test` again in a child process, alone and with `--nocapture`, and
/// assert that it passes there. Returns `true` inside the child, which runs
/// the test body: it has the real stderr and the global drop counter to
/// itself.
pub(super) fn in_child_process(module: &str, test: &str) -> bool {
    child_stderr(module, test).is_none()
}

/// Like [`in_child_process`], but returns `None` inside the child and the
/// child's stderr in the parent, for tests that check what was printed.
pub(super) fn child_stderr(module: &str, test: &str) -> Option<String> {
    const CHILD: &str = "ROLLY_TOKIO_TEST_CHILD";
    if std::env::var_os(CHILD).is_some() {
        return None;
    }
    // libtest names omit the crate prefix returned by `module_path!()`.
    let (_, module) = module
        .split_once("::")
        .expect("expected crate-qualified module path");
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args([&format!("{module}::{test}"), "--exact", "--nocapture"])
        .env(CHILD, "1")
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    assert!(output.status.success(), "{stdout}{stderr}");
    // `--exact` with a stale name runs nothing and still succeeds.
    assert!(stdout.contains("1 passed"), "no test named {test} ran");
    Some(stderr)
}
