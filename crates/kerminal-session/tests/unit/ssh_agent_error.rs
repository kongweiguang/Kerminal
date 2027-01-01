//! Public error contract when the SSH agent is unavailable.
//!
//! @author kongweiguang

use kerminal_application::PublicErrorCode;

/// A missing agent uses the authentication error code so external startup can offer an explicit password retry, without leaking the underlying path.
///
/// @author kongweiguang
#[test]
fn unavailable_agent_is_an_authentication_error_with_redacted_source() {
    let error = super::unavailable_ssh_agent(std::io::Error::new(
        std::io::ErrorKind::NotFound,
        "private-agent-path",
    ));
    assert_eq!(error.public_code(), PublicErrorCode::AuthenticationFailed);
    assert!(!error.public_message().contains("private-agent-path"));
    assert!(!format!("{error:?}").contains("private-agent-path"));
}
