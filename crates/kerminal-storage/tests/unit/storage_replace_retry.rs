//! Fault-injection regression for the narrow ReplaceFileW 1175 retry: retried at most once, and any revalidation failure preserves the first unknown result.
//!
//! @author kongweiguang

use std::{cell::Cell, fs, io, path::PathBuf};

use windows_sys::Win32::Foundation::ERROR_UNABLE_TO_REMOVE_REPLACED;

use super::{AtomicCommitError, CommitMode, commit_staged_file_with_replace_retry_using};

/// Each test uses its own temporary directory, never touching the real user data root.
struct Fixture {
    _root: tempfile::TempDir,
    staging: PathBuf,
    destination: PathBuf,
    pending: Vec<u8>,
}

impl Fixture {
    /// Writes a committable staging file and the replacement target; the test controls outcomes only through the injected commit, independent of real file locking.
    fn new() -> Self {
        let root = tempfile::tempdir().expect("create isolated directory");
        let staging = root.path().join("session.json.tmp");
        let destination = root.path().join("session.json");
        let pending = b"{\"version\":3,\"candidate\":true}".to_vec();
        fs::write(&staging, &pending).expect("write staging");
        fs::write(&destination, b"{\"version\":3,\"candidate\":false}").expect("write target");
        Self {
            _root: root,
            staging,
            destination,
            pending,
        }
    }
}

/// Builds the exact 1175 unknown result bound to the version constant, preventing test/production error-code drift.
fn replace_busy() -> AtomicCommitError {
    AtomicCommitError::CommitUnknown(io::Error::from_raw_os_error(
        ERROR_UNABLE_TO_REMOVE_REPLACED as i32,
    ))
}

/// Asserts the result is still the first CommitUnknown 1175, not downgraded to definitive not-committed or a fresh success.
fn assert_busy_unknown(result: Result<(), AtomicCommitError>) {
    let Err(AtomicCommitError::CommitUnknown(error)) = result else {
        panic!("expected the original commit-unknown result");
    };
    assert_eq!(
        error.raw_os_error(),
        Some(ERROR_UNABLE_TO_REMOVE_REPLACED as i32)
    );
}

/// After 1175, passing staging and CAS revalidation permits exactly one second commit and returns its definitive result.
#[test]
fn replace_1175_is_retried_once_after_revalidation() {
    let fixture = Fixture::new();
    let attempts = Cell::new(0);
    let waits = Cell::new(0);
    let revalidated = Cell::new(0);

    let result = commit_staged_file_with_replace_retry_using(
        &fixture.staging,
        &fixture.destination,
        CommitMode::ReplaceExisting,
        &fixture.pending,
        || {
            revalidated.set(revalidated.get() + 1);
            true
        },
        |_, _, _| {
            attempts.set(attempts.get() + 1);
            if attempts.get() == 1 {
                Err(replace_busy())
            } else {
                Ok(())
            }
        },
        || waits.set(waits.get() + 1),
    );

    assert!(result.is_ok());
    assert_eq!(attempts.get(), 2, "1175 后只允许一次重试");
    assert_eq!(waits.get(), 1);
    assert_eq!(revalidated.get(), 1);
}

/// A second 1175 must stop the flow; the single narrow retry must not grow into a retry loop.
#[test]
fn repeated_1175_is_not_retried_again() {
    let fixture = Fixture::new();
    let attempts = Cell::new(0);
    let waits = Cell::new(0);

    let result = commit_staged_file_with_replace_retry_using(
        &fixture.staging,
        &fixture.destination,
        CommitMode::ReplaceExisting,
        &fixture.pending,
        || true,
        |_, _, _| {
            attempts.set(attempts.get() + 1);
            Err(replace_busy())
        },
        || waits.set(waits.get() + 1),
    );

    assert_busy_unknown(result);
    assert_eq!(attempts.get(), 2, "最多只允许一次重试");
    assert_eq!(waits.get(), 1);
}

