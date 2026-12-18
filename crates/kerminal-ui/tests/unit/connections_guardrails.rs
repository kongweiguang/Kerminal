//! 连接错误恢复提示的展示契约测试。
//!
//! @author kongweiguang

use kerminal_application::{AppError, AuthenticationFailureDetail, AuthenticationFailureReason};

use crate::features::connections::panel::localized_error;

/// 私钥无法读取、无法解码及服务端拒绝认证需要不同的恢复提示，且不能显示诊断中的秘密。
/// @author kongweiguang
#[test]
fn ssh_key_errors_explain_recovery_without_exposing_source() {
    let cause = || std::io::Error::other("fixture-secret-path");
    let unreadable = localized_error(&AppError::infrastructure_with_source(
        "SSH private-key file could not be read",
        cause(),
    ));
    let invalid = localized_error(&AppError::infrastructure_with_source(
        "SSH private key could not be decoded",
        cause(),
    ));
    let refused = localized_error(&AppError::authentication_failed());

    assert!(unreadable.contains("readable") || unreadable.contains("重新选择"));
    assert!(invalid.contains("passphrase") || invalid.contains("口令"));
    assert!(refused.contains("username and credentials") || refused.contains("用户名和凭据"));
    assert!(!unreadable.contains("fixture-secret-path"));
    assert!(!invalid.contains("fixture-secret-path"));
}

/// 无认证失败与 partial_success 必须说明服务器方法或额外认证，不能误导用户检查凭据。
/// @author kongweiguang
#[test]
fn no_auth_and_partial_success_errors_explain_server_methods_without_credential_blame() {
    let rejected = localized_error(&AppError::authentication_failed_with_detail(
        AuthenticationFailureDetail::new(
            AuthenticationFailureReason::NoAuthRejected,
            vec!["publickey".to_owned()],
        ),
    ));
    assert!(rejected.contains("publickey") || rejected.contains("公钥"));
    assert!(!rejected.contains("username and credentials"));
    assert!(!rejected.contains("用户名和凭据"));

    let empty_methods = localized_error(&AppError::authentication_failed_with_detail(
        AuthenticationFailureDetail::new(AuthenticationFailureReason::NoAuthRejected, Vec::new()),
    ));
    assert!(!empty_methods.contains("不支持任何"));
    assert!(!empty_methods.contains("support any"));

    let partial = localized_error(&AppError::authentication_failed_with_detail(
        AuthenticationFailureDetail::new(
            AuthenticationFailureReason::AdditionalAuthenticationRequired,
            vec!["password".to_owned()],
        ),
    ));
    assert!(partial.contains("额外认证") || partial.contains("additional authentication"));
    assert!(!partial.contains("Check the username and credentials"));
    assert!(!partial.contains("检查用户名和凭据"));
}

/// RDP 依赖错误展示固定安装提示，不把底层执行路径或诊断 source 透给用户。
/// @author kongweiguang
#[test]
fn rdp_missing_client_errors_keep_actionable_safe_messages() {
    let windows = localized_error(&AppError::not_found(
        "Windows 远程桌面客户端 mstsc.exe 不可用",
    ));
    let macos = localized_error(&AppError::not_found(
        "macOS LaunchServices open 客户端不可用",
    ));
    let linux = localized_error(&AppError::not_found(
        "未找到 FreeRDP 图形客户端，请安装 xfreerdp 或 wlfreerdp",
    ));

    assert!(windows.contains("mstsc.exe"));
    assert!(macos.contains("Remote Desktop") || macos.contains("远程桌面"));
    assert!(linux.contains("xfreerdp") || linux.contains("wlfreerdp"));
    for message in [windows, macos, linux] {
        assert!(!message.contains("C:\\"));
        assert!(!message.contains("/usr/bin/"));
    }
}
