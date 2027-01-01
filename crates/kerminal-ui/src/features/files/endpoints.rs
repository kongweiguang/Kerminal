//! File endpoint path derivation, name validation, bookmark target mapping, and error handling for masking purposes.
//!
//! @author kongweiguang

use std::path::PathBuf;

use kerminal_core::model::{
    files::{BookmarkTarget, FileBookmark, FileEndpoint, RemotePath, TransferRequest},
    identity::HostId,
};
use kerminal_core::{
    AppError, AppResult, PublicErrorCode, platform::external_launch::ExternalTargetLease,
};

use crate::locale;
/// Select the appropriate English safety message based on the type of stability errors. For Chinese messages, continue to use the standardized masking messages provided by the application.
///
/// @author kongweiguang
pub(super) fn localized_error(error: &AppError) -> String {
    // The Transport Layer indicates that TCP connection establishment failed. The file section provides operational instructions similar to those found in the connection panel.
    if error.public_message() == "SSH TCP connection failed" {
        return locale::text(
            "无法连接 SSH 主机，请检查网络、地址和端口后重试。",
            "Cannot connect to the SSH host. Check the network, address and port, then retry.",
        )
        .to_string();
    }
    let english = match error.public_code() {
        PublicErrorCode::Invalid => "The file request is invalid.",
        PublicErrorCode::NotFound => "The selected file or directory was not found.",
        PublicErrorCode::Unsupported => {
            "This operation is not supported for the selected location."
        }
        PublicErrorCode::CapabilityNotSupported => {
            "The connection does not support this operation."
        }
        PublicErrorCode::Conflict => "The file changed or conflicts with the current state.",
        PublicErrorCode::Cancelled => "The operation was cancelled.",
        PublicErrorCode::Infrastructure => "The file operation failed.",
        PublicErrorCode::OutcomeUnknown => {
            "The result is unknown. Check the destination before retrying."
        }
        PublicErrorCode::AuthenticationFailed => "Connection authentication failed.",
        PublicErrorCode::Timeout => "The operation timed out.",
        PublicErrorCode::RemoteExit => "The remote command exited.",
        PublicErrorCode::ConfigurationCorrupt => {
            "The bookmark configuration is corrupt and needs recovery."
        }
    };
    locale::text(error.public_message(), english).to_string()
}

/// Temporary files are assigned a separate owner. Files without a valid source will not be opened. Ordinary targets do not require any leases.
///
/// @author kongweiguang
pub(super) fn retain_file_target_lease(
    endpoint: &FileEndpoint,
    lease: Option<&ExternalTargetLease>,
) -> AppResult<Option<ExternalTargetLease>> {
    let Some(host_id) = endpoint
        .host_id()
        .filter(|host_id| host_id.as_str().starts_with("external:"))
    else {
        return Ok(None);
    };
    let lease = lease
        .filter(|lease| lease.host_id() == host_id)
        .ok_or_else(|| AppError::conflict("临时连接已失效，无法打开文件。"))?;
    lease.retain().map(Some)
}

