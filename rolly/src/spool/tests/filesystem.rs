use std::fs;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
#[cfg(any(unix, windows))]
use std::path::Path;

#[cfg(unix)]
use super::support::set_mode;
use super::support::TestDir;
use crate::spool::fs::LOCK_FILE;
use crate::spool::*;

#[cfg(unix)]
#[test]
fn new_spool_directories_and_files_are_private() {
    let dir = TestDir::new("private");
    let mut spool = Spool::open(dir.config()).unwrap();
    spool
        .append(Signal::Traces, b"private telemetry", 1)
        .unwrap();
    for path in [
        dir.0.clone(),
        dir.0.join(Signal::Traces.directory_name()),
        dir.0.join(LOCK_FILE),
        dir.files(Signal::Traces).remove(0),
    ] {
        let mode = fs::metadata(path).unwrap().permissions().mode();
        assert_eq!(mode & 0o077, 0);
    }
}

#[cfg(unix)]
fn mode(path: &Path) -> u32 {
    fs::metadata(path).unwrap().permissions().mode() & 0o777
}

#[cfg(unix)]
#[test]
fn others_may_list_the_spool_directory_but_not_write_to_it() {
    let dir = TestDir::new("shared-root");
    let mut spool = Spool::open(dir.config()).unwrap();
    spool
        .append(Signal::Traces, b"private telemetry", 1)
        .unwrap();
    drop(spool);

    // The default for `mkdir`, systemd's StateDirectory= and most volumes.
    set_mode(&dir.0, 0o755);
    assert!(Spool::open(dir.config()).unwrap().has_data(Signal::Traces));
    for writable in [0o775, 0o757] {
        set_mode(&dir.0, writable);
        assert_eq!(
            Spool::open(dir.config()).unwrap_err().kind(),
            io::ErrorKind::PermissionDenied
        );
        assert_eq!(mode(&dir.0), writable, "permissions are never changed");
    }
    set_mode(&dir.0, 0o700);
}

#[cfg(unix)]
#[test]
fn refuses_exposed_signal_directories() {
    let dir = TestDir::new("exposed-signal");
    drop(Spool::open(dir.config()).unwrap());
    let traces = dir.0.join(Signal::Traces.directory_name());
    set_mode(&traces, 0o750);
    assert_eq!(
        Spool::open(dir.config()).unwrap_err().kind(),
        io::ErrorKind::PermissionDenied
    );
    assert_eq!(mode(&traces), 0o750);
}

#[cfg(unix)]
#[test]
fn refuses_a_lock_file_others_can_open() {
    let dir = TestDir::new("exposed-lock");
    drop(Spool::open(dir.config()).unwrap());
    // Others may list the spool directory, so a readable lock is one they
    // could open and hold.
    set_mode(&dir.0, 0o755);
    let lock = dir.0.join(LOCK_FILE);
    set_mode(&lock, 0o644);
    assert_eq!(
        Spool::open(dir.config()).unwrap_err().kind(),
        io::ErrorKind::PermissionDenied
    );
    assert_eq!(mode(&lock), 0o644);
}

#[cfg(unix)]
#[test]
fn exposed_segments_are_left_unread_and_their_names_unused() {
    let dir = TestDir::new("exposed-segment");
    let mut spool = Spool::open(dir.config()).unwrap();
    spool.append(Signal::Logs, b"private", 1).unwrap();
    // The newest segment, so its name is the next one to avoid.
    spool.append(Signal::Traces, b"maybe tampered", 1).unwrap();
    drop(spool);
    let exposed = dir.files(Signal::Traces).remove(0);
    set_mode(&exposed, 0o644);

    let mut spool = Spool::open(dir.config()).unwrap();
    assert_eq!(spool.skipped_segments(), 1);
    assert!(!spool.has_data(Signal::Traces));
    assert!(spool.has_data(Signal::Logs));
    spool.append(Signal::Traces, b"new", 1).unwrap();
    let (chunk, _) = spool.read(Signal::Traces, usize::MAX).unwrap();
    assert_eq!(chunk.unwrap().body, b"new");
    assert_eq!(
        fs::read(&exposed).unwrap()[HEADER_LEN..],
        *b"maybe tampered"
    );
    assert_eq!(mode(&exposed), 0o644);
}

/// Point `link` at the directory `target`: a symlink on Unix, a junction
/// on Windows, which needs no privileges.
#[cfg(any(unix, windows))]
fn link_dir(target: &Path, link: &Path) {
    #[cfg(unix)]
    std::os::unix::fs::symlink(target, link).unwrap();
    #[cfg(windows)]
    assert!(std::process::Command::new("cmd")
        .args(["/C", "mklink", "/J"])
        .args([link, target])
        .status()
        .unwrap()
        .success());
}

#[cfg(any(unix, windows))]
#[test]
fn refuses_a_symlinked_spool_directory() {
    let dir = TestDir::new("symlinked-root");
    fs::create_dir(&dir.0).unwrap();
    let target = dir.0.join("target");
    let link = dir.0.join("link");
    fs::create_dir(&target).unwrap();
    link_dir(&target, &link);

    for path in [link.clone(), link.join(""), link.join(".")] {
        assert_eq!(
            Spool::open(SpoolConfig::new(path)).unwrap_err().kind(),
            io::ErrorKind::PermissionDenied
        );
    }
    assert_eq!(fs::read_dir(&target).unwrap().count(), 0);
}

