//! It represents the atomic file storage used in the SSH forwarding configuration of the current version.
//!
//! @author kongweiguang

use std::{
    fs::{self, File, OpenOptions},
    io::{Read, Write},
    path::{Path, PathBuf},
};

use async_trait::async_trait;
use kerminal_application::{
    AppError, AppResult,
    operations::{PortForwardDefinition, PortForwardDefinitionRepository},
};
use serde::{Deserialize, Serialize};

use kerminal_storage::storage::{
    AtomicCommitError, CommitMode, StorageCoordinator, commit_staged_file,
};

const PORT_FORWARD_DEFINITIONS_FILE_NAME: &str = "definitions.json";
const PORT_FORWARD_DEFINITIONS_SCHEMA_VERSION: u32 = 1;
const MAX_PORT_FORWARD_DEFINITIONS_BYTES: u64 = 2 * 1024 * 1024;
const MAX_PORT_FORWARD_DEFINITIONS: usize = 2048;

/// Disk documents only contain data in the currently defined format. Old sessions.json files must be converted using the one-time migration tool before they can be used.
#[derive(Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct PortForwardDefinitionsDocument {
    #[serde(rename = "schema_version")]
    schema_version: u32,
    definitions: Vec<PortForwardDefinition>,
}

/// By using a formal data root and shared storage locks, it ensures that configuration updates do not conflict with the writing of other application files.
#[derive(Clone)]
pub struct PortForwardDefinitionStore {
    storage: StorageCoordinator,
}

impl PortForwardDefinitionStore {
    /// A shared coordinator with a uniquely configured root is used to manage the system. It prevents the storage system from automatically determining the home or development directory.
    pub fn new(storage: StorageCoordinator) -> Self {
        Self { storage }
    }

    /// Send the synchronized file I/O operations to the blocking pool, and read a single document from the current schema within the lock context.
    async fn read_definitions(&self) -> AppResult<Vec<PortForwardDefinition>> {
        let store = self.clone();
        tokio::task::spawn_blocking(move || {
            let _lock = store.storage.lock().map_err(storage_lock_error)?;
            let Some(directory) = store.ensure_directory(false)? else {
                return Ok(Vec::new());
            };
            let path = directory.join(PORT_FORWARD_DEFINITIONS_FILE_NAME);
            let document = read_document(&path)?;
            Ok(document.definitions)
        })
        .await
        .map_err(|error| {
            AppError::infrastructure_with_source("读取端口转发定义任务异常结束", error)
        })?
    }

    /// The processes of adding new entries and editing existing entries are now separated into explicit CAS operations. New documents are only generated after the lock level has been read again. Upserts are not considered as a means of resolving conflicts.
    async fn write_definition(
        &self,
        expected: Option<PortForwardDefinition>,
        definition: PortForwardDefinition,
    ) -> AppResult<()> {
        definition.validate()?;
        if let Some(expected) = expected.as_ref() {
            expected.validate()?;
            if expected.id != definition.id {
                return Err(AppError::invalid("编辑转发不能改变定义标识"));
            }
        }
        let store = self.clone();
        tokio::task::spawn_blocking(move || {
            let _lock = store.storage.lock().map_err(storage_lock_error)?;
            let directory = store
                .ensure_directory(true)?
                .ok_or_else(|| AppError::infrastructure("端口转发定义目录不可用"))?;
            let path = directory.join(PORT_FORWARD_DEFINITIONS_FILE_NAME);
            let original = read_document_bytes(&path)?;
            let mut document = parse_document(original.as_deref())?;
            validate_document(&document)?;
            let existing = document
                .definitions
                .iter_mut()
                .find(|existing| existing.id == definition.id);
            match (expected.as_ref(), existing) {
                (None, Some(_)) => {
                    return Err(AppError::conflict("端口转发定义已存在，请重新读取"));
                }
                (Some(_), None) => {
                    return Err(AppError::conflict("端口转发定义已被删除，请重新读取"));
                }
                (Some(expected), Some(existing)) if &*existing == expected => {
                    *existing = definition;
                }
                (Some(_), Some(_)) => {
                    return Err(AppError::conflict("端口转发定义已变化，请重新读取后编辑"));
                }
                (None, None) => {
                    if document.definitions.len() >= MAX_PORT_FORWARD_DEFINITIONS {
                        return Err(AppError::invalid("端口转发定义数量达到上限"));
                    }
                    document.definitions.push(definition);
                }
            }
            document
                .definitions
                .sort_by(|left, right| left.id.cmp(&right.id));
            let updated = encode_document(&document)?;
            commit_document(&path, original.as_deref(), &updated)
        })
        .await
        .map_err(|error| {
            AppError::infrastructure_with_source("保存端口转发定义任务异常结束", error)
        })?
    }

