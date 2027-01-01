//! Domain validation errors shared by value objects.
//!
//! @author kongweiguang

use std::fmt::{Display, Formatter};

/// Records only the error category, not the original ID that may contain sensitive information.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DomainError {
    /// The identifier is empty.
    EmptyIdentity,
    /// The identifier contains control characters; file-name restrictions are enforced separately by the concrete storage adapter.
    UnsafeIdentity,
}

impl Display for DomainError {
    /// Uses stable text that does not contain the original ID, avoiding leaking input content when validation fails.
    fn fmt(&self, formatter: &mut Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(match self {
            Self::EmptyIdentity => "标识不能为空",
            Self::UnsafeIdentity => "标识不能包含控制字符",
        })
    }
}

impl std::error::Error for DomainError {}
