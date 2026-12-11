use super::*;

#[tokio::test]
async fn a_panicking_snapshot_upload_releases_the_slot() {
    let shared = Arc::new(Shared {
        enabled: [true; 3],
        buffer: Arc::new(Buffer::new(1024, 1, usize::MAX)),
        snapshots: SnapshotSlot {
            limit: 16,
            state: Mutex::default(),
        },
        wake: Notify::new(),
        drops: std::sync::atomic::AtomicU8::new(0),
        stats: Stats::default(),
        shutdown_timeout: Duration::from_secs(1),
        shutdown: tokio::sync::watch::channel(None).0,
        stopped: tokio::sync::watch::channel(()).1,
    });
    shared.snapshots.replace(vec![1], &shared.wake);
    let (_, hold) = shared.take_snapshot().unwrap();
    shared.snapshots.replace(vec![2], &shared.wake);
    assert!(
        shared.take_snapshot().is_none(),
        "one snapshot upload at a time"
    );
    let result = tokio::spawn(async move {
        let _hold = hold;
        panic!("upload panicked");
    })
    .await;
    assert!(result.is_err());
    let (body, _) = shared.take_snapshot().unwrap();
    assert_eq!(body, Bytes::from_static(&[2]));
}
