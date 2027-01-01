//! Tests for default local shell selection and target environment consistency.
//!
//! @author kongweiguang

use std::ffi::OsStr;

use kerminal_application::preferences::DefaultLocalShellProvider;

use super::*;

/// Confirms the Unix default target uses the absolute account shell resolved by portable-pty and exports the same executable path.
///
/// @author kongweiguang
#[cfg(unix)]
#[test]
fn unix_default_target_exports_the_selected_shell() {
    let target = SystemDefaultLocalShellProvider::new()
        .resolve_default()
        .expect("账户默认 shell 应可解析");

    let selected = target.program.to_str().expect("默认 shell 路径应为 UTF-8");
    assert!(usable_unix_shell(selected));
    assert_eq!(
        target.environment.get(OsStr::new("SHELL")),
        Some(&target.program)
    );
}

/// Confirms invalid relative paths and directories are never treated as launchable account shells.
///
/// @author kongweiguang
#[cfg(unix)]
#[test]
fn unix_shell_validation_rejects_relative_path_and_directory() {
    let directory = tempfile::tempdir().expect("创建隔离 shell 测试目录");
    let directory_path = directory.path().to_str().expect("临时目录路径应为 UTF-8");

    assert!(!usable_unix_shell("bin/sh"));
    assert!(!usable_unix_shell(directory_path));
}

/// Confirms the Windows default PowerShell target does not fabricate a Unix SHELL environment variable.
///
/// @author kongweiguang
#[cfg(windows)]
#[test]
fn windows_default_target_does_not_define_unix_shell() {
    let target = SystemDefaultLocalShellProvider::new()
        .resolve_default()
        .expect("Windows 默认 shell 应可解析");

    assert!(!target.environment.contains_key(OsStr::new("SHELL")));
}

/// macOS default zsh/fish should carry `-l` to inherit the login PATH, while bash and non-macOS keep empty arguments to avoid breaking rcfile.
///
/// @author kongweiguang
#[test]
fn macos_default_shell_enables_login_mode_for_zsh_and_fish_only() {
    assert_eq!(
        default_unix_shell_arguments("/bin/zsh", true),
        vec![OsString::from("-l")]
    );
    assert_eq!(
        default_unix_shell_arguments("/opt/homebrew/bin/fish", true),
        vec![OsString::from("-l")]
    );
    assert!(default_unix_shell_arguments("/bin/bash", true).is_empty());
    assert!(default_unix_shell_arguments("/bin/zsh", false).is_empty());
}
