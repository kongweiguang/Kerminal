//! The RDPDR file involves device isolation at the backend, read-only access to the gate, and actual file transfers between devices.
//!
//! @author kongweiguang

use std::{fs, path::PathBuf};

use ironrdp_core::ReadCursor;
use ironrdp_rdpdr::{
    RdpdrBackend,
    pdu::efs::{
        Boolean, ClientDriveQueryDirectoryResponse, CreateDisposition, CreateOptions,
        DesiredAccess, DeviceCloseRequest, DeviceCreateRequest, DeviceIoRequest, DeviceIoResponse,
        DeviceReadRequest, DeviceWriteRequest, FileAttributes, FileDispositionInformation,
        FileInformationClass, FileInformationClassLevel, FileRenameInformation, MajorFunction,
        MinorFunction, NtStatus, ServerDriveIoRequest, ServerDriveQueryDirectoryRequest,
        ServerDriveSetInformationRequest, SharedAccess,
    },
};
use ironrdp_svc::SvcMessage;
use kerminal_application::connections::management::RdpSharedFolder;
use kerminal_infrastructure::connections::rdp_embedded::rdpdr::FolderBackend;

/// Each request should carry the device ID and file ID, to avoid borrowing handles between different shared directories.
fn header(device_id: u32, file_id: u32, major: MajorFunction) -> DeviceIoRequest {
    DeviceIoRequest {
        device_id,
        file_id,
        completion_id: 7,
        major_function: major,
        minor_function: MinorFunction::from(0),
    }
}

/// Generates synchronization file opening requests that are compatible with Windows RDPDR client files.
fn create(
    device_id: u32,
    path: &str,
    disposition: CreateDisposition,
    access: u32,
    options: CreateOptions,
) -> ServerDriveIoRequest {
    ServerDriveIoRequest::ServerCreateDriveRequest(DeviceCreateRequest {
        device_io_request: header(device_id, 0, MajorFunction::Create),
        desired_access: DesiredAccess::from_bits_retain(access),
        allocation_size: 0,
        file_attributes: FileAttributes::FILE_ATTRIBUTE_NORMAL,
        shared_access: SharedAccess::from_bits_retain(7),
        create_disposition: disposition,
        create_options: options,
        path: path.to_owned(),
    })
}

/// Decodes the actual RDPDR completion status, avoiding the issue of only checking whether Rust functions return a “Ok” result.
fn response(messages: &[SvcMessage]) -> (NtStatus, Vec<u8>) {
    assert_eq!(messages.len(), 1);
    let bytes = messages[0]
        .encode_unframed_pdu()
        .expect("RDPDR response encoding");
    let status = NtStatus::from(u32::from_le_bytes(
        bytes[12..16].try_into().expect("status"),
    ));
    (status, bytes)
}

/// Create a test backend and explicitly simulate the device recovery steps when the channel is announced.
fn backend(folders: Vec<RdpSharedFolder>) -> FolderBackend {
    let (mut backend, drives) = FolderBackend::new(&folders).expect("folders");
    assert_eq!(
        drives
            .iter()
            .map(|(_, name)| name.as_str())
            .collect::<Vec<_>>(),
        folders
            .iter()
            .map(|folder| folder.name.as_str())
            .collect::<Vec<_>>()
    );
    for (id, _) in drives {
        backend.restore_drive(id).expect("activate drive");
    }
    backend
}

/// Use the absolute path of the local machine to create the shared directory. This approach avoids accessing the user’s actual configuration settings.
fn folder(name: &str, path: PathBuf, read_only: bool) -> RdpSharedFolder {
    RdpSharedFolder {
        name: name.to_owned(),
        path,
        read_only,
    }
}

