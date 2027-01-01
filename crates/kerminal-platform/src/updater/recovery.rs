//! The updater restores records across processes; it saves signed files and minimum state configurations before the installation process begins.
//!
//! @author kongweiguang

use std::{
    fs::{self, File, OpenOptions},
    io::{self, Read, Write},
    path::{Path, PathBuf},
};

use kerminal_application::updates::{UpdateRecoveryId, UpdateRecoveryRecord, UpdateRecoveryState};
use kerminal_application::{AppError, AppResult};
use semver::Version;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tempfile::Builder;

use kerminal_storage::storage::{AtomicCommitError, CommitMode, commit_staged_file};

/// The receipt only stores information about the identity, version, SDK target, and summary. This helps prevent the need for persistent storage of URLs, signatures, or public keys across processes.
const MAX_RECEIPT_BYTES: u64 = 16 * 1024;

/// Restricts the amount of recovery directory scans that can be performed due to damage or manual expansion. If the limit is exceeded, the operation will be aborted and an explicit failure message will be displayed.
const MAX_RECOVERY_RECORDS: usize = 16;

const PENDING_RECEIPT: &str = "receipt.pending.json";
const INSTALLING_RECEIPT: &str = "receipt.installing.json";
const AWAITING_RECEIPT: &str = "receipt.awaiting-confirmation.json";
const ARTIFACT_FILE: &str = "verified-update.bin";

/// It is necessary to clearly distinguish between the scenarios where the installation has not yet begun, where the SDK has been called, and those where the SDK has returned a successful result.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
enum ReceiptState {
    PendingConfirmation,
    Installing,
    AwaitingConfirmation,
}

/// Cross-process receipt fields use a strict schema to prevent unknown values from being misinterpreted as valid, stable states.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct RecoveryReceipt {
    schema: u8,
    id: String,
    version: String,
    target: String,
    artifact_sha256: String,
    state: ReceiptState,
    installed_target_sha256: Option<String>,
}

/// The recovery directory only accepts private configuration paths that are explicitly injected into the composition root.
#[derive(Clone, Debug)]
pub(super) struct RecoveryStore {
    root: PathBuf,
    max_artifact_bytes: u64,
}

impl RecoveryStore {
    /// Create and verify the private recovery root. It is necessary to ensure that the root directory itself is not a symbolic link, thereby limiting the scope of deletion.
    pub(super) fn new(root: PathBuf, max_artifact_bytes: u64) -> AppResult<Self> {
        if max_artifact_bytes == 0 {
            return Err(AppError::invalid("更新恢复包大小限制无效"));
        }
        fs::create_dir_all(&root).map_err(|error| {
            AppError::infrastructure_with_source("初始化更新恢复目录失败", error)
        })?;
        let metadata = fs::symlink_metadata(&root)
            .map_err(|error| AppError::infrastructure_with_source("读取更新恢复目录失败", error))?;
        if metadata.file_type().is_symlink() || !metadata.is_dir() {
            return Err(AppError::invalid("更新恢复目录必须是普通目录"));
        }
        #[cfg(unix)]
        fs::set_permissions(&root, std::os::unix::fs::PermissionsExt::from_mode(0o700))
            .map_err(|error| AppError::infrastructure_with_source("保护更新恢复目录失败", error))?;
        let root = root
            .canonicalize()
            .map_err(|error| AppError::infrastructure_with_source("解析更新恢复目录失败", error))?;
        Ok(Self {
            root,
            max_artifact_bytes,
        })
    }

    /// Atomically persistently store the signed memory bytes; close the staging file handle before renaming to ensure compatibility with Windows directory moves.
    pub(super) fn persist_pending_bytes(
        &self,
        id: UpdateRecoveryId,
        version: &str,
        target: &str,
        verified_artifact: &[u8],
    ) -> AppResult<PathBuf> {
        validate_receipt_values(version, target)?;
        if verified_artifact.is_empty() || verified_artifact.len() as u64 > self.max_artifact_bytes
        {
            return Err(AppError::invalid("已验签更新包大小无效"));
        }
        let record_dir = self.record_dir(id);
        if record_dir.exists() {
            return Err(AppError::conflict("更新恢复记录身份已存在"));
        }
        let staging = Builder::new()
            .prefix(".staging-")
            .tempdir_in(&self.root)
            .map_err(|error| {
                AppError::infrastructure_with_source("创建更新恢复暂存目录失败", error)
            })?;
        #[cfg(unix)]
        fs::set_permissions(
            staging.path(),
            std::os::unix::fs::PermissionsExt::from_mode(0o700),
        )
        .map_err(|error| AppError::infrastructure_with_source("保护更新恢复暂存目录失败", error))?;

        let artifact_path = staging.path().join(ARTIFACT_FILE);
        let mut artifact_file = create_private_file(&artifact_path)
            .map_err(|error| AppError::infrastructure_with_source("创建更新恢复包失败", error))?;
        artifact_file
            .write_all(verified_artifact)
            .map_err(|error| AppError::infrastructure_with_source("写入更新恢复包失败", error))?;
        artifact_file
            .sync_all()
            .map_err(|error| AppError::infrastructure_with_source("同步更新恢复包失败", error))?;
        drop(artifact_file);
        let artifact_digest: [u8; 32] = Sha256::digest(verified_artifact).into();
        self.publish_pending(id, version, target, staging, hex_digest(&artifact_digest))
    }

