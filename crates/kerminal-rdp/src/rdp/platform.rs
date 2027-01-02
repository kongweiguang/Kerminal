//! Native RDP client discovery and process launch plans.
//!
//! @author kongweiguang

use std::{
    ffi::OsString,
    path::{Path, PathBuf},
    process::Stdio,
};

#[cfg(not(target_os = "linux"))]
use kerminal_core::AppError;
use kerminal_core::model::connections::HostEndpoint;
use kerminal_core::{
    AppResult,
    connections::{RdpClientLifecycle, RdpLaunchTarget},
};
use kerminal_storage::process_tree::spawn::ProcessSpawnOptions;
use tokio::process::Command;

use super::artifact::TemporaryRdpArtifact;
#[cfg(any(target_os = "windows", target_os = "macos"))]
use super::artifact::create_rdp_artifact;
#[cfg(target_os = "linux")]
use super::artifact::format_rdp_address;

/// Pre-processed startup methods and managed configuration files are available; plans do not store plaintext credentials.
pub(super) struct RdpLaunchPlan {
    program: PathBuf,
    args: Vec<OsString>,
    pub(super) artifact: Option<TemporaryRdpArtifact>,
    pub(super) endpoint: HostEndpoint,
    pub(super) lifecycle: RdpClientLifecycle,
}

impl RdpLaunchPlan {
    /// Create commands that do not require plaintext password parameters. The process tree and drop strategies are handled by the unified spawn wrapper configuration.
    pub(super) fn command(&self) -> Command {
        let mut command = Command::new(&self.program);
        command
            .args(&self.args)
            .stdin(Stdio::inherit())
            .stdout(Stdio::inherit())
            .stderr(Stdio::inherit());
        command
    }

    /// Hand over the original platform creation flags of the RDP client to a unified wrapper component, so that they aren’t overwritten by Windows’ own packaging flags.
    ///
    /// @author kongweiguang
    pub(super) fn spawn_options(&self) -> ProcessSpawnOptions {
        #[cfg(target_os = "windows")]
        let windows_creation_flags = 0x0800_0000;
        #[cfg(not(target_os = "windows"))]
        let windows_creation_flags = 0;

        ProcessSpawnOptions {
            kill_on_drop: true,
            windows_creation_flags,
        }
    }

    /// When canceling before starting, the configuration file will be explicitly cleaned up. If there is a failure, the error will be returned to the caller.
    pub(super) async fn cleanup(mut self) -> AppResult<()> {
        match self.artifact.take() {
            Some(artifact) => artifact.cleanup().await,
            None => Ok(()),
        }
    }
}

/// Generate commands for the current platform for the endpoint. On non-Windows platforms,
/// authentication is performed through client-side interactions. Linux-based FreeRDP directly
/// receives the target parameters without creating any temporary configuration files. Therefore,
/// the execution directory is intended only for use on Windows/macOS systems.
///
/// @author kongweiguang
pub(super) async fn build_launch_plan(
    runtime_directory: &Path,
    target: RdpLaunchTarget,
) -> AppResult<RdpLaunchPlan> {
    target.display.validate()?;
    #[cfg(target_os = "windows")]
    {
        build_windows_plan(runtime_directory, target).await
    }
    #[cfg(target_os = "macos")]
    {
        build_macos_plan(runtime_directory, target).await
    }
    #[cfg(target_os = "linux")]
    {
        let _ = runtime_directory;
        build_linux_plan(target)
    }
    #[cfg(not(any(target_os = "windows", target_os = "macos", target_os = "linux")))]
    {
        let _ = (runtime_directory, target);
        Err(AppError::unsupported("当前平台没有可用的 RDP 客户端适配器"))
    }
}

#[cfg(all(test, any(windows, target_os = "linux")))]
pub(super) use kerminal_storage::os_env::rdp_client::find_executable_in;
#[cfg(target_os = "linux")]
use kerminal_storage::os_env::rdp_client::resolve_freerdp_client;
#[cfg(target_os = "windows")]
use kerminal_storage::os_env::rdp_client::resolve_windows_client;

