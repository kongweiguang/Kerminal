//! RDP endpoint validation and private temporary connection files.
//!
//! @author kongweiguang

#[cfg(any(target_os = "windows", target_os = "macos", test))]
use std::path::Path;
use std::path::PathBuf;

use kerminal_application::{AppError, AppResult};
use kerminal_domain::connections::HostEndpoint;
#[cfg(any(target_os = "windows", target_os = "macos", test))]
use uuid::Uuid;

#[cfg(any(target_os = "windows", target_os = "macos", test))]
const RDP_ARTIFACT_PREFIX: &str = "connection-";

/// Only the path to the configuration file is provided; no credentials are cached or formatted in any way.
pub(super) struct TemporaryRdpArtifact {
    path: PathBuf,
    removed: bool,
}

impl TemporaryRdpArtifact {
    /// This value is provided for reading by the system client; it remains held by the process
    /// owner until the client exits. This path is only exposed on platforms that generate temporary
    /// RDP files. It is tested and built to ensure cross-platform file contract validation.
    ///
    /// @author kongweiguang
    #[cfg(any(target_os = "windows", target_os = "macos", test))]
    pub(super) fn path(&self) -> &Path {
        &self.path
    }

    /// Wait for the client to exit before deleting temporary files. “NotFound” indicates that cleanup is complete.
    pub(super) async fn cleanup(mut self) -> AppResult<()> {
        let result = match tokio::fs::remove_file(&self.path).await {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(AppError::infrastructure_with_source(
                "RDP 临时文件清理失败",
                error,
            )),
        };
        if result.is_ok() {
            self.removed = true;
        }
        result
    }
}