    /// Deleting an array simply redefines its definitions. If the target period has been modified by external processes, overwriting will be refused, and the new content will be retained.
    async fn delete_definition(&self, expected: PortForwardDefinition) -> AppResult<bool> {
        expected.validate()?;
        let store = self.clone();
        tokio::task::spawn_blocking(move || {
            let _lock = store.storage.lock().map_err(storage_lock_error)?;
            let Some(directory) = store.ensure_directory(false)? else {
                return Ok(false);
            };
            let path = directory.join(PORT_FORWARD_DEFINITIONS_FILE_NAME);
            let original = read_document_bytes(&path)?;
            let mut document = parse_document(original.as_deref())?;
            validate_document(&document)?;
            let Some(index) = document
                .definitions
                .iter()
                .position(|definition| definition.id == expected.id)
            else {
                return Ok(false);
            };
            if document.definitions[index] != expected {
                return Err(AppError::conflict("端口转发定义已变化，请重新确认删除目标"));
            }
            document.definitions.remove(index);
            let updated = encode_document(&document)?;
            commit_document(&path, original.as_deref(), &updated)?;
            Ok(true)
        })
        .await
        .map_err(|error| {
            AppError::infrastructure_with_source("删除端口转发定义任务异常结束", error)
        })?
    }

    /// Only fixed directory structures are created, and symbolic links are denied at each level. This prevents redirecting of files under the data root.
    fn ensure_directory(&self, create: bool) -> AppResult<Option<PathBuf>> {
        let root = self.storage.root();
        let mut current = root.to_path_buf();
        for component in ["data", "port-forwards"] {
            current.push(component);
            match fs::symlink_metadata(&current) {
                Ok(metadata) if metadata.is_dir() && !metadata.file_type().is_symlink() => {}
                Ok(_) => {
                    return Err(AppError::configuration_corrupt("端口转发定义目录")
                        .with_source(UnsafePortForwardPath));
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound && !create => {
                    return Ok(None);
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    fs::create_dir(&current).map_err(|source| {
                        AppError::infrastructure_with_source("创建端口转发定义目录失败", source)
                    })?;
                    let metadata = fs::symlink_metadata(&current).map_err(|source| {
                        AppError::infrastructure_with_source("检查端口转发定义目录失败", source)
                    })?;
                    if !metadata.is_dir() || metadata.file_type().is_symlink() {
                        return Err(AppError::configuration_corrupt("端口转发定义目录")
                            .with_source(UnsafePortForwardPath));
                    }
                }
                Err(source) => {
                    return Err(AppError::infrastructure_with_source(
                        "读取端口转发定义目录失败",
                        source,
                    ));
                }
            }
        }
        Ok(Some(current))
    }
}

#[async_trait]
impl PortForwardDefinitionRepository for PortForwardDefinitionStore {
    /// The saved definitions were successfully read. If the file is missing, it indicates that this is the first time using it. Any corrupted content will always be prevented from being loaded.
    async fn list(&self) -> AppResult<Vec<PortForwardDefinition>> {
        self.read_definitions().await
    }

