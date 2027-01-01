//! Regressions for merging acceptance UI/shutdown results.
//!
//! @author kongweiguang

use std::{error::Error, fmt, io};

use kerminal_application::{AppError, AppResult};

use super::acceptance_outcome;

/// A UI error type with a source chain, proving single-side failure returns the original error rather than a repackaged string.
///
/// @author kongweiguang
#[derive(Debug)]
struct UiMarkerError {
    message: &'static str,
    source: io::Error,
}

impl fmt::Display for UiMarkerError {
    /// Output only a test marker; the source chain is checked separately via `Error::source`.
    ///
    /// @author kongweiguang
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.message)
    }
}

impl Error for UiMarkerError {
    /// Keep the underlying cause to verify the merge entry does not drop source on single-side failure.
    ///
    /// @author kongweiguang
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        Some(&self.source)
    }
}

/// Construct a UI-side failure simulating a hidden-window flow returning an error while the composition root still shuts down.
///
/// @author kongweiguang
fn ui_failure(message: &'static str) -> Result<(), Box<dyn Error>> {
    Err(Box::new(UiMarkerError {
        message,
        source: io::Error::other("ui-source"),
    }))
}

/// Construct a composition root shutdown failure, verifying it is not swallowed by the UI failure branch.
///
/// @author kongweiguang
fn shutdown_failure(message: &'static str) -> AppResult<()> {
    Err(AppError::invalid(message))
}

/// When both sides fail, both causes must be kept, avoiding seeing only the earlier UI error and assuming reclaim finished.
///
/// @author kongweiguang
#[test]
fn combines_ui_and_shutdown_failures() {
    let message = acceptance_outcome(ui_failure("ui-proof"), shutdown_failure("shutdown-proof"))
        .expect_err("both failures must remain an error")
        .to_string();

    assert!(message.contains("ui-proof"));
    assert!(message.contains("shutdown-proof"));
}

/// With only UI failure, return the original error object; neither type nor `source` chain may be replaced by string merging.
///
/// @author kongweiguang
#[test]
fn reports_ui_failure_alone_with_original_type_and_source() {
    let error = acceptance_outcome(ui_failure("ui-only"), Ok(()))
        .expect_err("UI failure must remain an error");

    assert!(error.downcast_ref::<UiMarkerError>().is_some());
    assert_eq!(
        error.source().map(|source| source.to_string()).as_deref(),
        Some("ui-source")
    );
    assert!(!error.to_string().contains("组合根关闭失败"));
}

/// When UI succeeds but composition root shutdown fails, still return the original AppError with sanitized copy and source chain.
///
/// @author kongweiguang
#[test]
fn reports_shutdown_failure_alone_with_original_type_and_source() {
    let shutdown =
        AppError::infrastructure_with_source("shutdown-proof", io::Error::other("shutdown-source"));
    let error = acceptance_outcome(Ok(()), Err(shutdown))
        .expect_err("shutdown failure must remain an error");

    assert!(error.downcast_ref::<AppError>().is_some());
    assert_eq!(error.to_string(), "shutdown-proof");
    assert_eq!(
        error.source().map(|source| source.to_string()).as_deref(),
        Some("shutdown-source")
    );
    assert!(!error.to_string().contains("GPUI 右栏验收失败"));
}

/// Succeed only when both sides are normal.
///
/// @author kongweiguang
#[test]
fn accepts_only_when_both_sides_succeed() {
    assert!(acceptance_outcome(Ok(()), Ok(())).is_ok());
}
