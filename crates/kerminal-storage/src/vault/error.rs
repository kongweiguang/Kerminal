//! The security error boundaries of the Vault adapter.
//!
//! @author kongweiguang

use std::{error::Error, fmt, io};

use kerminal_application::AppError;

/// The unsubmitted, submitted-but-uncertain, and recovered cases are represented separately. None of the original key, plaintext, or TOML data is included in the output.
#[derive(Debug)]
pub enum VaultError {
    Io(io::Error),
    CommitNotCommitted(Box<VaultError>),
    CommitOutcomeUnknown(Box<VaultError>),
    InvalidData,
    MissingKey,
    KeyMismatch,
    MissingEntry,
    UnsafePath,
    ExportTargetExists,
    ExportTargetMissing,
    RecoveryRequired,
    LockUnavailable,
}

impl fmt::Display for VaultError {
    /// Return the stable summary instead of including details about the parsed context or credentials in the error message. This helps prevent potential security issues.
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::Io(_) => "vault storage I/O failed",
            Self::CommitNotCommitted(_) => "vault change was not committed",
            Self::CommitOutcomeUnknown(_) => "vault commit outcome is unknown",
            Self::InvalidData => "vault data is invalid",
            Self::MissingKey => "vault key is missing",
            Self::KeyMismatch => "vault key does not match encrypted entries",
            Self::MissingEntry => "vault entry is missing",
            Self::UnsafePath => "vault path is not a regular file",
            Self::ExportTargetExists => "vault key export destination already exists",
            Self::ExportTargetMissing => "vault key export destination does not exist",
            Self::RecoveryRequired => "vault transaction recovery is required",
            Self::LockUnavailable => "vault storage lock is unavailable",
        })
    }
}

impl Error for VaultError {
    /// Only file system errors are kept as sources for diagnosis, while the TOML text contained in parsing errors is not exposed.
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Io(error) => Some(error),
            Self::CommitNotCommitted(error) | Self::CommitOutcomeUnknown(error) => {
                Some(error.as_ref())
            }
            _ => None,
        }
    }
}

impl From<io::Error> for VaultError {
    /// File errors are kept for internal analysis purposes, but the display always shows nothing related to the path or file content.
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

/// Let the upper levels choose appropriate actions based on whether the result is unknown, pending submission, or requires recovery. Unknown results will not be treated as opportunities for blind retries.
pub(super) fn to_app_error(context: &'static str, error: VaultError) -> AppError {
    match error {
        error @ VaultError::CommitNotCommitted(_) => {
            AppError::conflict("凭据修改未提交，可在确认状态后重试").with_source(error)
        }
        error @ (VaultError::ExportTargetExists | VaultError::ExportTargetMissing) => {
            AppError::conflict("密钥导出目标状态与明确选择的覆盖方式不匹配").with_source(error)
        }
        error @ (VaultError::CommitOutcomeUnknown(_) | VaultError::RecoveryRequired) => {
            AppError::outcome_unknown_with_source(
                "凭据修改结果未知，请先检查恢复状态，不要重试",
                error,
            )
        }
        error => AppError::infrastructure_with_source(context, error),
    }
}
