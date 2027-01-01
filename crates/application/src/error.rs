//! The stable error codes and security messages returned by the application use cases.
//!
//! @author kongweiguang

use std::{
    error::Error,
    fmt::{Debug, Display, Formatter},
    sync::Arc,
};

use kerminal_domain::DomainError;

/// It refers to the stable error categories that are shared between the desktop and MCP. The serialization layer should only output this enumeration and `public_message`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PublicErrorCode {
    Invalid,
    NotFound,
    Unsupported,
    CapabilityNotSupported,
    Conflict,
    Cancelled,
    Infrastructure,
    OutcomeUnknown,
    AuthenticationFailed,
    Timeout,
    RemoteExit,
    ConfigurationCorrupt,
}

impl PublicErrorCode {
    /// Returns a stable English-language machine code, which facilitates branch processing by desktop systems and external MCP hosts.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Invalid => "invalid",
            Self::NotFound => "not_found",
            Self::Unsupported => "unsupported",
            Self::CapabilityNotSupported => "capability_not_supported",
            Self::Conflict => "conflict",
            Self::Cancelled => "cancelled",
            Self::Infrastructure => "infrastructure",
            Self::OutcomeUnknown => "outcome_unknown",
            Self::AuthenticationFailed => "authentication_failed",
            Self::Timeout => "timeout",
            Self::RemoteExit => "remote_exit",
            Self::ConfigurationCorrupt => "configuration_corrupt",
        }
    }
}

/// Application layer errors retain detailed information about the sources of the errors. Additionally, the Display/Debug module is configured to only display relevant security-related information.
#[derive(Clone)]
pub enum AppError {
    Invalid {
        context: &'static str,
    },
    NotFound {
        context: &'static str,
    },
    Unsupported {
        context: &'static str,
    },
    CapabilityNotSupported {
        capability: String,
    },
    Conflict {
        context: &'static str,
    },
    Cancelled {
        context: &'static str,
    },
    Infrastructure {
        context: &'static str,
        source: Option<Arc<dyn Error + Send + Sync>>,
    },
    /// Infrastructure failure, accompanied by controlled dynamic diagnostic messages (such as system error codes/errno values).
    ///
    /// The public documentation still uses only the fixed `context`; `detail` is used only for
    /// internal cleanup steps and CI identification purposes. It does not get involved in
    /// display/debug operations. This ensures that paths, commands, or credentials are not included
    /// in the system error messages.
    InfrastructureDetail {
        context: &'static str,
        detail: String,
        source: Option<Arc<dyn Error + Send + Sync>>,
    },
    /// The interactive connection established remotely disconnected unexpectedly. Only errors of this explicit type can trigger a reconnection of the session.
    RetryableRemoteDisconnect {
        source: Arc<dyn Error + Send + Sync>,
    },
    OutcomeUnknown {
        context: &'static str,
        source: Option<Arc<dyn Error + Send + Sync>>,
    },
    DiagnosticSource {
        code: PublicErrorCode,
        message: &'static str,
        source: Arc<dyn Error + Send + Sync>,
    },
    AuthenticationFailed,
    /// Authentication failed, accompanied by masking-related errors (rejection reasons and methods reported by the server). The stable error code remains unchanged.
    AuthenticationFailedWithDetail {
        detail: AuthenticationFailureDetail,
    },
    Timeout {
        operation: &'static str,
    },
    /// The timeout operation name should be used when details of dynamic cleanup steps (such as errno) need to be included. The classification and public description remain unchanged: Timeout.
    TimeoutDetail {
        operation: String,
    },
    RemoteExit {
        status: Option<i32>,
    },
    ConfigurationCorrupt {
        area: &'static str,
    },
}

/// The reasons for authentication failures are publicly available for disclosure. Only the category of rejection is indicated, without including any information about the username, password, or underlying text.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AuthenticationFailureReason {
    /// The password, private key, or agent credentials were rejected.
    Rejected,
    /// Explicit authentication-based login was rejected. The server has already recorded one attempt with an empty password.
    NoAuthRejected,
    /// The server indicates that the authentication process is successful. However, additional authentication steps are still required.
    AdditionalAuthenticationRequired,
}

