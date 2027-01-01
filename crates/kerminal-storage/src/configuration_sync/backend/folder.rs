//! Backend for local/cloud storage synchronization folders (iCloud Drive, OneDrive, Dropbox, Syncthing, SMB).
//!
//! Only the encrypted data and related information are written to the selected directory. This
//! approach prevents synchronization issues caused by temporary files in the same directory, as
//! well as avoiding the risk of incomplete files being synced to the cloud storage. Additionally,
//! SHA-256 hashing is used as the virtual ETag, thereby providing optimistic concurrency control
//! mechanisms.
//!
//! @author kongweiguang

use std::{
    fs, io,
    path::{Path, PathBuf},
};

use async_trait::async_trait;
use kerminal_application::{AppError, AppResult};
use tokio::task;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::{
    configuration_sync::crypto::sha256_hex,
    storage::{AtomicCommitError, CommitMode, commit_staged_file},
};

use super::{PutOutcome, PutPrecondition, RemoteObject, SyncBackend, validate_object_key};

const MAX_OBJECT_BYTES: u64 = 32 * 1024 * 1024;

/// An object storage backend that can synchronize directories on any local machine or cloud storage service.
#[derive(Clone)]
pub(crate) struct FolderBackend {
    root: PathBuf,
}

impl FolderBackend {
    /// The root path of the synchronization folder is bound to the system. No disk writes are performed during the construction phase.
    pub(crate) fn new(directory_path: impl Into<PathBuf>) -> AppResult<Self> {
        let root = directory_path.into();
        if root.as_os_str().is_empty() {
            return Err(AppError::invalid("同步文件夹路径不能为空"));
        }
        Ok(Self { root })
    }

    /// Merge and verify the relative object keys to ensure that all writes occur within the specified synchronization directory.
    fn resolve_path(&self, key: &str) -> AppResult<PathBuf> {
        let segments = validate_object_key(key)?;
        let mut path = self.root.clone();
        for segment in segments {
            path.push(segment);
        }
        Ok(path)
    }
}

#[async_trait]
impl SyncBackend for FolderBackend {
    /// Only the validity of the synchronization directory path (or its nearest existing parent directory) is verified. No disk writes are performed, and no `blobs/`s are created.
    async fn probe(&self, cancellation: CancellationToken) -> AppResult<()> {
        if cancellation.is_cancelled() {
            return Err(AppError::cancelled("已取消同步文件夹检查"));
        }
        let root = self.root.clone();
        task::spawn_blocking(move || probe_directory(&root))
            .await
            .map_err(|_| AppError::infrastructure("检查同步文件夹任务异常终止"))?
    }

    /// Create the target base directory as needed (do not create `blobs/`). Also, verify that write permissions are available by creating and deleting a single temporary file without a leading dot.
    async fn verify_write_access(&self, cancellation: CancellationToken) -> AppResult<()> {
        if cancellation.is_cancelled() {
            return Err(AppError::cancelled("已取消同步文件夹写权限检查"));
        }
        let root = self.root.clone();
        task::spawn_blocking(move || verify_directory_writable(&root))
            .await
            .map_err(|_| AppError::infrastructure("检查同步文件夹写权限任务异常终止"))?
    }

    async fn ensure_namespace(&self, cancellation: CancellationToken) -> AppResult<()> {
        if cancellation.is_cancelled() {
            return Err(AppError::cancelled("已取消创建同步文件夹"));
        }
        let root = self.root.clone();
        task::spawn_blocking(move || {
            fs::create_dir_all(root.join("blobs")).map_err(|source| {
                AppError::infrastructure_with_source("创建同步文件夹目录结构失败", source)
            })
        })
        .await
        .map_err(|_| AppError::infrastructure("初始化同步文件夹任务异常终止"))?
    }

    async fn get(
        &self,
        key: &str,
        cancellation: CancellationToken,
    ) -> AppResult<Option<RemoteObject>> {
        if cancellation.is_cancelled() {
            return Err(AppError::cancelled("已取消读取同步对象"));
        }
        let path = self.resolve_path(key)?;
        task::spawn_blocking(move || read_object(&path))
            .await
            .map_err(|_| AppError::infrastructure("读取同步对象任务异常终止"))?
    }

