//! The security classification of the CLI spawn error related to the regression of this machine.
//!
//! @author kongweiguang

use std::{error::Error, io};

use kerminal_application::{AppError, PublicErrorCode};

use super::local_spawn_failure;

/// Even after the classification changes, the Infrastructure code and the underlying spawn source will remain intact.
///
/// @author kongweiguang
fn assert_infrastructure_source(
    error: AppError,
    expected_message: &str,
    expected_kind: io::ErrorKind,
) {
    assert_eq!(error.public_code(), PublicErrorCode::Infrastructure);
    assert_eq!(error.public_message(), expected_message);
    let source = Error::source(&error).expect("Infrastructure 应保留原始 spawn source");
    assert_eq!(
        source
            .downcast_ref::<io::Error>()
            .expect("source 类型应保持 io::Error")
            .kind(),
        expected_kind
    );
}

/// Only provides recoverable CLI installation instructions when local Docker/Podman commands are unavailable.
///
/// @author kongweiguang
#[test]
fn missing_known_container_cli_uses_safe_install_guidance() {
    assert_infrastructure_source(
        local_spawn_failure("docker", false, io::Error::from(io::ErrorKind::NotFound)),
        "无法找到或启动本机 Docker CLI（docker），请确认已安装且命令位于 PATH 中",
        io::ErrorKind::NotFound,
    );
    assert_infrastructure_source(
        local_spawn_failure("podman", false, io::Error::from(io::ErrorKind::NotFound)),
        "无法找到或启动本机 Podman CLI（podman），请确认已安装且命令位于 PATH 中",
        io::ErrorKind::NotFound,
    );
}

/// Only those who have the necessary permissions to disable the local CLI will see these permission/policy notifications. The actual path of the local system is not disclosed.
///
/// @author kongweiguang
#[test]
fn known_container_cli_permission_denied_is_actionable_without_path_details() {
    assert_infrastructure_source(
        local_spawn_failure(
            "docker",
            false,
            io::Error::from(io::ErrorKind::PermissionDenied),
        ),
        "本机 Docker CLI（docker）启动被拒绝，请检查可执行权限或系统安全策略",
        io::ErrorKind::PermissionDenied,
    );
    assert_infrastructure_source(
        local_spawn_failure(
            "podman",
            false,
            io::Error::from(io::ErrorKind::PermissionDenied),
        ),
        "本机 Podman CLI（podman）启动被拒绝，请检查可执行权限或系统安全策略",
        io::ErrorKind::PermissionDenied,
    );
}

/// For custom CWD settings, other programs, and other OS-related errors, use general guidelines to avoid reporting ambiguities as signs of missing dependencies.
///
/// @author kongweiguang
#[test]
fn ambiguous_spawn_errors_keep_generic_message() {
    let generic = "本机运维命令启动失败";
    for kind in [io::ErrorKind::NotFound, io::ErrorKind::PermissionDenied] {
        assert_infrastructure_source(
            local_spawn_failure("docker", true, io::Error::from(kind)),
            generic,
            kind,
        );
        assert_infrastructure_source(
            local_spawn_failure("podman", true, io::Error::from(kind)),
            generic,
            kind,
        );
    }
    assert_infrastructure_source(
        local_spawn_failure(
            "C:\\private\\docker.exe",
            false,
            io::Error::from(io::ErrorKind::NotFound),
        ),
        generic,
        io::ErrorKind::NotFound,
    );
    assert_infrastructure_source(
        local_spawn_failure(
            "other-tool",
            false,
            io::Error::from(io::ErrorKind::NotFound),
        ),
        generic,
        io::ErrorKind::NotFound,
    );
    assert_infrastructure_source(
        local_spawn_failure("docker", false, io::Error::from(io::ErrorKind::Other)),
        generic,
        io::ErrorKind::Other,
    );
}
