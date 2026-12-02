//! 将多个共享目录映射到各自的 IronRDP 原生文件后端。
//!
//! @author kongweiguang

use std::{collections::HashMap, path::PathBuf};

use ironrdp_core::impl_as_any;
use ironrdp_pdu::{PduResult, encode_err, pdu_other_err};
use ironrdp_rdpdr::{
    NoopRdpdrBackend, RdpdrBackend,
    pdu::{
        RdpdrPdu,
        efs::{
            AnyIoCtlCode, ClientDriveNotifyChangeDirectoryResponse,
            ClientDriveQueryDirectoryResponse, ClientDriveSetInformationResponse,
            ClientDriveSetSecurityResponse, CreateDisposition, CreateOptions,
            DecodedDeviceControlRequest, DesiredAccess, DeviceControlRequest,
            DeviceControlResponse, DeviceCreateResponse, DeviceIoRequest, DeviceIoResponse,
            DeviceWriteResponse, FileInformationClass, Information, NtStatus,
            ServerDeviceAnnounceResponse, ServerDriveIoRequest,
        },
        esc::{ScardCall, ScardIoCtlCode},
    },
};
use ironrdp_svc::SvcMessage;
use kerminal_application::{
    AppError, AppResult,
    connections::management::{RdpDisplayOptions, RdpSharedFolder},
};

use super::rdpdr_path::{RelativePath, canonical_root, check_canonical_containment};

struct DriveSlot {
    root: PathBuf,
    read_only: bool,
    backend: Box<dyn RdpdrBackend>,
    // Unix 原生后端通过描述符固定根身份，必须让原始句柄与后端同寿命。
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    root_guard: Option<std::fs::File>,
}

/// 每个设备 ID 始终指向一个根和一个后端，避免不同目录的文件句柄互相串用。
#[derive(Default)]
pub struct FolderBackend {
    drives: HashMap<u32, DriveSlot>,
}

impl std::fmt::Debug for FolderBackend {
    /// 诊断仅展示数量，不输出用户本地目录和远端文件名。
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("FolderBackend")
            .field("drive_count", &self.drives.len())
            .finish()
    }
}

impl FolderBackend {
    /// 在阻塞工作线程中一次性验证全部根目录；任何一个失败都不发布部分映射。
    pub fn new(folders: &[RdpSharedFolder]) -> AppResult<(Self, Vec<(u32, String)>)> {
        RdpDisplayOptions::validate_shared_folders(folders)?;
        let mut drives = HashMap::new();
        let mut announcements = Vec::with_capacity(folders.len());
        for (index, folder) in folders.iter().enumerate() {
            let id =
                u32::try_from(index + 1).map_err(|_| AppError::invalid("RDP 共享目录数量无效"))?;
            let root = canonical_root(&folder.path)?;
            let (backend, root_guard) = native_backend(id, &folder.name, &root, folder.read_only)?;
            drives.insert(
                id,
                DriveSlot {
                    root,
                    read_only: folder.read_only,
                    backend,
                    root_guard,
                },
            );
            announcements.push((id, folder.name.clone()));
        }
        Ok((Self { drives }, announcements))
    }

    /// 只按协议携带的设备 ID 查找，未知设备不能转投其他共享目录。
    fn drive_mut(&mut self, id: u32) -> PduResult<&mut DriveSlot> {
        self.drives
            .get_mut(&id)
            .ok_or_else(|| pdu_other_err!("RDP 共享设备不存在"))
    }
}

impl_as_any!(FolderBackend);

impl RdpdrBackend for FolderBackend {
    /// 连接重置时逐一关闭各根目录的文件及目录句柄。
    fn reset(&mut self) -> PduResult<()> {
        let mut first_error = None;
        for drive in self.drives.values_mut() {
            if let Err(error) = drive.backend.reset()
                && first_error.is_none()
            {
                first_error = Some(error);
            }
        }
        first_error.map_or(Ok(()), Err)
    }

