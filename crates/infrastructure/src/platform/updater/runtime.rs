//! Updating candidates, asynchronous checks and downloads, as well as the lifecycle of SDK installations.
//!
//! @author kongweiguang

use std::{
    collections::HashMap,
    panic::{AssertUnwindSafe, catch_unwind},
    path::PathBuf,
    sync::{Arc, Mutex},
};

use async_trait::async_trait;
use cargo_packager_updater::{Update, reqwest::Certificate};
use kerminal_application::updates::{UpdateAvailability, UpdateRecoveryId, UpdateRecoveryRecord};
use kerminal_application::{
    AppError, AppResult, DownloadedUpdate, DownloadedUpdateId, UpdateCandidate, UpdateCandidateId,
    UpdateInstallResult, UpdatePort, UpdateProgress,
};
use tokio::sync::{Mutex as AsyncMutex, watch};
use tokio_util::sync::CancellationToken;

#[cfg(target_os = "linux")]
use sha2::{Digest, Sha256};

#[cfg(any(target_os = "linux", target_os = "macos", windows))]
use kerminal_application::UpdateInstallDisposition;

#[cfg(target_os = "linux")]
use std::{io, io::Read, os::unix::fs::PermissionsExt, path::Path};

#[cfg(windows)]
use cargo_packager_updater::UpdateFormat;

use super::{download::download_update, metadata, settings::UpdaterSettings};

#[cfg(any(target_os = "linux", test))]
#[path = "appimage_payload.rs"]
mod appimage_payload;

#[derive(Clone, Copy, Eq, PartialEq)]
enum CandidatePhase {
    Available,
    Downloading,
}

struct CandidateRecord {
    update: Update,
    phase: CandidatePhase,
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum DownloadedPhase {
    Ready,
    Installing,
    OutcomeUnknown,
    Discarding,
}

struct DownloadedRecord {
    update: Update,
    recovery_id: UpdateRecoveryId,
    phase: DownloadedPhase,
}

struct InstallPlan {
    update: Update,
    recovery_id: UpdateRecoveryId,
}

struct InstallOutcome {
    result: UpdateInstallResult,
}

#[derive(Default)]
struct StartupTargetSnapshot {
    installation_started: bool,
    digest_computed: bool,
    digest: Option<String>,
}

/// The adapter keeps the status of the synchronization SDK in a single runtime directory, without exposing any updates to the UI.
pub struct CargoPackagerUpdater {
    settings: Option<UpdaterSettings>,
    additional_trust_roots: Vec<Certificate>,
    recovery: super::recovery::RecoveryStore,
    current_target: Option<String>,
    current_version: String,
    availability: UpdateAvailability,
    startup_target_path: Option<PathBuf>,
    startup_target_snapshot: Arc<Mutex<StartupTargetSnapshot>>,
    candidates: Arc<Mutex<HashMap<UpdateCandidateId, CandidateRecord>>>,
    downloaded: Arc<Mutex<HashMap<DownloadedUpdateId, DownloadedRecord>>>,
    check_gate: AsyncMutex<()>,
    download_gate: AsyncMutex<()>,
}

/// When the async download future is discarded, the synchronization state is reset to prevent candidates from being stuck in the “Downloading” state indefinitely.
struct DownloadResetGuard {
    candidates: Arc<Mutex<HashMap<UpdateCandidateId, CandidateRecord>>>,
    candidate_id: UpdateCandidateId,
    active: bool,
}

impl CargoPackagerUpdater {
    /// Even if there is a lack of updates available, or the current installation format doesn’t allow for updates, we still create the same adapter to read and verify the recovery records.
    pub fn new(settings: Option<UpdaterSettings>, recovery_root: PathBuf) -> AppResult<Self> {
        Self::from_settings(settings, recovery_root, Vec::new())
    }

