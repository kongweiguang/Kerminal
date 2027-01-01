//! It is the local atomic file adapter that restores the state of the main window.
//!
//! @author kongweiguang

use std::{
    fs,
    io::{self, Read, Write},
    path::{Path, PathBuf},
};

use async_trait::async_trait;
use kerminal_application::{
    AppError, AppResult,
    platform::window_state::{
        WindowRect, WindowStateLoad, WindowStateRepository, WindowStateSnapshot, WindowStateSource,
        WindowStateUnavailableReason,
    },
};
use serde::{Deserialize, Serialize};

use kerminal_storage::storage::{
    AtomicCommitError, CommitMode, StorageCoordinator, commit_staged_file,
};

const CURRENT_SCHEMA_VERSION: u32 = 1;
// It is consistent with the upper limit of documents allowed for pre-checking during migration. If there are many groups involved, the window geometry cannot be preserved.
const MAX_STATE_BYTES: u64 = 16 * 1024 * 1024;
const CURRENT_FILE_NAME: &str = "window-state.json";

/// In the normal operating state, only current data is read and written. The old Tauri data can only be migrated during startup.
#[derive(Clone)]
pub struct WindowStateStore {
    storage: StorageCoordinator,
}

impl WindowStateStore {
    /// Only the current data root is accepted, and the old source entries are not retained. This prevents bypassing the completed migration contract in case of missing new files.
    ///
    /// @author kongweiguang
    pub fn new(storage: StorageCoordinator) -> Self {
        Self { storage }
    }

    /// Returns the path to the current GPUI independent file. This parameter is used only for diagnostic purposes and should not be made available as a configurable item for users.
    pub fn state_file(&self) -> PathBuf {
        self.storage.root().join(CURRENT_FILE_NAME)
    }

    /// Reading files and acquiring locks in the Tokio blocking pool helps prevent window event threads from having to wait for disk or OS operations.
    async fn load_blocking(&self) -> AppResult<WindowStateLoad> {
        let store = self.clone();
        tokio::task::spawn_blocking(move || store.load_sync())
            .await
            .map_err(|error| AppError::infrastructure_with_source("窗口状态读取线程失败", error))?
    }

    /// In the same blocking pool transaction, reverting a revision and submitting a CAS request does not require the caller to hold a synchronization lock; instead, they can simply wait for the result.
    async fn compare_and_swap_blocking(
        &self,
        expected_revision: Option<u64>,
        snapshot: WindowStateSnapshot,
    ) -> AppResult<u64> {
        let store = self.clone();
        tokio::task::spawn_blocking(move || {
            store.compare_and_swap_sync(expected_revision, snapshot)
        })
        .await
        .map_err(|error| AppError::infrastructure_with_source("窗口状态写入线程失败", error))?
    }

    /// If the current file is missing, it will be explicitly reported as “Missing”. After the migration, it cannot be restored from the old Tauri directory or imported implicitly.
    ///
    /// @author kongweiguang
    fn load_sync(&self) -> AppResult<WindowStateLoad> {
        let _lock = match self.storage.lock() {
            Ok(lock) => lock,
            Err(_) => {
                return Ok(WindowStateLoad::Unavailable {
                    reason: WindowStateUnavailableReason::StorageLockUnavailable,
                });
            }
        };
        let current_path = self.state_file();
        match read_current_file(&current_path) {
            Ok(Some(record)) => Ok(WindowStateLoad::Restored {
                snapshot: record.snapshot,
                revision: Some(record.revision),
                source: WindowStateSource::Current,
            }),
            Ok(None) => Ok(WindowStateLoad::Missing),
            Err(ReadStateError::UnsupportedSchemaVersion(version)) => {
                Ok(WindowStateLoad::Unavailable {
                    reason: WindowStateUnavailableReason::UnsupportedSchemaVersion(version),
                })
            }
            Err(ReadStateError::Corrupt) => Ok(WindowStateLoad::Unavailable {
                reason: WindowStateUnavailableReason::Corrupt,
            }),
            Err(ReadStateError::StorageUnavailable) => Ok(WindowStateLoad::Unavailable {
                reason: WindowStateUnavailableReason::StorageUnavailable,
            }),
        }
    }

