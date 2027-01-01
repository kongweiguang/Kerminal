//! 文件端点路径推导、名称校验、书签目标映射与脱敏错误文案辅助。
//!
//! @author kongweiguang

use std::path::PathBuf;

use kerminal_application::{
    AppError, AppResult, PublicErrorCode, platform::external_launch::ExternalTargetLease,
};
use kerminal_domain::{
    files::{BookmarkTarget, FileBookmark, FileEndpoint, RemotePath, TransferRequest},
    identity::HostId,
};

use crate::locale;
/// 按稳定错误类别选择英文安全文案，中文仍使用 application 统一的脱敏消息。
///
/// @author kongweiguang
pub(super) fn localized_error(error: &AppError) -> String {
    // 传输层以稳定英文上下文表达 TCP 建连失败；文件栏给出与连接面板一致的可操作说明。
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

/// 临时文件标签取得独立 owner；没有匹配来源时拒绝打开，普通目标不需要租约。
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

/// 目标文件系统拥有名称规则，统一领域入口防止 UI 复制把远端名称变成本机路径。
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

/// 按 main 的路径输入语义解析新建目录目标；相对输入锚定当前目录，根路径保持禁止。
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

/// 使用 POSIX 分隔符处理 SFTP 输入，避免本机 Windows 路径规则改写远端路径。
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

/// 将路径前置校验映射为短而可纠正的表单消息，不向用户暴露解析器内部错误。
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

/// 从 endpoint 获取末级文件名；POSIX 远端路径按斜杠解析，不经过宿主路径规则。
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

/// 浏览与文件导航共用父目录推导，完整保留主机、运行时和容器身份，避免跨文件系统降级。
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

/// 加载中以用户最新请求路径为刷新目标；成功响应提交后则使用已确认的浏览目录。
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

/// 加载开始时同步冻结请求 endpoint 与 generation，保证测试和异步列表回执遵守同一请求语义。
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

/// 只有当前代次与其请求 endpoint 同时吻合时才允许回执结束 pending，迟到失败/取消不清新请求。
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

/// 复用领域文件系统身份，避免队列定位与文件操作对主机或容器的判断分叉。
///
/// @author kongweiguang
pub(super) fn endpoint_same_filesystem(left: &FileEndpoint, right: &FileEndpoint) -> bool {
    left.same_filesystem(right)
}

/// 这里只排除跨目录和不可显示的名称；反斜杠在 POSIX 上合法，目标平台限制由 child_endpoint 核对。
///
/// @author kongweiguang
pub(super) fn valid_item_name(name: &str) -> bool {
    !name.is_empty()
        && name != "."
        && name != ".."
        && !name.contains('/')
        && !name.chars().any(char::is_control)
}

/// 左侧工作区若声明主机锁，只允许 endpoint 保持在该连接身份下。
///
/// @author kongweiguang
pub(super) fn endpoint_matches_locked_host(
    endpoint: &FileEndpoint,
    locked_host_id: Option<&HostId>,
) -> bool {
    locked_host_id.is_none_or(|locked| endpoint.host_id() == Some(locked))
}

/// 从持久任务请求识别临时目标身份；重试不能根据当前面板猜测原任务连接。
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

/// 仅在 bookmark target 与当前目录的协议身份一致时构造导航 endpoint。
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
                path: kerminal_domain::files::RemotePath::parse(&bookmark.path).ok()?,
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
            path: kerminal_domain::files::RemotePath::parse(&bookmark.path).ok()?,
        }),
        _ => None,
    }
}

/// 将本机、SSH 和容器路径映射到独立书签作用域，路径为当前 directory 本身。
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

/// 书签响应只有在请求代次仍有效且活动 endpoint 属于同一目标时才允许更新界面。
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
