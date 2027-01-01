//! Metadata and cancellation-boundary tests for the local shell platform discoverer.
//!
//! @author kongweiguang

use std::{ffi::OsString, fs, path::PathBuf};

use kerminal_application::{PublicErrorCode, local_shells::LocalShellDiscovery};
use tokio_util::sync::CancellationToken;

use super::*;

/// Discovery must respond to cancellation first, neither reading PATH nor returning an empty list that looks successful.
#[test]
fn cancelled_discovery_returns_cancelled_error() {
    let cancellation = CancellationToken::new();
    cancellation.cancel();

    let error = SystemLocalShellDiscovery::new()
        .discover(&cancellation)
        .expect_err("取消后不得继续扫描");
    assert_eq!(error.public_code(), PublicErrorCode::Cancelled);
}

/// Platform results contain only bounded candidates with stable IDs and absolute executable paths, never launching any candidate process.
#[test]
fn discovered_candidates_are_bounded_and_have_absolute_programs() {
    let candidates = SystemLocalShellDiscovery::new()
        .discover(&CancellationToken::new())
        .expect("文件系统发现应返回候选或空列表");

    assert!(candidates.len() <= MAX_LOCAL_SHELL_CANDIDATES);
    let mut ids = HashSet::new();
    for candidate in candidates {
        assert!(ids.insert(candidate.id().to_owned()));
        assert!(PathBuf::from(candidate.program()).is_absolute());
        assert!(
            candidate
                .display_name()
                .chars()
                .all(|character| !character.is_control())
        );
    }
}

/// Unsatisfied Unix permission bits must not treat plain text files as shells; on Windows the boundary is an actually existing exe.
#[test]
fn executable_file_check_rejects_missing_paths() {
    let directory = tempfile::tempdir().expect("创建隔离测试目录");
    let missing = directory.path().join("missing-shell");
    assert!(!is_executable_file(&missing));

    let executable = directory
        .path()
        .join(if cfg!(windows) { "shell.exe" } else { "shell" });
    fs::write(&executable, b"fixture").expect("写入隔离测试文件");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert!(!is_executable_file(&executable));
        fs::set_permissions(&executable, fs::Permissions::from_mode(0o700))
            .expect("设置可执行权限");
        assert!(is_executable_file(&executable));
    }
    #[cfg(windows)]
    assert!(is_executable_file(&executable));
}

/// Internal helpers for candidate collection stay zeroization-agnostic, ensuring candidate argv can carry space-containing paths directly as OsString.
#[test]
fn shell_candidates_keep_arguments_as_separate_os_strings() {
    let directory = tempfile::tempdir().expect("创建隔离测试目录");
    let executable = directory
        .path()
        .join(if cfg!(windows) { "shell.exe" } else { "shell" });
    fs::write(&executable, b"fixture").expect("写入隔离测试文件");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&executable, fs::Permissions::from_mode(0o700))
            .expect("设置可执行权限");
    }
    let mut candidates = Vec::new();
    let mut seen = HashSet::new();
    let args = vec![OsString::from("argument with spaces")];

    push_candidate(
        &mut candidates,
        &mut seen,
        "test-shell",
        "Test Shell",
        executable,
        args.clone(),
        &CancellationToken::new(),
    )
    .expect("有效候选应被收集");

    assert_eq!(candidates.len(), 1);
    assert_eq!(candidates[0].args(), args.as_slice());
}

/// The macOS candidate list prefers zsh and attaches `-l` for zsh/fish, while Linux keeps bash first with empty arguments.
///
/// @author kongweiguang
#[test]
fn unix_shell_discovery_prioritizes_zsh_and_login_args_on_macos() {
    let macos_specs = super::unix_shell_specs(true);
    assert_eq!(macos_specs[0].0, "zsh");
    assert_eq!(macos_specs[1].0, "bash");
    assert_eq!(
        super::unix_shell_default_arguments("zsh", true),
        vec![OsString::from("-l")]
    );
    assert_eq!(
        super::unix_shell_default_arguments("fish", true),
        vec![OsString::from("-l")]
    );
    assert!(super::unix_shell_default_arguments("bash", true).is_empty());

    let linux_specs = super::unix_shell_specs(false);
    assert_eq!(linux_specs[0].0, "bash");
    assert!(super::unix_shell_default_arguments("zsh", false).is_empty());
}
