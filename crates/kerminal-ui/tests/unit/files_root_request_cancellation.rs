//! The cancellation owner who retrieves the root directory must truly release the old provider and ensure the protection of the new generation.
//!
//! @author kongweiguang

use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};

use async_trait::async_trait;
use kerminal_application::{
    AppError, AppResult, ApplicationTaskExecutor, files::FileAccessProvider,
};
use kerminal_domain::{
    files::{
        DeleteTargetKind, DirectoryListing, FileEndpoint, FilePreview, TextDocument,
        WriteTextRequest, WriteTextResult,
    },
    identity::HostId,
};
use tokio::sync::mpsc;
use tokio::time::{Duration, timeout};
use tokio_util::sync::CancellationToken;

use super::BrowserPanel;

struct SuspendedFileProvider {
    started: mpsc::UnboundedSender<usize>,
    finished: mpsc::UnboundedSender<usize>,
    next_request: AtomicUsize,
}

#[async_trait]
impl FileAccessProvider for SuspendedFileProvider {
    /// The testing provider only accepts remote endpoints. This prevents other protocols from being mistaken for SFTP connections.
    fn supports(&self, endpoint: &FileEndpoint) -> bool {
        matches!(endpoint, FileEndpoint::Remote { .. })
    }

    /// Each read operation first reports the start, and then waits for the token passed by the executor. Canceling the receipt confirms that the worker has exited and is no longer waiting.
    async fn list_directory(
        &self,
        cancellation: CancellationToken,
        _endpoint: FileEndpoint,
    ) -> AppResult<DirectoryListing> {
        let request = self.next_request.fetch_add(1, Ordering::AcqRel) + 1;
        let _ = self.started.send(request);
        cancellation.cancelled().await;
        let _ = self.finished.send(request);
        Err(AppError::cancelled("test root provider cancelled"))
    }

    /// The root read test does not include any preview requests.
    async fn preview_file(
        &self,
        _cancellation: CancellationToken,
        _endpoint: FileEndpoint,
        _max_bytes: usize,
    ) -> AppResult<FilePreview> {
        Err(AppError::unsupported("test preview unavailable"))
    }

    /// The root read test does not consider editable text.
    async fn read_text_file(
        &self,
        _cancellation: CancellationToken,
        _endpoint: FileEndpoint,
        _max_bytes: usize,
    ) -> AppResult<TextDocument> {
        Err(AppError::unsupported("test text read unavailable"))
    }

    /// The root read test does not generate any text output.
    async fn write_text_file(
        &self,
        _cancellation: CancellationToken,
        _request: WriteTextRequest,
    ) -> AppResult<WriteTextResult> {
        Err(AppError::unsupported("test text write unavailable"))
    }

    /// The root read test does not create any directories.
    async fn create_directory(
        &self,
        _cancellation: CancellationToken,
        _endpoint: FileEndpoint,
    ) -> AppResult<()> {
        Err(AppError::unsupported("test create unavailable"))
    }

    /// The root read test does not rename the file.
    async fn rename(
        &self,
        _cancellation: CancellationToken,
        _source: FileEndpoint,
        _destination: FileEndpoint,
    ) -> AppResult<()> {
        Err(AppError::unsupported("test rename unavailable"))
    }

    /// The root read test does not modify any permissions.
    async fn chmod(
        &self,
        _cancellation: CancellationToken,
        _endpoint: FileEndpoint,
        _mode: u32,
    ) -> AppResult<()> {
        Err(AppError::unsupported("test chmod unavailable"))
    }

    /// The root read test does not delete any files.
    async fn delete(
        &self,
        _cancellation: CancellationToken,
        _endpoint: FileEndpoint,
        _kind: DeleteTargetKind,
    ) -> AppResult<()> {
        Err(AppError::unsupported("test delete unavailable"))
    }
}

/// The construction will only return the actual FileAccessProvider and observable start/stop channels after a cancel is received.
///
/// @author kongweiguang
fn suspended_provider() -> (
    Arc<SuspendedFileProvider>,
    mpsc::UnboundedReceiver<usize>,
    mpsc::UnboundedReceiver<usize>,
) {
    let (started, started_rx) = mpsc::unbounded_channel();
    let (finished, finished_rx) = mpsc::unbounded_channel();
    (
        Arc::new(SuspendedFileProvider {
            started,
            finished,
            next_request: AtomicUsize::new(0),
        }),
        started_rx,
        finished_rx,
    )
}

