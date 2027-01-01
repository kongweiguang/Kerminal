//! Private platform-semantics tests for storage owner PID probing.
//!
//! @author kongweiguang

use super::{TargetPidStatus, probe_target_pid};

/// The current process must be probeable by the kernel, confirming the success path never misjudges it as missing.
#[cfg(any(windows, unix))]
#[test]
fn target_pid_probe_recognizes_current_process() {
    assert_eq!(
        probe_target_pid(std::process::id()),
        TargetPidStatus::Running
    );
}

#[cfg(unix)]
/// Only ESRCH proves nonexistence; permission denied, signal interruption, and missing errno all stay unknown.
#[test]
fn unix_probe_error_classification_is_conservative() {
    use super::classify_unix_kill_error;

    assert_eq!(
        classify_unix_kill_error(Some(libc::ESRCH)),
        TargetPidStatus::Missing
    );
    assert_eq!(
        classify_unix_kill_error(Some(libc::EPERM)),
        TargetPidStatus::Unknown
    );
    assert_eq!(
        classify_unix_kill_error(Some(libc::EINTR)),
        TargetPidStatus::Unknown
    );
    assert_eq!(classify_unix_kill_error(None), TargetPidStatus::Unknown);
}

#[cfg(unix)]
/// Metadata that cannot be safely converted to pid_t must not serve as evidence for removing a stale owner.
#[test]
fn unix_probe_keeps_out_of_range_pid_unknown() {
    assert_eq!(probe_target_pid(u32::MAX), TargetPidStatus::Unknown);
}

#[cfg(unix)]
/// The three-state probe may only report Missing when the kernel explicitly reports nonexistence.
#[test]
fn unix_probe_recognizes_an_unused_pid() {
    assert_eq!(probe_target_pid(i32::MAX as u32), TargetPidStatus::Missing);
}

#[cfg(windows)]
/// The explicit invalid-PID error from OpenProcess is recyclable; access denied and other errors are not.
#[test]
fn windows_probe_error_classification_is_conservative() {
    use super::classify_windows_open_process_error;
    use windows_sys::Win32::Foundation::{ERROR_ACCESS_DENIED, ERROR_INVALID_PARAMETER};

    assert_eq!(
        classify_windows_open_process_error(ERROR_INVALID_PARAMETER),
        TargetPidStatus::Missing
    );
    assert_eq!(
        classify_windows_open_process_error(ERROR_ACCESS_DENIED),
        TargetPidStatus::Unknown
    );
    assert_eq!(
        classify_windows_open_process_error(u32::MAX),
        TargetPidStatus::Unknown
    );
}

#[cfg(windows)]
/// OpenProcess returns invalid parameter for a nonexistent high PID, proving the Windows missing branch is exercisable.
#[test]
fn windows_probe_recognizes_an_unused_pid() {
    assert_eq!(probe_target_pid(u32::MAX), TargetPidStatus::Missing);
}