/// First, the MSTSC system is used for detection. Then, a DPAPI file is created in the background, thereby avoiding the need for the UI or runtime workers to handle the disk synchronization operations.
///
/// @author kongweiguang
#[cfg(target_os = "windows")]
async fn build_windows_plan(
    runtime_directory: &Path,
    target: RdpLaunchTarget,
) -> AppResult<RdpLaunchPlan> {
    let program = resolve_windows_client()?;
    let endpoint = target.endpoint;
    let artifact_endpoint = endpoint.clone();
    let password = target.password;
    let display = target.display;
    let directory = runtime_directory.to_path_buf();
    let artifact = tokio::task::spawn_blocking(move || {
        let encrypted = password
            .as_ref()
            .filter(|password| !password.is_empty())
            .map(|password| super::windows_security::protect_rdp_password(password.as_str()))
            .transpose()?;
        create_rdp_artifact(
            &directory,
            &artifact_endpoint,
            encrypted.as_deref(),
            &display,
        )
    })
    .await
    .map_err(|error| AppError::infrastructure_with_source("RDP 临时文件 task 异常退出", error))??;
    let args = vec![artifact.path().as_os_str().to_os_string()];
    Ok(RdpLaunchPlan {
        program,
        args,
        artifact: Some(artifact),
        endpoint,
        lifecycle: RdpClientLifecycle::ManagedProcess,
    })
}

/// The system client is delegated through LaunchServices. Only `open` broker is considered a managed process; it is not treated as an RDP client.
///
/// @author kongweiguang
#[cfg(target_os = "macos")]
async fn build_macos_plan(
    runtime_directory: &Path,
    target: RdpLaunchTarget,
) -> AppResult<RdpLaunchPlan> {
    let program = PathBuf::from("/usr/bin/open");
    if !program.is_file() {
        return Err(AppError::not_found(
            "macOS LaunchServices open 客户端不可用",
        ));
    }
    // The old version of the macOS adapter does not write the vault password to a file. Instead, it relies on the system client to handle the authentication process.
    drop(target.password);
    let endpoint = target.endpoint;
    let display = target.display;
    let artifact_endpoint = endpoint.clone();
    let directory = runtime_directory.to_path_buf();
    let artifact = tokio::task::spawn_blocking(move || {
        create_rdp_artifact(&directory, &artifact_endpoint, None, &display)
    })
    .await
    .map_err(|error| AppError::infrastructure_with_source("RDP 临时文件 task 异常退出", error))??;
    let args = vec![
        OsString::from("-W"),
        artifact.path().as_os_str().to_os_string(),
    ];
    Ok(RdpLaunchPlan {
        program,
        args,
        artifact: Some(artifact),
        endpoint,
        lifecycle: RdpClientLifecycle::DelegatedToSystem,
    })
}

/// Linux uses the installed FreeRDP graphical client. Passwords are handled during the client interaction process, and are not stored in the argv or file parameters.
///
/// @author kongweiguang
#[cfg(target_os = "linux")]
fn build_linux_plan(target: RdpLaunchTarget) -> AppResult<RdpLaunchPlan> {
    let program = resolve_freerdp_client()?;
    drop(target.password);
    let endpoint = target.endpoint;
    let mut args = vec![OsString::from(format!(
        "/v:{}",
        format_rdp_address(&endpoint.host, endpoint.port)
    ))];
    let username = endpoint.username.trim();
    if !username.is_empty() {
        args.push(OsString::from(format!("/u:{username}")));
    }
    if target.display.fullscreen {
        args.push(OsString::from("/f"));
    } else if let (Some(width), Some(height)) = (target.display.width, target.display.height) {
        args.push(OsString::from(format!("/size:{width}x{height}")));
    }
    args.push(OsString::from("+clipboard"));
    Ok(RdpLaunchPlan {
        program,
        args,
        artifact: None,
        endpoint,
        lifecycle: RdpClientLifecycle::ManagedProcess,
    })
}
