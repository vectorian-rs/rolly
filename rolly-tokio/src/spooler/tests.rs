use super::*;
use crate::exporter::TRACES;
use crate::test_http::TempDir;
use tokio::time::Instant;

async fn spooler(dir: &TempDir, limit: Duration) -> Arc<Spooler> {
    Spooler::open(SpoolConfig::new(dir.0.clone()), limit)
        .await
        .unwrap()
}

/// A disk operation that takes `duration`.
fn slow(duration: Duration) -> impl FnOnce(&mut Spool) -> io::Result<((), Discards)> {
    move |_| {
        std::thread::sleep(duration);
        Ok(((), Discards::default()))
    }
}

#[tokio::test]
async fn waiting_for_the_disk_does_not_count_against_the_deadline() {
    let dir = TempDir::new("spooler-queue");
    let spooler = spooler(&dir, Duration::from_millis(300)).await;
    // Together over the deadline, each well within it.
    let ops: Vec<_> = (0..5)
        .map(|_| {
            let spooler = spooler.clone();
            tokio::spawn(async move { spooler.blocking(0, slow(Duration::from_millis(100))).await })
        })
        .collect();
    for op in ops {
        assert_eq!(op.await.unwrap(), Some(()));
    }
    assert!(spooler.on.load(Ordering::Relaxed));
}

#[tokio::test]
async fn a_stuck_disk_fails_waiting_operations_without_waiting_for_it() {
    let dir = TempDir::new("spooler-stuck");
    let spooler = spooler(&dir, Duration::from_millis(100)).await;
    let stuck = {
        let spooler = spooler.clone();
        tokio::spawn(async move { spooler.blocking(0, slow(Duration::from_secs(1))).await })
    };
    tokio::time::sleep(Duration::from_millis(20)).await;

    let start = Instant::now();
    let body = Bytes::from_static(b"batch");
    assert!(!spooler.append(TRACES, body, 1, Spill::HeldBack).await);
    assert!(start.elapsed() < Duration::from_millis(500));
    assert_eq!(stuck.await.unwrap(), None);
    assert!(!spooler.on.load(Ordering::Relaxed));
    assert!(!spooler.has_data(TRACES));
}
