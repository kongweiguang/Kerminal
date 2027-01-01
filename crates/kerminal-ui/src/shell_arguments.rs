//! Safely quotes a single command argument based on the confirmed shell dialect.
//!
//! @author kongweiguang

use kerminal_core::model::connections::RemoteShellDialect;

/// Confines untrusted arguments within a single shell literal; unknown dialects fail closed instead of guessing the target shell.
///
/// @author kongweiguang
pub(crate) fn quote_shell_argument(value: &str, dialect: RemoteShellDialect) -> Option<String> {
    match dialect {
        RemoteShellDialect::Posix => Some(format!("'{}'", value.replace('\'', "'\\''"))),
        RemoteShellDialect::Fish => {
            let escaped = value.replace('\\', "\\\\").replace('\'', "\\'");
            Some(format!("'{escaped}'"))
        }
        RemoteShellDialect::PowerShell => Some(format!("'{}'", value.replace('\'', "''"))),
        RemoteShellDialect::Unknown => None,
    }
}
