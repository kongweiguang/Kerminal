//! Serial service assembly contract tests for desktop composition.
//!
//! @author kongweiguang

use super::create_serial_port_service;
use tokio_util::sync::CancellationToken;

/// Confirm the real platform service assembled by desktop can respond to cancel before device access, avoiding closing forms triggering enumeration.
#[tokio::test]
async fn composed_serial_port_service_rejects_cancelled_enumeration() {
    let service = create_serial_port_service();
    let cancellation = CancellationToken::new();
    cancellation.cancel();

    let error = service
        .list(cancellation)
        .await
        .expect_err("cancelled enumeration must not query platform devices");
    assert_eq!(error.public_code().as_str(), "cancelled");
}