    /// Initializing shared recovery status; the private trust root is only used for isolated TLS testing purposes, and does not affect the URL or any installed policies.
    fn from_settings(
        settings: Option<UpdaterSettings>,
        recovery_root: PathBuf,
        additional_trust_roots: Vec<Certificate>,
    ) -> AppResult<Self> {
        let runtime_supported = UpdaterSettings::supports_current_runtime();
        let startup_target_path = current_runtime_target_path();
        let current_target = cargo_packager_updater::target();
        let current_version = settings
            .as_ref()
            .map(|configured| configured.current_version().to_string())
            .unwrap_or_else(|| env!("CARGO_PKG_VERSION").to_owned());
        let max_recovery_bytes = settings
            .as_ref()
            .map(UpdaterSettings::max_update_bytes)
            .unwrap_or(super::settings::MAX_UPDATE_BYTES);
        let availability = match (&settings, runtime_supported, current_target.is_some()) {
            (None, _, _) => UpdateAvailability::Unavailable {
                reason: "此构建没有有效的更新源或签名公钥",
            },
            (Some(_), false, _) => UpdateAvailability::Unavailable {
                reason: "当前安装形态不支持应用内自动更新",
            },
            (Some(_), _, false) => UpdateAvailability::Unavailable {
                reason: "当前系统无法确定更新目标",
            },
            (Some(_), true, true) => UpdateAvailability::Configured,
        };
        let recovery = super::recovery::RecoveryStore::new(recovery_root, max_recovery_bytes)?;
        Ok(Self {
            settings,
            additional_trust_roots,
            recovery,
            current_target,
            current_version,
            availability,
            startup_target_path,
            startup_target_snapshot: Arc::new(Mutex::new(StartupTargetSnapshot::default())),
            candidates: Arc::new(Mutex::new(HashMap::new())),
            downloaded: Arc::new(Mutex::new(HashMap::new())),
            check_gate: AsyncMutex::new(()),
            download_gate: AsyncMutex::new(()),
        })
    }

    /// The rescan process continues to execute summary calculations and directory synchronization in the blocking pool. When the application task receives a cancel command, it still waits for the persistence to disk boundary.
    async fn load_recoveries(&self) -> AppResult<Vec<UpdateRecoveryRecord>> {
        let recovery = self.recovery.clone();
        let current_version = self.current_version.clone();
        let current_target = self.current_target.clone();
        let startup_target_path = self.startup_target_path.clone();
        let startup_target_snapshot = Arc::clone(&self.startup_target_snapshot);
        tokio::task::spawn_blocking(move || {
            let target = current_target.as_deref().unwrap_or("");
            let initial = recovery.list(&current_version, target, None)?;
            if initial.is_empty() {
                return Ok(initial);
            }
            let mut snapshot = startup_target_snapshot
                .lock()
                .map_err(|_| AppError::infrastructure("更新目标回读状态不可用"))?;
            if !snapshot.digest_computed && !snapshot.installation_started {
                snapshot.digest = startup_target_path
                    .as_deref()
                    .and_then(|path| recovery.target_sha256(path).ok());
                snapshot.digest_computed = true;
            }
            recovery.list(&current_version, target, snapshot.digest.as_deref())
        })
        .await
        .map_err(|error| {
            AppError::infrastructure_with_source("读取更新恢复状态的后台任务失败", error)
        })?
    }

    /// Deleting the explicitly abandoned pending packages; the file system is cleared and placed in the blocking pool to prevent blocking of asynchronous workers.
    async fn remove_recovery(&self, recovery_id: UpdateRecoveryId) -> AppResult<()> {
        let recovery = self.recovery.clone();
        tokio::task::spawn_blocking(move || recovery.remove(recovery_id))
            .await
            .map_err(|error| {
                AppError::infrastructure_with_source("清理更新恢复材料的后台任务失败", error)
            })?
    }

    /// When the update source is missing or the platform does not support it, the network interface should be disabled. However, the ability to read and write from the recovery store remains intact.
    fn require_configured_settings(&self) -> AppResult<&UpdaterSettings> {
        match self.availability {
            UpdateAvailability::Configured => self
                .settings
                .as_ref()
                .ok_or_else(|| AppError::unsupported("当前构建未配置应用内更新源")),
            UpdateAvailability::Unavailable { reason } => Err(AppError::unsupported(reason)),
        }
    }
}

#[async_trait]
impl UpdatePort for CargoPackagerUpdater {
    /// Static capability queries allow builds that lack the necessary feeds to still display a link to the recovery interface in the UI.
    fn availability(&self) -> UpdateAvailability {
        self.availability
    }

