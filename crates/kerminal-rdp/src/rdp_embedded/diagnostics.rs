//! IronRDP provides secure authentication, transmission, and remote connection mechanisms.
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
// SSPI 0.23 does not provide a named constant for the STATUS_ACCESS_DENIED status in Windows.
const STATUS_ACCESS_DENIED: NStatusCode = NStatusCode(0xc000_0022);

/// CredSSP’s TSRequest returns the server-side NTSTATUS code as InvalidToken; it only recognizes specific account or credentials-related errors.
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

/// The source of the data may be indicated using either “General” or “Custom” labels. It’s necessary to trace the chain of errors involved, as it’s not possible to guess the password based solely on the diagnostic string.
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

/// Only those cases where the specific socket connection is clearly broken can be identified as network interruptions. This helps prevent false alarms regarding protocol or TLS errors, which might be caused by actual connections being lost.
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

/// Timeout, authentication issues, and other transmission failures can occur during the handshake and reactivation process. These issues cannot be simply attributed to protocol errors.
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

/// Authentication, transmission, and protocol-related errors are categorized according to their origins; the publicly available information does not include details about the content returned by the server.
pub(super) fn map_connector_error(error: ConnectorError, context: &'static str) -> AppError {
    if authentication_failure(&error) {
        AppError::authentication_failed().with_source(error)
    } else if is_transport_failure(&error) {
        AppError::infrastructure_with_source(NETWORK_INTERRUPTED, error)
    } else {
        AppError::infrastructure_with_source(context, error)
    }
}

/// Non-NLA instances will return LogonErrors during the activity phase. Only cases where credentials are explicitly failed will be terminated, and users will be given the option to try again with a new password.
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

/// IronRDP converts the server's ErrorInfo into English descriptions. Only fixed upstream values are displayed; other information is not shown directly.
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