    /// Within the shared root lock, revisions are compared and atomic replacements are performed. The writing process is limited by the size of the data being read, to prevent the creation of files that cannot be reread.
    /// @author kongweiguang
    fn compare_and_swap_sync(
        &self,
        expected_revision: Option<u64>,
        snapshot: WindowStateSnapshot,
    ) -> AppResult<u64> {
        if !snapshot.normal_bounds.is_valid() {
            return Err(AppError::invalid("窗口状态尺寸超出允许范围"));
        }
        let _lock = self
            .storage
            .lock()
            .map_err(|_| AppError::infrastructure("窗口状态存储锁不可用"))?;
        let destination = self.state_file();
        let current = read_current_file(&destination).map_err(read_error_to_app_error)?;
        let actual_revision = current.as_ref().map(|record| record.revision);
        if actual_revision != expected_revision {
            return Err(AppError::conflict("窗口状态已被另一实例修改，请重新读取"));
        }
        let revision = expected_revision
            .unwrap_or(0)
            .checked_add(1)
            .ok_or_else(|| AppError::conflict("窗口状态 revision 已耗尽"))?;
        let document = WindowStateDocument {
            schema_version: CURRENT_SCHEMA_VERSION,
            revision,
            state: PersistedWindowState::from(snapshot),
        };
        let serialized = serde_json::to_vec(&document)
            .map_err(|error| AppError::infrastructure_with_source("窗口状态序列化失败", error))?;
        if serialized.len() as u64 >= MAX_STATE_BYTES {
            return Err(AppError::invalid("窗口状态超出允许大小，原状态已保留"));
        }
        let mut staging = tempfile::Builder::new()
            .prefix(".window-state-")
            .suffix(".tmp")
            .tempfile_in(self.storage.root())
            .map_err(|error| {
                AppError::infrastructure_with_source("窗口状态 staging 创建失败", error)
            })?;
        staging
            .as_file_mut()
            .write_all(&serialized)
            .map_err(|error| {
                AppError::infrastructure_with_source("窗口状态 staging 写入失败", error)
            })?;
        staging.as_file_mut().write_all(b"\n").map_err(|error| {
            AppError::infrastructure_with_source("窗口状态 staging 写入失败", error)
        })?;
        staging.as_file_mut().flush().map_err(|error| {
            AppError::infrastructure_with_source("窗口状态 staging 写入失败", error)
        })?;
        let (_, staging_path) = staging.keep().map_err(|error| {
            AppError::infrastructure_with_source("窗口状态 staging 关闭失败", error.error)
        })?;
        let mode = if current.is_some() {
            CommitMode::ReplaceExisting
        } else {
            CommitMode::CreateNew
        };
        match commit_staged_file(&staging_path, &destination, mode) {
            Ok(()) => Ok(revision),
            Err(AtomicCommitError::NotCommitted(error)) => {
                let _ = fs::remove_file(&staging_path);
                Err(AppError::infrastructure_with_source(
                    "窗口状态未能提交",
                    error,
                ))
            }
            Err(AtomicCommitError::CommitUnknown(error)) => {
                Err(AppError::outcome_unknown_with_source(
                    "窗口状态提交结果未知，请重新读取确认",
                    error,
                ))
            }
        }
    }
}

#[async_trait]
impl WindowStateRepository for WindowStateStore {
    /// Move any files that may cause blocking issues, as well as those involving storage locks, into the Tokio blocking pool.
    async fn load(&self) -> AppResult<WindowStateLoad> {
        self.load_blocking().await
    }

    /// Use CAS to ensure that multiple desktop processes do not overlap each other’s window sizes. The implementation follows the principles of root-level atomic commits.
    async fn compare_and_swap(
        &self,
        expected_revision: Option<u64>,
        snapshot: WindowStateSnapshot,
    ) -> AppResult<u64> {
        self.compare_and_swap_blocking(expected_revision, snapshot)
            .await
    }
}

