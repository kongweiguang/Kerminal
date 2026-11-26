//! 验证上游真实错误类型、登录通知与断开原因不会泄漏诊断内容。
//!
//! @author kongweiguang

#[path = "../src/connections/rdp_embedded/diagnostics.rs"]
mod diagnostics;

use std::io;

use diagnostics::{
    failure_reason, logon_error_is_auth_failure, map_connector_error, remote_disconnect_message,
};
use ironrdp_connector::{
    ConnectorError, ConnectorErrorKind,
    sspi::{
        self, ErrorKind,
        credssp::{NStatusCode, TsRequest},
    },
};
use ironrdp_pdu::rdp::{
    server_error_info::{ErrorInfo, ProtocolIndependentCode},
    session_info::{
        LogonErrorNotificationData, LogonErrorNotificationDataErrorCode,
        LogonErrorNotificationType, LogonErrorsInfo,
    },
};
use ironrdp_session::GracefulDisconnectReason;
use kerminal_application::{PublicErrorCode, connections::rdp_session::RdpCloseReason};

/// 经过上游 TSRequest 的真实错误转换，覆盖 InvalidToken 内携带的 Windows 状态码。
fn status_error(status: NStatusCode) -> ConnectorError {
    let request = TsRequest {
        error_code: Some(status),
        ..Default::default()
    };
    ConnectorError::new(
        "CredSSP",
        ConnectorErrorKind::Credssp(request.check_error().expect_err("server status")),
    )
}

/// 错误密码、空密码被拒绝及账户锁定均可通过明确的服务端状态开启一次性密码重试。
#[test]
fn rdp_credssp_classifies_windows_account_statuses_and_wrapped_errors() {
    for status in [
        NStatusCode(0xc000_0022),
        NStatusCode::WRONG_PASSWORD,
        NStatusCode::LOGON_FAILURE,
        NStatusCode::ACCOUNT_LOCKED_OUT,
        NStatusCode::PASSWORD_EXPIRED,
        NStatusCode::ACCOUNT_DISABLED,
        NStatusCode::NO_SUCH_USER,
    ] {
        let error = map_connector_error(status_error(status), "RDP 认证或激活失败");
        assert_eq!(error.public_code(), PublicErrorCode::AuthenticationFailed);
        assert_eq!(failure_reason(&error), RdpCloseReason::AuthFailed);
    }
    for kind in [
        ErrorKind::LogonDenied,
        ErrorKind::UnknownCredentials,
        ErrorKind::NoCredentials,
        ErrorKind::IncompleteCredentials,
    ] {
        let inner = ConnectorError::new(
            "CredSSP",
            ConnectorErrorKind::Credssp(sspi::Error::new(kind, "sensitive")),
        );
        let outer = ConnectorError::new("outer", ConnectorErrorKind::General).with_source(inner);
        let error = map_connector_error(outer, "RDP 认证或激活失败");
        assert_eq!(error.public_code(), PublicErrorCode::AuthenticationFailed);
        assert!(!error.to_string().contains("sensitive"));
    }
    let denied = ConnectorError::new("CredSSP", ConnectorErrorKind::AccessDenied);
    assert_eq!(
        map_connector_error(denied, "failed").public_code(),
        PublicErrorCode::AuthenticationFailed
    );
}

/// 没有凭据证据的通用错误、无效报文、完整性失败和域控超时不能误报为错误密码。
#[test]
fn rdp_credssp_does_not_misclassify_protocol_or_security_errors() {
    let errors = [
        ConnectorError::new("general", ConnectorErrorKind::General),
        ConnectorError::new(
            "CredSSP",
            ConnectorErrorKind::Credssp(sspi::Error::new(ErrorKind::InvalidToken, "invalid")),
        ),
        ConnectorError::new(
            "CredSSP",
            ConnectorErrorKind::Credssp(sspi::Error::new(ErrorKind::MessageAltered, "integrity")),
        ),
        status_error(NStatusCode::IO_TIMEOUT),
        status_error(NStatusCode::NO_LOGON_SERVERS),
    ];
    for error in errors {
        let error = map_connector_error(error, "RDP 认证或激活失败");
        assert_eq!(error.public_code(), PublicErrorCode::Infrastructure);
        assert_eq!(failure_reason(&error), RdpCloseReason::ProtocolError);
    }
}