    /// After writing the receipt, use the “no-clobber” or “write-through” method to move the directory and restore the complete recovery record.
    fn publish_pending(
        &self,
        id: UpdateRecoveryId,
        version: &str,
        target: &str,
        staging: tempfile::TempDir,
        artifact_sha256: String,
    ) -> AppResult<PathBuf> {
        let record_dir = self.record_dir(id);
        let receipt = RecoveryReceipt {
            schema: 1,
            id: id.as_uuid().to_string(),
            version: version.to_owned(),
            target: target.to_owned(),
            artifact_sha256,
            state: ReceiptState::PendingConfirmation,
            installed_target_sha256: None,
        };
        write_new_receipt(&staging.path().join(PENDING_RECEIPT), &receipt)
            .map_err(|error| AppError::infrastructure_with_source("写入更新恢复收据失败", error))?;
        sync_directory(staging.path())
            .map_err(|error| AppError::infrastructure_with_source("同步更新恢复目录失败", error))?;
        commit_staged_file(staging.path(), &record_dir, CommitMode::MoveNoReplace).map_err(
            |error| {
                map_recovery_commit_error(error, "提交更新恢复记录失败", "提交更新恢复记录结果未知")
            },
        )?;
        Ok(record_dir)
    }

    /// Submit the installing record before calling the SDK functions. Do not execute the installation code until the target file is fully created.
    pub(super) fn mark_installing(&self, id: UpdateRecoveryId) -> AppResult<()> {
        self.transition_receipt(id, ReceiptState::Installing, None)
    }

    /// When the SDK clearly does not cause any side effects, it reverts to the pending state, retaining the original handle for safe retries within the same process.
    pub(super) fn restore_pending(&self, id: UpdateRecoveryId) -> AppResult<()> {
        let directory = self.checked_record_dir(id)?;
        let receipt = read_latest_receipt(&directory)?;
        validate_receipt(&receipt, id)?;
        match receipt.state {
            ReceiptState::PendingConfirmation => Ok(()),
            ReceiptState::Installing => {
                self.transition_receipt(id, ReceiptState::PendingConfirmation, None)
            }
            ReceiptState::AwaitingConfirmation => {
                Err(AppError::conflict("安装结果已提交，不能恢复为待安装状态"))
            }
        }
    }