/// The two roots can handle both read and write requests, as well as read-only requests. Functions such as listing directories, reading/writing data, renaming files, and deleting them all use the actual IRP mechanism.
#[test]
fn rdp_rdpdr_backend_multifolder_roundtrip_and_readonly() {
    let temp = tempfile::tempdir().expect("isolated roots");
    let writable = temp.path().join("write");
    let readonly = temp.path().join("read");
    fs::create_dir_all(&writable).expect("write root");
    fs::create_dir_all(&readonly).expect("read root");
    fs::write(readonly.join("visible.txt"), b"readonly").expect("fixture");
    let mut backend = backend(vec![
        folder("write", writable.clone(), false),
        folder("read", readonly.clone(), true),
    ]);

    let (status, bytes) = response(
        &backend
            .handle_drive_io_request(create(
                1,
                "\\new.txt",
                CreateDisposition::FILE_OPEN_IF,
                0x0011_0083,
                CreateOptions::empty(),
            ))
            .expect("create"),
    );
    assert_eq!(status, NtStatus::SUCCESS);
    let file_id = u32::from_le_bytes(bytes[16..20].try_into().expect("file ID"));
    let (status, _) = response(
        &backend
            .handle_drive_io_request(ServerDriveIoRequest::DeviceWriteRequest(
                DeviceWriteRequest {
                    device_io_request: header(1, file_id, MajorFunction::Write),
                    offset: 0,
                    write_data: b"hello".to_vec(),
                },
            ))
            .expect("write"),
    );
    assert_eq!(status, NtStatus::SUCCESS);
    let (status, bytes) = response(
        &backend
            .handle_drive_io_request(ServerDriveIoRequest::DeviceReadRequest(DeviceReadRequest {
                device_io_request: header(1, file_id, MajorFunction::Read),
                offset: 0,
                length: 5,
            }))
            .expect("read"),
    );
    assert_eq!(status, NtStatus::SUCCESS);
    assert_eq!(&bytes[20..], b"hello");
    fs::create_dir(writable.join("sub")).expect("nested directory");
    let (status, bytes) = response(
        &backend
            .handle_drive_io_request(create(
                1,
                "sub/mixed.txt",
                CreateDisposition::FILE_CREATE,
                0x0010_0083,
                CreateOptions::empty(),
            ))
            .expect("mixed separator create"),
    );
    assert_eq!(status, NtStatus::SUCCESS);
    let mixed_id = u32::from_le_bytes(bytes[16..20].try_into().expect("mixed ID"));
    let (status, _) = response(
        &backend
            .handle_drive_io_request(ServerDriveIoRequest::DeviceCloseRequest(
                DeviceCloseRequest {
                    device_io_request: header(1, mixed_id, MajorFunction::Close),
                },
            ))
            .expect("close mixed file"),
    );
    assert_eq!(status, NtStatus::SUCCESS);
    assert!(writable.join("sub/mixed.txt").exists());

    let (status, bytes) = response(
        &backend
            .handle_drive_io_request(create(
                1,
                "\\",
                CreateDisposition::FILE_OPEN,
                0x0010_0081,
                CreateOptions::FILE_DIRECTORY_FILE | CreateOptions::FILE_SYNCHRONOUS_IO_NONALERT,
            ))
            .expect("open directory"),
    );
    assert_eq!(status, NtStatus::SUCCESS);
    let dir_id = u32::from_le_bytes(bytes[16..20].try_into().expect("directory ID"));
    let utf16_name: Vec<u8> = "new.txt"
        .encode_utf16()
        .flat_map(u16::to_le_bytes)
        .collect();
    let mut found = false;
    let mut initial = true;
    for _ in 0..32 {
        let query = ServerDriveQueryDirectoryRequest {
            device_io_request: header(1, dir_id, MajorFunction::DirectoryControl),
            file_info_class_lvl: FileInformationClassLevel::FILE_NAMES_INFORMATION,
            initial_query: u8::from(initial),
            path: if initial {
                "\\*".to_owned()
            } else {
                String::new()
            },
        };
        initial = false;
        let (status, bytes) = response(
            &backend
                .handle_drive_io_request(ServerDriveIoRequest::ServerDriveQueryDirectoryRequest(
                    query,
                ))
                .expect("list"),
        );
        if status == NtStatus::NO_MORE_FILES {
            break;
        }
        assert_eq!(status, NtStatus::SUCCESS);
        if bytes
            .windows(utf16_name.len())
            .any(|window| window == utf16_name)
        {
            found = true;
            break;
        }
    }
    assert!(
        found,
        "directory enumeration did not return the created file"
    );

    let rename = ServerDriveSetInformationRequest {
        device_io_request: header(1, file_id, MajorFunction::SetInformation),
        set_buffer: FileInformationClass::Rename(FileRenameInformation {
            replace_if_exists: Boolean::False,
            file_name: "\\renamed.txt".to_owned(),
        }),
    };
    let (status, _) = response(
        &backend
            .handle_drive_io_request(ServerDriveIoRequest::ServerDriveSetInformationRequest(
                rename,
            ))
            .expect("rename"),
    );
    assert_eq!(status, NtStatus::SUCCESS);
    assert!(writable.join("renamed.txt").exists());
    let delete = ServerDriveSetInformationRequest {
        device_io_request: header(1, file_id, MajorFunction::SetInformation),
        set_buffer: FileInformationClass::Disposition(FileDispositionInformation {
            delete_pending: 1,
        }),
    };
    let (status, _) = response(
        &backend
            .handle_drive_io_request(ServerDriveIoRequest::ServerDriveSetInformationRequest(
                delete,
            ))
            .expect("delete"),
    );
    assert_eq!(status, NtStatus::SUCCESS);
    let (status, _) = response(
        &backend
            .handle_drive_io_request(ServerDriveIoRequest::DeviceCloseRequest(
                DeviceCloseRequest {
                    device_io_request: header(1, file_id, MajorFunction::Close),
                },
            ))
            .expect("close"),
    );
    assert_eq!(status, NtStatus::SUCCESS);
    assert!(!writable.join("renamed.txt").exists());

    let (status, bytes) = response(
        &backend
            .handle_drive_io_request(create(
                2,
                "\\visible.txt",
                CreateDisposition::FILE_OPEN,
                0x0010_0081,
                CreateOptions::empty(),
            ))
            .expect("read-only open"),
    );
    assert_eq!(status, NtStatus::SUCCESS);
    let readonly_id = u32::from_le_bytes(bytes[16..20].try_into().expect("read-only ID"));
    let (status, bytes) = response(
        &backend
            .handle_drive_io_request(ServerDriveIoRequest::DeviceReadRequest(DeviceReadRequest {
                device_io_request: header(2, readonly_id, MajorFunction::Read),
                offset: 0,
                length: 8,
            }))
            .expect("read-only read"),
    );
    assert_eq!(status, NtStatus::SUCCESS);
    assert_eq!(&bytes[20..], b"readonly");
    let (status, _) = response(
        &backend
            .handle_drive_io_request(create(
                2,
                "\\blocked.txt",
                CreateDisposition::FILE_OPEN_IF,
                0x0010_0083,
                CreateOptions::empty(),
            ))
            .expect("denied create"),
    );
    assert_eq!(status, NtStatus::ACCESS_DENIED);
    for access in [
        DesiredAccess::GENERIC_WRITE.bits(),
        DesiredAccess::GENERIC_ALL.bits(),
        DesiredAccess::DELETE.bits(),
        DesiredAccess::MAXIMUM_ALLOWED.bits(),
        DesiredAccess::ACCESS_SYSTEM_SECURITY.bits(),
    ] {
        let (status, _) = response(
            &backend
                .handle_drive_io_request(create(
                    2,
                    "\\visible.txt",
                    CreateDisposition::FILE_OPEN,
                    access,
                    CreateOptions::empty(),
                ))
                .expect("denied mutation access"),
        );
        assert_eq!(status, NtStatus::ACCESS_DENIED);
    }
    let (status, _) = response(
        &backend
            .handle_drive_io_request(create(
                2,
                "\\visible.txt",
                CreateDisposition::FILE_OPEN,
                0x0010_0081,
                CreateOptions::FILE_DELETE_ON_CLOSE,
            ))
            .expect("denied delete on close"),
    );
    assert_eq!(status, NtStatus::ACCESS_DENIED);
    let (status, _) = response(
        &backend
            .handle_drive_io_request(ServerDriveIoRequest::DeviceWriteRequest(
                DeviceWriteRequest {
                    device_io_request: header(2, readonly_id, MajorFunction::Write),
                    offset: 0,
                    write_data: b"bad".to_vec(),
                },
            ))
            .expect("denied write"),
    );
    assert_eq!(status, NtStatus::ACCESS_DENIED);
    for set_buffer in [
        FileInformationClass::Disposition(FileDispositionInformation { delete_pending: 1 }),
        FileInformationClass::Rename(FileRenameInformation {
            replace_if_exists: Boolean::False,
            file_name: "\\blocked.txt".to_owned(),
        }),
    ] {
        let request = ServerDriveSetInformationRequest {
            device_io_request: header(2, readonly_id, MajorFunction::SetInformation),
            set_buffer,
        };
        let (status, _) = response(
            &backend
                .handle_drive_io_request(ServerDriveIoRequest::ServerDriveSetInformationRequest(
                    request,
                ))
                .expect("denied mutation"),
        );
        assert_eq!(status, NtStatus::ACCESS_DENIED);
    }
    assert_eq!(
        fs::read(readonly.join("visible.txt")).expect("unchanged"),
        b"readonly"
    );
    backend.reset().expect("close all handles");
}

