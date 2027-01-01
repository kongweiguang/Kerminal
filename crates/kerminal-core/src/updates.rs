//! Desktop update use cases are related to infrastructure ports; the application layer only handles version candidates and observable progress.
//!
//! @author kongweiguang

use std::{future::Future, path::PathBuf, sync::Arc};

use async_trait::async_trait;
use tokio::sync::{Mutex, watch};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::{AppError, AppResult};

/// Use different types of isolation methods to prevent errors during the download process, ensuring that only properly verified installation packages are used as inputs.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct UpdateCandidateId(Uuid);

impl UpdateCandidateId {
    /// It is allocated by the adapter when checking the results and entering the running state directory. This prevents the reuse of published versions as identities.
    pub fn new() -> Self {
        Self(Uuid::new_v4())
    }
}

impl Default for UpdateCandidateId {
    /// By default, only new opaque identities are created, without any network-related checks or other associated side effects.
    fn default() -> Self {
        Self::new()
    }
}

/// An independent identity generated after successful download and verification by the updater’s signature.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct DownloadedUpdateId(Uuid);

impl DownloadedUpdateId {
    /// Only after the transmission and signature verification are completed by the infra component, can an installable identity be created.
    pub fn new() -> Self {
        Self(Uuid::new_v4())
    }
}

impl Default for DownloadedUpdateId {
    /// By default, only opaque identities are created. This does not mean that the update package has been downloaded or that the signature has been verified.
    fn default() -> Self {
        Self::new()
    }
}

/// The independent identity for cross-process update and recovery records should not be mistakenly interpreted as an installable download handle.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct UpdateRecoveryId(Uuid);

impl UpdateRecoveryId {
    /// It is created by the infrastructure during the writing of recovery records. The UI can only use it to confirm or clean up the recovery materials.
    pub fn new() -> Self {
        Self(Uuid::new_v4())
    }

    /// Recreating a standardized identity from the UUID in the recovery directory does not mean that the package has been verified or allowed for installation.
    pub fn from_uuid(value: Uuid) -> Self {
        Self(value)
    }

    /// The opaque identity information is serialized along with the restricted receipt file name and body of the message.
    pub fn as_uuid(self) -> Uuid {
        self.0
    }
}

impl Default for UpdateRecoveryId {
    /// By default, only opaque recovery identities are assigned. This does not trigger any side effects related to updates.
    fn default() -> Self {
        Self::new()
    }
}

/// The recovery status displayed during startup; no state can be considered as valid for automatic installation authorization by the UI.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum UpdateRecoveryState {
    PendingConfirmation,
    OutcomeUnknown,
    VersionMatchedAwaitingConfirmation,
}

/// This is the minimum amount of recovery information that should be displayed on the setup interface. This information does not include any update URLs, signatures, public keys, or installation parameters.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct UpdateRecoveryRecord {
    pub id: UpdateRecoveryId,
    pub version: String,
    pub target: String,
    pub artifact_sha256: String,
    pub state: UpdateRecoveryState,
    pub recovery_path: PathBuf,
}

/// Status of merging source configuration with platform capabilities; retains the ability to read recovery records in case of no source available.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum UpdateAvailability {
    Configured,
    Unavailable { reason: &'static str },
}

/// The update candidates only include the information that can be displayed, and do not contain download URLs, public keys, or the original signature text.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct UpdateCandidate {
    pub id: UpdateCandidateId,
    pub version: String,
    pub notes: Option<String>,
    pub published_at: Option<String>,
}

/// The progress is updated using the “watch latest value” mechanism. This ensures that frequent downloads by the terminal do not cause delays in the UI event queue.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct UpdateProgress {
    pub received_bytes: u64,
    pub total_bytes: Option<u64>,
}

/// The download progress is sent by the application layer; the UI does not have access to details related to Tokio watch or channels.
pub struct UpdateProgressReporter {
    sender: watch::Sender<UpdateProgress>,
}

/// Subscribe to the latest available values. The lock is used only when multiple asynchronous readers need to be synchronized with each other; it does not block threads during waiting periods.
#[derive(Clone)]
pub struct UpdateProgressSubscription {
    receiver: Arc<Mutex<watch::Receiver<UpdateProgress>>>,
}