    /// During startup, it checks the validation data and artifacts. Only when all requirements are met by the SDK responses and the target summary matches perfectly will the processes be automatically terminated.
    pub(super) fn list(
        &self,
        current_version: &str,
        current_target: &str,
        current_target_sha256: Option<&str>,
    ) -> AppResult<Vec<UpdateRecoveryRecord>> {
        let entries = fs::read_dir(&self.root)
            .map_err(|error| AppError::infrastructure_with_source("读取更新恢复目录失败", error))?;
        let mut records = Vec::new();
        let current_version = Version::parse(current_version)
            .map_err(|_| AppError::invalid("当前应用版本不是有效 SemVer"))?;

        for entry in entries {
            let entry = entry.map_err(|error| {
                AppError::infrastructure_with_source("读取更新恢复记录失败", error)
            })?;
            let file_type = entry.file_type().map_err(|error| {
                AppError::infrastructure_with_source("检查更新恢复记录失败", error)
            })?;
            if file_type.is_symlink() {
                return Err(AppError::invalid("更新恢复目录包含符号链接"));
            }
            if !file_type.is_dir() {
                continue;
            }
            let Some(id) = entry.file_name().to_str().and_then(parse_record_id) else {
                continue;
            };
            if records.len() >= MAX_RECOVERY_RECORDS {
                return Err(AppError::invalid("更新恢复记录数量超过允许上限"));
            }
            let directory = entry.path();
            let receipt = read_latest_receipt(&directory)?;
            validate_receipt(&receipt, id)?;
            let artifact_path = directory.join(ARTIFACT_FILE);
            let artifact_exists = match fs::symlink_metadata(&artifact_path) {
                Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_file() => {
                    return Err(AppError::invalid("更新恢复包必须是普通文件"));
                }
                Ok(_) => true,
                Err(error) if error.kind() == io::ErrorKind::NotFound => false,
                Err(error) => {
                    return Err(AppError::infrastructure_with_source(
                        "检查更新恢复包失败",
                        error,
                    ));
                }
            };
            if artifact_exists {
                let digest = hash_bounded_file(&artifact_path, self.max_artifact_bytes).map_err(
                    |error| AppError::infrastructure_with_source("校验更新恢复包失败", error),
                )?;
                if digest != receipt.artifact_sha256 {
                    return Err(AppError::invalid("更新恢复包摘要与收据不匹配"));
                }
            } else if receipt.state != ReceiptState::AwaitingConfirmation {
                return Err(AppError::invalid("更新恢复收据引用的安装包缺失"));
            }

            let version_matches =
                Version::parse(&receipt.version).is_ok_and(|version| version == current_version);
            let target_matches = receipt.target == current_target;
            if receipt.state == ReceiptState::AwaitingConfirmation
                && version_matches
                && target_matches
                && receipt.installed_target_sha256.as_deref() == current_target_sha256
                && receipt.installed_target_sha256.is_some()
            {
                self.remove(id)?;
                continue;
            }

            let state = match receipt.state {
                ReceiptState::PendingConfirmation => UpdateRecoveryState::PendingConfirmation,
                ReceiptState::Installing if version_matches && target_matches => {
                    UpdateRecoveryState::VersionMatchedAwaitingConfirmation
                }
                ReceiptState::Installing => UpdateRecoveryState::OutcomeUnknown,
                ReceiptState::AwaitingConfirmation if !version_matches || !target_matches => {
                    UpdateRecoveryState::PendingConfirmation
                }
                ReceiptState::AwaitingConfirmation
                    if receipt.installed_target_sha256.is_none()
                        && version_matches
                        && target_matches =>
                {
                    UpdateRecoveryState::VersionMatchedAwaitingConfirmation
                }
                ReceiptState::AwaitingConfirmation => UpdateRecoveryState::OutcomeUnknown,
            };
            records.push(UpdateRecoveryRecord {
                id,
                version: receipt.version,
                target: receipt.target,
                artifact_sha256: receipt.artifact_sha256,
                state,
                recovery_path: directory,
            });
        }
        Ok(records)
    }