    /// Check the SDK manifest using the asynchronous bounded metadata adapter to ensure that network reads are cancellable and the total time limit is clearly defined.
    async fn check(&self, cancel: CancellationToken) -> AppResult<Option<UpdateCandidate>> {
        if cancel.is_cancelled() {
            return Err(AppError::cancelled("检查更新已取消"));
        }
        let settings = self.require_configured_settings()?;
        let _check_guard = lock_or_cancel(&self.check_gate, &cancel, "检查更新已取消").await?;
        if cancel.is_cancelled() {
            return Err(AppError::cancelled("检查更新已取消"));
        }
        self.candidates
            .lock()
            .map_err(|_| AppError::infrastructure("更新候选目录不可用"))?
            .retain(|_, record| record.phase == CandidatePhase::Downloading);

        let update =
            metadata::check(settings, cancel.clone(), &self.additional_trust_roots).await?;

        if cancel.is_cancelled() {
            return Err(AppError::cancelled("检查更新已取消"));
        }
        let Some(update) = update else {
            return Ok(None);
        };
        let candidate = UpdateCandidate {
            id: UpdateCandidateId::new(),
            version: update.version.clone(),
            notes: update.body.clone(),
            published_at: update.date.map(|date| date.to_string()),
        };
        self.candidates
            .lock()
            .map_err(|_| AppError::infrastructure("更新候选目录不可用"))?
            .insert(
                candidate.id,
                CandidateRecord {
                    update,
                    phase: CandidatePhase::Available,
                },
            );
        Ok(Some(candidate))
    }

    /// The gate is set up using only the candidates and installation handle from this session. The historical cache will not block the download of the latest candidates.
    async fn download(
        &self,
        candidate_id: UpdateCandidateId,
        cancel: CancellationToken,
        progress: watch::Sender<UpdateProgress>,
    ) -> AppResult<DownloadedUpdate> {
        if cancel.is_cancelled() {
            return Err(AppError::cancelled("下载更新已取消"));
        }
        let settings = self.require_configured_settings()?;
        let _download_guard =
            lock_or_cancel(&self.download_gate, &cancel, "下载更新已取消").await?;
        if cancel.is_cancelled() {
            return Err(AppError::cancelled("下载更新已取消"));
        }
        if !self
            .downloaded
            .lock()
            .map_err(|_| AppError::infrastructure("已验签更新目录不可用"))?
            .is_empty()
        {
            return Err(AppError::conflict("已有更新包等待安装或释放"));
        }
        let update = {
            let mut candidates = self
                .candidates
                .lock()
                .map_err(|_| AppError::infrastructure("更新候选目录不可用"))?;
            let record = candidates
                .get_mut(&candidate_id)
                .ok_or_else(|| AppError::not_found("更新候选已失效"))?;
            if record.phase != CandidatePhase::Available {
                return Err(AppError::conflict("该更新候选正在下载"));
            }
            record.phase = CandidatePhase::Downloading;
            record.update.clone()
        };
        let mut reset_guard = DownloadResetGuard {
            candidates: self.candidates.clone(),
            candidate_id,
            active: true,
        };
        progress.send_replace(UpdateProgress::default());

        let bytes = download_update(
            &update,
            cancel.clone(),
            progress,
            settings.max_update_bytes(),
            &self.additional_trust_roots,
        )
        .await?;
        if cancel.is_cancelled() {
            return Err(AppError::cancelled("下载更新已取消"));
        }
        if bytes.is_empty() {
            return Err(AppError::infrastructure("更新包为空"));
        }
        if bytes.len() as u64 > settings.max_update_bytes() {
            return Err(AppError::invalid("更新包超过允许的大小限制"));
        }

        let recovery_id = UpdateRecoveryId::new();
        let recovery = self.recovery.clone();
        let target = self
            .current_target
            .clone()
            .ok_or_else(|| AppError::unsupported("当前系统无法确定更新目标"))?;
        let version = update.version.clone();
        tokio::task::spawn_blocking(move || {
            recovery.persist_pending_bytes(recovery_id, &version, &target, &bytes)?;
            recovery.artifact_path(recovery_id)?;
            Ok::<(), AppError>(())
        })
        .await
        .map_err(|error| {
            AppError::infrastructure_with_source("保存更新恢复材料的后台任务失败", error)
        })??;
        if cancel.is_cancelled() {
            self.remove_recovery(recovery_id).await?;
            return Err(AppError::cancelled("下载更新已取消"));
        }

        let mut downloaded = self
            .downloaded
            .lock()
            .map_err(|_| AppError::infrastructure("已验签更新目录不可用"))?;
        if !downloaded.is_empty() {
            return Err(AppError::conflict("已有更新包等待安装或释放"));
        }
        self.candidates
            .lock()
            .map_err(|_| AppError::infrastructure("更新候选目录不可用"))?
            .remove(&candidate_id)
            .ok_or_else(|| AppError::conflict("下载期间更新候选已失效"))?;
        let update_id = DownloadedUpdateId::new();
        let version = update.version.clone();
        downloaded.insert(
            update_id,
            DownloadedRecord {
                update,
                recovery_id,
                phase: DownloadedPhase::Ready,
            },
        );
        reset_guard.active = false;
        Ok(DownloadedUpdate {
            id: update_id,
            version,
        })
    }