/// The authentication failure diagnosis only stores the reasons for the failure and the method names announced by the server. This ensures that the information can be displayed or analyzed without revealing any secrets.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AuthenticationFailureDetail {
    pub reason: AuthenticationFailureReason,
    pub remaining_methods: Vec<String>,
}

impl AuthenticationFailureDetail {
    /// The system employs a centralized approach to masking diagnoses. The list of empty methods remains empty, thereby avoiding any assumptions that the server does not support any methods at all.
    pub fn new(reason: AuthenticationFailureReason, remaining_methods: Vec<String>) -> Self {
        Self {
            reason,
            remaining_methods,
        }
    }
}

/// The error return type for use case service sharing.
pub type AppResult<T> = Result<T, AppError>;

impl AppError {
    /// Fixed strings must come from constants in the source code. This helps prevent callers from incorporating arbitrary host names, paths, or credentials into the error messages.
    pub fn invalid(context: &'static str) -> Self {
        Self::Invalid { context }
    }

    /// It’s important to keep a stable “not found” category, and ensure that all public documentation uses fixed descriptions without any input values.
    pub fn not_found(context: &'static str) -> Self {
        Self::NotFound { context }
    }

    /// Clear classifications should be provided for those business intentions that are not supported, afin to define the boundaries of the UI’s functionality.
    pub fn unsupported(context: &'static str) -> Self {
        Self::Unsupported { context }
    }

    /// Indicates insufficient current protocol capabilities. The capability name is a fixed protocol term and does not include any user-inputted values.
    pub fn capability_not_supported(capability: &'static str) -> Self {
        Self::CapabilityNotSupported {
            capability: capability.to_owned(),
        }
    }

    /// It indicates a state conflict. The caller can decide to refresh, retry, or handle the issue manually based on the use case.
    pub fn conflict(context: &'static str) -> Self {
        Self::Conflict { context }
    }

    /// Separate user-initiated cancellations from transmission failures to avoid false cancellations being mistaken for actual failures.
    pub fn cancelled(context: &'static str) -> Self {
        Self::Cancelled { context }
    }

    /// Record fixed causes of business failures. For dynamic underlying reasons, use the constructor with the `source` parameter.
    pub fn infrastructure(context: &'static str) -> Self {
        Self::Infrastructure {
            context,
            source: None,
        }
    }