    /// Only those paths that are explicitly confirmed by the user or safely abandoned before installation will be considered for deletion. No directory symbolic links will be used to determine the paths to be deleted.
    pub(super) fn remove(&self, id: UpdateRecoveryId) -> AppResult<()> {
        let directory = self.record_dir(id);
        match fs::symlink_metadata(&directory) {
            Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_dir() => {
                Err(AppError::invalid("更新恢复记录路径不安全"))
            }
            Ok(_) => {
                fs::remove_dir_all(&directory).map_err(|error| {
                    AppError::infrastructure_with_source("清理已确认的更新恢复材料失败", error)
                })?;
                sync_directory(&self.root).map_err(|error| {
                    AppError::infrastructure_with_source("同步更新恢复清理结果失败", error)
                })
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(AppError::infrastructure_with_source(
                "读取更新恢复记录失败",
                error,
            )),
        }
    }

    /// Returns the path of the ordinary artifact, which is restricted by the restored root. This prevents the SDK from accessing any arbitrary paths or symbolic links.
    pub(super) fn artifact_path(&self, id: UpdateRecoveryId) -> AppResult<PathBuf> {
        let directory = self.checked_record_dir(id)?;
        let path = directory.join(ARTIFACT_FILE);
        let metadata = fs::symlink_metadata(&path)
            .map_err(|error| AppError::infrastructure_with_source("读取更新恢复包失败", error))?;
        if metadata.file_type().is_symlink() || !metadata.is_file() {
            return Err(AppError::invalid("更新恢复包路径不安全"));
        }
        Ok(path)
    }

    /// Before installation, please carefully read the details provided in the receipt. This ensures that the bounded artifact is properly installed, and prevents any issues where temporarily saved files are replaced, thereby bypassing the original verification process.
    pub(super) fn read_verified_artifact(&self, id: UpdateRecoveryId) -> AppResult<Vec<u8>> {
        let directory = self.checked_record_dir(id)?;
        let receipt = read_latest_receipt(&directory)?;
        validate_receipt(&receipt, id)?;
        if receipt.state != ReceiptState::PendingConfirmation {
            return Err(AppError::conflict("更新恢复记录不处于可安装阶段"));
        }
        let path = self.artifact_path(id)?;
        let bytes = read_bounded_file(&path, self.max_artifact_bytes)
            .map_err(|error| AppError::infrastructure_with_source("读取已验签更新包失败", error))?;
        let artifact_digest: [u8; 32] = Sha256::digest(&bytes).into();
        if hex_digest(&artifact_digest) != receipt.artifact_sha256 {
            return Err(AppError::invalid("已验签更新包摘要与收据不匹配"));
        }
        Ok(bytes)
    }

    /// Only the summary of regular files related to the current running target is generated, which can be used to read-back the updated target files when starting up the SDK.
    pub(super) fn target_sha256(&self, path: &Path) -> AppResult<String> {
        let metadata = fs::symlink_metadata(path)
            .map_err(|error| AppError::infrastructure_with_source("读取当前更新目标失败", error))?;
        if metadata.file_type().is_symlink() || !metadata.is_file() {
            return Err(AppError::invalid("当前更新目标必须是普通文件"));
        }
        hash_bounded_file(path, self.max_artifact_bytes)
            .map_err(|error| AppError::infrastructure_with_source("计算更新目标摘要失败", error))
    }

    /// Checked that the specified directory is indeed a direct subdirectory of the recovery root directory. This prevents any potential issues due to incorrect path concatenation.
    fn checked_record_dir(&self, id: UpdateRecoveryId) -> AppResult<PathBuf> {
        let directory = self.record_dir(id);
        let metadata = fs::symlink_metadata(&directory)
            .map_err(|error| AppError::infrastructure_with_source("读取更新恢复记录失败", error))?;
        if metadata.file_type().is_symlink() || !metadata.is_dir() {
            return Err(AppError::invalid("更新恢复记录路径不安全"));
        }
        Ok(directory)
    }

    /// A unique first-level subdirectory is created based on an opaque UUID. The caller cannot provide any arbitrary path segments.
    fn record_dir(&self, id: UpdateRecoveryId) -> PathBuf {
        self.root.join(id.as_uuid().to_string())
    }

    /// By adding new state records without overwriting existing files from previous stages, it’s always possible to retrieve the information from the last complete stage in case of crashes.
    fn transition_receipt(
        &self,
        id: UpdateRecoveryId,
        state: ReceiptState,
        installed_target_sha256: Option<String>,
    ) -> AppResult<()> {
        let directory = self.checked_record_dir(id)?;
        let mut receipt = read_latest_receipt(&directory)?;
        validate_receipt(&receipt, id)?;
        receipt.state = state;
        receipt.installed_target_sha256 = installed_target_sha256;
        let destination = match state {
            ReceiptState::PendingConfirmation => directory.join(PENDING_RECEIPT),
            ReceiptState::Installing => directory.join(INSTALLING_RECEIPT),
            ReceiptState::AwaitingConfirmation => directory.join(AWAITING_RECEIPT),
        };
        if destination.exists() {
            let committed = read_receipt_file(&destination)?;
            validate_receipt(&committed, id)?;
            if committed.state != receipt.state
                || committed.version != receipt.version
                || committed.target != receipt.target
                || committed.artifact_sha256 != receipt.artifact_sha256
                || committed.installed_target_sha256 != receipt.installed_target_sha256
            {
                return Err(AppError::conflict("更新恢复收据状态不可重复提交"));
            }
        } else {
            let temp_path = directory.join(format!("receipt.next-{}.tmp", uuid::Uuid::new_v4()));
            write_new_receipt(&temp_path, &receipt).map_err(|error| {
                AppError::infrastructure_with_source("写入更新恢复收据失败", error)
            })?;
            commit_staged_file(&temp_path, &destination, CommitMode::CreateNew).map_err(
                |error| {
                    map_recovery_commit_error(
                        error,
                        "提交更新恢复状态失败",
                        "提交更新恢复状态结果未知",
                    )
                },
            )?;
        }
        let previous_paths = match state {
            ReceiptState::PendingConfirmation => [Some(directory.join(INSTALLING_RECEIPT)), None],
            ReceiptState::Installing => [Some(directory.join(PENDING_RECEIPT)), None],
            ReceiptState::AwaitingConfirmation => [
                Some(directory.join(INSTALLING_RECEIPT)),
                Some(directory.join(PENDING_RECEIPT)),
            ],
        };
        for previous_path in previous_paths.into_iter().flatten() {
            match fs::remove_file(previous_path) {
                Ok(()) => {}
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => {
                    return Err(AppError::infrastructure_with_source(
                        "清理旧更新收据失败",
                        error,
                    ));
                }
            }
        }
        sync_directory(&directory)
            .map_err(|error| AppError::infrastructure_with_source("同步更新恢复状态失败", error))?;
        Ok(())
    }
}

/// Limit the size of files that can be read in a summary mode. This helps prevent situations where the recovery directory becomes too large, potentially leading to exhaustion of disk or memory resources.
fn hash_bounded_file(path: &Path, max_bytes: u64) -> io::Result<String> {
    let file = File::open(path)?;
    if file.metadata()?.len() > max_bytes {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "update artifact exceeds limit",
        ));
    }
    let mut reader = io::BufReader::new(file);
    let mut hasher = Sha256::new();
    let mut buffer = [0_u8; 64 * 1024];
    let mut received_total = 0_u64;
    loop {
        let received = reader.read(&mut buffer)?;
        if received == 0 {
            break;
        }
        received_total = received_total.checked_add(received as u64).ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidData, "update artifact size overflow")
        })?;
        if received_total > max_bytes {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "update artifact exceeds limit",
            ));
        }
        hasher.update(&buffer[..received]);
    }
    Ok(hex_digest(hasher.finalize().as_slice()))
}