#[derive(Serialize)]
struct WindowStateDocument {
    schema_version: u32,
    revision: u64,
    state: PersistedWindowState,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
struct PersistedWindowState {
    normal_bounds: WindowRect,
    maximized: bool,
    fullscreen: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    host_navigation:
        Option<kerminal_application::platform::window_state::HostNavigationWindowState>,
}

impl From<WindowStateSnapshot> for PersistedWindowState {
    /// Keep the disk DTOs separate from the GPUI/API DTOs. This helps prevent unexpected upgrades to the file format due to changes in the desktop API.
    fn from(snapshot: WindowStateSnapshot) -> Self {
        Self {
            normal_bounds: snapshot.normal_bounds,
            maximized: snapshot.maximized,
            fullscreen: snapshot.fullscreen,
            host_navigation: snapshot.host_navigation,
        }
    }
}

impl From<PersistedWindowState> for WindowStateSnapshot {
    /// Only those local disk DTOs that have passed verification regarding version, structure, and geometry are considered for mapping.
    fn from(state: PersistedWindowState) -> Self {
        Self {
            normal_bounds: state.normal_bounds,
            maximized: state.maximized,
            fullscreen: state.fullscreen,
            host_navigation: state.host_navigation,
        }
    }
}

#[derive(Deserialize)]
struct WindowStateEnvelope {
    schema_version: u32,
}

#[derive(Deserialize)]
struct DecodedWindowStateDocument {
    schema_version: u32,
    revision: u64,
    state: PersistedWindowState,
}

struct CurrentWindowState {
    revision: u64,
    snapshot: WindowStateSnapshot,
}

#[derive(Debug)]
enum ReadStateError {
    Corrupt,
    UnsupportedSchemaVersion(u32),
    StorageUnavailable,
}

/// First, detect the version of the minimum envelope. Then, parse the fixed DTO format. In future versions, if additional fields are introduced, the system will still be able to correctly reject those fields.
fn read_current_file(path: &Path) -> Result<Option<CurrentWindowState>, ReadStateError> {
    let Some(bytes) = read_bounded_file(path)? else {
        return Ok(None);
    };
    let envelope = serde_json::from_slice::<WindowStateEnvelope>(&bytes)
        .map_err(|_| ReadStateError::Corrupt)?;
    if envelope.schema_version != CURRENT_SCHEMA_VERSION {
        return Err(ReadStateError::UnsupportedSchemaVersion(
            envelope.schema_version,
        ));
    }
    let document = serde_json::from_slice::<DecodedWindowStateDocument>(&bytes)
        .map_err(|_| ReadStateError::Corrupt)?;
    if document.schema_version != CURRENT_SCHEMA_VERSION
        || document.revision == 0
        || !document.state.normal_bounds.is_valid()
    {
        return Err(ReadStateError::Corrupt);
    }
    Ok(Some(CurrentWindowState {
        revision: document.revision,
        snapshot: document.state.into(),
    }))
}

/// The size of the state file is limited, and symbolic links are disallowed. This prevents the state file from being loaded from any paths that the user can control during startup.
fn read_bounded_file(path: &Path) -> Result<Option<Vec<u8>>, ReadStateError> {
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err(ReadStateError::StorageUnavailable),
    };
    if metadata.file_type().is_symlink() || !metadata.is_file() || metadata.len() > MAX_STATE_BYTES
    {
        return Err(ReadStateError::Corrupt);
    }
    let file = fs::File::open(path).map_err(|_| ReadStateError::StorageUnavailable)?;
    let mut bytes = Vec::with_capacity(metadata.len() as usize);
    file.take(MAX_STATE_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| ReadStateError::StorageUnavailable)?;
    if bytes.len() as u64 > MAX_STATE_BYTES {
        return Err(ReadStateError::Corrupt);
    }
    Ok(Some(bytes))
}

/// Error messages related to underlying system operations are mapped to errors encountered during the masking process. The path and JSON content involved in these errors are not included in the public message logs.
fn read_error_to_app_error(error: ReadStateError) -> AppError {
    match error {
        ReadStateError::Corrupt => AppError::conflict("窗口状态文件损坏，原内容已保留"),
        ReadStateError::UnsupportedSchemaVersion(_) => {
            AppError::conflict("窗口状态版本暂不支持，原内容已保留")
        }
        ReadStateError::StorageUnavailable => AppError::infrastructure("窗口状态存储不可用"),
    }
}