    /// 只恢复对应根目录；Windows 原生后端在此重新激活设备。
    fn restore_drive(&mut self, device_id: u32) -> PduResult<()> {
        self.drive_mut(device_id)?.backend.restore_drive(device_id)
    }

    /// 撤销被服务器拒绝的设备，并关闭该设备持有的全部句柄。
    fn remove_drive(&mut self, device_id: u32) -> PduResult<Vec<SvcMessage>> {
        let drive = self.drive_mut(device_id)?;
        #[cfg(windows)]
        {
            drive.backend.remove_drive(device_id)
        }
        #[cfg(not(windows))]
        {
            drive.backend.reset()?;
            Ok(Vec::new())
        }
    }

    /// 将设备通告结果定向交给原后端，避免拒绝结果影响其他共享目录。
    fn handle_server_device_announce_response(
        &mut self,
        pdu: ServerDeviceAnnounceResponse,
    ) -> PduResult<()> {
        self.drive_mut(pdu.device_id)?
            .backend
            .handle_server_device_announce_response(pdu)
    }

    /// 本会话不通告智能卡，异常请求仍返回标准失败而不悬挂。
    fn handle_scard_call(
        &mut self,
        req: DeviceControlRequest<ScardIoCtlCode>,
        call: ScardCall,
    ) -> PduResult<Vec<SvcMessage>> {
        NoopRdpdrBackend.handle_scard_call(req, call)
    }

    /// 只读和路径规则在原生后端前统一执行；读写使用先前已验证的原生句柄，避免路径重解析竞态。
    fn handle_drive_io_request(
        &mut self,
        mut req: ServerDriveIoRequest,
    ) -> PduResult<Vec<SvcMessage>> {
        let id = request_header(&req).device_id;
        let drive = self.drive_mut(id)?;
        if let Some(response) = reject_request(&req, drive)? {
            return Ok(vec![SvcMessage::from(response)]);
        }
        normalize_request_paths(&mut req);
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        {
            match req {
                ServerDriveIoRequest::ServerDriveQueryDirectoryRequest(request) => {
                    super::rdpdr_unix::query_directory(drive.backend.as_mut(), request)
                }
                other => drive.backend.handle_drive_io_request(other),
            }
        }
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        {
            drive.backend.handle_drive_io_request(req)
        }
    }

    /// 不暴露设备控制扩展，避免 IOCTL 绕开只读和共享根边界。
    fn handle_drive_device_control(
        &mut self,
        req: DecodedDeviceControlRequest<AnyIoCtlCode>,
    ) -> PduResult<Vec<SvcMessage>> {
        let drive = self.drive_mut(req.request.header.device_id)?;
        let status = if drive.read_only {
            NtStatus::ACCESS_DENIED
        } else {
            NtStatus::NOT_SUPPORTED
        };
        Ok(vec![SvcMessage::from(RdpdrPdu::DeviceControlResponse(
            DeviceControlResponse::new(req.request, status, None),
        ))])
    }

    /// 收集各根目录延迟回复；任何后端失败必须让会话感知，不能丢弃响应。
    fn poll_deferred_messages(&mut self) -> PduResult<Vec<SvcMessage>> {
        let mut messages = Vec::new();
        for drive in self.drives.values_mut() {
            messages.extend(drive.backend.poll_deferred_messages()?);
        }
        Ok(messages)
    }
}