/// All commonly used directory information returns the same decodable file names, including those resulting from format conversion at the Unix level.
#[test]
fn rdp_rdpdr_backend_supports_directory_information_classes() {
    let temp = tempfile::tempdir().expect("isolated root");
    fs::write(temp.path().join("alpha.txt"), b"data").expect("fixture");
    let mut backend = backend(vec![folder("test", temp.path().to_path_buf(), false)]);
    let (status, bytes) = response(
        &backend
            .handle_drive_io_request(create(
                1,
                "\\",
                CreateDisposition::FILE_OPEN,
                0x0010_0081,
                CreateOptions::FILE_DIRECTORY_FILE | CreateOptions::FILE_SYNCHRONOUS_IO_NONALERT,
            ))
            .expect("open directory"),
    );
    assert_eq!(status, NtStatus::SUCCESS);
    let dir_id = u32::from_le_bytes(bytes[16..20].try_into().expect("directory ID"));
    for class in [
        FileInformationClassLevel::FILE_NAMES_INFORMATION,
        FileInformationClassLevel::FILE_DIRECTORY_INFORMATION,
        FileInformationClassLevel::FILE_FULL_DIRECTORY_INFORMATION,
        FileInformationClassLevel::FILE_BOTH_DIRECTORY_INFORMATION,
    ] {
        let query = ServerDriveQueryDirectoryRequest {
            device_io_request: header(1, dir_id, MajorFunction::DirectoryControl),
            file_info_class_lvl: class.clone(),
            initial_query: 1,
            path: "\\alpha.txt".to_owned(),
        };
        let (status, bytes) = response(
            &backend
                .handle_drive_io_request(ServerDriveIoRequest::ServerDriveQueryDirectoryRequest(
                    query,
                ))
                .expect("directory query"),
        );
        assert_eq!(status, NtStatus::SUCCESS);
        let mut cursor = ReadCursor::new(&bytes[4..]);
        let reply = DeviceIoResponse::decode(&mut cursor).expect("device completion");
        let result = ClientDriveQueryDirectoryResponse::decode_for_class(class, reply, &mut cursor)
            .expect("decode information class");
        let name = match result.buffer.expect("entry") {
            FileInformationClass::Names(entry) => entry.file_name,
            FileInformationClass::Directory(entry) => entry.file_name,
            FileInformationClass::FullDirectory(entry) => entry.file_name,
            FileInformationClass::BothDirectory(entry) => entry.file_name,
            other => panic!("unexpected directory information: {other:?}"),
        };
        assert_eq!(name, "alpha.txt");
    }
    backend.reset().expect("close handles");
}