    /// The installation cannot be canceled midway; the receipt status is only updated based on the SDK results. For unknown results, the materials will be retained for manual verification.
    ///
    /// @author kongweiguang
    async fn install(&self, update_id: DownloadedUpdateId) -> UpdateInstallResult {
        let plan = {
            let downloaded = self.downloaded.lock().map_err(|_| {
                UpdateInstallResult::NotStarted(AppError::infrastructure("已验签更新目录不可用"))
            });
            let mut downloaded = match downloaded {
                Ok(downloaded) => downloaded,
                Err(result) => return result,
            };
            let record = downloaded.get_mut(&update_id).ok_or_else(|| {
                UpdateInstallResult::NotStarted(AppError::not_found("已验签更新包不存在"))
            });
            let record = match record {
                Ok(record) => record,
                Err(result) => return result,
            };
            match record.phase {
                DownloadedPhase::Ready => {}
                DownloadedPhase::Installing => {
                    return UpdateInstallResult::NotStarted(AppError::conflict("更新包正在安装"));
                }
                DownloadedPhase::OutcomeUnknown => {
                    return UpdateInstallResult::OutcomeUnknown(AppError::outcome_unknown(
                        "该更新包的安装结果待人工确认，不能自动重放",
                    ));
                }
                DownloadedPhase::Discarding => {
                    return UpdateInstallResult::NotStarted(AppError::conflict(
                        "更新包正在清理，不能开始安装",
                    ));
                }
            }
            record.phase = DownloadedPhase::Installing;
            InstallPlan {
                update: record.update.clone(),
                recovery_id: record.recovery_id,
            }
        };
        let recovery_id = plan.recovery_id;
        let downloaded = Arc::clone(&self.downloaded);
        let recovery = self.recovery.clone();
        let startup_target_snapshot = Arc::clone(&self.startup_target_snapshot);
        let install_task = tokio::task::spawn_blocking(move || {
            let outcome = match recovery.read_verified_artifact(recovery_id) {
                Err(error) => InstallOutcome {
                    result: UpdateInstallResult::NotStarted(error),
                },
                Ok(bytes) => {
                    let snapshot_started = startup_target_snapshot
                        .lock()
                        .map(|mut snapshot| snapshot.installation_started = true)
                        .map_err(|_| AppError::infrastructure("更新目标回读状态不可用"));
                    match snapshot_started {
                        Err(error) => InstallOutcome {
                            result: UpdateInstallResult::NotStarted(error),
                        },
                        Ok(()) => match recovery.mark_installing(recovery_id) {
                            Ok(()) => {
                                catch_unwind(AssertUnwindSafe(|| perform_install(plan, bytes)))
                                    .unwrap_or_else(|_| InstallOutcome {
                                        result: UpdateInstallResult::OutcomeUnknown(
                                            AppError::outcome_unknown(
                                                "安装器执行异常，目标状态需要人工核实",
                                            ),
                                        ),
                                    })
                            }
                            Err(error) => match recovery.restore_pending(recovery_id) {
                                Ok(()) => InstallOutcome {
                                    result: UpdateInstallResult::NotStarted(error),
                                },
                                Err(restore_error) => InstallOutcome {
                                    result: UpdateInstallResult::OutcomeUnknown(
                                        AppError::outcome_unknown_with_source(
                                            "安装器未启动，但恢复收据状态需要人工核实",
                                            restore_error,
                                        ),
                                    ),
                                },
                            },
                        },
                    }
                }
            };

            let result = finalize_install_outcome(&recovery, recovery_id, outcome.result);
            finish_install_record(&downloaded, update_id, &result);
            result
        });
        match install_task.await {
            Ok(result) => result,
            Err(error) => {
                mark_install_unknown(&self.downloaded, update_id);
                UpdateInstallResult::OutcomeUnknown(AppError::outcome_unknown_with_source(
                    "安装任务异常结束，目标状态需要人工核实",
                    error,
                ))
            }
        }
    }

