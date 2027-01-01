//! The system sends notifications to the adapter for boundary testing purposes; intentionally avoid sending notifications to the actual desktop environment.
//!
//! @author kongweiguang

use crate::platform::notification::NotifyRustAdapter;
use kerminal_application::platform::NotificationPort;
use kerminal_application::{AppError, platform::NotificationPayload};

/// It’s better to use longer descriptions to indicate that the native boundary rejects certain requests, thereby preventing direct invocation of the OS notification API without going through the application’s policies.
#[tokio::test]
async fn adapter_rejects_unbounded_payload_without_touching_os() {
    let result = NotifyRustAdapter
        .send(NotificationPayload {
            title: "T".repeat(73),
            body: "body".to_owned(),
        })
        .await;
    assert!(matches!(result, Err(AppError::Invalid { .. })));
}

/// Empty titles and NUL bytes are treated as format errors, and therefore no default values are provided in the notification crate.
#[tokio::test]
async fn adapter_rejects_invalid_native_text() {
    let empty_title = NotifyRustAdapter
        .send(NotificationPayload {
            title: "  ".to_owned(),
            body: "body".to_owned(),
        })
        .await;
    let nul_body = NotifyRustAdapter
        .send(NotificationPayload {
            title: "Kerminal".to_owned(),
            body: "unsafe\0body".to_owned(),
        })
        .await;
    assert!(matches!(empty_title, Err(AppError::Invalid { .. })));
    assert!(matches!(nul_body, Err(AppError::Invalid { .. })));
}