/// The access, modification, and change times associated with Unix directory operations must be consistent with the actual stat information of the files.
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn rdp_rdpdr_backend_unix_directory_timestamps_match_stat() {
    use std::{
        os::unix::fs::MetadataExt,
        time::{Duration, UNIX_EPOCH},
    };
    let temp = tempfile::tempdir().expect("isolated root");
    let path = temp.path().join("time.txt");
    fs::write(&path, b"data").expect("fixture");
    let file = fs::OpenOptions::new()
        .write(true)
        .open(&path)
        .expect("open fixture");
    let times = fs::FileTimes::new()
        .set_accessed(UNIX_EPOCH + Duration::from_secs(1_000_000_000))
        .set_modified(UNIX_EPOCH + Duration::from_secs(1_100_000_000));
    file.set_times(times).expect("set timestamps");
    drop(file);
    let metadata = fs::metadata(&path).expect("stat fixture");
    let mut backend = backend(vec![folder("test", temp.path().to_path_buf(), false)]);
    let (status, bytes) = response(
        &backend
            .handle_drive_io_request(create(
                1,
                "\\",
                CreateDisposition::FILE_OPEN,
                0x0010_0081,
                CreateOptions::FILE_DIRECTORY_FILE | CreateOptions::FILE_SYNCHRONOUS_IO_NONALERT,
            ))
            .expect("open directory"),
    );
    assert_eq!(status, NtStatus::SUCCESS);
    let dir_id = u32::from_le_bytes(bytes[16..20].try_into().expect("directory ID"));
    let query = ServerDriveQueryDirectoryRequest {
        device_io_request: header(1, dir_id, MajorFunction::DirectoryControl),
        file_info_class_lvl: FileInformationClassLevel::FILE_BOTH_DIRECTORY_INFORMATION,
        initial_query: 1,
        path: "\\time.txt".to_owned(),
    };
    let (status, bytes) = response(
        &backend
            .handle_drive_io_request(ServerDriveIoRequest::ServerDriveQueryDirectoryRequest(
                query,
            ))
            .expect("directory query"),
    );
    assert_eq!(status, NtStatus::SUCCESS);
    let mut cursor = ReadCursor::new(&bytes[4..]);
    let reply = DeviceIoResponse::decode(&mut cursor).expect("device completion");
    let response = ClientDriveQueryDirectoryResponse::decode_for_class(
        FileInformationClassLevel::FILE_BOTH_DIRECTORY_INFORMATION,
        reply,
        &mut cursor,
    )
    .expect("decode information");
    let Some(FileInformationClass::BothDirectory(entry)) = response.buffer else {
        panic!("directory entry expected")
    };
    let filetime = |seconds: i64| seconds * 10_000_000 + 116_444_736_000_000_000;
    assert_eq!(entry.last_access_time, filetime(metadata.atime()));
    assert_eq!(entry.last_write_time, filetime(metadata.mtime()));
    assert_eq!(entry.change_time, filetime(metadata.ctime()));
    backend.reset().expect("close handles");
}