    /// Only those packages that have not been yet submitted will be released. If the cleanup fails, only those records that are still in the “Discarding” state will be restored.
    ///
    /// @author kongweiguang
    async fn discard(&self, update_id: DownloadedUpdateId) -> AppResult<()> {
        let recovery_id = {
            let mut downloaded = self
                .downloaded
                .lock()
                .map_err(|_| AppError::infrastructure("已验签更新目录不可用"))?;
            let Some(record) = downloaded.get_mut(&update_id) else {
                return Ok(());
            };
            match record.phase {
                DownloadedPhase::Installing => {
                    return Err(AppError::conflict("更新安装已开始，不能再丢弃"));
                }
                DownloadedPhase::OutcomeUnknown => {
                    return Err(AppError::outcome_unknown(
                        "更新安装结果待人工核实，暂存包已保留",
                    ));
                }
                DownloadedPhase::Discarding => {
                    return Err(AppError::conflict("更新恢复材料正在清理"));
                }
                DownloadedPhase::Ready => record.phase = DownloadedPhase::Discarding,
            }
            record.recovery_id
        };
        match self.remove_recovery(recovery_id).await {
            Ok(()) => {
                if let Ok(mut downloaded) = self.downloaded.lock() {
                    downloaded.remove(&update_id);
                }
                Ok(())
            }
            Err(error) => {
                if let Ok(mut downloaded) = self.downloaded.lock()
                    && let Some(record) = downloaded.get_mut(&update_id)
                    && record.phase == DownloadedPhase::Discarding
                {
                    record.phase = DownloadedPhase::Ready;
                }
                Err(error)
            }
        }
    }

    /// Start the read-back process. After starting the process, the cached data will be retained. Existing processes that have already started will not be replaced by the new data.
    async fn recoveries(&self) -> AppResult<Vec<UpdateRecoveryRecord>> {
        self.load_recoveries().await
    }