/// Before reading from memory, check the file length once more. Also, re-check the hard limit during the reading process.
fn read_bounded_file(path: &Path, max_bytes: u64) -> io::Result<Vec<u8>> {
    let file = File::open(path)?;
    let length = file.metadata()?.len();
    if length > max_bytes {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "update artifact exceeds limit",
        ));
    }
    let capacity = usize::try_from(length)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "update artifact is too large"))?;
    let mut reader = io::BufReader::new(file);
    let mut bytes = Vec::with_capacity(capacity);
    let mut buffer = [0_u8; 64 * 1024];
    loop {
        let received = reader.read(&mut buffer)?;
        if received == 0 {
            break;
        }
        let next_len = bytes.len().checked_add(received).ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidData, "update artifact size overflow")
        })?;
        if next_len as u64 > max_bytes {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "update artifact exceeds limit",
            ));
        }
        bytes.extend_from_slice(&buffer[..received]);
    }
    Ok(bytes)
}

/// Limit the size of JSON serialized data, and use “create_new” to prevent overwriting already submitted versions.
fn write_new_receipt(path: &Path, receipt: &RecoveryReceipt) -> io::Result<()> {
    let bytes = serde_json::to_vec(receipt)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    if bytes.len() as u64 > MAX_RECEIPT_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "update receipt exceeds limit",
        ));
    }
    let mut file = create_private_file(path)?;
    file.write_all(&bytes)?;
    file.sync_all()
}

/// The materials that have been read-back have been synchronized with atomic movements. If the directory synchronization after submission fails, it is necessary to retain the unknown result category for the caller to read-back.
fn map_recovery_commit_error(
    error: AtomicCommitError,
    not_committed_context: &'static str,
    unknown_context: &'static str,
) -> AppError {
    match error {
        AtomicCommitError::NotCommitted(source) => {
            AppError::infrastructure_with_source(not_committed_context, source)
        }
        AtomicCommitError::CommitUnknown(source) => {
            AppError::outcome_unknown_with_source(unknown_context, source)
        }
    }
}

/// Create a regular file that can only be accessed and modified by the current user. This ensures that secrets update packages cannot be read by other accounts on the same machine.
fn create_private_file(path: &Path) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options.open(path)
}