    /// Newly created entries can only be written with missing IDs. Other callers are not allowed to bypass the application’s gatekeeping mechanism to override existing configurations.
    async fn create(&self, definition: PortForwardDefinition) -> AppResult<()> {
        self.write_definition(None, definition).await
    }

    /// The precise configuration of baselines can only be applied after it has been approved through the CAS system. PID, listener information, and running leases are not retained after the modification.
    async fn update(
        &self,
        expected: PortForwardDefinition,
        definition: PortForwardDefinition,
    ) -> AppResult<()> {
        self.write_definition(Some(expected), definition).await
    }

    /// Atomic deletion with precise ID control; active resources are prevented from being deleted until this method is called at the application layer.
    async fn delete(&self, expected: PortForwardDefinition) -> AppResult<bool> {
        self.delete_definition(expected).await
    }
}

/// If a file is missing, an empty document will be created; if a document already exists, it must strictly comply with the current schema and pass the full definition verification.
fn read_document(path: &Path) -> AppResult<PortForwardDefinitionsDocument> {
    let bytes = read_document_bytes(path)?;
    let document = parse_document(bytes.as_deref())?;
    validate_document(&document)?;
    Ok(document)
}

/// It allows safe reading of ordinary files, with size limitations applied. Symbolic links, non-file objects, and data that changes during reading cannot be disguised as empty lists.
fn read_document_bytes(path: &Path) -> AppResult<Option<Vec<u8>>> {
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(source) => {
            return Err(AppError::infrastructure_with_source(
                "读取端口转发定义元数据失败",
                source,
            ));
        }
    };
    if metadata.file_type().is_symlink() || !metadata.is_file() {
        return Err(
            AppError::configuration_corrupt("端口转发定义文件").with_source(UnsafePortForwardPath)
        );
    }
    if metadata.len() > MAX_PORT_FORWARD_DEFINITIONS_BYTES {
        return Err(AppError::configuration_corrupt("端口转发定义文件")
            .with_source(PortForwardDocumentTooLarge));
    }
    let file = File::open(path)
        .map_err(|source| AppError::infrastructure_with_source("打开端口转发定义失败", source))?;
    let mut bytes = Vec::with_capacity(metadata.len() as usize);
    file.take(MAX_PORT_FORWARD_DEFINITIONS_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|source| AppError::infrastructure_with_source("读取端口转发定义失败", source))?;
    if bytes.len() as u64 > MAX_PORT_FORWARD_DEFINITIONS_BYTES {
        return Err(AppError::configuration_corrupt("端口转发定义文件")
            .with_source(PortForwardDocumentTooLarge));
    }
    Ok(Some(bytes))
}

/// Rejects empty documents, documents with unknown schemas, and those containing unknown fields. Versions that do not match the default requirements will not be downgraded to the default list.
fn parse_document(bytes: Option<&[u8]>) -> AppResult<PortForwardDefinitionsDocument> {
    let Some(bytes) = bytes else {
        return Ok(PortForwardDefinitionsDocument {
            schema_version: PORT_FORWARD_DEFINITIONS_SCHEMA_VERSION,
            definitions: Vec::new(),
        });
    };
    validate_config_shapes(bytes)?;
    let document: PortForwardDefinitionsDocument =
        serde_json::from_slice(bytes).map_err(|source| {
            AppError::configuration_corrupt("端口转发定义文件").with_source(source)
        })?;
    if document.schema_version != PORT_FORWARD_DEFINITIONS_SCHEMA_VERSION {
        return Err(AppError::configuration_corrupt("端口转发定义文件")
            .with_source(UnsupportedPortForwardSchema));
    }
    Ok(document)
}

