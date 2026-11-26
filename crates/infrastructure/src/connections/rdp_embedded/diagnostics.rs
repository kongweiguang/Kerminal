//! IronRDP 认证、传输和远端断线的安全分类。
//!
//! @author kongweiguang

use std::{error::Error, io};

use ironrdp_connector::{
    ConnectorError, ConnectorErrorKind,
    sspi::{self, ErrorKind as SspiErrorKind, credssp::NStatusCode},
};
use ironrdp_pdu::rdp::{
    server_error_info::{ErrorInfo, ProtocolIndependentCode},
    session_info::{
        LogonErrorNotificationData, LogonErrorNotificationDataErrorCode,
        LogonErrorNotificationType, LogonErrorsInfo,
    },
};
use ironrdp_session::GracefulDisconnectReason;
use kerminal_application::{AppError, PublicErrorCode, connections::rdp_session::RdpCloseReason};

const NETWORK_INTERRUPTED: &str = "RDP 连接已中断，请检查网络后重试";
// SSPI 0.23 未为 Windows 的 STATUS_ACCESS_DENIED 提供具名常量。
const STATUS_ACCESS_DENIED: NStatusCode = NStatusCode(0xc000_0022);

/// CredSSP 的 TSRequest 将服务端 NTSTATUS 包在 InvalidToken 中；只识别明确的账户或凭据状态。
fn credential_status(status: NStatusCode) -> bool {
    matches!(
        status,
        STATUS_ACCESS_DENIED
            | NStatusCode::INVALID_ACCOUNT_NAME
            | NStatusCode::NO_SUCH_USER
            | NStatusCode::WRONG_PASSWORD
            | NStatusCode::ILL_FORMED_PASSWORD
            | NStatusCode::PASSWORD_RESTRICTION
            | NStatusCode::LOGON_FAILURE
            | NStatusCode::ACCOUNT_RESTRICTION
            | NStatusCode::INVALID_LOGON_HOURS
            | NStatusCode::INVALID_WORKSTATION
            | NStatusCode::PASSWORD_EXPIRED
            | NStatusCode::ACCOUNT_DISABLED
            | NStatusCode::LOGON_NOT_GRANTED
            | NStatusCode::LOGON_TYPE_NOT_GRANTED
            | NStatusCode::PASSWORD_MUST_CHANGE
            | NStatusCode::ACCOUNT_LOCKED_OUT
            | NStatusCode::INSUFFICIENT_LOGON_INFO
            | NStatusCode::SMARTCARD_LOGON_REQUIRED
            | NStatusCode::CTX_LOGON_DISABLED
    )
}

/// 上游可能用 General/Custom 包装来源；遍历类型化错误链，不能按诊断字符串猜密码错误。
fn authentication_failure(error: &(dyn Error + 'static)) -> bool {
    let mut current = Some(error);
    while let Some(source) = current {
        if let Some(connector) = source.downcast_ref::<ConnectorError>()
            && matches!(connector.kind(), ConnectorErrorKind::AccessDenied)
        {
            return true;
        }
        if let Some(sspi) = source.downcast_ref::<sspi::Error>()
            && (matches!(
                sspi.error_type,
                SspiErrorKind::LogonDenied
                    | SspiErrorKind::UnknownCredentials
                    | SspiErrorKind::NoCredentials
                    | SspiErrorKind::IncompleteCredentials
            ) || sspi.nstatus.is_some_and(credential_status))
        {
            return true;
        }
        current = source.source();
    }
    false
}

/// 只把明确的套接字断开类错误识别为网络中断，避免把协议或 TLS 错误误报为断线。
pub(super) fn is_transport_failure(error: &(dyn Error + 'static)) -> bool {
    let mut current = Some(error);
    while let Some(source) = current {
        if let Some(error) = source.downcast_ref::<io::Error>()
            && matches!(
                error.kind(),
                io::ErrorKind::ConnectionAborted
                    | io::ErrorKind::ConnectionRefused
                    | io::ErrorKind::ConnectionReset
                    | io::ErrorKind::BrokenPipe
                    | io::ErrorKind::NotConnected
                    | io::ErrorKind::UnexpectedEof
                    | io::ErrorKind::TimedOut
                    | io::ErrorKind::NetworkDown
                    | io::ErrorKind::NetworkUnreachable
                    | io::ErrorKind::HostUnreachable
            )
        {
            return true;
        }
        current = source.source();
    }
    false
}

/// 认证、超时和明确的传输故障贯穿握手与重激活，不能统一降为协议错误。
pub(super) fn failure_reason(error: &AppError) -> RdpCloseReason {
    match error.public_code() {
        PublicErrorCode::AuthenticationFailed => RdpCloseReason::AuthFailed,
        PublicErrorCode::Timeout => RdpCloseReason::Timeout,
        _ if is_transport_failure(error)
            || matches!(
                error,
                AppError::Infrastructure {
                    context: "RDP TCP 连接失败",
                    ..
                }
            ) =>
        {
            RdpCloseReason::NetworkError
        }
        _ => RdpCloseReason::ProtocolError,
    }
}

/// 认证、传输和协议错误分别保留类型与原始来源；公开文案不展开服务器返回的内容。
pub(super) fn map_connector_error(error: ConnectorError, context: &'static str) -> AppError {
    if authentication_failure(&error) {
        AppError::authentication_failed().with_source(error)
    } else if is_transport_failure(&error) {
        AppError::infrastructure_with_source(NETWORK_INTERRUPTED, error)
    } else {
        AppError::infrastructure_with_source(context, error)
    }
}

/// 非 NLA 会在活动阶段返回 LogonErrors；只对明确凭据失败中止并提供密码重试。
pub(super) fn logon_error_is_auth_failure(info: &LogonErrorsInfo) -> bool {
    match info.error_type {
        LogonErrorNotificationType::AccessDenied => true,
        LogonErrorNotificationType::NtStatus(status) => {
            credential_status(NStatusCode(status))
                || matches!(
                    info.error_data,
                    LogonErrorNotificationData::ErrorCode(
                        LogonErrorNotificationDataErrorCode::FailedBadPassword
                    )
                )
        }
        _ => false,
    }
}

/// IronRDP 将服务器 ErrorInfo 转成英文描述；仅识别固定上游值，其余内容不直接显示。
pub(super) fn remote_disconnect_message(reason: &GracefulDisconnectReason) -> &'static str {
    match reason {
        GracefulDisconnectReason::UserInitiated => "远端用户已断开 RDP 会话",
        GracefulDisconnectReason::ServerInitiated => "远程服务器已断开 RDP 会话",
        GracefulDisconnectReason::Other(description)
            if *description
                == ErrorInfo::ProtocolIndependentCode(ProtocolIndependentCode::LogoffByUser)
                    .description() =>
        {
            "远端用户已注销 RDP 会话"
        }
        GracefulDisconnectReason::Other(description)
            if *description
                == ErrorInfo::ProtocolIndependentCode(
                    ProtocolIndependentCode::RpcInitiatedLogoff,
                )
                .description() =>
        {
            "远程管理员已注销 RDP 会话"
        }
        GracefulDisconnectReason::Other(_) => "远程服务器已结束 RDP 会话",
    }
}