/// Based on the receipts from the latest stage of file reading, the one with the highest submission order will be selected when multiple stages coexist temporarily.
fn read_latest_receipt(directory: &Path) -> AppResult<RecoveryReceipt> {
    for name in [AWAITING_RECEIPT, INSTALLING_RECEIPT, PENDING_RECEIPT] {
        let path = directory.join(name);
        let metadata = match fs::symlink_metadata(&path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => {
                return Err(AppError::infrastructure_with_source(
                    "读取更新恢复收据失败",
                    error,
                ));
            }
        };
        if metadata.file_type().is_symlink()
            || !metadata.is_file()
            || metadata.len() > MAX_RECEIPT_BYTES
        {
            return Err(AppError::invalid("更新恢复收据格式或大小无效"));
        }
        let receipt = read_receipt_file(&path)?;
        let expected_state = match name {
            AWAITING_RECEIPT => ReceiptState::AwaitingConfirmation,
            INSTALLING_RECEIPT => ReceiptState::Installing,
            _ => ReceiptState::PendingConfirmation,
        };
        if receipt.state != expected_state {
            return Err(AppError::invalid("更新恢复阶段与收据文件不匹配"));
        }
        return Ok(receipt);
    }
    Err(AppError::not_found("更新恢复收据不存在"))
}

/// Only bounded ordinary receipt files are read. The phase verification is performed by the caller, based on the file name.
fn read_receipt_file(path: &Path) -> AppResult<RecoveryReceipt> {
    let metadata = fs::symlink_metadata(path)
        .map_err(|error| AppError::infrastructure_with_source("读取更新恢复收据失败", error))?;
    if metadata.file_type().is_symlink()
        || !metadata.is_file()
        || metadata.len() > MAX_RECEIPT_BYTES
    {
        return Err(AppError::invalid("更新恢复收据格式或大小无效"));
    }
    let bytes = fs::read(path)
        .map_err(|error| AppError::infrastructure_with_source("读取更新恢复收据失败", error))?;
    serde_json::from_slice(&bytes)
        .map_err(|error| AppError::infrastructure_with_source("更新恢复收据损坏", error))
}

/// The persistence boundary of files during the creation phase is updated simultaneously with the directory metadata, ensuring that any confirmed states are not lost after a restart.
fn sync_directory(path: &Path) -> io::Result<()> {
    #[cfg(unix)]
    File::open(path)?.sync_all()?;
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}

/// Check the version, target, and summary length specified in the receipt. Any characters that are not allowed, or any excessively long UI content, should be rejected.
fn validate_receipt_values(version: &str, target: &str) -> AppResult<()> {
    if Version::parse(version).is_err()
        || version.len() > 128
        || target.is_empty()
        || target.len() > 128
        || target.chars().any(char::is_control)
    {
        return Err(AppError::invalid("更新恢复收据字段无效"));
    }
    Ok(())
}

/// Verify the identity of each “receipt” field, as well as all other fields that may not be considered trustworthy. This helps prevent discrepancies between directory names and the actual content of the files.
fn validate_receipt(receipt: &RecoveryReceipt, id: UpdateRecoveryId) -> AppResult<()> {
    if receipt.schema != 1 || receipt.id != id.as_uuid().to_string() {
        return Err(AppError::invalid("更新恢复收据版本或身份不匹配"));
    }
    validate_receipt_values(&receipt.version, &receipt.target)?;
    validate_digest(&receipt.artifact_sha256)?;
    if receipt.state != ReceiptState::AwaitingConfirmation
        && receipt.installed_target_sha256.is_some()
    {
        return Err(AppError::invalid("更新恢复阶段不能包含已安装目标摘要"));
    }
    if let Some(digest) = receipt.installed_target_sha256.as_deref() {
        validate_digest(digest)?;
    }
    Ok(())
}

/// Only 32-byte SHA-256 hexadecimal representations are accepted. This prevents issues with displaying and comparing summaries in different encodings.
fn validate_digest(digest: &str) -> AppResult<()> {
    if digest.len() != 64
        || !digest
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    {
        return Err(AppError::invalid("更新恢复摘要格式无效"));
    }
    Ok(())
}

/// The UUID is determined based solely on the names of the first-level directories. All other file names and staging directories are not considered in the recovery process.
fn parse_record_id(name: &str) -> Option<UpdateRecoveryId> {
    uuid::Uuid::parse_str(name)
        .ok()
        .map(UpdateRecoveryId::from_uuid)
}

/// Format the SHA-256 digest in a unique lowercase hexadecimal format for use in receipts and the user interface.
fn hex_digest(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut output = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        output.push(HEX[(byte >> 4) as usize] as char);
        output.push(HEX[(byte & 0x0f) as usize] as char);
    }
    output
}

#[cfg(test)]
#[path = "../../tests/support/updater_recovery_unit.rs"]
mod tests;