/// The domain configuration also supports compatibility with MCP readings. The repository will reject any unknown nested fields to prevent the accidental saving of sensitive information, or the incorrect storage of wrong options.
fn validate_config_shapes(bytes: &[u8]) -> AppResult<()> {
    let value: serde_json::Value = serde_json::from_slice(bytes).map_err(|source| {
        AppError::configuration_corrupt("端口转发定义文件").with_source(source)
    })?;
    let definitions = value
        .get("definitions")
        .and_then(serde_json::Value::as_array)
        .ok_or_else(|| AppError::configuration_corrupt("端口转发定义文件"))?;
    for definition in definitions {
        let config = definition
            .get("config")
            .and_then(serde_json::Value::as_object)
            .ok_or_else(|| AppError::configuration_corrupt("端口转发定义文件"))?;
        if config.keys().any(|key| {
            ![
                "hostId",
                "name",
                "kind",
                "bind",
                "destination",
                "proxyProtocol",
                "remoteAccessScope",
                "proxyApplyScope",
            ]
            .contains(&key.as_str())
        }) {
            return Err(AppError::configuration_corrupt("端口转发定义文件"));
        }
        for field in ["bind", "destination"] {
            let Some(endpoint) = config.get(field).filter(|value| !value.is_null()) else {
                continue;
            };
            if endpoint.as_object().is_none_or(|endpoint| {
                endpoint
                    .keys()
                    .any(|key| !["host", "port"].contains(&key.as_str()))
            }) {
                return Err(AppError::configuration_corrupt("端口转发定义文件"));
            }
        }
    }
    Ok(())
}

/// Verifies the integrity of all records and ensures that IDs are unique. Any corrupted data will be rejected before any write operations can be performed.
fn validate_document(document: &PortForwardDefinitionsDocument) -> AppResult<()> {
    if document.definitions.len() > MAX_PORT_FORWARD_DEFINITIONS {
        return Err(AppError::configuration_corrupt("端口转发定义文件")
            .with_source(TooManyPortForwardDefinitions));
    }
    let mut ids = std::collections::HashSet::with_capacity(document.definitions.len());
    for definition in &document.definitions {
        definition
            .validate()
            .map_err(|error| AppError::configuration_corrupt("端口转发定义").with_source(error))?;
        if !ids.insert(definition.id.as_str()) {
            return Err(AppError::configuration_corrupt("端口转发定义文件")
                .with_source(DuplicatePortForwardDefinition));
        }
    }
    Ok(())
}

/// Serialize fixed-version files and limit their size. Ensure that the order of file fields remains consistent for easy review.
fn encode_document(document: &PortForwardDefinitionsDocument) -> AppResult<Vec<u8>> {
    let mut bytes = serde_json::to_vec_pretty(document)
        .map_err(|source| AppError::infrastructure_with_source("序列化端口转发定义失败", source))?;
    bytes.push(b'\n');
    if bytes.len() as u64 > MAX_PORT_FORWARD_DEFINITIONS_BYTES {
        return Err(AppError::invalid("端口转发定义文件超过大小上限"));
    }
    Ok(bytes)
}

/// The read-back operation involves managing permissions for atomic commits and the semantics of “no-clobber”. Unknown commits are retained in the staging area, and are verified through read-back from the original transaction.
fn commit_document(path: &Path, original: Option<&[u8]>, updated: &[u8]) -> AppResult<()> {
    let staging = write_staging(path, updated)?;
    let current = match read_document_bytes(path) {
        Ok(current) => current,
        Err(error) => {
            let _ = fs::remove_file(&staging);
            return Err(error);
        }
    };
    if current.as_deref() != original {
        let _ = fs::remove_file(&staging);
        return Err(AppError::conflict(
            "端口转发定义在保存期间已变化，请重新读取",
        ));
    }
    let mode = if original.is_some() {
        CommitMode::ReplaceExisting
    } else {
        CommitMode::CreateNew
    };
    match commit_staged_file(&staging, path, mode) {
        Ok(()) => {}
        Err(AtomicCommitError::NotCommitted(source)) => {
            let _ = fs::remove_file(&staging);
            if source.kind() == std::io::ErrorKind::AlreadyExists {
                return Err(AppError::conflict(
                    "端口转发定义在创建期间已出现，请重新读取",
                ));
            }
            return Err(AppError::infrastructure_with_source(
                "端口转发定义原子提交失败",
                source,
            ));
        }
        Err(AtomicCommitError::CommitUnknown(source)) => {
            return Err(AppError::outcome_unknown_with_source(
                "端口转发定义提交结果未知，请重新读取后处理",
                source,
            ));
        }
    }
    match read_document_bytes(path) {
        Ok(Some(current)) if current == updated => {}
        Ok(_) => return Err(AppError::outcome_unknown("端口转发定义提交后回读不一致")),
        Err(error) => {
            return Err(AppError::outcome_unknown_with_source(
                "端口转发定义提交后无法确认，请重新读取处理",
                error,
            ));
        }
    }
    Ok(())
}

