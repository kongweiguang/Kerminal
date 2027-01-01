//! Safe file operations and revision rules shared by snippets and workflows.
//!
//! @author kongweiguang

use std::{
    fs::{self, OpenOptions},
    io::{self, Write},
    path::{Path, PathBuf},
};

use kerminal_application::{AppError, AppResult};
use kerminal_domain::preferences::ConfigRevision;
use sha2::{Digest, Sha256};
use uuid::Uuid;

use kerminal_storage::storage::{
    AtomicCommitError, CommitMode, StorageCoordinator, StorageLock, commit_staged_file,
};

/// Snippets and workflows share the config root, mutex and read-only recovery gate.
#[derive(Clone)]
pub struct FileCommandCatalogRepository {
    pub(super) storage: StorageCoordinator,
    pub(super) writable: bool,
}

impl FileCommandCatalogRepository {
    /// Reuse the application-level store coordinator; recovery state is fixed at process startup instead of guessed per repository.
    pub fn new(storage: StorageCoordinator, writable: bool) -> Self {
        Self { storage, writable }
    }

    /// Take the same `.storage.lock` before synchronous disk access, preventing concurrent replacement by other config repositories of this app.
    pub(super) fn lock(&self) -> AppResult<StorageLock<'_>> {
        self.storage
            .lock()
            .map_err(|source| AppError::infrastructure_with_source("无法取得配置存储锁", source))
    }

    /// Read-only recovery state blocks snippet and workflow writes, preserving original files for user recovery.
    pub(super) fn ensure_writable(&self) -> AppResult<()> {
        if self.writable {
            Ok(())
        } else {
            Err(AppError::conflict("配置处于只读恢复状态，命令目录不能修改"))
        }
    }

    /// Only allow ASCII file IDs under the fixed directory, avoiding separators, path segments and Unicode collisions.
    pub(super) fn document_path(&self, directory: &str, id: &str) -> AppResult<PathBuf> {
        if id.is_empty()
            || id.len() > 160
            || id == "."
            || id == ".."
            || !id
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
        {
            return Err(AppError::invalid("命令目录标识无效"));
        }
        Ok(self
            .storage
            .root()
            .join(directory)
            .join(format!("{id}.toml")))
    }

    /// List regular TOML files in the given directory, without following directory or document symlinks.
    pub(super) fn list_paths(&self, directory: &str) -> AppResult<Vec<PathBuf>> {
        let directory_path = self.storage.root().join(directory);
        match fs::symlink_metadata(&directory_path) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => return Err(io_failure("读取命令目录失败", error)),
            Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_dir() => {
                return Err(AppError::conflict("命令目录不是普通目录，已阻止读取"));
            }
            Ok(_) => {}
        }
        let entries = fs::read_dir(&directory_path)
            .map_err(|source| io_failure("读取命令目录失败", source))?;
        let mut paths = Vec::new();
        for entry in entries {
            let entry = entry.map_err(|source| io_failure("枚举命令目录失败", source))?;
            let path = entry.path();
            if path.extension().is_none_or(|extension| extension != "toml") {
                continue;
            }
            let metadata = fs::symlink_metadata(&path)
                .map_err(|source| io_failure("读取命令目录项失败", source))?;
            if metadata.file_type().is_symlink() || !metadata.is_file() {
                return Err(AppError::conflict(
                    "命令目录包含不安全的 TOML 项，已阻止读取",
                ));
            }
            paths.push(path);
        }
        paths.sort();
        Ok(paths)
    }

    /// Read regular UTF-8 documents and bind the raw-byte revision; parse failures never touch the original file.
    pub(super) fn read_document(&self, path: &Path) -> AppResult<Option<(String, ConfigRevision)>> {
        let metadata = match fs::symlink_metadata(path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(io_failure("读取命令文档失败", error)),
        };
        if metadata.file_type().is_symlink() || !metadata.is_file() {
            return Err(AppError::conflict("命令文档不是普通文件，已阻止读取"));
        }
        let bytes = fs::read(path).map_err(|source| io_failure("读取命令文档失败", source))?;
        let revision = revision(&bytes);
        let text = String::from_utf8(bytes)
            .map_err(|source| AppError::infrastructure_with_source("命令文档不是 UTF-8", source))?;
        Ok(Some((text, revision)))
    }

    /// Atomically create or replace a document per raw-content revision; unknown commit results must be confirmed by re-reading the target.
    pub(super) fn write_document(
        &self,
        path: &Path,
        source: &str,
        expected_revision: Option<&ConfigRevision>,
    ) -> AppResult<ConfigRevision> {
        self.ensure_writable()?;
        let parent = path
            .parent()
            .ok_or_else(|| AppError::invalid("命令文档路径无效"))?;
        match fs::symlink_metadata(parent) {
            Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_dir() => {
                return Err(AppError::conflict("命令目录不是普通目录，已阻止写入"));
            }
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                fs::create_dir(parent).map_err(|source| io_failure("创建命令目录失败", source))?;
            }
            Err(error) => return Err(io_failure("检查命令目录失败", error)),
        }
        let latest = self.read_document(path)?;
        let mode = match (expected_revision, latest.as_ref()) {
            (None, None) => CommitMode::CreateNew,
            (Some(expected), Some((_, actual))) if expected == actual => {
                CommitMode::ReplaceExisting
            }
            _ => {
                return Err(AppError::conflict(
                    "命令文档已被其它操作修改，请重新读取后保存",
                ));
            }
        };

        let staging = parent.join(format!(".command-{}.tmp", Uuid::new_v4()));
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&staging)
            .map_err(|source| io_failure("创建命令文档暂存文件失败", source))?;
        file.write_all(source.as_bytes())
            .and_then(|()| file.sync_all())
            .map_err(|source| {
                let _ = fs::remove_file(&staging);
                io_failure("写入命令文档暂存文件失败", source)
            })?;
        drop(file);

        match commit_staged_file(&staging, path, mode) {
            Ok(()) => Ok(revision(source.as_bytes())),
            Err(AtomicCommitError::NotCommitted(source)) => {
                let _ = fs::remove_file(&staging);
                Err(io_failure("原子保存命令文档失败", source))
            }
            Err(AtomicCommitError::CommitUnknown(error)) => {
                let committed = self
                    .read_document(path)?
                    .is_some_and(|(actual, _)| actual == source);
                if committed {
                    Ok(revision(source.as_bytes()))
                } else {
                    Err(AppError::infrastructure_with_source(
                        "命令文档提交结果未知，请重新读取",
                        error,
                    ))
                }
            }
        }
    }

    /// Delete a user document per content revision; on Unix directory-sync failure re-read and keep the result unknown, on Windows no unsupported directory fsync is attempted.
    pub(super) fn delete_document(
        &self,
        path: &Path,
        expected_revision: Option<&ConfigRevision>,
    ) -> AppResult<bool> {
        self.ensure_writable()?;
        let Some((_, latest)) = self.read_document(path)? else {
            return Ok(false);
        };
        if expected_revision.is_some_and(|expected| expected != &latest) {
            return Err(AppError::conflict(
                "命令文档已被其它操作修改，请重新读取后删除",
            ));
        }
        if let Some((_, confirmed)) = self.read_document(path)? {
            if confirmed != latest {
                return Err(AppError::conflict("命令文档已被外部编辑，请重新读取后删除"));
            }
        } else {
            return Ok(false);
        }
        fs::remove_file(path).map_err(|source| io_failure("删除命令文档失败", source))?;
        #[cfg(unix)]
        if let Some(parent) = path.parent()
            && let Err(source) = fs::File::open(parent).and_then(|directory| directory.sync_all())
        {
            let target_is_gone = matches!(
                fs::symlink_metadata(path),
                Err(ref error) if error.kind() == io::ErrorKind::NotFound
            );
            let context = if target_is_gone {
                "命令文档已删除但目录同步失败，持久性未知，请重新读取确认"
            } else {
                "删除命令文档提交结果未知，请重新读取确认"
            };
            return Err(AppError::outcome_unknown_with_source(context, source));
        }
        Ok(true)
    }
}

/// Classify internal I/O failures into stable infrastructure errors, keeping the OS cause for diagnostics.
pub(super) fn io_failure(context: &'static str, source: io::Error) -> AppError {
    AppError::infrastructure_with_source(context, source)
}

/// Compute the config-repository-compatible SHA-256 revision over raw UTF-8 bytes.
fn revision(bytes: &[u8]) -> ConfigRevision {
    let digest = Sha256::digest(bytes);
    let mut hex = String::with_capacity(digest.len() * 2);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(hex, "{byte:02x}");
    }
    ConfigRevision::from_sha256(hex)
}

/// When checking directory entry extensions, keep the original TOML file name; no trim or case normalization on IDs.
pub(super) fn document_id(path: &Path) -> AppResult<String> {
    let id = path
        .file_stem()
        .and_then(|stem| stem.to_str())
        .ok_or_else(|| AppError::invalid("命令文件名不是有效 UTF-8"))?;
    if id.is_empty()
        || id == "."
        || id == ".."
        || !id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
    {
        return Err(AppError::invalid("命令文件名包含无效标识"));
    }
    Ok(id.to_owned())
}
