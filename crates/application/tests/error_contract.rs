//! Application error codes and masking boundary contracts.
//!
//! @author kongweiguang

use std::{error::Error, io};

use kerminal_application::{AppError, PublicErrorCode};

/// The underlying diagnostic causes are retained for internal audits purposes. However, no original error messages are returned during display/debug operations.
#[test]
fn infrastructure_error_retains_source_without_displaying_it() {
    let error = AppError::infrastructure_with_source(
        "本地配置读取失败",
        io::Error::other("secret=/private/path/token"),
    );

    assert_eq!(error.public_code(), PublicErrorCode::Infrastructure);
    assert_eq!(error.to_string(), "本地配置读取失败");
    assert!(!format!("{error:?}").contains("/private/path/token"));
    assert!(error.source().is_some());
}

/// The configuration corruption error does not represent the current recovery status of the host. The status should be expressed separately by `recovery result`.
#[test]
fn corrupt_configuration_message_does_not_claim_recovery_state() {
    let error = AppError::configuration_corrupt("settings");

    assert_eq!(error.public_code(), PublicErrorCode::ConfigurationCorrupt);
    assert_eq!(error.public_message(), "配置文件损坏，需要恢复");
}

/// The unknown commit result must have a unique and stable code. This helps to prevent the caller from mistakenly assuming that the operation can be safely rolled back, leading to an incorrect determination of failure.
#[test]
fn unknown_commit_result_has_stable_code_and_retains_source() {
    let error = AppError::outcome_unknown_with_source(
        "配置提交结果未知，请重新读取确认",
        io::Error::other("private staging detail"),
    );

    assert_eq!(error.public_code(), PublicErrorCode::OutcomeUnknown);
    assert_eq!(error.public_code().as_str(), "outcome_unknown");
    assert_eq!(error.to_string(), "配置提交结果未知，请重新读取确认");
    assert!(error.source().is_some());
    assert!(!format!("{error:?}").contains("private staging detail"));
}

/// For dedicated remote connection failures, the source information is retained. However, the external error codes remain unchanged to ensure compatibility and prevent disclosure of underlying connection details.
///
/// @author kongweiguang
#[test]
fn retryable_remote_disconnect_is_typed_and_redacted() {
    let error = AppError::retryable_remote_disconnect(io::Error::other("private socket detail"));

    assert!(error.is_retryable_remote_disconnect());
    assert_eq!(error.public_code(), PublicErrorCode::Infrastructure);
    assert_eq!(error.to_string(), "远端终端连接意外中断，可重试");
    assert!(!format!("{error:?}").contains("private socket detail"));
    assert!(
        error
            .source()
            .and_then(|source| source.downcast_ref::<io::Error>())
            .is_some()
    );
}

/// General errors, explicit cancellations, and packaged diagnostic errors cannot impersonate the dedicated reconnect signal.
///
/// @author kongweiguang
#[test]
fn unrelated_or_wrapped_errors_are_not_retryable_disconnects() {
    let errors = [
        AppError::infrastructure("普通传输错误"),
        AppError::cancelled("用户取消"),
        AppError::timeout("连接超时"),
        AppError::authentication_failed(),
        AppError::remote_exit(Some(7)),
        AppError::retryable_remote_disconnect(io::Error::other("source"))
            .with_source(io::Error::other("wrapped")),
    ];

    assert!(
        errors
            .iter()
            .all(|error| !error.is_retryable_remote_disconnect())
    );
}