/// The temporary files are in the same directory as the target, to avoid moving across volumes. Unix systems limit permissions and use create_new to prevent overwriting of placeholder files.
fn write_staging(destination: &Path, contents: &[u8]) -> AppResult<PathBuf> {
    let parent = destination
        .parent()
        .ok_or_else(|| AppError::infrastructure("端口转发定义缺少父目录"))?;
    for _ in 0..8 {
        let staging = parent.join(format!(".definitions-{}.pending", uuid::Uuid::new_v4()));
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        match options.open(&staging) {
            Ok(mut file) => {
                if let Err(source) = file.write_all(contents).and_then(|()| file.sync_all()) {
                    let _ = fs::remove_file(&staging);
                    return Err(AppError::infrastructure_with_source(
                        "写入端口转发定义 staging 失败",
                        source,
                    ));
                }
                return Ok(staging);
            }
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(source) => {
                return Err(AppError::infrastructure_with_source(
                    "创建端口转发定义 staging 失败",
                    source,
                ));
            }
        }
    }
    Err(AppError::conflict("端口转发定义 staging 名称冲突"))
}

/// The details regarding the underlying locking mechanism used by StorageCoordinator are kept confidential, only used for internal error troubleshooting purposes. These details are not made available to the user interface or system texts.
fn storage_lock_error(source: kerminal_storage::storage::StorageLockError) -> AppError {
    AppError::infrastructure_with_source("无法锁定端口转发定义存储", source)
}

#[derive(Debug)]
struct UnsafePortForwardPath;

impl std::fmt::Display for UnsafePortForwardPath {
    /// The diagnosis only indicates that the target is not an ordinary file or directory. User data paths are not included in the error messages.
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("port forward storage path is not a regular file or directory")
    }
}

impl std::error::Error for UnsafePortForwardPath {}

#[derive(Debug)]
struct PortForwardDocumentTooLarge;

impl std::fmt::Display for PortForwardDocumentTooLarge {
    /// Size restrictions are maintained as separate diagnostic categories, ensuring that abnormal files are not mistakenly identified as readable empty directories.
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("port forward definitions exceed the size limit")
    }
}

impl std::error::Error for PortForwardDocumentTooLarge {}

#[derive(Debug)]
struct UnsupportedPortForwardSchema;

impl std::fmt::Display for UnsupportedPortForwardSchema {
    /// Versions that cannot be supported require migration or upgrade. The current storage system will not automatically overwrite these versions.
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("unsupported port forward definitions schema")
    }
}

impl std::error::Error for UnsupportedPortForwardSchema {}

#[derive(Debug)]
struct TooManyPortForwardDefinitions;

impl std::fmt::Display for TooManyPortForwardDefinitions {
    /// It serves to protect the memory capacity and the size of the workbench list, in relation to the maximum number of documents that can be recorded.
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("too many port forward definitions")
    }
}

impl std::error::Error for TooManyPortForwardDefinitions {}

#[derive(Debug)]
struct DuplicatePortForwardDefinition;

impl std::fmt::Display for DuplicatePortForwardDefinition {
    /// Repeating IDs can lead to confusion when updating or deleting targets. Therefore, it’s necessary to restore the entire document to its original state.
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("duplicate port forward definition id")
    }
}

impl std::error::Error for DuplicatePortForwardDefinition {}