    async fn put(
        &self,
        key: &str,
        bytes: Vec<u8>,
        precondition: PutPrecondition<'_>,
        cancellation: CancellationToken,
    ) -> AppResult<PutOutcome> {
        if cancellation.is_cancelled() {
            return Err(AppError::cancelled("已取消写入同步对象"));
        }
        let path = self.resolve_path(key)?;
        let expected = match precondition {
            PutPrecondition::Unconditional => OwnedPrecondition::Unconditional,
            PutPrecondition::IfNoneMatch => OwnedPrecondition::IfNoneMatch,
            PutPrecondition::IfMatch(tag) => OwnedPrecondition::IfMatch(tag.to_owned()),
        };
        task::spawn_blocking(move || write_object(&path, &bytes, expected))
            .await
            .map_err(|_| AppError::infrastructure("写入同步对象任务异常终止"))?
    }

    async fn delete(&self, key: &str, cancellation: CancellationToken) -> AppResult<()> {
        if cancellation.is_cancelled() {
            return Err(AppError::cancelled("已取消删除同步对象"));
        }
        let path = self.resolve_path(key)?;
        task::spawn_blocking(move || match fs::remove_file(&path) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(source) => Err(AppError::infrastructure_with_source(
                "删除同步文件夹中的过期对象失败",
                source,
            )),
        })
        .await
        .map_err(|_| AppError::infrastructure("删除同步对象任务异常终止"))?
    }
}

enum OwnedPrecondition {
    Unconditional,
    IfNoneMatch,
    IfMatch(String),
}

/// Only the target synchronization path and its nearest existing parent directory are verified. It does not involve any disk writes.
fn probe_directory(root: &Path) -> AppResult<()> {
    match fs::symlink_metadata(root) {
        Ok(meta) if meta.file_type().is_symlink() => {
            Err(AppError::invalid("同步文件夹路径不能是符号链接"))
        }
        Ok(meta) if !meta.is_dir() => Err(AppError::invalid("所选同步路径不是文件夹")),
        Ok(_) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            validate_missing_directory_ancestor(root)
        }
        Err(error) if error.kind() == io::ErrorKind::NotADirectory => {
            Err(AppError::invalid("所选同步路径的父级不是文件夹"))
        }
        Err(source) => Err(AppError::infrastructure_with_source(
            "无法访问指定的同步文件夹",
            source,
        )),
    }
}

/// When the target directory does not exist yet, try finding the nearest existing parent directory and ensure that it is not a symbolic link directory.
///
/// Avoid creating directories during the `probe` stage. Also, prevent illegal parent directory creations before the `verify_write_access` stage.
fn validate_missing_directory_ancestor(root: &Path) -> AppResult<()> {
    for ancestor in root.ancestors().skip(1) {
        if ancestor.as_os_str().is_empty() {
            break;
        }
        match fs::symlink_metadata(ancestor) {
            Ok(meta) if meta.file_type().is_symlink() => {
                return Err(AppError::invalid("同步文件夹路径不能位于符号链接下"));
            }
            Ok(meta) if !meta.is_dir() => {
                return Err(AppError::invalid("所选同步路径的父级不是文件夹"));
            }
            Ok(_) => return Ok(()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(source) => {
                return Err(AppError::infrastructure_with_source(
                    "无法访问指定的同步文件夹父级目录",
                    source,
                ));
            }
        }
    }
    Err(AppError::infrastructure("无法找到可用的同步文件夹父级目录"))
}

/// Make sure that the base directory exists, and create one probe file without a leading dot. Do not create any `blobs/` subdirectories.
///
/// Keep consistency with the backend of remote objects: Even when calling `verify_write_access`
/// individually, the security verification can be completed automatically. Additionally, in Windows
/// systems, it is necessary to close the file handle before deleting the file, to prevent the
/// creation of temporary detection files.
fn verify_directory_writable(root: &Path) -> AppResult<()> {
    match fs::symlink_metadata(root) {
        Ok(meta) if meta.file_type().is_symlink() => {
            return Err(AppError::invalid("同步文件夹路径不能是符号链接"));
        }
        Ok(meta) if !meta.is_dir() => {
            return Err(AppError::invalid("所选同步路径不是文件夹"));
        }
        Ok(_) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            validate_missing_directory_ancestor(root)?;
            fs::create_dir_all(root).map_err(|source| {
                AppError::infrastructure_with_source("无法创建指定的同步文件夹", source)
            })?;
        }
        Err(error) if error.kind() == io::ErrorKind::NotADirectory => {
            return Err(AppError::invalid("所选同步路径的父级不是文件夹"));
        }
        Err(source) => {
            return Err(AppError::infrastructure_with_source(
                "无法访问指定的同步文件夹",
                source,
            ));
        }
    }
    let probe_file = root.join(format!("kerminal-write-probe-{}.tmp", Uuid::new_v4()));
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&probe_file)
        .map_err(|source| AppError::infrastructure_with_source("同步文件夹不可写", source))?;
    let write_result = io::Write::write_all(&mut file, b"kerminal");
    drop(file);
    let _ = fs::remove_file(&probe_file);
    write_result
        .map_err(|source| AppError::infrastructure_with_source("写入连接测试文件失败", source))?;
    Ok(())
}

