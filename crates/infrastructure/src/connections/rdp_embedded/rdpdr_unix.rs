//! Unix 原生后端的根目录句柄固定，阻止配置路径在会话中被替换成符号链接。
//!
//! @author kongweiguang

use std::{
    fs::{File, OpenOptions},
    os::{
        fd::AsRawFd,
        unix::fs::{MetadataExt, OpenOptionsExt},
    },
    path::{Path, PathBuf},
};

use ironrdp_core::ReadCursor;
use ironrdp_pdu::{PduResult, decode_err, encode_err, pdu_other_err};
use ironrdp_rdpdr::{
    RdpdrBackend,
    pdu::{
        RdpdrPdu,
        efs::{
            ClientDriveQueryDirectoryResponse, DeviceIoResponse, FileDirectoryInformation,
            FileFullDirectoryInformation, FileInformationClass, FileInformationClassLevel,
            FileNamesInformation, ServerDriveIoRequest, ServerDriveQueryDirectoryRequest,
        },
    },
};
use ironrdp_svc::SvcMessage;
use kerminal_application::{AppError, AppResult};

/// 保持根目录描述符存活：
/// - Linux 使用 `/proc/self/fd/<fd>` 魔术目录别名，内核允许直接拼接子路径且不受原路径重命名影响；
/// - macOS 的 `/dev/fd/<fd>`（fdescfs）不支持子路径遍历（会报 ENOTDIR），因此向后端传规范路径，
///   并在每次路径型 IRP 前通过 `verify_pinned_root` 校验 `(dev, ino)` 防止目录被替换。
///
/// @author kongweiguang
pub(super) fn pin_root(root: &Path) -> AppResult<(File, String)> {
    let guard = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(root)
        .map_err(|error| AppError::infrastructure_with_source("固定 RDP 共享目录失败", error))?;
    let actual = descriptor_path(&guard)?;
    if actual != root {
        return Err(AppError::conflict("RDP 共享目录在打开时发生变化"));
    }
    #[cfg(target_os = "linux")]
    let alias = {
        let alias = format!("/proc/self/fd/{}", guard.as_raw_fd());
        let reopened = File::open(&alias).map_err(|error| {
            AppError::infrastructure_with_source("RDP 共享目录句柄别名不可用", error)
        })?;
        let expected = guard.metadata().map_err(|error| {
            AppError::infrastructure_with_source("读取 RDP 共享目录句柄失败", error)
        })?;
        let observed = reopened.metadata().map_err(|error| {
            AppError::infrastructure_with_source("读取 RDP 共享目录别名失败", error)
        })?;
        if expected.dev() != observed.dev() || expected.ino() != observed.ino() {
            return Err(AppError::conflict("RDP 共享目录句柄身份不一致"));
        }
        alias
    };
    #[cfg(target_os = "macos")]
    let alias = root
        .to_str()
        .ok_or_else(|| AppError::invalid("RDP 共享根路径不是 UTF-8"))?
        .to_owned();
    Ok((guard, alias))
}

/// 核对 macOS 共享根路径当前仍指向初始固定句柄对应的同一真实目录，拒绝重命名或软链替换。
///
/// @author kongweiguang
#[cfg(target_os = "macos")]
pub(super) fn verify_pinned_root(guard: &File, root: &Path) -> bool {
    let Ok(expected) = guard.metadata() else {
        return false;
    };
    let Ok(observed) = std::fs::symlink_metadata(root) else {
        return false;
    };
    !observed.file_type().is_symlink()
        && observed.is_dir()
        && expected.dev() == observed.dev()
        && expected.ino() == observed.ino()
}

