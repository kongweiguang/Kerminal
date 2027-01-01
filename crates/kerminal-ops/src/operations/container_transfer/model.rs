//! Verifies the path, destination, and local inventory for container-based stream replication.
//!
//! @author kongweiguang

use std::{
    fs,
    path::{Path, PathBuf},
};

use kerminal_core::model::files::{ContainerRuntime, FileEndpoint, TransferKind};

use kerminal_core::{AppError, AppResult, operations::CommandExecutionTarget};

/// An archived object, along with its child files/directories. The relative segments remain independent, allowing for secure transmission as part of the argv.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct LocalManifest {
    pub root_name: String,
    pub entries: Vec<LocalManifestEntry>,
    pub total_bytes: u64,
}

/// The list items only include ordinary directories or files that can be processed by the tar unpacker.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct LocalManifestEntry {
    pub relative: Vec<String>,
    pub directory: bool,
    pub bytes: u64,
}

/// Record the verified references required for executing remote container commands. The reference string should not include credentials or any program names.
#[derive(Debug, Clone)]
pub(super) struct ContainerEndpoint<'a> {
    pub host_id: Option<&'a kerminal_core::model::identity::HostId>,
    pub runtime: ContainerRuntime,
    pub container_id: &'a str,
    pub path: &'a kerminal_core::model::files::RemotePath,
}

/// Map the container endpoint to local machines or existing hosts as command targets. Also, verify that the GNU/Linux container path constraints are properly configured.
pub(super) fn container_endpoint(endpoint: &FileEndpoint) -> AppResult<ContainerEndpoint<'_>> {
    let FileEndpoint::Container {
        host_id,
        runtime,
        container_id,
        path,
    } = endpoint
    else {
        return Err(AppError::unsupported("容器传输只处理容器文件端点"));
    };
    validate_container_id(container_id)?;
    if !path.as_str().starts_with('/')
        || path.as_str().len() > 4096
        || path.as_str().split('/').any(|segment| segment == "..")
    {
        return Err(AppError::invalid("容器传输路径必须是安全的绝对路径"));
    }
    Ok(ContainerEndpoint {
        host_id: host_id.as_ref(),
        runtime: *runtime,
        container_id,
        path,
    })
}

/// The runtime enumeration only maps to fixed CLI names. Configurations and MCP strings cannot specify executable programs.
pub(super) fn runtime_program(runtime: ContainerRuntime) -> &'static str {
    match runtime {
        ContainerRuntime::Docker => "docker",
        ContainerRuntime::Podman => "podman",
    }
}

/// The container ID should use an ASCII subset of the Docker/Podman name or ID. Injection of the “reject” flag and paths is prohibited.
pub(super) fn validate_container_id(value: &str) -> AppResult<()> {
    let mut characters = value.chars();
    if !characters
        .next()
        .is_some_and(|character| character.is_ascii_alphanumeric())
        || value.len() > 128
        || !characters.all(|character| {
            character.is_ascii_alphanumeric() || matches!(character, '_' | '.' | '-')
        })
    {
        return Err(AppError::invalid("容器标识格式无效"));
    }
    Ok(())
}

/// Select the local CLI or SSH-enabled host by its ID, without creating a temporary HostId.
pub(super) fn command_target(
    host_id: Option<&kerminal_core::model::identity::HostId>,
) -> CommandExecutionTarget {
    host_id.map_or(CommandExecutionTarget::Local, |host| {
        CommandExecutionTarget::Host(host.clone())
    })
}

/// Collect the archive list in a stable order from the local machine source. Ignore symbolic links and special files, as they should not be included in the collection process.
pub(super) fn collect_local_manifest(
    source: &Path,
    kind: TransferKind,
) -> AppResult<LocalManifest> {
    let metadata = fs::symlink_metadata(source)
        .map_err(|error| AppError::infrastructure_with_source("读取本机传输源失败", error))?;
    let root_name = source
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| AppError::invalid("本机传输源必须有可编码的文件名"))?
        .to_owned();
    validate_archive_name(&root_name)?;
    let mut entries = Vec::new();
    let total_bytes;
    match (
        kind,
        metadata.file_type().is_file(),
        metadata.file_type().is_dir(),
        metadata.file_type().is_symlink(),
    ) {
        (TransferKind::File, true, _, false) => {
            total_bytes = metadata.len();
            entries.push(LocalManifestEntry {
                relative: Vec::new(),
                directory: false,
                bytes: metadata.len(),
            });
        }
        (TransferKind::Directory, _, true, false) => {
            let mut directory_bytes = 0_u64;
            collect_directory(source, Vec::new(), &mut entries, &mut directory_bytes)?;
            total_bytes = directory_bytes;
        }
        (_, _, _, true) => return Err(AppError::unsupported("传输暂不跟随或重建符号链接")),
        _ => return Err(AppError::invalid("本机源类型与传输请求不匹配")),
    }
    Ok(LocalManifest {
        root_name,
        entries,
        total_bytes,
    })
}

