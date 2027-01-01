//! Pure operating-system detection of external RDP clients (`mstsc.exe`, FreeRDP, or macOS `open`),
//! separated from `kerminal-rdp` so connection probing never drags 16 `ironrdp-*` crates into session crates.
//!
//! @author kongweiguang

#[cfg(any(target_os = "windows", target_os = "linux", target_os = "macos"))]
use std::path::Path;
#[cfg(any(target_os = "windows", target_os = "linux"))]
use std::path::PathBuf;

use kerminal_application::{AppError, AppResult};

/// The RDP client availability level confirmed locally on this host; the macOS system opener does not prove an RDP app is associated.
///
/// @author kongweiguang
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RdpProbeAvailability {
    /// The MSTSC client for the Windows platform is available for use.
    #[cfg(target_os = "windows")]
    WindowsMstsc,
    /// The FreeRDP client is available for use on Linux platforms.
    #[cfg(target_os = "linux")]
    LinuxFreeRdp,
    /// The macOS platform system opener is available for use (does not verify an associated RDP client).
    #[cfg(target_os = "macos")]
    MacSystemLauncher,
}

/// Checks whether the platform external RDP client or system launcher exists without spawning processes or creating temporary files.
///
/// @author kongweiguang
pub fn probe_client_availability() -> AppResult<RdpProbeAvailability> {
    #[cfg(target_os = "windows")]
    {
        resolve_windows_client()?;
        Ok(RdpProbeAvailability::WindowsMstsc)
    }
    #[cfg(target_os = "linux")]
    {
        resolve_freerdp_client()?;
        Ok(RdpProbeAvailability::LinuxFreeRdp)
    }
    #[cfg(target_os = "macos")]
    {
        let launcher = Path::new("/usr/bin/open");
        if launcher.is_file() {
            Ok(RdpProbeAvailability::MacSystemLauncher)
        } else {
            Err(AppError::not_found("macOS 系统启动器不可用"))
        }
    }
    #[cfg(not(any(target_os = "windows", target_os = "linux", target_os = "macos")))]
    {
        Err(AppError::unsupported("当前平台没有可用的 RDP 客户端适配器"))
    }
}

/// Searches for `mstsc.exe` in Windows System32 first, falling back to `PATH`, without executing any binary.
///
/// @author kongweiguang
#[cfg(target_os = "windows")]
pub fn resolve_windows_client() -> AppResult<PathBuf> {
    let system_root = std::env::var_os("WINDIR").or_else(|| std::env::var_os("SystemRoot"));
    if let Some(root) = system_root {
        let candidate = PathBuf::from(root).join("System32").join("mstsc.exe");
        if is_runnable_file(&candidate) {
            return Ok(candidate);
        }
    }
    find_executable_in_path(&["mstsc.exe"]).ok_or(AppError::not_found(
        "Windows 远程桌面客户端 mstsc.exe 不可用",
    ))
}

/// Searches for an installed X11 or Wayland FreeRDP 2/3 binary on Linux without invoking a shell.
///
/// @author kongweiguang
#[cfg(target_os = "linux")]
pub fn resolve_freerdp_client() -> AppResult<PathBuf> {
    find_executable_in_path(&[
        "xfreerdp3",
        "wlfreerdp3",
        "xfreerdp",
        "wlfreerdp",
        "xfreerdp2",
    ])
    .ok_or(AppError::not_found(
        "未找到 FreeRDP 图形客户端，请安装 xfreerdp 或 wlfreerdp",
    ))
}

/// Scans `PATH` entries for the first runnable candidate executable without shell expansion.
///
/// @author kongweiguang
#[cfg(any(windows, target_os = "linux"))]
fn find_executable_in_path(names: &[&str]) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    let directories = std::env::split_paths(&path).collect::<Vec<_>>();
    find_executable_in(directories.iter().map(PathBuf::as_path), names)
}

/// Returns the first runnable file in directory search order, shared with isolated platform tests.
///
/// @author kongweiguang
#[cfg(any(windows, target_os = "linux"))]
pub fn find_executable_in<'a>(
    directories: impl IntoIterator<Item = &'a Path>,
    names: &[&str],
) -> Option<PathBuf> {
    directories.into_iter().find_map(|directory| {
        names
            .iter()
            .map(|name| directory.join(name))
            .find(|candidate| is_runnable_file(candidate))
    })
}

/// Checks that a path is a regular file (and executable on Unix) before treating it as a runnable client.
///
/// @author kongweiguang
#[cfg(any(windows, target_os = "linux"))]
pub fn is_runnable_file(path: &Path) -> bool {
    let Ok(metadata) = std::fs::metadata(path) else {
        return false;
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        metadata.is_file() && metadata.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        metadata.is_file()
    }
}