/// Windows 原生后端支持多个卷，但每个实例独占一个目录以统一跨平台设备隔离。
#[cfg(windows)]
fn native_backend(
    id: u32,
    name: &str,
    root: &std::path::Path,
    read_only: bool,
) -> AppResult<(Box<dyn RdpdrBackend>, Option<std::fs::File>)> {
    use ironrdp_rdpdr_native::{RedirectedDrive, WindowsRdpdrBackendFactory};
    let text = root
        .to_str()
        .ok_or_else(|| AppError::invalid("RDP 共享根路径不是 UTF-8"))?;
    // std::fs::canonicalize 在 Windows 返回扩展路径；上游 factory 要求普通盘符路径。
    let path = text.strip_prefix(r"\\?\").unwrap_or(text);
    if path.starts_with("UNC\\") {
        return Err(AppError::capability_not_supported("RDP UNC shared root"));
    }
    let drive = RedirectedDrive::new(id, name, PathBuf::from(path), read_only)
        .map_err(|error| AppError::infrastructure_with_source("创建 RDP 共享目录失败", error))?;
    Ok((
        Box::new(WindowsRdpdrBackendFactory::new(drive).build()),
        None,
    ))
}

/// Unix 上游实例只有一个根目录，按设备分别构造，不将多个目录合并到同一根。
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn native_backend(
    _id: u32,
    _name: &str,
    root: &std::path::Path,
    _read_only: bool,
) -> AppResult<(Box<dyn RdpdrBackend>, Option<std::fs::File>)> {
    use ironrdp_rdpdr_native::backend::NixRdpdrBackend;
    let (guard, alias) = super::rdpdr_unix::pin_root(root)?;
    Ok((Box::new(NixRdpdrBackend::new(alias)), Some(guard)))
}

/// 未提供原生句柄隔离的平台不能退回普通路径拼接。
#[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
fn native_backend(
    _id: u32,
    _name: &str,
    _root: &std::path::Path,
    _read_only: bool,
) -> AppResult<(Box<dyn RdpdrBackend>, Option<std::fs::File>)> {
    Err(AppError::capability_not_supported(
        "RDP shared folders on this platform",
    ))
}

/// 取出每个 IRP 的原始设备身份，禁止借用其他共享的 file_id。
fn request_header(req: &ServerDriveIoRequest) -> &DeviceIoRequest {
    match req {
        ServerDriveIoRequest::ServerCreateDriveRequest(r) => &r.device_io_request,
        ServerDriveIoRequest::ServerDriveQueryInformationRequest(r) => &r.device_io_request,
        ServerDriveIoRequest::DeviceCloseRequest(r) => &r.device_io_request,
        ServerDriveIoRequest::ServerDriveQueryDirectoryRequest(r) => &r.device_io_request,
        ServerDriveIoRequest::ServerDriveNotifyChangeDirectoryRequest(r) => &r.device_io_request,
        ServerDriveIoRequest::ServerDriveQueryVolumeInformationRequest(r) => &r.device_io_request,
        ServerDriveIoRequest::DeviceControlRequest(r) => &r.header,
        ServerDriveIoRequest::DeviceReadRequest(r) => &r.device_io_request,
        ServerDriveIoRequest::DeviceWriteRequest(r) => &r.device_io_request,
        ServerDriveIoRequest::DeviceFlushBuffersRequest(r) => &r.device_io_request,
        ServerDriveIoRequest::ServerDriveSetInformationRequest(r) => &r.device_io_request,
        ServerDriveIoRequest::ServerDriveLockControlRequest(r) => &r.device_io_request,
        ServerDriveIoRequest::ServerDriveQuerySecurityRequest(r) => &r.device_io_request,
        ServerDriveIoRequest::ServerDriveSetSecurityRequest(r) => &r.device_io_request,
    }
}

/// 在协议边界返回匹配的 NTSTATUS，防止只读目录的任何写入或路径逃逸。
fn reject_request(req: &ServerDriveIoRequest, drive: &DriveSlot) -> PduResult<Option<RdpdrPdu>> {
    let denied_create = |request: &ironrdp_rdpdr::pdu::efs::DeviceCreateRequest, status| {
        RdpdrPdu::DeviceCreateResponse(DeviceCreateResponse {
            device_io_reply: DeviceIoResponse::new(request.device_io_request.clone(), status),
            file_id: 0,
            information: Information::file_superseded(),
        })
    };
    match req {
        ServerDriveIoRequest::ServerCreateDriveRequest(request) => {
            let writes = request.desired_access.intersects(
                DesiredAccess::FILE_WRITE_DATA_OR_FILE_ADD_FILE
                    | DesiredAccess::FILE_APPEND_DATA_OR_FILE_ADD_SUBDIRECTORY
                    | DesiredAccess::FILE_WRITE_EA
                    | DesiredAccess::FILE_WRITE_ATTRIBUTES
                    | DesiredAccess::FILE_DELETE_CHILD
                    | DesiredAccess::DELETE
                    | DesiredAccess::WRITE_DAC
                    | DesiredAccess::WRITE_OWNER
                    | DesiredAccess::GENERIC_ALL
                    | DesiredAccess::GENERIC_WRITE
                    | DesiredAccess::MAXIMUM_ALLOWED
                    | DesiredAccess::ACCESS_SYSTEM_SECURITY,
            ) || request.create_disposition != CreateDisposition::FILE_OPEN
                || request
                    .create_options
                    .contains(CreateOptions::FILE_DELETE_ON_CLOSE);
            if drive.read_only && writes {
                return Ok(Some(denied_create(request, NtStatus::ACCESS_DENIED)));
            }
            if request.create_options.intersects(
                CreateOptions::FILE_OPEN_REPARSE_POINT | CreateOptions::FILE_OPEN_BY_FILE_ID,
            ) {
                return Ok(Some(denied_create(request, NtStatus::ACCESS_DENIED)));
            }
            let path = match RelativePath::parse_wire(&request.path) {
                Ok(path) => path,
                Err(_) => return Ok(Some(denied_create(request, NtStatus::ACCESS_DENIED))),
            };
            if !root_identity_matches(drive) || !preflight_path(&drive.root, &path) {
                return Ok(Some(denied_create(request, NtStatus::ACCESS_DENIED)));
            }
        }
        ServerDriveIoRequest::DeviceWriteRequest(request) if drive.read_only => {
            return Ok(Some(RdpdrPdu::DeviceWriteResponse(DeviceWriteResponse {
                device_io_reply: DeviceIoResponse::new(
                    request.device_io_request.clone(),
                    NtStatus::ACCESS_DENIED,
                ),
                length: 0,
            })));
        }
        ServerDriveIoRequest::ServerDriveSetInformationRequest(request) => {
            let bad_path = match &request.set_buffer {
                FileInformationClass::Rename(rename) => RelativePath::parse_wire(&rename.file_name)
                    .map_or(true, |path| !preflight_path(&drive.root, &path)),
                _ => false,
            };
            if drive.read_only || !root_identity_matches(drive) || bad_path {
                return Ok(Some(RdpdrPdu::ClientDriveSetInformationResponse(
                    ClientDriveSetInformationResponse::new(request, NtStatus::ACCESS_DENIED)
                        .map_err(|error| encode_err!(error))?,
                )));
            }
        }
        ServerDriveIoRequest::ServerDriveQueryDirectoryRequest(request)
            if request.initial_query != 0
                && (!root_identity_matches(drive)
                    || query_parent(&request.path).is_none_or(|path| {
                        check_canonical_containment(&drive.root, &path, false).is_err()
                    })) =>
        {
            return Ok(Some(RdpdrPdu::ClientDriveQueryDirectoryResponse(
                ClientDriveQueryDirectoryResponse {
                    device_io_reply: DeviceIoResponse::new(
                        request.device_io_request.clone(),
                        NtStatus::ACCESS_DENIED,
                    ),
                    buffer: None,
                },
            )));
        }
        ServerDriveIoRequest::ServerDriveNotifyChangeDirectoryRequest(request) => {
            return Ok(Some(RdpdrPdu::ClientDriveNotifyChangeDirectoryResponse(
                ClientDriveNotifyChangeDirectoryResponse::new(
                    request.device_io_request.clone(),
                    NtStatus::NOT_SUPPORTED,
                    Vec::new(),
                ),
            )));
        }
        ServerDriveIoRequest::DeviceControlRequest(request) => {
            let status = if drive.read_only {
                NtStatus::ACCESS_DENIED
            } else {
                NtStatus::NOT_SUPPORTED
            };
            return Ok(Some(RdpdrPdu::DeviceControlResponse(
                DeviceControlResponse::new(request.clone(), status, None),
            )));
        }
        ServerDriveIoRequest::ServerDriveSetSecurityRequest(request) => {
            let status = if drive.read_only {
                NtStatus::ACCESS_DENIED
            } else {
                NtStatus::NOT_SUPPORTED
            };
            return Ok(Some(RdpdrPdu::ClientDriveSetSecurityResponse(
                ClientDriveSetSecurityResponse::new(request, status)
                    .map_err(|error| encode_err!(error))?,
            )));
        }
        _ => {}
    }
    Ok(None)
}

/// 在严格校验后统一 RDPDR 分隔符，确保 Unix 和 Windows 后端解释同一相对路径。
fn normalize_request_paths(req: &mut ServerDriveIoRequest) {
    match req {
        ServerDriveIoRequest::ServerCreateDriveRequest(request) => {
            request.path = request.path.replace('/', "\\");
        }
        ServerDriveIoRequest::ServerDriveQueryDirectoryRequest(request) => {
            request.path = request.path.replace('/', "\\");
        }
        ServerDriveIoRequest::ServerDriveSetInformationRequest(request) => {
            if let FileInformationClass::Rename(rename) = &mut request.set_buffer {
                rename.file_name = rename.file_name.replace('/', "\\");
            }
        }
        _ => {}
    }
}

/// macOS 上在路径型 IRP 进入原生后端前核对根目录句柄 `(dev, ino)` 未被替换；
/// Linux 已通过 `/proc/self/fd/<fd>` 内核句柄隔离，Windows 由原生卷句柄隔离。
///
/// @author kongweiguang
#[cfg(target_os = "macos")]
fn root_identity_matches(drive: &DriveSlot) -> bool {
    drive
        .root_guard
        .as_ref()
        .is_some_and(|guard| super::rdpdr_unix::verify_pinned_root(guard, &drive.root))
}

#[cfg(not(target_os = "macos"))]
fn root_identity_matches(_drive: &DriveSlot) -> bool {
    true
}

/// 根内已有目标及待创建目标分别核对目标或父目录；实际授权由原生句柄再次保证。
fn preflight_path(root: &std::path::Path, path: &RelativePath) -> bool {
    let candidate = root.join(path.as_path_buf());
    let creating = match std::fs::symlink_metadata(&candidate) {
        Ok(_) => false,
        Err(error)
            if error.kind() == std::io::ErrorKind::NotFound && path.components().len() > 0 =>
        {
            true
        }
        Err(_) => return false,
    };
    check_canonical_containment(root, path, creating).is_ok()
}

/// 目录查询末尾允许通配符，但其父目录仍遵循严格相对路径规则。
fn query_parent(path: &str) -> Option<RelativePath> {
    if path.is_empty() {
        return RelativePath::parse("").ok();
    }
    if path.starts_with('/') || path.starts_with("\\\\") || path.contains('\0') {
        return None;
    }
    let normalized = path.replace('/', "\\");
    let normalized = normalized.strip_prefix('\\').unwrap_or(&normalized);
    let (parent, pattern) = normalized.rsplit_once('\\').unwrap_or(("", normalized));
    if pattern.is_empty()
        || matches!(pattern, "." | "..")
        || pattern.encode_utf16().count() > 255
        || pattern
            .chars()
            .any(|ch| ch.is_control() || matches!(ch, ':' | '|' | '/' | '\\'))
    {
        return None;
    }
    RelativePath::parse(parent).ok()
}
