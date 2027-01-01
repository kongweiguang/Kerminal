//! Map multiple shared directories to their respective IronRDP native file backends.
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
    // The Unix native backend fixes the root identity through descriptors, and it is necessary to ensure that the original handle has the same lifespan as the backend.
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    root_guard: Option<std::fs::File>,
}

/// Each device ID always points to a root and a backend, preventing file handles from different directories from being used interchangeably.
#[derive(Default)]
pub struct FolderBackend {
    drives: HashMap<u32, DriveSlot>,
}

impl std::fmt::Debug for FolderBackend {
    /// The diagnosis only shows the quantities, without displaying information about the user’s local directory or remote file names.
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("FolderBackend")
            .field("drive_count", &self.drives.len())
            .finish()
    }
}

impl FolderBackend {
    /// Verify all root directories in one go while working on blocking worker threads. If any verification fails, no part of the mapping will be published.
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

    /// Only devices whose IDs are specified in the agreement will be searched for. Unknown devices cannot be transferred to other shared directories.
    fn drive_mut(&mut self, id: u32) -> PduResult<&mut DriveSlot> {
        self.drives
            .get_mut(&id)
            .ok_or_else(|| pdu_other_err!("RDP 共享设备不存在"))
    }
}

impl_as_any!(FolderBackend);

impl RdpdrBackend for FolderBackend {
    /// When the connection is reset, the file and directory handles of each root directory are closed one by one.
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

    /// Only the corresponding root directory is restored. In Windows, the native backend will reactivate the device again.
    fn restore_drive(&mut self, device_id: u32) -> PduResult<()> {
        self.drive_mut(device_id)?.backend.restore_drive(device_id)
    }

    /// Revoke the device that was rejected by the server, and close all handles held by that device.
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

    /// Directly send the device notification results to the original backend, ensuring that rejected requests do not affect other shared directories.
    fn handle_server_device_announce_response(
        &mut self,
        pdu: ServerDeviceAnnounceResponse,
    ) -> PduResult<()> {
        self.drive_mut(pdu.device_id)?
            .backend
            .handle_server_device_announce_response(pdu)
    }

    /// This session does not notify the smart card. Abnormal requests are still returned as standard failures, without any suspension.
    fn handle_scard_call(
        &mut self,
        req: DeviceControlRequest<ScardIoCtlCode>,
        call: ScardCall,
    ) -> PduResult<Vec<SvcMessage>> {
        NoopRdpdrBackend.handle_scard_call(req, call)
    }

    /// Read-only and path rules are executed uniformly before the native backend; read-write operations use previously verified native handles to avoid race conditions caused by path redirection.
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

    /// Avoid exposing device control extensions, and prevent IOCTLs from bypassing read-only and shared root boundaries.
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

    /// Collect the delayed responses from each root directory; any backend failure must be reported to the session, and no responses should be discarded.
    fn poll_deferred_messages(&mut self) -> PduResult<Vec<SvcMessage>> {
        let mut messages = Vec::new();
        for drive in self.drives.values_mut() {
            messages.extend(drive.backend.poll_deferred_messages()?);
        }
        Ok(messages)
    }
}

/// Windows native backend supports multiple volumes. However, each instance is assigned a unique directory, enabling seamless isolation across various platforms and devices.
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
    // In Windows, the std::fs::canonicalize function returns the extended path. The upstream factory requires that the path be a standard file system path.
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

/// In Unix, upstream instances have only one root directory. These directories are created separately for each device, and no more than one directory is merged into the same root directory.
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

/// Platforms that do not provide native handle isolation cannot revert to standard path concatenation.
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

/// Remove the original device identity of each IRP, and prohibit borrowing other shared file_ids.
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

/// Return a matching NTSTATUS at the protocol boundary, to prevent any writes to read-only directories or path escapes.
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

/// After rigorous verification, a unified RDPDR delimiter is used to ensure that both Unix and Windows backends interpret relative paths consistently.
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

/// On macOS, before a path-based IRP enters the native backend, it is checked that the root
/// directory handle `(dev, ino)` has not been replaced. On Linux, it is isolated using the
/// `/proc/self/fd/<fd>` kernel handle, while on Windows, it is isolated using the native volume
/// handle.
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

/// The existing targets within the root directory and the targets to be created should be checked separately for their target or parent directories. The actual authorization is once again ensured by the native handle.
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

/// Wildcards are allowed at the end of the directory path, but parent directories still follow strict relative path rules.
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