    /// Manually confirming the deletion of only the specified recovery directories. If the cleanup fails, the system will revert to the original state without overwriting any data that was still in use.
    ///
    /// @author kongweiguang
    async fn acknowledge_recovery(&self, recovery_id: UpdateRecoveryId) -> AppResult<()> {
        let active_id = {
            let mut downloaded = self
                .downloaded
                .lock()
                .map_err(|_| AppError::infrastructure("已验签更新目录不可用"))?;
            let matching = downloaded
                .iter_mut()
                .find(|(_, record)| record.recovery_id == recovery_id)
                .map(|(update_id, record)| {
                    let prior_phase = record.phase;
                    match prior_phase {
                        DownloadedPhase::Installing => {
                            return Err(AppError::conflict("更新安装已开始，不能确认或清理"));
                        }
                        DownloadedPhase::Discarding => {
                            return Err(AppError::conflict("更新恢复材料正在清理"));
                        }
                        DownloadedPhase::Ready | DownloadedPhase::OutcomeUnknown => {
                            record.phase = DownloadedPhase::Discarding;
                        }
                    }
                    Ok((*update_id, prior_phase))
                });
            matching.transpose()?
        };
        match self.remove_recovery(recovery_id).await {
            Ok(()) => {
                if let (Some((update_id, _)), Ok(mut downloaded)) =
                    (active_id, self.downloaded.lock())
                {
                    downloaded.remove(&update_id);
                }
                Ok(())
            }
            Err(error) => {
                if let (Some((update_id, prior_phase)), Ok(mut downloaded)) =
                    (active_id, self.downloaded.lock())
                    && let Some(record) = downloaded.get_mut(&update_id)
                    && record.phase == DownloadedPhase::Discarding
                {
                    record.phase = prior_phase;
                }
                Err(error)
            }
        }
    }
}

/// Even after successful installation, clearing the cache still cannot prevent a reboot. In case of failure, it’s necessary to maintain a persistent mechanism for safe retries.
fn finalize_install_outcome(
    recovery: &super::recovery::RecoveryStore,
    id: UpdateRecoveryId,
    result: UpdateInstallResult,
) -> UpdateInstallResult {
    if matches!(&result, UpdateInstallResult::Installed(_)) {
        if let Err(error) = recovery.remove(id) {
            tracing::warn!(error = %error, "更新安装已完成，但本次缓存清理失败");
        }
    } else if matches!(
        &result,
        UpdateInstallResult::NotStarted(_) | UpdateInstallResult::FailedNoEffect(_)
    ) && let Err(error) = recovery.restore_pending(id)
    {
        return UpdateInstallResult::OutcomeUnknown(AppError::outcome_unknown_with_source(
            "安装无副作用，但恢复收据状态无法回退",
            error,
        ));
    }
    result
}

impl Drop for DownloadResetGuard {
    /// The fallback mode is only used when the lease is still held by this guard; the synchronization lock does not cross asynchronous boundaries.
    ///
    /// @author kongweiguang
    fn drop(&mut self) {
        if !self.active {
            return;
        }
        if let Ok(mut candidates) = self.candidates.lock()
            && let Some(record) = candidates.get_mut(&self.candidate_id)
            && record.phase == CandidatePhase::Downloading
        {
            record.phase = CandidatePhase::Available;
        }
    }
}

/// The migration of the cache is only performed after the SDK is completed. Any unknown results will result in the installation package being retained for manual recovery purposes. If the migration succeeds, the package will be released.
fn finish_install_record(
    downloaded: &Mutex<HashMap<DownloadedUpdateId, DownloadedRecord>>,
    update_id: DownloadedUpdateId,
    result: &UpdateInstallResult,
) {
    let Ok(mut downloaded) = downloaded.lock() else {
        return;
    };
    match result {
        UpdateInstallResult::Installed(_) => {
            downloaded.remove(&update_id);
        }
        UpdateInstallResult::NotStarted(_) | UpdateInstallResult::FailedNoEffect(_) => {
            if let Some(record) = downloaded.get_mut(&update_id) {
                record.phase = DownloadedPhase::Ready;
            }
        }
        UpdateInstallResult::OutcomeUnknown(_) => {
            if let Some(record) = downloaded.get_mut(&update_id) {
                record.phase = DownloadedPhase::OutcomeUnknown;
            }
        }
    }
}

/// The exception itself does not necessarily indicate whether platform-side side effects have been triggered. Therefore, only the handle is locked, and blind reinstallation is prohibited.
///
/// @author kongweiguang
fn mark_install_unknown(
    downloaded: &Mutex<HashMap<DownloadedUpdateId, DownloadedRecord>>,
    update_id: DownloadedUpdateId,
) {
    if let Ok(mut downloaded) = downloaded.lock()
        && let Some(record) = downloaded.get_mut(&update_id)
    {
        record.phase = DownloadedPhase::OutcomeUnknown;
    }
}

/// Retain the native error types of the SDK; convert panics into the same error boundary before using the file snapshot to determine the actual replacement results.
fn perform_install(plan: InstallPlan, bytes: Vec<u8>) -> InstallOutcome {
    #[cfg(target_os = "linux")]
    {
        let bytes = match appimage_payload::prepare(bytes, 1024 * 1024 * 1024) {
            Ok(bytes) => bytes,
            Err(error) => {
                return InstallOutcome {
                    result: UpdateInstallResult::NotStarted(AppError::infrastructure_with_source(
                        "更新包不是有效的 AppImage，安装器未启动",
                        error,
                    )),
                };
            }
        };
        let before = match appimage_snapshot(&plan.update.extract_path) {
            Ok(snapshot) => snapshot,
            Err(error) => {
                return InstallOutcome {
                    result: UpdateInstallResult::NotStarted(AppError::infrastructure_with_source(
                        "无法确认当前 AppImage，安装器未启动",
                        error,
                    )),
                };
            }
        };
        let sdk_result: cargo_packager_updater::Result<()> =
            match catch_unwind(AssertUnwindSafe(|| plan.update.install(bytes))) {
                Ok(result) => result,
                Err(_) => Err(io::Error::other("updater SDK panicked").into()),
            };
        return reconcile_appimage_install(sdk_result, &plan.update.extract_path, before);
    }

    #[cfg(windows)]
    {
        if !matches!(plan.update.format, UpdateFormat::Nsis) {
            return InstallOutcome {
                result: UpdateInstallResult::NotStarted(AppError::unsupported(
                    "当前只允许通过 NSIS 安装更新",
                )),
            };
        }
        return match plan.update.install(bytes) {
            // The revised SDK will launch the PowerShell launcher. This launcher will create a
            // FILETIME based on the parent process’s PID and UTC time zone settings, waiting for
            // the current process to exit before initiating NSIS. Any failures in saving changes or
            // during the launcher’s initialization will be reported as errors.
            Err(error) => InstallOutcome {
                result: UpdateInstallResult::NotStarted(AppError::infrastructure_with_source(
                    "NSIS 安装器未启动",
                    error,
                )),
            },
            // Ok(()) indicates that the launcher has been successfully started. The SDK will no
            // longer be used to terminate the process on behalf of the caller. After that, the
            // desktop host will gracefully exit through app.quit() in the GPUI main thread. The
            // NSIS will then be activated after the old process exits.
            Ok(()) => InstallOutcome {
                result: UpdateInstallResult::Installed(UpdateInstallDisposition::RestartRequired),
            },
        };
    }

    #[cfg(target_os = "macos")]
    {
        return match plan.update.install(bytes) {
            Ok(()) => InstallOutcome {
                result: UpdateInstallResult::Installed(UpdateInstallDisposition::RestartRequired),
            },
            // The SDK will first unpack the package and replace the.app file; no errors can prove that the backup rollback was complete.
            Err(error) => InstallOutcome {
                result: UpdateInstallResult::OutcomeUnknown(AppError::outcome_unknown_with_source(
                    "macOS 应用替换结果需要人工核实",
                    error,
                )),
            },
        };
    }

    #[allow(unreachable_code)]
    InstallOutcome {
        result: UpdateInstallResult::NotStarted(AppError::unsupported("当前平台不支持应用内更新")),
    }
}

#[cfg(target_os = "linux")]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct AppImageSnapshot {
    sha256: [u8; 32],
    mode: u32,
}