/// Run the actual provider method through the production ApplicationTaskExecutor, while retaining the full path to cancel it on the worker.
///
/// @author kongweiguang
fn start_root_provider_read(
    executor: ApplicationTaskExecutor,
    provider: Arc<SuspendedFileProvider>,
    cancellation: CancellationToken,
    endpoint: FileEndpoint,
) -> tokio::task::JoinHandle<AppResult<DirectoryListing>> {
    tokio::spawn(async move {
        executor
            .run_cancellable(cancellation, move |operation_cancellation| async move {
                provider
                    .list_directory(operation_cancellation, endpoint)
                    .await
            })
            .await
    })
}

/// The bounded waiting mechanism will pause the execution of the provider until it can be started or released. If there is a failure, the system will report timing issues instead of causing an infinite pause in the test process.
///
/// @author kongweiguang
async fn receive_read_event(receiver: &mut mpsc::UnboundedReceiver<usize>) -> usize {
    timeout(Duration::from_secs(2), receiver.recv())
        .await
        .expect("root provider event should arrive")
        .expect("root provider event channel should remain open")
}

/// A bounded join executor waiter, which ensures that the actual operation returns after cancellation, rather than just setting the token.
///
/// @author kongweiguang
async fn wait_for_worker(
    worker: tokio::task::JoinHandle<AppResult<DirectoryListing>>,
) -> AppResult<DirectoryListing> {
    timeout(Duration::from_secs(2), worker)
        .await
        .expect("root provider worker should finish after cancellation")
        .expect("root provider worker should remain joinable")
}

/// Explicitly match the cancel results to avoid debugging formats that rely on DirectoryListing.
///
/// @author kongweiguang
fn assert_cancelled(result: AppResult<DirectoryListing>) {
    let error = match result {
        Ok(_) => panic!("suspended root provider must return cancellation"),
        Err(error) => error,
    };
    assert_eq!(
        error.public_code(),
        kerminal_application::PublicErrorCode::Cancelled
    );
}

/// After the cancel of the old root read, it is necessary to release the provider. Its acknowledgment cannot be cleared for tokens from the new generation.
///
/// @author kongweiguang
#[tokio::test]
async fn replacing_root_request_releases_old_provider_without_clearing_new_owner() {
    let executor = ApplicationTaskExecutor::new(tokio::runtime::Handle::current());
    let (provider, mut started, mut finished) = suspended_provider();
    let endpoint = FileEndpoint::remote(HostId::new(), "/srv").expect("valid remote endpoint");
    let mut panel = BrowserPanel::new(endpoint.clone());

    let first = panel.begin_root_request_cancellation(1);
    let first_worker = start_root_provider_read(
        executor.clone(),
        provider.clone(),
        first.clone(),
        endpoint.clone(),
    );
    assert_eq!(receive_read_event(&mut started).await, 1);

    let second = panel.begin_root_request_cancellation(2);
    assert!(first.is_cancelled());
    let second_worker = start_root_provider_read(executor, provider, second.clone(), endpoint);
    assert_eq!(receive_read_event(&mut started).await, 2);
    assert_eq!(receive_read_event(&mut finished).await, 1);
    assert_cancelled(wait_for_worker(first_worker).await);

    panel.finish_root_request_cancellation(1);
    let current = panel
        .root_request_cancellation
        .as_ref()
        .expect("new root request owner remains installed");
    assert_eq!(current.generation, 2);
    assert!(!second.is_cancelled());

    panel.cancel_root_request_cancellation();
    assert!(second.is_cancelled());
    assert_eq!(receive_read_event(&mut finished).await, 2);
    assert_cancelled(wait_for_worker(second_worker).await);
}

/// BrowserPanel Drop cancels the remaining suspended root providers and waits for all task holders of the executor to reclaim their resources.
///
/// @author kongweiguang
#[tokio::test]
async fn dropping_browser_panel_releases_root_provider() {
    let executor = ApplicationTaskExecutor::new(tokio::runtime::Handle::current());
    let (provider, mut started, mut finished) = suspended_provider();
    let endpoint = FileEndpoint::remote(HostId::new(), "/srv").expect("valid remote endpoint");
    let mut panel = BrowserPanel::new(endpoint.clone());
    let cancellation = panel.begin_root_request_cancellation(1);
    let worker = start_root_provider_read(executor, provider, cancellation.clone(), endpoint);
    assert_eq!(receive_read_event(&mut started).await, 1);

    drop(panel);

    assert!(cancellation.is_cancelled());
    assert_eq!(receive_read_event(&mut finished).await, 1);
    assert_cancelled(wait_for_worker(worker).await);
}