impl UpdateProgressSubscription {
    /// Wait for the next latest snapshot or cancel the collaboration. Keep the watch channel and Tokio details in the application.
    pub async fn next(&self, cancellation: CancellationToken) -> Option<UpdateProgress> {
        let mut receiver = self.receiver.lock().await;
        tokio::select! {
            biased;
            changed = receiver.changed() => changed
                .ok()
                .map(|()| *receiver.borrow_and_update()),
            _ = cancellation.cancelled() => None,
        }
    }
}

/// The handle of the successfully downloaded update package; its ID can only be interpreted by the infra corresponding to the running state directory.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DownloadedUpdate {
    pub id: DownloadedUpdateId,
    pub version: String,
}

/// After the macOS/Linux installer replaces the disk file, the caller must terminate the old process and restart it.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum UpdateInstallDisposition {
    RestartRequired,
}

/// The installation process uses deterministic results to determine whether the submission can be retried safely, or requires manual confirmation.
#[derive(Clone, Debug)]
pub enum UpdateInstallResult {
    Installed(UpdateInstallDisposition),
    NotStarted(AppError),
    FailedNoEffect(AppError),
    OutcomeUnknown(AppError),
}

impl UpdateInstallResult {
    /// Only failures that can prove that the installer has not been started or that the target has not changed are allowed to reuse the same verified handle.
    pub fn can_retry(&self) -> bool {
        matches!(self, Self::NotStarted(_) | Self::FailedNoEffect(_))
    }
}

/// Updated the blocking updater API for port isolation, as well as downloaded cache and platform installation processes.
#[async_trait]
pub trait UpdatePort: Send + Sync + 'static {
    /// Returns the static status of the capability, enabling the UI to clearly indicate why a network request is not possible before initiating it.
    fn availability(&self) -> UpdateAvailability {
        UpdateAvailability::Configured
    }

    /// Check the current build target; both cancel and network errors must be distinguished from “no updates”.
    async fn check(&self, cancel: CancellationToken) -> AppResult<Option<UpdateCandidate>>;

    /// Download and verify the signature of the selected candidate. The implementation team must ensure that duplicate downloads and invalid IDs are avoided.
    async fn download(
        &self,
        candidate_id: UpdateCandidateId,
        cancel: CancellationToken,
        progress: watch::Sender<UpdateProgress>,
    ) -> AppResult<DownloadedUpdate>;

    /// Install packages that have already passed the signature verification. Only those results with no side effects can be reused, and the original handle can be reused for retries.
    async fn install(&self, update_id: DownloadedUpdateId) -> UpdateInstallResult;

    /// When the user cancels before installation, the temporary storage package is released, preventing it from occupying memory and disk space.
    async fn discard(&self, update_id: DownloadedUpdateId) -> AppResult<()>;

    /// Returns the entries that require manual verification during startup. By default, there are no such entries, to prevent unauthorized entities from manipulating the status of the system.
    async fn recoveries(&self) -> AppResult<Vec<UpdateRecoveryRecord>> {
        Ok(Vec::new())
    }

    /// Only the specified recovery materials will be removed after being verified by the user. Never replay the SDK installation process itself.
    async fn acknowledge_recovery(&self, _recovery_id: UpdateRecoveryId) -> AppResult<()> {
        Err(AppError::unsupported("当前更新器不支持恢复材料确认"))
    }
}

/// The use case interface performs pre-checking of cancellations and delegates version checking, downloading, and installation to a single port.
#[derive(Clone)]
pub struct UpdateService {
    port: Arc<dyn UpdatePort>,
}

impl UpdateService {
    /// A single updater adapter is injected by the composition root, preventing the UI from having to handle update operations on its own.
    pub fn new(port: Arc<dyn UpdatePort>) -> Self {
        Self { port }
    }

    /// Query the current capabilities of the same update adapter. It does not access the network, and does not affect the recovery process.
    pub fn availability(&self) -> UpdateAvailability {
        self.port.availability()
    }

    /// Create a typed progress channel; only the application can pass the reporter to the update port.
    pub fn progress_channel() -> (UpdateProgressReporter, UpdateProgressSubscription) {
        let (sender, receiver) = watch::channel(UpdateProgress::default());
        (
            UpdateProgressReporter { sender },
            UpdateProgressSubscription {
                receiver: Arc::new(Mutex::new(receiver)),
            },
        )
    }

    /// If the user cancels, the request will not be triggered. Any errors will be retained by the adapter, and then sent back.
    pub async fn check(&self, cancel: CancellationToken) -> AppResult<Option<UpdateCandidate>> {
        self.check_with_cancellation(cancel, CancellationToken::new())
            .await
    }

