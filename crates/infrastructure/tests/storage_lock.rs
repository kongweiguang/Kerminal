//! The old version of shared storage lock allows mutual read operations, fault tolerance, and concurrent access.
//!
//! @author kongweiguang

use std::{
    fs,
    fs::OpenOptions,
    path::Path,
    sync::mpsc,
    sync::{
        Arc, Barrier, Condvar, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    thread,
    time::Duration,
};

use kerminal_infrastructure::storage::{StorageCoordinator, StorageLockError};
use sysinfo::{Pid, System};

/// Manually created ownership records, similar to those used in older versions of FileStore, are written here. These records do not contain any user data or sensitive information.
fn write_v1_owner(path: &Path, pid: u32, process_started_at_unix_seconds: u64, nonce: &str) {
    let created_at_unix_ms = 1_800_000_000_000_u64;
    let text = format!(
        "schema_version = 1\npid = {pid}\nprocess_started_at_unix_seconds = {process_started_at_unix_seconds}\ncreated_at_unix_ms = {created_at_unix_ms}\nnonce = \"{nonce}\"\n"
    );
    fs::write(path, text).expect("write synthetic legacy lock metadata");
}

/// Read the startup time of the current testing process, which is used to create an active “owner” that can be recognized by older versions.
fn current_process_started_at() -> u64 {
    let system = System::new_all().expect("read system processes");
    system
        .process(Pid::from_u32(std::process::id()))
        .map(|process| process.start_time())
        .filter(|started_at| *started_at > 0)
        .expect("read current test process start time")
}

/// Select a high PID within the range allowed by the current platform. This prevents the Unix system from encountering overflow issues during the conversion of test PIDs.
fn unused_process_id() -> u32 {
    let system = System::new_all().expect("read system processes");
    #[cfg(windows)]
    let mut candidates = (u32::MAX - 1024..=u32::MAX).rev();
    #[cfg(unix)]
    let mut candidates = ((i32::MAX as u32) - 1024..=i32::MAX as u32).rev();

    candidates
        .find(|pid| !system.processes().contains_key(&Pid::from_u32(*pid)))
        .expect("find an unused synthetic process id")
}

/// During the lock period, it is still allowed for the old v1 reader to read fixed fields from the second handle. When the lock is released, only the own nonce file will be deleted.
#[test]
fn publishes_legacy_v1_metadata_and_removes_owned_lock() {
    let root = tempfile::tempdir().expect("create isolated storage root");
    let storage = StorageCoordinator::new(root.path());
    let lock_path = root.path().join(".storage.lock");

    let guard = storage.lock().expect("acquire storage lock");
    let source = fs::read_to_string(&lock_path).expect("read published owner metadata");
    let metadata: toml::Value = toml::from_str(&source).expect("decode old-compatible TOML");
    let table = metadata.as_table().expect("owner must be a TOML table");
    let mut names = table.keys().map(String::as_str).collect::<Vec<_>>();
    names.sort_unstable();

    assert_eq!(
        names,
        [
            "created_at_unix_ms",
            "nonce",
            "pid",
            "process_started_at_unix_seconds",
            "schema_version",
        ]
    );
    assert_eq!(table["schema_version"].as_integer(), Some(1));
    assert_eq!(
        table["pid"].as_integer(),
        Some(i64::from(std::process::id()))
    );
    assert!(
        table["nonce"]
            .as_str()
            .is_some_and(|nonce| !nonce.is_empty())
    );

    drop(guard);
    assert!(!lock_path.exists(), "released owner record must be removed");
}

/// Effective old version activities must be identified as conflicting by the new adapter. They cannot be overwritten with outdated files.
#[test]
fn rejects_live_legacy_v1_owner_without_changing_it() {
    let root = tempfile::tempdir().expect("create isolated storage root");
    let lock_path = root.path().join(".storage.lock");
    write_v1_owner(
        &lock_path,
        std::process::id(),
        current_process_started_at(),
        "synthetic-legacy-live-owner",
    );
    let original = fs::read(&lock_path).expect("capture synthetic owner bytes");

    let storage = StorageCoordinator::new(root.path());
    let result = storage.lock();

    assert!(matches!(result, Err(StorageLockError::Locked)));
    assert_eq!(
        fs::read(&lock_path).expect("preserved owner bytes"),
        original
    );
}

/// Empty files, corrupted TOML files, and versions in the future must be kept intact and reported accordingly. They should not be mistakenly converted into writable states.
#[test]
fn rejects_invalid_or_future_metadata_without_overwriting() {
    for invalid in [
        String::new(),
        "schema_version = [broken".to_owned(),
        "schema_version = 2\npid = 1\nprocess_started_at_unix_seconds = 1\ncreated_at_unix_ms = 1\nnonce = \"future\"\n".to_owned(),
        "schema_version = 1\npid = 1\nprocess_started_at_unix_seconds = 0\ncreated_at_unix_ms = 1\nnonce = \"unknown-start-time\"\n".to_owned(),
    ] {
        let root = tempfile::tempdir().expect("create isolated storage root");
        let lock_path = root.path().join(".storage.lock");
        fs::write(&lock_path, &invalid).expect("write invalid synthetic metadata");

        let storage = StorageCoordinator::new(root.path());
        let result = storage.lock();

        assert!(matches!(result, Err(StorageLockError::InvalidMetadata)));
        assert_eq!(
            fs::read_to_string(&lock_path).expect("invalid owner remains available for recovery"),
            invalid
        );
    }
}

/// Only the old owner whose PID no longer exists can be reclaimed. After the new owner is released, it will return to a locked-free state.
#[test]
fn reclaims_only_provably_stale_legacy_owner() {
    let root = tempfile::tempdir().expect("create isolated storage root");
    let lock_path = root.path().join(".storage.lock");
    write_v1_owner(&lock_path, unused_process_id(), 1, "synthetic-stale-owner");

    let storage = StorageCoordinator::new(root.path());
    let guard = storage
        .lock()
        .expect("reclaim dead owner and publish a new one");
    let new_source = fs::read_to_string(&lock_path).expect("read replacement owner");
    let new_metadata: toml::Value = toml::from_str(&new_source).expect("decode replacement owner");
    assert_eq!(
        new_metadata["pid"].as_integer(),
        Some(i64::from(std::process::id()))
    );
    assert_ne!(
        new_metadata["nonce"].as_str(),
        Some("synthetic-stale-owner")
    );

    drop(guard);
    assert!(!lock_path.exists());
}

#[cfg(unix)]
/// The overflow during the conversion from Unix pid_t to another type is considered an unknown condition. Therefore, the original owner must be retained and cannot be reclaimed.
#[test]
fn preserves_legacy_owner_when_pid_exceeds_pid_t_range() {
    let root = tempfile::tempdir().expect("create isolated storage root");
    let lock_path = root.path().join(".storage.lock");
    write_v1_owner(&lock_path, u32::MAX, 1, "synthetic-out-of-range-owner");
    let original = fs::read(&lock_path).expect("capture synthetic owner bytes");

    let storage = StorageCoordinator::new(root.path());
    assert!(matches!(storage.lock(), Err(StorageLockError::Locked)));
    assert_eq!(
        fs::read(&lock_path).expect("unknown PID owner remains available for recovery"),
        original
    );
}

/// When the nonce changes, the old guard must retain the new owner’s files, to prevent the release of the path from causing the controller to be deleted.
#[test]
fn release_preserves_replaced_owner_nonce() {
    let root = tempfile::tempdir().expect("create isolated storage root");
    let lock_path = root.path().join(".storage.lock");
    let storage = StorageCoordinator::new(root.path());
    let guard = storage.lock().expect("acquire storage lock");
    write_v1_owner(
        &lock_path,
        std::process::id(),
        current_process_started_at(),
        "synthetic-replacement-owner",
    );
    let replacement = fs::read(&lock_path).expect("capture replacement owner bytes");

    drop(guard);

    assert_eq!(
        fs::read(&lock_path).expect("replacement owner preserved"),
        replacement
    );
}

/// Old files that have been exclusively locked by other handles cannot be reclaimed or rewritten by the new coordinator.
#[test]
fn stale_recovery_respects_an_existing_os_file_lock() {
    let root = tempfile::tempdir().expect("create isolated storage root");
    let lock_path = root.path().join(".storage.lock");
    write_v1_owner(&lock_path, unused_process_id(), 1, "synthetic-stale-owner");
    let original = fs::read(&lock_path).expect("capture stale owner bytes before locking");
    let stale_owner = OpenOptions::new()
        .read(true)
        .write(true)
        .open(&lock_path)
        .expect("open synthetic stale owner");
    stale_owner.lock().expect("hold OS advisory lock");

    let storage = StorageCoordinator::new(root.path());
    assert!(matches!(storage.lock(), Err(StorageLockError::Locked)));

    drop(stale_owner);
    assert_eq!(
        fs::read(&lock_path).expect("owner remains on disk"),
        original
    );
    let guard = storage
        .lock()
        .expect("reclaim after advisory lock owner releases it");
    drop(guard);
    assert!(!lock_path.exists());
}

/// When multiple threads sharing the same coordinator attempt to acquire locks at the same time, the reclaim process for stale locks and protected areas always occurs in a serial manner.
#[test]
fn concurrent_stale_recovery_is_serialized_for_shared_coordinator() {
    const WORKERS: usize = 6;
    let root = tempfile::tempdir().expect("create isolated storage root");
    let lock_path = root.path().join(".storage.lock");
    write_v1_owner(
        &lock_path,
        unused_process_id(),
        1,
        "synthetic-racing-stale-owner",
    );
    let storage = StorageCoordinator::new(root.path());
    let start = Arc::new(Barrier::new(WORKERS + 1));
    let active = Arc::new(AtomicUsize::new(0));
    let overlap_detected = Arc::new(AtomicBool::new(false));
    let mut workers = Vec::with_capacity(WORKERS);

    for _ in 0..WORKERS {
        let storage = storage.clone();
        let start = Arc::clone(&start);
        let active = Arc::clone(&active);
        let overlap_detected = Arc::clone(&overlap_detected);
        workers.push(thread::spawn(move || {
            start.wait();
            let guard = storage
                .lock()
                .expect("shared coordinator serializes lock owners");
            if active.fetch_add(1, Ordering::SeqCst) != 0 {
                overlap_detected.store(true, Ordering::SeqCst);
            }
            thread::sleep(Duration::from_millis(2));
            active.fetch_sub(1, Ordering::SeqCst);
            drop(guard);
        }));
    }

    start.wait();
    for worker in workers {
        worker.join().expect("join lock worker");
    }

    assert!(
        !overlap_detected.load(Ordering::SeqCst),
        "cloned coordinators never overlap protected owners"
    );
    assert!(!lock_path.exists(), "last owner removes its v1 metadata");
}

/// The independent coordinator reclaims resources through the old file object lock mechanism, and during concurrent access, at most one party can become the owner of the resource.
#[test]
fn concurrent_stale_recovery_is_serialized_across_coordinators() {
    const WORKERS: usize = 8;
    let root = tempfile::tempdir().expect("create isolated storage root");
    let lock_path = root.path().join(".storage.lock");
    write_v1_owner(
        &lock_path,
        unused_process_id(),
        1,
        "synthetic-cross-coordinator-stale-owner",
    );

    let start = Arc::new(Barrier::new(WORKERS + 1));
    let active = Arc::new(AtomicUsize::new(0));
    let successes = Arc::new(AtomicUsize::new(0));
    let locked = Arc::new(AtomicUsize::new(0));
    let unexpected = Arc::new(AtomicUsize::new(0));
    // Concurrency-based reclaiming in Windows may expose temporary conflicts that are marked as
    // “delete-pending” as I/O errors. It’s important to record the types of errors along with the
    // errno value, so that failure messages can distinguish between path conflicts and actual
    // permissions/disk failures.
    let unexpected_details = Arc::new(Mutex::new(Vec::<String>::new()));
    let overlap_detected = Arc::new(AtomicBool::new(false));
    let release_owner = Arc::new((Mutex::new(false), Condvar::new()));
    let (attempt_tx, attempt_rx) = mpsc::channel();
    let mut workers = Vec::with_capacity(WORKERS);

    for _ in 0..WORKERS {
        let storage = StorageCoordinator::new(root.path());
        let start = Arc::clone(&start);
        let active = Arc::clone(&active);
        let successes = Arc::clone(&successes);
        let locked = Arc::clone(&locked);
        let unexpected = Arc::clone(&unexpected);
        let unexpected_details = Arc::clone(&unexpected_details);
        let overlap_detected = Arc::clone(&overlap_detected);
        let release_owner = Arc::clone(&release_owner);
        let attempt_tx = attempt_tx.clone();
        workers.push(thread::spawn(move || {
            start.wait();
            let guard = match storage.lock() {
                Ok(guard) => {
                    successes.fetch_add(1, Ordering::SeqCst);
                    if active.fetch_add(1, Ordering::SeqCst) != 0 {
                        overlap_detected.store(true, Ordering::SeqCst);
                    }
                    Some(guard)
                }
                Err(StorageLockError::Locked) => {
                    locked.fetch_add(1, Ordering::SeqCst);
                    None
                }
                Err(error) => {
                    unexpected.fetch_add(1, Ordering::SeqCst);
                    let detail = match &error {
                        StorageLockError::Io(io) => {
                            format!(
                                "Io(kind={:?}, raw_os_error={:?})",
                                io.kind(),
                                io.raw_os_error()
                            )
                        }
                        other => format!("{other:?}"),
                    };
                    unexpected_details
                        .lock()
                        .expect("record unexpected lock error")
                        .push(detail);
                    None
                }
            };
            attempt_tx.send(()).expect("report lock attempt");

            if let Some(guard) = guard {
                let (release_mutex, release_condition) = &*release_owner;
                let mut released = release_mutex.lock().expect("lock test release state");
                while !*released {
                    released = release_condition
                        .wait(released)
                        .expect("wait for test owner release");
                }
                active.fetch_sub(1, Ordering::SeqCst);
                drop(guard);
            }
        }));
    }
    drop(attempt_tx);

    start.wait();
    for _ in 0..WORKERS {
        attempt_rx.recv().expect("collect every lock attempt");
    }
    let observed_successes = successes.load(Ordering::SeqCst);
    let observed_locked = locked.load(Ordering::SeqCst);
    let observed_unexpected = unexpected.load(Ordering::SeqCst);
    let observed_unexpected_details = unexpected_details
        .lock()
        .expect("read unexpected lock errors")
        .clone();
    let observed_active = active.load(Ordering::SeqCst);
    let observed_overlap = overlap_detected.load(Ordering::SeqCst);

    let (release_mutex, release_condition) = &*release_owner;
    *release_mutex.lock().expect("lock test release state") = true;
    release_condition.notify_all();
    for worker in workers {
        worker.join().expect("join independent coordinator");
    }

    assert_eq!(observed_successes, 1);
    // First, assert that there are no unexpected errors. Otherwise, the failure of the locked count will mask the specific errno value, making it impossible to distinguish between temporary conflicts and real failures.
    assert_eq!(
        observed_unexpected, 0,
        "unexpected lock errors must be zero; observed: {observed_unexpected_details:?}"
    );
    assert!(
        observed_unexpected_details.is_empty(),
        "unexpected lock error kinds: {observed_unexpected_details:?}"
    );
    assert_eq!(observed_locked, WORKERS - 1);
    assert_eq!(
        observed_active, 1,
        "the winning owner stays held through all attempts"
    );
    assert!(
        !observed_overlap,
        "independent coordinators never overlap owners"
    );
    assert!(
        !lock_path.exists(),
        "the single winning owner releases its v1 record"
    );
}