/// Unix 0.9 只支持 BothDirectory 且传错时间字段；统一修正后转换为请求的信息类。
pub(super) fn query_directory(
    backend: &mut dyn RdpdrBackend,
    mut request: ServerDriveQueryDirectoryRequest,
) -> PduResult<Vec<SvcMessage>> {
    let requested = request.file_info_class_lvl.clone();
    if !matches!(
        requested,
        FileInformationClassLevel::FILE_NAMES_INFORMATION
            | FileInformationClassLevel::FILE_DIRECTORY_INFORMATION
            | FileInformationClassLevel::FILE_FULL_DIRECTORY_INFORMATION
            | FileInformationClassLevel::FILE_BOTH_DIRECTORY_INFORMATION
    ) {
        return backend.handle_drive_io_request(
            ServerDriveIoRequest::ServerDriveQueryDirectoryRequest(request),
        );
    }
    request.file_info_class_lvl = FileInformationClassLevel::FILE_BOTH_DIRECTORY_INFORMATION;
    let mut messages = backend.handle_drive_io_request(
        ServerDriveIoRequest::ServerDriveQueryDirectoryRequest(request),
    )?;
    if messages.len() != 1 {
        return Err(pdu_other_err!("RDP Unix 目录查询回复数量无效"));
    }
    let message = messages
        .pop()
        .ok_or_else(|| pdu_other_err!("RDP Unix 目录查询缺少回复"))?;
    let bytes = message
        .encode_unframed_pdu()
        .map_err(|error| encode_err!(error))?;
    let body = bytes
        .get(4..)
        .ok_or_else(|| pdu_other_err!("RDP Unix 目录查询回复无效"))?;
    let mut cursor = ReadCursor::new(body);
    let reply = DeviceIoResponse::decode(&mut cursor).map_err(|error| decode_err!(error))?;
    let mut response = ClientDriveQueryDirectoryResponse::decode_for_class(
        FileInformationClassLevel::FILE_BOTH_DIRECTORY_INFORMATION,
        reply,
        &mut cursor,
    )
    .map_err(|error| decode_err!(error))?;
    if let Some(buffer) = response.buffer.take() {
        let FileInformationClass::BothDirectory(mut entry) = buffer else {
            return Err(pdu_other_err!("RDP Unix 目录信息类型无效"));
        };
        // 上游把 ctime、atime、mtime 依次放进了访问、修改、变更字段；恢复正确顺序。
        entry.last_access_time = entry.last_write_time;
        entry.last_write_time = entry.change_time;
        entry.change_time = entry.creation_time;
        response.buffer = Some(match requested {
            FileInformationClassLevel::FILE_BOTH_DIRECTORY_INFORMATION => {
                FileInformationClass::BothDirectory(entry)
            }
            FileInformationClassLevel::FILE_NAMES_INFORMATION => {
                FileInformationClass::Names(FileNamesInformation {
                    next_entry_offset: entry.next_entry_offset,
                    file_index: entry.file_index,
                    file_name: entry.file_name,
                })
            }
            FileInformationClassLevel::FILE_DIRECTORY_INFORMATION => {
                FileInformationClass::Directory(FileDirectoryInformation {
                    next_entry_offset: entry.next_entry_offset,
                    file_index: entry.file_index,
                    creation_time: entry.creation_time,
                    last_access_time: entry.last_access_time,
                    last_write_time: entry.last_write_time,
                    change_time: entry.change_time,
                    end_of_file: entry.end_of_file,
                    allocation_size: entry.allocation_size,
                    file_attributes: entry.file_attributes,
                    file_name: entry.file_name,
                })
            }
            FileInformationClassLevel::FILE_FULL_DIRECTORY_INFORMATION => {
                FileInformationClass::FullDirectory(FileFullDirectoryInformation {
                    next_entry_offset: entry.next_entry_offset,
                    file_index: entry.file_index,
                    creation_time: entry.creation_time,
                    last_access_time: entry.last_access_time,
                    last_write_time: entry.last_write_time,
                    change_time: entry.change_time,
                    end_of_file: entry.end_of_file,
                    allocation_size: entry.allocation_size,
                    file_attributes: entry.file_attributes,
                    ea_size: entry.ea_size,
                    file_name: entry.file_name,
                })
            }
            _ => return Err(pdu_other_err!("RDP Unix 目录信息类型不受支持")),
        });
    }
    Ok(vec![SvcMessage::from(
        RdpdrPdu::ClientDriveQueryDirectoryResponse(response),
    )])
}

/// Linux 通过 procfs 读取已打开描述符的真实路径，避免只相信打开前的字符串。
#[cfg(target_os = "linux")]
fn descriptor_path(file: &File) -> AppResult<PathBuf> {
    std::fs::canonicalize(format!("/proc/self/fd/{}", file.as_raw_fd())).map_err(|error| {
        AppError::infrastructure_with_source("读取 RDP 共享目录真实路径失败", error)
    })
}

/// macOS 使用 F_GETPATH 读取已打开目录路径，不从可被替换的原始路径推断句柄身份。
#[cfg(target_os = "macos")]
fn descriptor_path(file: &File) -> AppResult<PathBuf> {
    use std::{ffi::CStr, os::unix::ffi::OsStrExt};
    let mut buffer = [0u8; libc::PATH_MAX as usize];
    // SAFETY: 描述符有效，F_GETPATH 要求的 PATH_MAX 缓冲在调用期间可写且存活。
    let result = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_GETPATH, buffer.as_mut_ptr()) };
    if result < 0 {
        return Err(AppError::infrastructure_with_source(
            "读取 RDP 共享目录真实路径失败",
            std::io::Error::last_os_error(),
        ));
    }
    let bytes = CStr::from_bytes_until_nul(&buffer)
        .map_err(|_| AppError::invalid("RDP 共享目录路径无效"))?
        .to_bytes();
    let path = Path::new(std::ffi::OsStr::from_bytes(bytes));
    std::fs::canonicalize(path).map_err(|error| {
        AppError::infrastructure_with_source("解析 RDP 共享目录真实路径失败", error)
    })
}