/// 重激活期间的上游 I/O 来源必须保留网络分类和中文提示，不能显示底层错误原文。
#[test]
fn rdp_connector_network_failure_remains_distinct_from_authentication() {
    let source = io::Error::new(io::ErrorKind::ConnectionReset, "private network detail");
    let error =
        ConnectorError::new("read frame by hint", ConnectorErrorKind::Custom).with_source(source);
    let error = map_connector_error(error, "RDP 重新激活失败");
    assert_eq!(failure_reason(&error), RdpCloseReason::NetworkError);
    assert_eq!(error.public_message(), "RDP 连接已中断，请检查网络后重试");
    assert!(!error.to_string().contains("private network detail"));
}

/// 仅密码或账户状态触发认证重试；普通会话选项中的相同数值只是 session ID。
#[test]
fn rdp_active_logon_errors_distinguish_credentials_from_session_notifications() {
    let bad_password = LogonErrorsInfo {
        error_type: LogonErrorNotificationType::NtStatus(NStatusCode::LOGON_FAILURE.0),
        error_data: LogonErrorNotificationData::ErrorCode(
            LogonErrorNotificationDataErrorCode::FailedBadPassword,
        ),
    };
    assert!(logon_error_is_auth_failure(&bad_password));
    let locked = LogonErrorsInfo {
        error_type: LogonErrorNotificationType::NtStatus(NStatusCode::ACCOUNT_LOCKED_OUT.0),
        error_data: LogonErrorNotificationData::ErrorCode(
            LogonErrorNotificationDataErrorCode::FailedOther,
        ),
    };
    assert!(logon_error_is_auth_failure(&locked));
    let denied = LogonErrorsInfo {
        error_type: LogonErrorNotificationType::AccessDenied,
        ..locked.clone()
    };
    assert!(logon_error_is_auth_failure(&denied));
    let session_option = LogonErrorsInfo {
        error_type: LogonErrorNotificationType::SessionBusyOptions,
        error_data: LogonErrorNotificationData::SessionId(0),
    };
    assert!(!logon_error_is_auth_failure(&session_option));
    let server_timeout = LogonErrorsInfo {
        error_type: LogonErrorNotificationType::NtStatus(NStatusCode::IO_TIMEOUT.0),
        error_data: LogonErrorNotificationData::ErrorCode(
            LogonErrorNotificationDataErrorCode::FailedOther,
        ),
    };
    assert!(!logon_error_is_auth_failure(&server_timeout));
}

/// 上游把 ErrorInfo 转为英文文本；已知注销状态映射成中文，未知原因不回显敏感内容。
#[test]
fn rdp_disconnect_messages_are_chinese_and_do_not_echo_server_text() {
    assert_eq!(
        remote_disconnect_message(&GracefulDisconnectReason::UserInitiated),
        "远端用户已断开 RDP 会话"
    );
    assert_eq!(
        remote_disconnect_message(&GracefulDisconnectReason::ServerInitiated),
        "远程服务器已断开 RDP 会话"
    );
    let logoff =
        ErrorInfo::ProtocolIndependentCode(ProtocolIndependentCode::LogoffByUser).description();
    assert_eq!(
        remote_disconnect_message(&GracefulDisconnectReason::Other(logoff)),
        "远端用户已注销 RDP 会话"
    );
    let other = GracefulDisconnectReason::Other("secret server detail".to_owned());
    assert_eq!(
        remote_disconnect_message(&other),
        "远程服务器已结束 RDP 会话"
    );
}