    /// Combine the cancellation of users with the closure of applications, and wait for the port tasks to complete the cleanup before returning.
    pub async fn check_with_cancellation(
        &self,
        user_cancel: CancellationToken,
        application_cancel: CancellationToken,
    ) -> AppResult<Option<UpdateCandidate>> {
        let port = Arc::clone(&self.port);
        run_cancellable(
            "更新检查后台任务失败",
            "检查更新已取消",
            "应用退出时取消更新检查",
            user_cancel,
            application_cancel,
            move |cancel| async move { port.check(cancel).await },
        )
        .await
    }

    /// Check the cancel status before downloading to prevent canceled updates from continuing to block the network API.
    pub async fn download(
        &self,
        candidate_id: UpdateCandidateId,
        cancel: CancellationToken,
        progress: watch::Sender<UpdateProgress>,
    ) -> AppResult<DownloadedUpdate> {
        if cancel.is_cancelled() {
            return Err(AppError::cancelled("下载更新已取消"));
        }
        self.port.download(candidate_id, cancel, progress).await
    }

    /// Download through the application-owned reporter, and wait for the adapter to release the network and temporary storage resources after canceling.
    pub async fn download_with_cancellation(
        &self,
        candidate_id: UpdateCandidateId,
        user_cancel: CancellationToken,
        application_cancel: CancellationToken,
        progress: UpdateProgressReporter,
    ) -> AppResult<DownloadedUpdate> {
        let port = Arc::clone(&self.port);
        run_cancellable(
            "更新下载后台任务失败",
            "下载更新已取消",
            "应用退出时取消更新下载",
            user_cancel,
            application_cancel,
            move |cancel| async move { port.download(candidate_id, cancel, progress.sender).await },
        )
        .await
    }

    /// It only accepts type-verified handle, and leaves the deterministic classification of the installation submission results to the host.
    pub async fn install(&self, update_id: DownloadedUpdateId) -> UpdateInstallResult {
        self.port.install(update_id).await
    }

    /// The temporary storage package is released when the user explicitly decides to abandon the installation process before submitting it. The reason for the adapter’s refusal to delete these recovery files remains unknown.
    pub async fn discard(&self, update_id: DownloadedUpdateId) -> AppResult<()> {
        self.port.discard(update_id).await
    }

    /// querying persistent recovery entries for clear display in the UI; the call itself does not retry, nor does it involve any installation or deletion of any materials.
    pub async fn recoveries(&self) -> AppResult<Vec<UpdateRecoveryRecord>> {
        self.port.recoveries().await
    }

    /// Send the user's manual verification of the recovery results to the infrastructure. Only the specified records need to be cleared, without invoking the installer.
    pub async fn acknowledge_recovery(&self, recovery_id: UpdateRecoveryId) -> AppResult<()> {
        self.port.acknowledge_recovery(recovery_id).await
    }
}

/// The callable ports can be placed under the managed Tokio tasks. Cancelation involves notifying the ports first, and then joining their cleanup results.
async fn run_cancellable<T, Build, Fut>(
    task_error_context: &'static str,
    user_cancel_context: &'static str,
    application_cancel_context: &'static str,
    user_cancel: CancellationToken,
    application_cancel: CancellationToken,
    build: Build,
) -> AppResult<T>
where
    T: Send + 'static,
    Build: FnOnce(CancellationToken) -> Fut + Send + 'static,
    Fut: Future<Output = AppResult<T>> + Send + 'static,
{
    if user_cancel.is_cancelled() {
        return Err(AppError::cancelled(user_cancel_context));
    }
    if application_cancel.is_cancelled() {
        return Err(AppError::cancelled(application_cancel_context));
    }

    let operation_cancel = CancellationToken::new();
    let task_cancel = operation_cancel.clone();
    let mut task = tokio::spawn(async move { build(task_cancel).await });
    tokio::select! {
        biased;
        result = &mut task => result
            .map_err(|error| AppError::infrastructure_with_source(task_error_context, error))?,
        _ = user_cancel.cancelled() => {
            operation_cancel.cancel();
            task.await
                .map_err(|error| AppError::infrastructure_with_source(task_error_context, error))?
        }
        _ = application_cancel.cancelled() => {
            operation_cancel.cancel();
            task.await
                .map_err(|error| AppError::infrastructure_with_source(task_error_context, error))?
        }
    }
}