/// Read a single object from the synchronized folder, using SHA-256 as the virtual ETag.
fn read_object(path: &Path) -> AppResult<Option<RemoteObject>> {
    let meta = match fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(source) => {
            return Err(AppError::infrastructure_with_source(
                "读取同步文件夹对象元数据失败",
                source,
            ));
        }
    };
    if meta.file_type().is_symlink() || !meta.is_file() {
        return Err(AppError::conflict(
            "同步文件夹内存在不安全符号链接或非文件项",
        ));
    }
    if meta.len() > MAX_OBJECT_BYTES {
        return Err(AppError::invalid("同步对象超出安全体积上限"));
    }
    let bytes = fs::read(path)
        .map_err(|source| AppError::infrastructure_with_source("读取同步对象失败", source))?;
    let etag = sha256_hex(&bytes);
    Ok(Some(RemoteObject {
        bytes,
        etag: Some(etag),
    }))
}

/// Write data to the synchronization object and verify the expected ETag before committing the change. This simulates the conditional write semantics of COS.
fn write_object(
    path: &Path,
    bytes: &[u8],
    precondition: OwnedPrecondition,
) -> AppResult<PutOutcome> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|source| {
            AppError::infrastructure_with_source("创建同步对象子目录失败", source)
        })?;
    }
    let existing = read_object(path)?;
    match (&precondition, existing.as_ref()) {
        (OwnedPrecondition::IfNoneMatch, Some(_)) => return Ok(PutOutcome::PreconditionFailed),
        (OwnedPrecondition::IfMatch(expected), Some(current))
            if current.etag.as_deref() != Some(expected.as_str()) =>
        {
            return Ok(PutOutcome::PreconditionFailed);
        }
        (OwnedPrecondition::IfMatch(_), None) => return Ok(PutOutcome::PreconditionFailed),
        _ => {}
    }

    let parent = path
        .parent()
        .ok_or_else(|| AppError::invalid("同步对象路径缺少父目录"))?;
    let staged = parent.join(format!(".sync-obj-{}.tmp", Uuid::new_v4()));
    let write_res = (|| -> io::Result<()> {
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&staged)?;
        io::Write::write_all(&mut file, bytes)?;
        file.sync_all()?;
        Ok(())
    })();
    if let Err(source) = write_res {
        let _ = fs::remove_file(&staged);
        return Err(AppError::infrastructure_with_source(
            "写入同步暂存对象失败",
            source,
        ));
    }

    let mode = match precondition {
        OwnedPrecondition::IfNoneMatch => CommitMode::CreateNew,
        _ if existing.is_some() => CommitMode::ReplaceExisting,
        _ => CommitMode::CreateNew,
    };
    let new_etag = sha256_hex(bytes);
    match commit_staged_file(&staged, path, mode) {
        Ok(()) => Ok(PutOutcome::Written {
            etag: Some(new_etag),
        }),
        Err(AtomicCommitError::NotCommitted(source))
            if source.kind() == io::ErrorKind::AlreadyExists
                && matches!(precondition, OwnedPrecondition::IfNoneMatch) =>
        {
            let _ = fs::remove_file(&staged);
            Ok(PutOutcome::PreconditionFailed)
        }
        Err(AtomicCommitError::NotCommitted(source)) => {
            let _ = fs::remove_file(&staged);
            Err(AppError::infrastructure_with_source(
                "提交同步文件夹对象失败",
                source,
            ))
        }
        Err(AtomicCommitError::CommitUnknown(source)) => match fs::read(path) {
            Ok(actual) if actual == bytes => Ok(PutOutcome::Written {
                etag: Some(new_etag),
            }),
            _ => Err(AppError::outcome_unknown_with_source(
                "同步文件夹对象写入结果未知",
                source,
            )),
        },
    }
}