/// The malicious path was rejected during the actual RDPDR creation process, and cannot be processed by the native backend.
#[test]
fn rdp_rdpdr_backend_rejects_traversal_irps() {
    let temp = tempfile::tempdir().expect("root");
    let mut backend = backend(vec![folder("test", temp.path().to_path_buf(), false)]);
    for path in [
        "..\\secret",
        "dir\\..\\secret",
        "dir/../secret",
        "C:\\secret",
        "\\\\server\\share",
        "file\0suffix",
    ] {
        let (status, _) = response(
            &backend
                .handle_drive_io_request(create(
                    1,
                    path,
                    CreateDisposition::FILE_OPEN,
                    0x0010_0081,
                    CreateOptions::empty(),
                ))
                .expect("rejected request"),
        );
        assert_eq!(status, NtStatus::ACCESS_DENIED, "path {path:?}");
    }
    backend.reset().expect("close handles");
}

/// Even if the request reaches the device interface, symbolic links pointing to locations outside of the shared root must still be rejected.
#[test]
fn rdp_rdpdr_backend_rejects_symlink_escape() {
    let temp = tempfile::tempdir().expect("isolated roots");
    let root = temp.path().join("root");
    let outside = temp.path().join("outside");
    fs::create_dir_all(&root).expect("root");
    fs::create_dir_all(&outside).expect("outside");
    fs::write(outside.join("secret.txt"), b"secret").expect("fixture");
    #[cfg(unix)]
    let linked = std::os::unix::fs::symlink(&outside, root.join("escape"));
    #[cfg(windows)]
    let linked = std::os::windows::fs::symlink_dir(&outside, root.join("escape"));
    #[cfg(not(any(unix, windows)))]
    let linked: std::io::Result<()> = Err(std::io::Error::other("symlinks unsupported"));
    if linked.is_err() {
        return;
    }
    let mut backend = backend(vec![folder("test", root, false)]);
    let (status, _) = response(
        &backend
            .handle_drive_io_request(create(
                1,
                "\\escape\\secret.txt",
                CreateDisposition::FILE_OPEN,
                0x0010_0081,
                CreateOptions::empty(),
            ))
            .expect("escape response"),
    );
    assert_eq!(status, NtStatus::ACCESS_DENIED);
    backend.reset().expect("close handles");
}