    /// The underlying error chain is retained for internal diagnosis purposes. At the same time, sensitive source content is not displayed or logged in the debug mode.
    pub fn infrastructure_with_source<E>(context: &'static str, source: E) -> Self
    where
        E: Error + Send + Sync + 'static,
    {
        Self::Infrastructure {
            context,
            source: Some(Arc::new(source)),
        }
    }

    /// The record includes details about the fixed business context, along with a controlled system diagnostic suffix. This suffix is not included in the public documentation.
    ///
    /// Currently, it is used only to include error codes related to the “kind” and “errno” fields
    /// in the cleanup steps. This ensures that the CI process fails with a system error code
    /// instead of just an error message. Additionally, it helps prevent paths, commands, or
    /// credentials from being included in the error messages.
    ///
    /// @author kongweiguang
    pub fn infrastructure_with_detail<E>(context: &'static str, detail: String, source: E) -> Self
    where
        E: Error + Send + Sync + 'static,
    {
        Self::InfrastructureDetail {
            context,
            detail,
            source: Some(Arc::new(source)),
        }
    }

    /// Use a dedicated error branch to mark the disconnection of remote interactive sessions, while retaining the typed diagnostic source beyond masking.
    ///
    /// This category only serves for front-end sessions that allow automatic reconnection; the
    /// caller cannot determine the possibility of reconnection through general infrastructure
    /// errors or `with_source`.
    ///
    /// @author kongweiguang
    pub fn retryable_remote_disconnect<E>(source: E) -> Self
    where
        E: Error + Send + Sync + 'static,
    {
        Self::RetryableRemoteDisconnect {
            source: Arc::new(source),
        }
    }

    /// Only matches the dedicated disconnection variant, to avoid the Manager misinterpreting authentication, timeout, cancel, and ordinary I/O errors as reconnection signals.
    ///
    /// @author kongweiguang
    pub fn is_retryable_remote_disconnect(&self) -> bool {
        matches!(self, Self::RetryableRemoteDisconnect { .. })
    }

    /// The submission action has reached the system boundary, but the result cannot be confirmed before reading-back. The caller must retain the reference materials and recovery materials for further confirmation.
    pub fn outcome_unknown(context: &'static str) -> Self {
        Self::OutcomeUnknown {
            context,
            source: None,
        }
    }

    /// Retain the underlying reasons for the unknown commit results, ensuring that the external orchestration does not mistakenly consider it a confirmed failure that can be safely rolled back.
    pub fn outcome_unknown_with_source<E>(context: &'static str, source: E) -> Self
    where
        E: Error + Send + Sync + 'static,
    {
        Self::OutcomeUnknown {
            context,
            source: Some(Arc::new(source)),
        }
    }

    /// For any stable business categories, masking of diagnostic reasons is performed to prevent loss of internal causes during verification or recovery processes.
    pub fn with_source<E>(self, source: E) -> Self
    where
        E: Error + Send + Sync + 'static,
    {
        let code = self.public_code();
        let message = self.public_message();
        Self::DiagnosticSource {
            code,
            message,
            source: Arc::new(source),
        }
    }

    /// Authentication failures are categorized separately to prevent issues caused by the UI or MCP attempting to guess the underlying SSH credentials.
    pub fn authentication_failed() -> Self {
        Self::AuthenticationFailed
    }

    /// The “Stable Authentication Failure” category is retained, along with details on the reasons for the failure and the method used by the server to handle such situations, afin that users can get clearer instructions during the interface navigation.
    pub fn authentication_failed_with_detail(detail: AuthenticationFailureDetail) -> Self {
        Self::AuthenticationFailedWithDetail { detail }
    }

    /// Returned masking diagnosis due to authentication failure. General authentication fails, or the result is None after being packaged using `with_source`.
    pub fn authentication_failure_detail(&self) -> Option<&AuthenticationFailureDetail> {
        match self {
            Self::AuthenticationFailedWithDetail { detail } => Some(detail),
            _ => None,
        }
    }

    /// It is necessary to distinguish between timeout issues and general network failures, so that the interface can provide retry functionality.
    pub fn timeout(operation: &'static str) -> Self {
        Self::Timeout { operation }
    }

    /// The timeout operation name is used when details of dynamic cleanup steps need to be included. The category and public description are consistent with `timeout`.
    ///
    /// @author kongweiguang
    pub fn timeout_owned(operation: String) -> Self {
        Self::TimeoutDetail { operation }
    }

    /// The operation name of the timeout error record, used to identify specific failed steps for cleanup and diagnosis.
    ///
    /// `public_message` returns "Operation timed out" for all timeouts. It is impossible to
    /// determine whether the issue is due to command budget issues or a depletion of some cleanup
    /// steps based solely on the public documentation. The operation name itself is a source code
    /// constant or a controlled step name, and can be safely used for internal diagnostics and CI
    /// assertions.
    ///
    /// @author kongweiguang
    pub fn timeout_operation(&self) -> Option<&str> {
        match self {
            Self::Timeout { operation } => Some(operation),
            Self::TimeoutDetail { operation } => Some(operation),
            _ => None,
        }
    }

    /// Returns the controlled dynamic diagnostic suffix for infrastructure errors, which is used in internal cleanup processes and to identify system error codes.
    ///
    /// This detail does not go into `public_message`/Display/Debug, to prevent any dynamic text
    /// other than system error codes from being displayed to the UI or MCP. It can only be accessed
    /// when there is a clear need for diagnosing certain internal paths.
    ///
    /// @author kongweiguang
    pub fn diagnostic_detail(&self) -> Option<&str> {
        match self {
            Self::InfrastructureDetail { detail, .. } => Some(detail),
            _ => None,
        }
    }

    /// Retain the remote exit status for use in reporting command results, afin to avoid misinterpreting non-zero exit codes as connection failures.
    pub fn remote_exit(status: Option<i32>) -> Self {
        Self::RemoteExit { status }
    }

    /// The configuration is damaged, and a separate error code is used for reporting the issue. This allows the application to enter a read-only recovery state, rather than overwriting the original files.
    pub fn configuration_corrupt(area: &'static str) -> Self {
        Self::ConfigurationCorrupt { area }
    }

    /// Returns a stable machine code that contains no dynamic context or underlying error messages.
    ///
    /// @author kongweiguang
    pub const fn public_code(&self) -> PublicErrorCode {
        match self {
            Self::Invalid { .. } => PublicErrorCode::Invalid,
            Self::NotFound { .. } => PublicErrorCode::NotFound,
            Self::Unsupported { .. } => PublicErrorCode::Unsupported,
            Self::CapabilityNotSupported { .. } => PublicErrorCode::CapabilityNotSupported,
            Self::Conflict { .. } => PublicErrorCode::Conflict,
            Self::Cancelled { .. } => PublicErrorCode::Cancelled,
            Self::Infrastructure { .. }
            | Self::InfrastructureDetail { .. }
            | Self::RetryableRemoteDisconnect { .. } => PublicErrorCode::Infrastructure,
            Self::OutcomeUnknown { .. } => PublicErrorCode::OutcomeUnknown,
            Self::DiagnosticSource { code, .. } => *code,
            Self::AuthenticationFailed | Self::AuthenticationFailedWithDetail { .. } => {
                PublicErrorCode::AuthenticationFailed
            }
            Self::Timeout { .. } | Self::TimeoutDetail { .. } => PublicErrorCode::Timeout,
            Self::RemoteExit { .. } => PublicErrorCode::RemoteExit,
            Self::ConfigurationCorrupt { .. } => PublicErrorCode::ConfigurationCorrupt,
        }
    }

    /// Return a safe version of the text that can be displayed directly to users. Only controlled source code constants are used; paths, commands, or the original source code are not displayed.
    ///
    /// @author kongweiguang
    pub const fn public_message(&self) -> &'static str {
        match self {
            Self::Invalid { context }
            | Self::NotFound { context }
            | Self::Unsupported { context }
            | Self::Conflict { context }
            | Self::Cancelled { context }
            | Self::Infrastructure { context, .. }
            | Self::InfrastructureDetail { context, .. }
            | Self::OutcomeUnknown { context, .. } => context,
            Self::RetryableRemoteDisconnect { .. } => "远端终端连接意外中断，可重试",
            Self::DiagnosticSource { message, .. } => message,
            Self::CapabilityNotSupported { .. } => "当前连接不支持此能力",
            Self::AuthenticationFailed | Self::AuthenticationFailedWithDetail { .. } => {
                "连接认证失败"
            }
            Self::Timeout { .. } | Self::TimeoutDetail { .. } => "操作超时",
            Self::RemoteExit { .. } => "远端命令已退出",
            Self::ConfigurationCorrupt { .. } => "配置文件损坏，需要恢复",
        }
    }
}

impl From<DomainError> for AppError {
    /// When there are validation errors during the conversion process, the unverified ID information will not be retained.
    fn from(_error: DomainError) -> Self {
        Self::invalid("领域标识无效")
    }
}

impl Debug for AppError {
    /// The debug output includes stable code and security-related information. The underlying source code will only be accessed when explicitly audited by the caller.
    fn fmt(&self, formatter: &mut Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("AppError")
            .field("code", &self.public_code().as_str())
            .field("message", &self.public_message())
            .finish()
    }
}

impl Display for AppError {
    /// The data is often returned directly by the IPC/MCP layer. Therefore, only the masking text intended for users is displayed.
    fn fmt(&self, formatter: &mut Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.public_message())
    }
}

impl Error for AppError {
    /// The underlying source code is only visible within internal error logs. It does not participate in any display/debugging operations, nor is it involved in protocol serialization processes.
    ///
    /// @author kongweiguang
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Infrastructure {
                source: Some(source),
                ..
            }
            | Self::InfrastructureDetail {
                source: Some(source),
                ..
            }
            | Self::RetryableRemoteDisconnect { source }
            | Self::OutcomeUnknown {
                source: Some(source),
                ..
            }
            | Self::DiagnosticSource { source, .. } => Some(source.as_ref()),
            _ => None,
        }
    }
}
