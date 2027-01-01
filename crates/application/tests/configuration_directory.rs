//! Configure fixed identities for use case applications, request receipts, and cancel gate tests.
//!
//! @author kongweiguang

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use kerminal_application::configuration_directory::ConfigurationDirectoryPort;
use kerminal_application::{
    AppError, AppResult, ConfigurationDirectoryKind, ConfigurationDirectoryService,
    OpenConfigurationDirectoryResult,
};
use tokio_util::sync::CancellationToken;

#[derive(Default)]
struct FakeDirectoryPort {
    calls: Mutex<Vec<ConfigurationDirectoryKind>>,
}

#[async_trait]
impl ConfigurationDirectoryPort for FakeDirectoryPort {
    /// Record the identity of the fixed directory and reject requests during testing, simulating the collaboration boundary of the platform ports.
    async fn request_open(
        &self,
        kind: ConfigurationDirectoryKind,
        cancellation: CancellationToken,
    ) -> AppResult<()> {
        if cancellation.is_cancelled() {
            return Err(AppError::cancelled("测试目录请求已取消"));
        }
        self.calls.lock().expect("calls mutex").push(kind);
        Ok(())
    }
}

/// The application receipt only indicates that the request has been accepted by the system, without implying that a file manager window has been displayed.
#[tokio::test]
async fn returns_request_accepted_for_fixed_snippets_kind() {
    let port = Arc::new(FakeDirectoryPort::default());
    let service = ConfigurationDirectoryService::new(port.clone());

    let result = service
        .open(
            ConfigurationDirectoryKind::Snippets,
            CancellationToken::new(),
        )
        .await
        .expect("open request");

    assert_eq!(
        result,
        OpenConfigurationDirectoryResult::RequestAccepted {
            kind: ConfigurationDirectoryKind::Snippets,
        }
    );
    assert_eq!(
        *port.calls.lock().expect("calls mutex"),
        [ConfigurationDirectoryKind::Snippets]
    );
}

/// The recovery entry on the preference page only requests access to the root directory, without allowing expansion to any arbitrary path.
///
/// @author kongweiguang
#[tokio::test]
async fn opens_the_fixed_configuration_root_kind() {
    let port = Arc::new(FakeDirectoryPort::default());
    let service = ConfigurationDirectoryService::new(port.clone());

    let result = service
        .open(ConfigurationDirectoryKind::Root, CancellationToken::new())
        .await
        .expect("open request");

    assert_eq!(
        result,
        OpenConfigurationDirectoryResult::RequestAccepted {
            kind: ConfigurationDirectoryKind::Root,
        }
    );
    assert_eq!(
        *port.calls.lock().expect("calls mutex"),
        [ConfigurationDirectoryKind::Root]
    );
}

/// Canceled calls will be returned at the application boundary, and the platform file manager will not be launched.
#[tokio::test]
async fn cancellation_prevents_open_request() {
    let port = Arc::new(FakeDirectoryPort::default());
    let service = ConfigurationDirectoryService::new(port.clone());
    let cancellation = CancellationToken::new();
    cancellation.cancel();

    assert!(
        service
            .open(ConfigurationDirectoryKind::Snippets, cancellation)
            .await
            .is_err()
    );
    assert!(port.calls.lock().expect("calls mutex").is_empty());
}