/// Calculate the SHA-256 hash of the target file, as well as determine its execution permissions. These values are used for verification purposes after the file is replaced in the SDK.
#[cfg(target_os = "linux")]
fn appimage_snapshot(path: &Path) -> io::Result<AppImageSnapshot> {
    let path_metadata = std::fs::symlink_metadata(path)?;
    if path_metadata.file_type().is_symlink() || !path_metadata.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "AppImage target must be a regular file",
        ));
    }
    let file = std::fs::File::open(path)?;
    let metadata = file.metadata()?;
    if metadata.len() > 1024 * 1024 * 1024 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "AppImage exceeds the update target size limit",
        ));
    }
    let mut reader = std::io::BufReader::new(file);
    let mut hasher = Sha256::new();
    let mut buffer = [0_u8; 64 * 1024];
    let mut read_total = 0_u64;
    loop {
        let received = reader.read(&mut buffer)?;
        if received == 0 {
            break;
        }
        read_total = read_total
            .checked_add(received as u64)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "AppImage size overflow"))?;
        if read_total > 1024 * 1024 * 1024 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "AppImage exceeds the update target size limit",
            ));
        }
        hasher.update(&buffer[..received]);
    }
    Ok(AppImageSnapshot {
        sha256: hasher.finalize().into(),
        mode: metadata.permissions().mode() & 0o7777,
    })
}