impl Drop for TemporaryRdpArtifact {
    /// The normal path explicitly reports any cleaning errors. The Drop system is only responsible for removing any remaining files during abnormal situations.
    fn drop(&mut self) {
        if !self.removed {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

/// It can be securely written to the RDP configuration or individual argv elements at the endpoint.
pub(super) fn validate_endpoint(endpoint: &HostEndpoint) -> AppResult<()> {
    if endpoint.host.trim().is_empty()
        || endpoint.host.chars().any(|character| {
            character.is_whitespace() || character.is_control() || matches!(character, '\r' | '\n')
        })
        || endpoint.port == 0
        || endpoint.username.chars().any(char::is_control)
    {
        return Err(AppError::invalid("RDP 连接地址或用户名无效"));
    }
    Ok(())
}

/// Format IPv6 addresses in RDP file format, using brackets for identification purposes. Keep the port numbers separated without any ambiguity.
pub(super) fn format_rdp_address(host: &str, port: u16) -> String {
    let host = host.trim();
    if host.contains(':') && !host.starts_with('[') {
        format!("[{host}]:{port}")
    } else {
        format!("{host}:{port}")
    }
}

/// The encrypted version of DPAPI is stored in `password 51:b`, while the plaintext version is
/// prevented from entering the RDP file or process parameters. The RDP file format is designed for
/// use only by Win/macOS clients. Still, unit tests continue to cover all aspects related to
/// credentials protection.
///
/// @author kongweiguang
#[cfg(any(target_os = "windows", target_os = "macos", test))]
pub(super) fn rdp_file_content(
    endpoint: &HostEndpoint,
    encrypted_password: Option<&str>,
    display: &kerminal_application::connections::management::RdpDisplayOptions,
) -> String {
    let mut lines = vec![
        format!(
            "full address:s:{}",
            format_rdp_address(&endpoint.host, endpoint.port)
        ),
        "authentication level:i:2".to_owned(),
        "enablecredsspsupport:i:1".to_owned(),
        "redirectclipboard:i:1".to_owned(),
        format!(
            "prompt for credentials:i:{}",
            if encrypted_password.is_some() { 0 } else { 1 }
        ),
        format!(
            "screen mode id:i:{}",
            if display.fullscreen { 2 } else { 1 }
        ),
    ];
    if !display.fullscreen
        && let (Some(width), Some(height)) = (display.width, display.height)
    {
        lines.push(format!("desktopwidth:i:{width}"));
        lines.push(format!("desktopheight:i:{height}"));
    }
    let username = endpoint.username.trim();
    if !username.is_empty() {
        lines.push(format!("username:s:{username}"));
    }
    if let Some(encrypted_password) = encrypted_password {
        lines.push(format!("password 51:b:{encrypted_password}"));
    }
    lines.join("\r\n") + "\r\n"
}

/// Create a unique temporary connection file. In Windows, this is accomplished using the
/// CreateFileW atomic operation, with the owner-only DACL being applied. The temporary file is only
/// used by the Win/macOS launcher that processes the RDP file. Atomic write verification is
/// retained during testing.
///
/// @author kongweiguang
#[cfg(any(target_os = "windows", target_os = "macos", test))]
pub(super) fn create_rdp_artifact(
    runtime_directory: &Path,
    endpoint: &HostEndpoint,
    encrypted_password: Option<&str>,
    display: &kerminal_application::connections::management::RdpDisplayOptions,
) -> AppResult<TemporaryRdpArtifact> {
    validate_endpoint(endpoint)?;
    display.validate()?;
    std::fs::create_dir_all(runtime_directory).map_err(|error| {
        AppError::infrastructure_with_source("无法创建 RDP 临时文件目录", error)
    })?;
    let path = runtime_directory.join(format!("{RDP_ARTIFACT_PREFIX}{}.rdp", Uuid::new_v4()));
    let content = rdp_file_content(endpoint, encrypted_password, display);
    write_private_file(&path, content.as_bytes())?;
    Ok(TemporaryRdpArtifact {
        path,
        removed: false,
    })
}

/// When creating a file, access is restricted first, and then the content is written to it. Unix
/// uses the “owner-only mode”, while Windows employs the “owner-only DACL”. This approach is only
/// used during the compilation process on platforms where private RDP files are required, as well
/// as in unit tests. This helps prevent unnecessary write paths from being included in the Linux
/// FreeRDP build.
///
/// @author kongweiguang
#[cfg(any(target_os = "windows", target_os = "macos", test))]
fn write_private_file(path: &Path, contents: &[u8]) -> AppResult<()> {
    #[cfg(target_os = "windows")]
    {
        super::windows_security::write_owner_only_file(path, contents)
    }
    #[cfg(unix)]
    {
        use std::{fs::OpenOptions, io::Write, os::unix::fs::OpenOptionsExt};
        let mut options = OpenOptions::new();
        options.create_new(true).write(true).mode(0o600);
        let mut file = options.open(path).map_err(|error| {
            AppError::infrastructure_with_source("无法创建受限 RDP 临时文件", error)
        })?;
        let result = file.write_all(contents).and_then(|()| file.flush());
        drop(file);
        finish_partial_file_write(path, result)
    }
    #[cfg(not(any(unix, target_os = "windows")))]
    {
        use std::{fs::OpenOptions, io::Write};
        let mut options = OpenOptions::new();
        options.create_new(true).write(true);
        let mut file = options.open(path).map_err(|error| {
            AppError::infrastructure_with_source("无法创建 RDP 临时文件", error)
        })?;
        let result = file.write_all(contents).and_then(|()| file.flush());
        drop(file);
        finish_partial_file_write(path, result)
    }
}

/// Failed to clean up files created by the current task. Reports indicate that both writing and
/// cleaning processes failed simultaneously. This issue occurs only during temporary RDP file
/// creation transactions. In Linux environments, such files are not created at all.
///
/// @author kongweiguang
#[cfg(any(target_os = "windows", target_os = "macos", test))]
pub(super) fn finish_partial_file_write(
    path: &Path,
    write_result: std::io::Result<()>,
) -> AppResult<()> {
    match write_result {
        Ok(()) => Ok(()),
        Err(write_error) => match std::fs::remove_file(path) {
            Ok(()) => Err(AppError::infrastructure_with_source(
                "无法写入 RDP 临时文件",
                write_error,
            )),
            Err(cleanup_error) if cleanup_error.kind() == std::io::ErrorKind::NotFound => Err(
                AppError::infrastructure_with_source("无法写入 RDP 临时文件", write_error),
            ),
            Err(cleanup_error) => Err(AppError::infrastructure_with_source(
                "RDP 临时文件写入与失败清理均未完成",
                FileWriteCleanupFailure {
                    write: write_error,
                    cleanup: cleanup_error,
                },
            )),
        },
    }
}

/// Also, it retains the internal logs related to temporary file writing errors and cleanup failures.
#[cfg(any(target_os = "windows", target_os = "macos", test))]
#[derive(Debug)]
struct FileWriteCleanupFailure {
    write: std::io::Error,
    cleanup: std::io::Error,
}

#[cfg(any(target_os = "windows", target_os = "macos", test))]
impl std::fmt::Display for FileWriteCleanupFailure {
    /// The error message contains no information related to RDP endpoints, file paths, or credentials.
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "write: {}; cleanup: {}",
            self.write.kind(),
            self.cleanup.kind()
        )
    }
}

#[cfg(any(target_os = "windows", target_os = "macos", test))]
impl std::error::Error for FileWriteCleanupFailure {}