/// On macOS the temp dir is under `/var`, a symlink to `/private/var`
/// that root owns. System links are refused like any other; use the
/// direct path. Elsewhere this has nothing to check.
#[cfg(unix)]
#[test]
fn refuses_symlinked_system_ancestors() {
    let temp = std::env::temp_dir();
    let real = temp.canonicalize().unwrap();
    if temp == real {
        return;
    }
    let dir = TestDir::new("root-link");
    let through_link = temp.join(dir.0.strip_prefix(&real).unwrap());
    assert_eq!(
        Spool::open(SpoolConfig::new(through_link))
            .unwrap_err()
            .kind(),
        io::ErrorKind::PermissionDenied
    );
    assert!(!dir.0.exists());
}

#[cfg(any(unix, windows))]
#[test]
fn refuses_a_symlinked_ancestor_before_creating_directories() {
    let dir = TestDir::new("symlinked-ancestor");
    fs::create_dir(&dir.0).unwrap();
    let target = dir.0.join("target");
    let link = dir.0.join("link");
    fs::create_dir(&target).unwrap();
    link_dir(&target, &link);

    assert_eq!(
        Spool::open(SpoolConfig::new(link.join("missing").join("spool")))
            .unwrap_err()
            .kind(),
        io::ErrorKind::PermissionDenied
    );
    assert_eq!(fs::read_dir(&target).unwrap().count(), 0);
}

#[cfg(unix)]
#[test]
fn shared_writable_ancestors_must_be_sticky() {
    let parent = TestDir::new("shared-parent");
    fs::create_dir(&parent.0).unwrap();
    let config = SpoolConfig::new(parent.0.join("spool"));
    set_mode(&parent.0, 0o777);
    assert_eq!(
        Spool::open(config.clone()).unwrap_err().kind(),
        io::ErrorKind::PermissionDenied
    );
    assert!(!config.dir.exists());
    set_mode(&parent.0, 0o1777);
    assert!(Spool::open(config).is_ok());
}

#[cfg(unix)]
#[test]
fn skips_a_symlinked_segment_without_touching_its_target() {
    let dir = TestDir::new("symlinked-segment");
    drop(Spool::open(dir.config()).unwrap());
    let target = dir.0.join("target");
    fs::write(&target, b"leave alone").unwrap();
    set_mode(&target, 0o600);
    let link = segment_path(&dir.0, Signal::Traces, 0, CLOSED);
    std::os::unix::fs::symlink(&target, &link).unwrap();

    let mut spool = Spool::open(dir.config()).unwrap();
    assert_eq!(spool.skipped_segments(), 1);
    assert!(spool.read(Signal::Traces, usize::MAX).unwrap().0.is_none());
    assert_eq!(fs::read_link(link).unwrap(), target);
    assert_eq!(fs::read(target).unwrap(), b"leave alone");
}

#[cfg(unix)]
#[test]
fn refuses_a_symlinked_signal_directory() {
    let dir = TestDir::new("symlinked-signal");
    drop(Spool::open(dir.config()).unwrap());
    let traces = dir.0.join(Signal::Traces.directory_name());
    let elsewhere = dir.0.join("elsewhere");
    fs::rename(&traces, &elsewhere).unwrap();
    std::os::unix::fs::symlink(&elsewhere, &traces).unwrap();
    assert_eq!(
        Spool::open(dir.config()).unwrap_err().kind(),
        io::ErrorKind::PermissionDenied
    );
}

#[cfg(unix)]
#[test]
fn refuses_a_writable_or_symlinked_lock_file() {
    let dir = TestDir::new("unsafe-lock");
    drop(Spool::open(dir.config()).unwrap());
    let lock = dir.0.join(LOCK_FILE);
    set_mode(&lock, 0o666);
    assert_eq!(
        Spool::open(dir.config()).unwrap_err().kind(),
        io::ErrorKind::PermissionDenied
    );

    let target = dir.0.join("other-lock");
    set_mode(&lock, 0o600);
    fs::rename(&lock, &target).unwrap();
    std::os::unix::fs::symlink(&target, &lock).unwrap();
    assert!(Spool::open(dir.config()).is_err());
}

#[test]
fn lock_allows_one_spool_per_directory() {
    let dir = TestDir::new("lock");
    let first = Spool::open(dir.config()).unwrap();

    let err = Spool::open(dir.config()).unwrap_err();
    assert!(err.to_string().contains("in use"), "{err}");

    drop(first);
    Spool::open(dir.config()).unwrap();
}

#[test]
fn open_waits_briefly_for_a_lock_being_released() {
    let dir = TestDir::new("lock-release");
    drop(Spool::open(dir.config()).unwrap());
    // Stands in for a child process that shares the lock while it starts.
    let holder = File::open(dir.0.join(LOCK_FILE)).unwrap();
    holder.try_lock().unwrap();
    let release = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(20));
        drop(holder);
    });
    Spool::open(dir.config()).unwrap();
    release.join().unwrap();
}