/// Using the SDK return value to distinguish between the snapshot before and after the actual AppImage, without any side effects. Also, it helps to identify if the files have been replaced or if there are unknown states.
#[cfg(target_os = "linux")]
fn reconcile_appimage_install<E>(
    sdk_result: Result<(), E>,
    target: &Path,
    before: AppImageSnapshot,
) -> InstallOutcome
where
    E: std::error::Error + Send + Sync + 'static,
{
    let sdk_error = sdk_result.err();
    let after = appimage_snapshot(target);
    match (sdk_error, after) {
        (None, Ok(after)) if after.mode & 0o111 != 0 => InstallOutcome {
            result: UpdateInstallResult::Installed(UpdateInstallDisposition::RestartRequired),
        },
        (None, Ok(_)) => InstallOutcome {
            result: UpdateInstallResult::OutcomeUnknown(AppError::outcome_unknown(
                "AppImage 更新后缺少执行权限，目标状态需要人工核实",
            )),
        },
        (Some(error), Ok(after)) if after == before => InstallOutcome {
            result: UpdateInstallResult::FailedNoEffect(AppError::infrastructure_with_source(
                "AppImage 更新失败，原文件完整保留",
                error,
            )),
        },
        (Some(error), Ok(_)) => InstallOutcome {
            result: UpdateInstallResult::OutcomeUnknown(AppError::outcome_unknown_with_source(
                "AppImage 替换结果需要人工核实",
                error,
            )),
        },
        (None, Err(error)) => InstallOutcome {
            result: UpdateInstallResult::OutcomeUnknown(AppError::outcome_unknown_with_source(
                "无法读取 AppImage 替换结果",
                error,
            )),
        },
        (Some(error), Err(_read_error)) => InstallOutcome {
            result: UpdateInstallResult::OutcomeUnknown(AppError::outcome_unknown_with_source(
                "AppImage 替换结果需要人工核实",
                error,
            )),
        },
    }
}

/// The true target files for updating the operating mode are only identified during the initialization phase. In macOS, the matching is done based on the exact components of the bundle.
fn current_runtime_target_path() -> Option<PathBuf> {
    #[cfg(target_os = "linux")]
    {
        std::env::var_os("APPIMAGE").map(PathBuf::from)
    }
    #[cfg(target_os = "macos")]
    {
        use std::ffi::OsStr;

        let executable = std::env::current_exe().ok()?;
        let macos_dir = executable.parent()?;
        let contents_dir = macos_dir.parent()?;
        if executable.file_name()? != OsStr::new("kerminal")
            || macos_dir.file_name()? != OsStr::new("MacOS")
            || contents_dir.file_name()? != OsStr::new("Contents")
        {
            return None;
        }
        Some(executable)
    }
    #[cfg(windows)]
    {
        None
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
    {
        None
    }
}

/// Also, monitor for cancellations while waiting for shared operation slots. It is not allowed for canceled requests to remain in the queue after long downloads.
async fn lock_or_cancel<'a>(
    gate: &'a AsyncMutex<()>,
    cancellation: &CancellationToken,
    message: &'static str,
) -> AppResult<tokio::sync::MutexGuard<'a, ()>> {
    tokio::select! {
        biased;
        _ = cancellation.cancelled() => Err(AppError::cancelled(message)),
        guard = gate.lock() => Ok(guard),
    }
}

#[cfg(test)]
#[path = "../../../tests/support/updater_runtime_unit.rs"]
mod tests;

#[cfg(test)]
#[path = "../../../tests/support/updater_acceptance_unit.rs"]
mod acceptance_tests;