/// Sort the directory entries recursively by file name. This ensures that the archiving order is consistent, and the total size only includes the content of regular files.
fn collect_directory(
    directory: &Path,
    relative: Vec<String>,
    entries: &mut Vec<LocalManifestEntry>,
    total_bytes: &mut u64,
) -> AppResult<()> {
    let metadata = fs::symlink_metadata(directory)
        .map_err(|error| AppError::infrastructure_with_source("读取本机传输目录失败", error))?;
    if metadata.file_type().is_symlink() || !metadata.is_dir() {
        return Err(AppError::unsupported("目录传输只接受普通目录与文件"));
    }
    entries.push(LocalManifestEntry {
        relative: relative.clone(),
        directory: true,
        bytes: 0,
    });
    let mut children = fs::read_dir(directory)
        .map_err(|error| AppError::infrastructure_with_source("读取本机传输目录失败", error))?
        .map(|entry| entry.map(|entry| (entry.file_name(), entry.path())))
        .collect::<Result<Vec<_>, _>>()
        .map_err(|error| AppError::infrastructure_with_source("读取本机目录项失败", error))?;
    children.sort_by(|left, right| left.0.cmp(&right.0));
    for (name, path) in children {
        let name = name
            .to_str()
            .ok_or_else(|| AppError::unsupported("本机路径包含不可编码名称"))?
            .to_owned();
        validate_archive_name(&name)?;
        let metadata = fs::symlink_metadata(&path)
            .map_err(|error| AppError::infrastructure_with_source("读取本机目录项失败", error))?;
        let mut child_relative = relative.clone();
        child_relative.push(name);
        if metadata.file_type().is_symlink() {
            return Err(AppError::unsupported("目录传输暂不跟随或重建符号链接"));
        }
        if metadata.is_dir() {
            collect_directory(&path, child_relative, entries, total_bytes)?;
        } else if metadata.is_file() {
            let opened = fs::File::open(&path)
                .and_then(|file| file.metadata())
                .map_err(|error| {
                    AppError::infrastructure_with_source("打开本机传输文件失败", error)
                })?;
            if !opened.is_file() || opened.len() != metadata.len() {
                return Err(AppError::conflict("本机传输文件在读取前发生变化"));
            }
            *total_bytes = total_bytes.saturating_add(opened.len());
            entries.push(LocalManifestEntry {
                relative: child_relative,
                directory: false,
                bytes: opened.len(),
            });
        } else {
            return Err(AppError::unsupported("目录传输不支持设备、管道或 socket"));
        }
    }
    Ok(())
}

/// The archive item can only have one UTF-8 directory name, to avoid the host path syntax entering the container's POSIX namespace.
pub(super) fn validate_archive_name(name: &str) -> AppResult<()> {
    if name.is_empty()
        || name == "."
        || name == ".."
        || name.contains(['/', '\\', ':'])
        || name.chars().any(char::is_control)
    {
        return Err(AppError::invalid("传输对象名称无效"));
    }
    Ok(())
}

/// Add a security directory entry to the container target. Do not use the Windows path notation to construct the remote path.
pub(super) fn remote_child(
    path: &kerminal_core::model::files::RemotePath,
    name: &str,
) -> AppResult<kerminal_core::model::files::RemotePath> {
    path.join_name(name)
        .map_err(|_| AppError::invalid("容器传输路径项无效"))
}

/// Fix the local target parent directory as a canonical path. This prevents relative paths and symbolic links to the parent directory from changing during transmission.
pub(super) fn canonical_local_target(path: &Path) -> AppResult<PathBuf> {
    let name = path
        .file_name()
        .and_then(|value| value.to_str())
        .ok_or_else(|| AppError::invalid("本机目标必须有可编码的文件名"))?;
    validate_archive_name(name)?;
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let canonical_parent = fs::canonicalize(parent)
        .map_err(|error| AppError::infrastructure_with_source("解析本机目标目录失败", error))?;
    let metadata = fs::symlink_metadata(&canonical_parent)
        .map_err(|error| AppError::infrastructure_with_source("读取本机目标目录失败", error))?;
    if metadata.file_type().is_symlink() || !metadata.is_dir() {
        return Err(AppError::invalid("本机目标父路径必须是普通目录"));
    }
    Ok(canonical_parent.join(name))
}

/// Generate stable copy and rename candidates based on the same directory number. The actual result will be determined by the caller after checking the existence of the candidates first.
pub(super) fn renamed_local_candidate(path: &Path, index: u32) -> AppResult<PathBuf> {
    let name = path
        .file_name()
        .and_then(|value| value.to_str())
        .ok_or_else(|| AppError::invalid("本机目标必须有可编码的文件名"))?;
    let (stem, extension) = match name.rsplit_once('.') {
        Some((stem, extension)) if !stem.is_empty() && !extension.is_empty() => {
            (stem, format!(".{extension}"))
        }
        _ => (name, String::new()),
    };
    let parent = path
        .parent()
        .ok_or_else(|| AppError::invalid("本机目标缺少父目录"))?;
    Ok(parent.join(format!("{stem} ({index}){extension}")))
}

/// Generate candidates for renaming in the same directory as the container target. The extension rules remain consistent with those used during local replication.
pub(super) fn renamed_remote_candidate(
    path: &kerminal_core::model::files::RemotePath,
    index: u32,
) -> AppResult<kerminal_core::model::files::RemotePath> {
    let name = path
        .as_str()
        .rsplit('/')
        .next()
        .filter(|name| !name.is_empty())
        .ok_or_else(|| AppError::invalid("容器目标必须有文件名"))?;
    let (stem, extension) = match name.rsplit_once('.') {
        Some((stem, extension)) if !stem.is_empty() && !extension.is_empty() => {
            (stem, format!(".{extension}"))
        }
        _ => (name, String::new()),
    };
    let parent = path
        .parent()
        .ok_or_else(|| AppError::invalid("容器目标缺少父目录"))?;
    remote_child(&parent, &format!("{stem} ({index}){extension}"))
}

/// Add the transferred archive name to the staging directory of the container. The caller will still pass the full path as a structured argv.
pub(super) fn joined_remote_path(
    base: &kerminal_core::model::files::RemotePath,
    archive_name: &str,
    relative: &[String],
) -> AppResult<kerminal_core::model::files::RemotePath> {
    let mut path = remote_child(base, archive_name)?;
    for part in relative {
        path = remote_child(&path, part)?;
    }
    Ok(path)
}