/// The target file system has a consistent naming convention. Using a unified domain entry helps prevent UI duplication, ensuring that remote names are converted into local paths correctly.
///
/// @author kongweiguang
pub(super) fn child_endpoint(endpoint: &FileEndpoint, name: &str) -> Option<FileEndpoint> {
    endpoint.join_name(name).ok()
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum DirectoryPathError {
    Empty,
    NotAbsolute,
    Root,
    Invalid,
}

/// Enter the path of the main directory to create a new directory for semantic analysis. The relative path should point to the current directory; the root path remains disabled.
///
/// @author kongweiguang
pub(super) fn create_directory_destination(
    current: &FileEndpoint,
    input: &str,
) -> Result<FileEndpoint, DirectoryPathError> {
    let input = input.trim();
    if input.is_empty() {
        return Err(DirectoryPathError::Empty);
    }
    match current {
        FileEndpoint::Local { path } => {
            let entered = PathBuf::from(input);
            let destination = if entered.is_absolute() {
                entered
            } else {
                path.join(entered)
            };
            if destination.file_name().is_none() {
                return Err(DirectoryPathError::Root);
            }
            Ok(FileEndpoint::Local { path: destination })
        }
        FileEndpoint::Remote { host_id, path } => {
            let resolved = resolve_remote_directory_input(path, input);
            let destination =
                RemotePath::parse(&resolved).map_err(|_| DirectoryPathError::Invalid)?;
            if !destination.as_str().starts_with('/') {
                return Err(DirectoryPathError::NotAbsolute);
            }
            if destination.as_str() == "/" {
                return Err(DirectoryPathError::Root);
            }
            Ok(FileEndpoint::Remote {
                host_id: host_id.clone(),
                path: destination,
            })
        }
        FileEndpoint::Container {
            host_id,
            runtime,
            container_id,
            path,
        } => {
            let resolved = resolve_remote_directory_input(path, input);
            let destination =
                RemotePath::parse_container(&resolved).map_err(|_| DirectoryPathError::Invalid)?;
            if destination.as_str() == "/" {
                return Err(DirectoryPathError::Root);
            }
            Ok(FileEndpoint::Container {
                host_id: host_id.clone(),
                runtime: *runtime,
                container_id: container_id.clone(),
                path: destination,
            })
        }
    }
}

/// Use POSIX separators to handle SFTP inputs, thereby avoiding any potential issues related to local Windows path rules interfering with remote paths.
///
/// @author kongweiguang
pub(super) fn resolve_remote_directory_input(current: &RemotePath, input: &str) -> String {
    let input = input.replace('\\', "/");
    if input.starts_with('/') {
        input
    } else if current.as_str() == "/" {
        format!("/{input}")
    } else {
        format!("{}/{input}", current.as_str())
    }
}

/// The path validation mechanism is represented as a short, easily understandable form message. This ensures that users are not exposed to any internal errors of the parser.
///
/// @author kongweiguang
pub(super) fn directory_path_error_message(error: DirectoryPathError) -> String {
    match error {
        DirectoryPathError::Empty => {
            locale::text("请输入目录路径。", "Enter a directory path.").to_string()
        }
        DirectoryPathError::NotAbsolute => locale::text(
            "目录路径必须是绝对路径。",
            "The directory path must be absolute.",
        )
        .to_string(),
        DirectoryPathError::Root => locale::text(
            "不能在根目录路径上新建目录。",
            "A new directory path cannot be the root.",
        )
        .to_string(),
        DirectoryPathError::Invalid => {
            locale::text("目录路径无效。", "The directory path is invalid.").to_string()
        }
    }
}

/// Get the final file name from the endpoint; POSIX remote paths are parsed using slashes, without going through the host path rules.
pub(super) fn endpoint_name(endpoint: &FileEndpoint) -> Option<String> {
    match endpoint {
        FileEndpoint::Local { path } => path.file_name()?.to_str().map(str::to_owned),
        FileEndpoint::Remote { path, .. } | FileEndpoint::Container { path, .. } => path
            .as_str()
            .trim_end_matches('/')
            .rsplit('/')
            .next()
            .filter(|name| !name.is_empty())
            .map(str::to_owned),
    }
}

/// Utilizes the same parent directory for browsing and file navigation. Maintains the host, runtime, and container identities accurately, preventing any degradation across different file systems.
///
/// @author kongweiguang
pub(crate) fn parent_endpoint(endpoint: &FileEndpoint) -> Option<FileEndpoint> {
    match endpoint {
        FileEndpoint::Local { path } => Some(FileEndpoint::Local {
            path: path.parent()?.to_path_buf(),
        }),
        FileEndpoint::Remote { host_id, path } => Some(FileEndpoint::Remote {
            host_id: host_id.clone(),
            path: path.parent()?,
        }),
        FileEndpoint::Container {
            host_id,
            runtime,
            container_id,
            path,
        } => Some(FileEndpoint::Container {
            host_id: host_id.clone(),
            runtime: *runtime,
            container_id: container_id.clone(),
            path: path.parent()?,
        }),
    }
}

/// During the loading process, the system will use the path specified in the user’s latest request as the target for refreshing. After a successful response is received, the system will use the confirmed browsing directory instead.
///
/// @author kongweiguang
pub(super) fn panel_refresh_target<'a>(
    committed_endpoint: &'a FileEndpoint,
    requested_endpoint: Option<&'a FileEndpoint>,
    loading: bool,
) -> Option<&'a FileEndpoint> {
    if loading {
        requested_endpoint
    } else {
        Some(committed_endpoint)
    }
}

/// The synchronization of the request endpoint and generation is initiated at the beginning of the loading process. This ensures that both testing and asynchronous list notifications follow the same request semantics.
///
/// @author kongweiguang
pub(super) fn begin_panel_load_request(
    generation: &mut u64,
    loading: &mut bool,
    requested_endpoint: &mut Option<FileEndpoint>,
    endpoint: &FileEndpoint,
) -> u64 {
    *generation = (*generation).wrapping_add(1);
    *loading = true;
    *requested_endpoint = Some(endpoint.clone());
    *generation
}

