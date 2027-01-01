//! The root directory handle of the Unix native backend is fixed, preventing configuration paths from being replaced with symbolic links during a session.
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

/// Keeping the root directory descriptor alive:
/// - Linux uses `/proc/self/fd/<fd>` as an alias for magic directories. The kernel allows for the direct concatenation of subpaths, and this does not affect the renaming of the original paths.
/// - MacOS’s `/dev/fd/<fd>` (fdescfs) does not support subpath traversal (will report ENOTDIR).
///   Therefore, the standard path must be passed to the backend. Additionally, before each
///   path-related IRP, `verify_pinned_root` is used for validation, while `(dev, ino)` is utilized to
///   prevent directories from being replaced.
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

/// Verify that the macOS shared root path still points to the same real directory corresponding to the initial fixed handle. Do not allow renaming or soft link replacement.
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

/// In Unix 0.9, the “BothDirectory” parameter was only supported when the time field was correctly specified. After corrections were made, this functionality was integrated into the request parameters.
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
        // In the upstream process, the values of ctime, atime, and mtime were correctly placed in the fields for access, modification, and change respectively. The proper order has now been restored.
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

/// Linux uses procfs to obtain the actual path of opened descriptors, avoiding relying solely on the string values prior to opening the file.
#[cfg(target_os = "linux")]
fn descriptor_path(file: &File) -> AppResult<PathBuf> {
    std::fs::canonicalize(format!("/proc/self/fd/{}", file.as_raw_fd())).map_err(|error| {
        AppError::infrastructure_with_source("读取 RDP 共享目录真实路径失败", error)
    })
}

/// MacOS uses F_GETPATH to read the paths of open directories, and does not infer the handle identity from the original paths that can be replaced.
#[cfg(target_os = "macos")]
fn descriptor_path(file: &File) -> AppResult<PathBuf> {
    use std::{ffi::CStr, os::unix::ffi::OsStrExt};
    let mut buffer = [0u8; libc::PATH_MAX as usize];
    // SECURITY: The descriptor is valid. The PATH_MAX buffer required by F_GETPATH must be writable and accessible during the call.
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