/// Unix native backends maintain the original root handle; local replacements of directories with the same name cannot redirect the session to a new directory.
/// - Linux continues to read the contents of the original directory using `/proc/self/fd/<fd>`;
/// - MacOS does not support traversing subpaths due to `/dev/fd/<fd>`. Therefore, when changes are detected in the root `(dev, ino)`, access is denied using `ACCESS_DENIED`.
///
/// @author kongweiguang
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn rdp_rdpdr_backend_pins_unix_root_across_replacement() {
    let temp = tempfile::tempdir().expect("isolated roots");
    let original = temp.path().join("original");
    let moved = temp.path().join("moved");
    fs::create_dir(&original).expect("root");
    fs::write(original.join("file.txt"), b"original").expect("original file");
    let mut backend = backend(vec![folder("pinned", original.clone(), false)]);
    fs::rename(&original, &moved).expect("move original root");
    fs::create_dir(&original).expect("replacement root");
    fs::write(original.join("file.txt"), b"replacement").expect("replacement file");
    let (status, bytes) = response(
        &backend
            .handle_drive_io_request(create(
                1,
                "\\file.txt",
                CreateDisposition::FILE_OPEN,
                0x0010_0081,
                CreateOptions::empty(),
            ))
            .expect("open pinned"),
    );
    #[cfg(target_os = "linux")]
    {
        assert_eq!(status, NtStatus::SUCCESS);
        let file_id = u32::from_le_bytes(bytes[16..20].try_into().expect("file ID"));
        let (status, bytes) = response(
            &backend
                .handle_drive_io_request(ServerDriveIoRequest::DeviceReadRequest(
                    DeviceReadRequest {
                        device_io_request: header(1, file_id, MajorFunction::Read),
                        offset: 0,
                        length: 8,
                    },
                ))
                .expect("read pinned"),
        );
        assert_eq!(status, NtStatus::SUCCESS);
        assert_eq!(&bytes[20..], b"original");
    }
    #[cfg(target_os = "macos")]
    {
        let _ = bytes;
        assert_eq!(status, NtStatus::ACCESS_DENIED);
    }
    backend.reset().expect("close handles");
}

/// Every configuration must be a directory. Missing or ordinary files should not be silently skipped.
#[test]
fn rdp_rdpdr_backend_rejects_missing_and_file_roots() {
    let temp = tempfile::tempdir().expect("root");
    let file = temp.path().join("file");
    fs::write(&file, b"data").expect("fixture");
    assert!(FolderBackend::new(&[folder("missing", temp.path().join("missing"), false)]).is_err());
    assert!(FolderBackend::new(&[folder("file", file, false)]).is_err());
    assert!(
        FolderBackend::new(&[
            folder("valid", temp.path().to_path_buf(), false),
            folder("missing", temp.path().join("missing"), false),
        ])
        .is_err()
    );
}
