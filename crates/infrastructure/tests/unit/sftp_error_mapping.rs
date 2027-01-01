//! Protocol errors only expose fixed reasons; remote dynamic text must never reach transfer cards.
//!
//! @author kongweiguang

use kerminal_application::PublicErrorCode;

use super::{SftpError, map_sftp_error};

/// Quota failures keep a readable reason while isolating host, path, and credential text the library error may carry.
///
/// @author kongweiguang
#[test]
fn sftp_limit_failure_keeps_a_specific_safe_reason() {
    let error = map_sftp_error(SftpError::Limited("private-host/private-file".into()));

    assert_eq!(error.public_code(), PublicErrorCode::Infrastructure);
    assert_eq!(error.public_message(), "SFTP 资源配额不足或请求超过限制");
    assert!(!error.public_message().contains("private-host"));
    assert!(!error.public_message().contains("private-file"));
}