/// When CAS revalidation is rejected (target revision changed or cancelled), the first unknown result is preserved and real conflicts are never overwritten.
#[test]
fn rejected_revalidation_preserves_first_unknown() {
    let fixture = Fixture::new();
    let attempts = Cell::new(0);
    let revalidated = Cell::new(0);

    let result = commit_staged_file_with_replace_retry_using(
        &fixture.staging,
        &fixture.destination,
        CommitMode::ReplaceExisting,
        &fixture.pending,
        || {
            revalidated.set(revalidated.get() + 1);
            false
        },
        |_, _, _| {
            attempts.set(attempts.get() + 1);
            Err(replace_busy())
        },
        || {},
    );

    assert_busy_unknown(result);
    assert_eq!(attempts.get(), 1, "复核拒绝后不能再提交");
    assert_eq!(revalidated.get(), 1);
}

/// A second NotCommitted still preserves the first unknown, so a transient lock is never misjudged as definitively not committed.
#[test]
fn second_not_committed_preserves_first_unknown() {
    let fixture = Fixture::new();
    let attempts = Cell::new(0);

    let result = commit_staged_file_with_replace_retry_using(
        &fixture.staging,
        &fixture.destination,
        CommitMode::ReplaceExisting,
        &fixture.pending,
        || true,
        |_, _, _| {
            attempts.set(attempts.get() + 1);
            if attempts.get() == 1 {
                Err(replace_busy())
            } else {
                Err(AtomicCommitError::NotCommitted(io::Error::other(
                    "second attempt failed before committing",
                )))
            }
        },
        || {},
    );

    assert_busy_unknown(result);
    assert_eq!(attempts.get(), 2);
}

/// Non-1175 errors and other commit modes never enter the retry; the original error classification is returned unchanged.
#[test]
fn other_errors_and_modes_are_not_retried() {
    let fixture = Fixture::new();
    let attempts = Cell::new(0);
    let waits = Cell::new(0);
    let revalidated = Cell::new(0);

    let result = commit_staged_file_with_replace_retry_using(
        &fixture.staging,
        &fixture.destination,
        CommitMode::ReplaceExisting,
        &fixture.pending,
        || {
            revalidated.set(revalidated.get() + 1);
            true
        },
        |_, _, _| {
            attempts.set(attempts.get() + 1);
            Err(AtomicCommitError::CommitUnknown(
                io::Error::from_raw_os_error(5),
            ))
        },
        || waits.set(waits.get() + 1),
    );

    let Err(AtomicCommitError::CommitUnknown(error)) = result else {
        panic!("expected the original access-denied unknown");
    };
    assert_eq!(error.raw_os_error(), Some(5));
    assert_eq!(attempts.get(), 1);
    assert_eq!(waits.get(), 0);
    assert_eq!(revalidated.get(), 0);

    let attempts = Cell::new(0);
    let result = commit_staged_file_with_replace_retry_using(
        &fixture.staging,
        &fixture.destination,
        CommitMode::CreateNew,
        &fixture.pending,
        || panic!("create-new must not revalidate for a replace retry"),
        |_, _, _| {
            attempts.set(attempts.get() + 1);
            Err(replace_busy())
        },
        || panic!("create-new must not wait for a replace retry"),
    );

    assert_busy_unknown(result);
    assert_eq!(attempts.get(), 1);
}

/// When staging content changes during the wait, the second commit input cannot be confirmed, so the flow stops and preserves the first unknown result.
#[test]
fn changed_staging_preserves_first_unknown() {
    let fixture = Fixture::new();
    let attempts = Cell::new(0);
    let revalidated = Cell::new(0);
    let staging = fixture.staging.clone();

    let result = commit_staged_file_with_replace_retry_using(
        &fixture.staging,
        &fixture.destination,
        CommitMode::ReplaceExisting,
        &fixture.pending,
        || {
            revalidated.set(revalidated.get() + 1);
            true
        },
        |_, _, _| {
            attempts.set(attempts.get() + 1);
            Err(replace_busy())
        },
        || {
            fs::write(&staging, b"tampered and much longer than expected")
                .expect("mutate staging during wait")
        },
    );

    assert_busy_unknown(result);
    assert_eq!(attempts.get(), 1, "staging 不匹配时不能再提交");
    assert_eq!(revalidated.get(), 0, "staging 复核失败时不能调用 CAS 复核");
}
