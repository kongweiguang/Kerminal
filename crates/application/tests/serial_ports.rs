//! Cancel and result boundaries of use case applications in the serial port directory.
//!
//! @author kongweiguang

use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};

use async_trait::async_trait;
use kerminal_application::{
    AppError, AppResult,
    connections::{SerialPortDescriptor, SerialPortRepository, SerialPortService},
};
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

struct FakeSerialPortRepository {
    calls: AtomicUsize,
    fail: bool,
}

struct WaitingSerialPortRepository {
    started: Notify,
}

#[async_trait]
impl SerialPortRepository for WaitingSerialPortRepository {
    /// Wait for this cancel token. Confirming the cancel operation can be transmitted from the application use case to the directory adapter being enumerated.
    /// @author kongweiguang
    async fn list(&self, cancel: CancellationToken) -> AppResult<Vec<SerialPortDescriptor>> {
        self.started.notify_one();
        cancel.cancelled().await;
        Err(AppError::cancelled("测试串口枚举已取消"))
    }
}

#[async_trait]
impl SerialPortRepository for FakeSerialPortRepository {
    /// The test directory returns a fixed snapshot or controlled errors, and the serial port devices of the current machine are not accessed.
    /// @author kongweiguang
    async fn list(&self, cancel: CancellationToken) -> AppResult<Vec<SerialPortDescriptor>> {
        self.calls.fetch_add(1, Ordering::Relaxed);
        if cancel.is_cancelled() {
            return Err(AppError::cancelled("测试串口目录请求已取消"));
        }
        if self.fail {
            return Err(AppError::infrastructure("测试串口目录不可用"));
        }
        Ok(vec![SerialPortDescriptor {
            name: "COM17".to_owned(),
            manufacturer: Some("Test vendor".to_owned()),
            product: Some("Test adapter".to_owned()),
            vendor_id: Some(0x1234),
            product_id: Some(0x5678),
        }])
    }
}

/// It confirms that the use case transmits device identity and hardware metadata as they are, without requiring any UI to be bound to the driver crate.
/// @author kongweiguang
#[tokio::test]
async fn lists_platform_descriptors_without_rewriting_identity() {
    let repository = Arc::new(FakeSerialPortRepository {
        calls: AtomicUsize::new(0),
        fail: false,
    });
    let service = SerialPortService::new(repository.clone());

    let ports = service
        .list(CancellationToken::new())
        .await
        .expect("serial directory is available");

    assert_eq!(ports.len(), 1);
    assert_eq!(ports[0].name, "COM17");
    assert_eq!(ports[0].manufacturer.as_deref(), Some("Test vendor"));
    assert_eq!(ports[0].product.as_deref(), Some("Test adapter"));
    assert_eq!(ports[0].vendor_id, Some(0x1234));
    assert_eq!(ports[0].product_id, Some(0x5678));
    assert_eq!(repository.calls.load(Ordering::Relaxed), 1);
}

/// Canceled panel requests must be completed before entering the blocking device enumeration phase.
/// @author kongweiguang
#[tokio::test]
async fn does_not_enumerate_after_request_was_cancelled() {
    let repository = Arc::new(FakeSerialPortRepository {
        calls: AtomicUsize::new(0),
        fail: false,
    });
    let service = SerialPortService::new(repository.clone());
    let cancel = CancellationToken::new();
    cancel.cancel();

    let error = service.list(cancel).await.expect_err("cancel is respected");

    assert_eq!(error.public_code().as_str(), "cancelled");
    assert_eq!(repository.calls.load(Ordering::Relaxed), 0);
}

/// After the enumeration starts, the cancel operation must also reach the repository. It cannot simply discard the returned results in the UI.
/// @author kongweiguang
#[tokio::test]
async fn forwards_cancellation_to_an_in_flight_enumeration() {
    let repository = Arc::new(WaitingSerialPortRepository {
        started: Notify::new(),
    });
    let service = SerialPortService::new(repository.clone());
    let cancel = CancellationToken::new();
    let task = {
        let service = service.clone();
        let cancel = cancel.clone();
        tokio::spawn(async move { service.list(cancel).await })
    };

    repository.started.notified().await;
    cancel.cancel();
    let error = task
        .await
        .expect("enumeration task joins")
        .expect_err("cancelled enumeration is not a successful empty list");

    assert_eq!(error.public_code().as_str(), "cancelled");
}

/// If a directory error is not correctly handled, it may result in an indication that “no device is available”. This would make it difficult for users to distinguish between empty lists and cases where enumeration failed.
/// @author kongweiguang
#[tokio::test]
async fn preserves_repository_failure_category() {
    let repository = Arc::new(FakeSerialPortRepository {
        calls: AtomicUsize::new(0),
        fail: true,
    });
    let service = SerialPortService::new(repository.clone());

    let error = service
        .list(CancellationToken::new())
        .await
        .expect_err("repository failure is surfaced");

    assert_eq!(error.public_code().as_str(), "infrastructure");
    assert_eq!(repository.calls.load(Ordering::Relaxed), 1);
}