/// Only when the current generation matches the requested endpoint at the same time, can the receipt be canceled and the request remain pending. Late requests or canceled requests will not be reissued.
///
/// @author kongweiguang
pub(super) fn finish_panel_load_request(
    current_generation: u64,
    request_generation: u64,
    pending_endpoint: &mut Option<FileEndpoint>,
    response_endpoint: &FileEndpoint,
) -> bool {
    if current_generation != request_generation
        || pending_endpoint.as_ref() != Some(response_endpoint)
    {
        return false;
    }
    *pending_endpoint = None;
    true
}

/// Utilize the identity of the file system in the reuse domain, to avoid conflicts between queue positioning and file operations, which could lead to incorrect decisions regarding the host or container.
///
/// @author kongweiguang
pub(super) fn endpoint_same_filesystem(left: &FileEndpoint, right: &FileEndpoint) -> bool {
    left.same_filesystem(right)
}

/// Only those names that cross directories or are not valid for display are excluded from the list. Backslashes are allowed in POSIX formats, and platform-specific restrictions are determined by the child endpoint.
///
/// @author kongweiguang
pub(super) fn valid_item_name(name: &str) -> bool {
    !name.is_empty()
        && name != "."
        && name != ".."
        && !name.contains('/')
        && !name.chars().any(char::is_control)
}

/// If the workspace on the left side declares a host lock, only the endpoint is allowed to remain under that connection identity.
///
/// @author kongweiguang
pub(super) fn endpoint_matches_locked_host(
    endpoint: &FileEndpoint,
    locked_host_id: Option<&HostId>,
) -> bool {
    locked_host_id.is_none_or(|locked| endpoint.host_id() == Some(locked))
}

/// Identify temporary target identities through persistent task requests. Retries cannot rely on the current panel to guess the original task connection.
///
/// @author kongweiguang
pub(super) fn temporary_host_for_request(request: &TransferRequest) -> AppResult<Option<HostId>> {
    let mut temporary_host = None;
    for endpoint in [&request.source, &request.destination] {
        let Some(host_id) = endpoint
            .host_id()
            .filter(|host_id| host_id.as_str().starts_with("external:"))
        else {
            continue;
        };
        if temporary_host
            .as_ref()
            .is_some_and(|current: &HostId| current != host_id)
        {
            return Err(AppError::invalid(
                "传输任务引用了多个临时连接，拒绝猜测重试目标",
            ));
        }
        temporary_host = Some(host_id.clone());
    }
    Ok(temporary_host)
}

/// The navigation endpoint is only created when the protocol identity of the bookmark target matches that of the current directory.
pub(super) fn bookmark_endpoint(
    current: &FileEndpoint,
    bookmark: &FileBookmark,
) -> Option<FileEndpoint> {
    match (current, &bookmark.target) {
        (FileEndpoint::Local { .. }, BookmarkTarget::Local) => Some(FileEndpoint::Local {
            path: PathBuf::from(&bookmark.path),
        }),
        (FileEndpoint::Remote { .. }, BookmarkTarget::Remote { host_id }) => {
            Some(FileEndpoint::Remote {
                host_id: host_id.clone(),
                path: kerminal_core::model::files::RemotePath::parse(&bookmark.path).ok()?,
            })
        }
        (
            FileEndpoint::Container { .. },
            BookmarkTarget::Container {
                host_id,
                runtime,
                container_id,
            },
        ) => Some(FileEndpoint::Container {
            host_id: host_id.clone(),
            runtime: *runtime,
            container_id: container_id.clone(),
            path: kerminal_core::model::files::RemotePath::parse(&bookmark.path).ok()?,
        }),
        _ => None,
    }
}

/// Map the local machine, SSH, and container paths to separate bookmark scopes. The paths refer to the current directory itself.
pub(super) fn bookmark_target(endpoint: &FileEndpoint) -> Option<(BookmarkTarget, String)> {
    match endpoint {
        FileEndpoint::Local { path } => Some((BookmarkTarget::Local, path.to_str()?.to_owned())),
        FileEndpoint::Remote { host_id, path } => Some((
            BookmarkTarget::Remote {
                host_id: host_id.clone(),
            },
            path.as_str().to_owned(),
        )),
        FileEndpoint::Container {
            host_id,
            runtime,
            container_id,
            path,
        } => Some((
            BookmarkTarget::Container {
                host_id: host_id.clone(),
                runtime: *runtime,
                container_id: container_id.clone(),
            },
            path.as_str().to_owned(),
        )),
    }
}

/// The bookmark response can only be updated when the request generation is still valid and the active endpoint belongs to the same target.
///
/// @author kongweiguang
pub(super) fn bookmark_response_is_current(
    request_generation: u64,
    current_generation: u64,
    requested_target: &BookmarkTarget,
    current_endpoint: &FileEndpoint,
) -> bool {
    request_generation == current_generation
        && bookmark_target(current_endpoint)
            .is_some_and(|(current_target, _)| &current_target == requested_target)
}
