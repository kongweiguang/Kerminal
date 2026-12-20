// Copyright 2019-2023 Tauri Programme within The Commons Conservancy
// Copyright 2023-2023 CrabNebula Ltd.
// SPDX-License-Identifier: Apache-2.0
// SPDX-License-Identifier: MIT

//! # cargo-packager-updater
//!
//! Updater for apps that was packaged by [`cargo-packager`](https://docs.rs/cargo-packager).
//!
//! ## Checking for an update
//!
//! you can check for an update using [`check_update`] function or construct a new [`Updater`]
//! using [`UpdaterBuilder`], both methods require the current version of the app and
//! a [`Config`] that specifies the endpoints to request updates from and the public key of the update signature.
//!
//! ```no_run
//! use cargo_packager_updater::{check_update, Config};
//!
//! let config = Config {
//!   endpoints: vec!["http://myserver.com/updates".parse().unwrap()],
//!   pubkey: "<pubkey here>".into(),
//!   ..Default::default()
//! };
//! if let Some(update) = check_update("0.1.0".parse().unwrap(), config).expect("failed while checking for update") {
//!     update.download_and_install().expect("failed to download and install update");
//! } else {
//!     // there is no updates
//! }
//!
//! ```
//!
//! ## Endpoints
//!
//! Each endpoint optionally could have `{{arch}}`, `{{target}}` or `{{current_version}}`
//! which will be detected and replaced with the appropriate value before making a request to the endpoint.
//!
//! - `{{current_version}}`: The version of the app that is requesting the update.
//! - `{{target}}`: The operating system name (one of `linux`, `windows` or `macos`).
//! - `{{arch}}`: The architecture of the machine (one of `x86_64`, `i686`, `aarch64` or `armv7`).
//!
//! for example:
//! ```text
//! "https://releases.myapp.com/{{target}}/{{arch}}/{{current_version}}"
//! ```
//! will turn into
//! ```text
//! "https://releases.myapp.com/windows/x86_64/0.1.0"
//! ```
//!
//! if you need more data, you can set additional request headers [`UpdaterBuilder::header`] to your liking.
//!
//! ## Endpoint Response
//!
//! The updater expects the endpoint to respond with 2 possible responses:
//!
//! 1. [`204 No Content`](https://datatracker.ietf.org/doc/html/rfc2616#section-10.2.5) in case there is no updates available.
//! 2. [`200 OK`](https://datatracker.ietf.org/doc/html/rfc2616#section-10.2.1) and a JSON response that could be either a JSON representing all available platform updates
//!    or if using endpoints variables (see above) or a header to attach the current updater target,
//!    then it can just return information for the requested target.
//!
//! The JSON response is expected to have these fields set:
//!
//! - `version`: must be a valid semver, with or without a leading `v``, meaning that both `1.0.0` and `v1.0.0` are valid.
//! - `url` or `platforms.[target].url`: must be a valid url to the update bundle
//! - `signature` or `platforms.[target].signature`: must be the content of the generated `.sig` file. The signature may change each time you run build your app so make sure to always update it.
//! - `format` or `platforms.[target].format`: must be one of `app`, `appimage`, `nsis` or `wix`.
//!
//! <div style="border-left: 2px solid rgba(47,129,247);padding-left:0.75em;">
//!   <p style="display:flex;align-items:center;gap:3px;color:rgb(47,129,247)">
//!     <svg viewBox="0 0 16 16" version="1.1" width="16" height="16" aria-hidden="true"><path fill="rgb(47,129,247)" d="M0 8a8 8 0 1 1 16 0A8 8 0 0 1 0 8Zm8-6.5a6.5 6.5 0 1 0 0 13 6.5 6.5 0 0 0 0-13ZM6.5 7.75A.75.75 0 0 1 7.25 7h1a.75.75 0 0 1 .75.75v2.75h.25a.75.75 0 0 1 0 1.5h-2a.75.75 0 0 1 0-1.5h.25v-2h-.25a.75.75 0 0 1-.75-.75ZM8 6a1 1 0 1 1 0-2 1 1 0 0 1 0 2Z"></path></svg>
//!     Note
//!   </p>
//!   if using <code>platforms</code> object, each key is in the <code>OS-ARCH</code> format, where <code>OS</code> is one of <code>linux</code>, <code>macos</code> or <code>windows</code>, and <code>ARCH</code> is one of <code>x86_64</code>, <code>aarch64</code>, <code>i686</code> or <code>armv7</code>, see the example below.
//! </div>
//! <br>
//!
//! It can also contain these optional fields:
//! - `notes`: Here you can add notes about the update, like release notes.
//! - `pub_date`: must be formatted according to [RFC 3339](https://datatracker.ietf.org/doc/html/rfc3339#section-5.8) if present.
//!
//! Here is an example of the two expected JSON formats:
//!
//!  - **JSON for all platforms**
//!
//!    ```json
//!    {
//!      "version": "v1.0.0",
//!      "notes": "Test version",
//!      "pub_date": "2020-06-22T19:25:57Z",
//!      "platforms": {
//!        "darwin-x86_64": {
//!          "signature": "Content of app.tar.gz.sig",
//!          "url": "https://github.com/username/reponame/releases/download/v1.0.0/app-x86_64.app.tar.gz",
//!          "format": "app"
//!        },
//!        "darwin-aarch64": {
//!          "signature": "Content of app.tar.gz.sig",
//!          "url": "https://github.com/username/reponame/releases/download/v1.0.0/app-aarch64.app.tar.gz",
//!          "format": "app"
//!        },
//!        "linux-x86_64": {
//!          "signature": "Content of app.AppImage.sig",
//!          "url": "https://github.com/username/reponame/releases/download/v1.0.0/app-amd64.AppImage.tar.gz",
//!          "format": "appimage"
//!        },
//!        "windows-x86_64": {
//!          "signature": "Content of app-setup.exe.sig or app.msi.sig, depending on the chosen format",
//!          "url": "https://github.com/username/reponame/releases/download/v1.0.0/app-x64-setup.nsis.zip",
//!          "format": "nsis or wix depending on the chosen format"
//!        }
//!      }
//!    }
//!    ```
//!
//!  - **JSON for one platform**
//!
//!    ```json
//!    {
//!      "version": "0.2.0",
//!      "pub_date": "2020-09-18T12:29:53+01:00",
//!      "url": "https://mycompany.example.com/myapp/releases/myrelease.tar.gz",
//!      "signature": "Content of the relevant .sig file",
//!      "format": "app or nsis or wix or appimage depending on the release target and the chosen format",
//!      "notes": "These are some release notes"
//!    }
//!    ```
//!
//!
//! ## Update install mode on Windows
//!
//! You can specify which install mode to use on Windows using [`WindowsConfig::install_mode`] which can be one of:
//!
//! - [`"Passive"`](WindowsUpdateInstallMode::Passive): There will be a small window with a progress bar. The update will be installed without requiring any user interaction. Generally recommended and the default mode.
//! - [`"BasicUi"`](WindowsUpdateInstallMode::BasicUi): There will be a basic user interface shown which requires user interaction to finish the installation.
//! - [`"Quiet"`](WindowsUpdateInstallMode::Quiet): There will be no progress feedback to the user. With this mode the installer cannot request admin privileges by itself so it only works in user-wide installations or when your app itself already runs with admin privileges. Generally not recommended.

#![deny(missing_docs)]

use base64::Engine;
use cargo_packager_utils::current_exe::current_exe;
use http::{
    header::{ACCEPT, USER_AGENT},
    HeaderName,
};
use minisign_verify::{PublicKey, Signature};
use percent_encoding::{AsciiSet, CONTROLS};
use reqwest::{
    blocking::Client,
    header::{HeaderMap, HeaderValue},
    StatusCode,
};
use semver::Version;
use serde::{Deserialize, Serialize};
use std::{
    collections::HashMap,
    io::{Cursor, Read},
    path::{Path, PathBuf},
    time::Duration,
};
use time::OffsetDateTime;
use url::Url;

mod custom_serialization;
mod error;

pub use crate::error::*;
pub use http;
pub use reqwest;
pub use semver;
pub use url;

/// Windows FILETIME 的原始布局，用于读取当前进程的 UTC 创建时刻。
#[cfg(windows)]
#[repr(C)]
struct FileTime {
    low_date_time: u32,
    high_date_time: u32,
}

#[cfg(windows)]
#[link(name = "kernel32")]
#[allow(non_snake_case)]
extern "system" {
    fn GetCurrentProcess() -> *mut core::ffi::c_void;
    fn GetProcessTimes(
        h_process: *mut core::ffi::c_void,
        lp_creation_time: *mut FileTime,
        lp_exit_time: *mut FileTime,
        lp_kernel_time: *mut FileTime,
        lp_user_time: *mut FileTime,
    ) -> i32;
}

/// 返回 PID 和进程创建时间的 UTC FILETIME，避免 PID 被回收后误等到另一个进程。
///
/// 单独 PID 不能唯一标识进程；创建时间与 PID 同时匹配时，PowerShell 才能确认等待的是
/// 启动安装器前的同一个 Kerminal 进程，而不是后续重用该 PID 的无关进程。
#[cfg(windows)]
fn current_process_identity() -> Option<(u32, u64)> {
    let mut creation_time = FileTime {
        low_date_time: 0,
        high_date_time: 0,
    };
    let mut exit_time = FileTime {
        low_date_time: 0,
        high_date_time: 0,
    };
    let mut kernel_time = FileTime {
        low_date_time: 0,
        high_date_time: 0,
    };
    let mut user_time = FileTime {
        low_date_time: 0,
        high_date_time: 0,
    };

    // SAFETY: 伪句柄来自当前进程，四个输出指针均指向可写的栈上 FILETIME。
    let succeeded = unsafe {
        GetProcessTimes(
            GetCurrentProcess(),
            &mut creation_time,
            &mut exit_time,
            &mut kernel_time,
            &mut user_time,
        )
    };
    if succeeded == 0 {
        return None;
    }

    let creation_filetime =
        (u64::from(creation_time.high_date_time) << 32) | u64::from(creation_time.low_date_time);
    Some((std::process::id(), creation_filetime))
}

/// 将动态文本编码为 PowerShell 单引号字面量，避免路径或参数改变命令结构。
///
/// Windows 路径原生是 UTF-16；逐段保留 UTF-16 单元，避免 `to_string_lossy` 破坏无法往返为 UTF-8 的路径。
// @author kongweiguang
#[cfg(windows)]
fn powershell_single_quoted(value: &std::ffi::OsStr) -> std::ffi::OsString {
    use std::os::windows::ffi::{OsStrExt, OsStringExt};

    let mut literal = std::ffi::OsString::from("'");
    let mut chunk = Vec::new();
    for code_unit in value.encode_wide() {
        if code_unit == u16::from(b'\'') {
            if !chunk.is_empty() {
                literal.push(std::ffi::OsString::from_wide(&chunk));
                chunk.clear();
            }
            literal.push("''");
        } else {
            chunk.push(code_unit);
        }
    }
    if !chunk.is_empty() {
        literal.push(std::ffi::OsString::from_wide(&chunk));
    }
    literal.push("'");
    literal
}

/// 将一个 NSIS 参数编码为 Windows CreateProcess 命令行中的独立参数。
///
/// Start-Process 会把 ArgumentList 数组重新拼成一条命令行，因此这里先按 Windows 引号规则保护空格、引号和尾部反斜杠。
// @author kongweiguang
#[cfg(windows)]
fn windows_process_argument(argument: &str) -> String {
    if !argument.is_empty()
        && !argument
            .chars()
            .any(|character| character.is_whitespace() || character == '"')
    {
        return argument.to_owned();
    }

    let mut encoded = String::with_capacity(argument.len() + 2);
    let mut backslashes = 0usize;
    encoded.push('"');
    for character in argument.chars() {
        if character == '\\' {
            backslashes += 1;
            continue;
        }

        if character == '"' {
            for _ in 0..(backslashes * 2 + 1) {
                encoded.push('\\');
            }
            encoded.push('"');
        } else {
            for _ in 0..backslashes {
                encoded.push('\\');
            }
            encoded.push(character);
        }
        backslashes = 0;
    }

    for _ in 0..(backslashes * 2) {
        encoded.push('\\');
    }
    encoded.push('"');
    encoded
}

/// 判断参数是否使用 NSIS 规定的安装目录开关，该开关必须保留原样并位于末尾。
// @author kongweiguang
#[cfg(windows)]
fn is_nsis_install_directory_argument(argument: &str) -> bool {
    argument
        .get(..3)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("/D="))
}

/// 将路径和每个 NSIS 参数分别编码为安全的 PowerShell 字面量。
///
/// 无父进程身份时保留原有命令形式；需要等待时由下方扩展 helper 添加前置逻辑。
// @author kongweiguang
#[cfg(windows)]
fn nsis_start_process_script(
    executable: &std::ffi::OsStr,
    installer_args: &[&str],
) -> crate::Result<std::ffi::OsString> {
    nsis_start_process_script_with_parent_wait(executable, installer_args, None, 0)
}

/// 构造 NSIS 启动脚本，可选地先等待指定 PID 且创建时间匹配的父进程退出。
///
/// 等待循环仅使用 PowerShell 5.1 支持的单行语句：进程消失、身份不匹配或读取时间失败时
/// 停止等待，超时返回 1，避免安装器与仍在退出的应用争抢同一个安装目录。
// @author kongweiguang
#[cfg(windows)]
fn nsis_start_process_script_with_parent_wait(
    executable: &std::ffi::OsStr,
    installer_args: &[&str],
    parent_identity: Option<(u32, u64)>,
    wait_timeout_secs: u64,
) -> crate::Result<std::ffi::OsString> {
    let directory_arg_count = installer_args
        .iter()
        .filter(|argument| is_nsis_install_directory_argument(argument))
        .count();
    let directory_arg_index = installer_args
        .iter()
        .position(|argument| is_nsis_install_directory_argument(argument));
    if directory_arg_count > 1
        || directory_arg_index.is_some_and(|index| {
            index + 1 != installer_args.len() || installer_args[index][3..].contains('"')
        })
    {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "NSIS /D= must be the final installer argument and contain no double quote",
        )
        .into());
    }

    let mut script = std::ffi::OsString::new();
    if let Some((pid, expected_filetime)) = parent_identity {
        script.push("$kerminalDeadline = [DateTime]::UtcNow.AddSeconds(");
        script.push(wait_timeout_secs.to_string());
        script.push("); while ($true) { $kerminalParent = Get-Process -Id ");
        script.push(pid.to_string());
        script.push(" -ErrorAction SilentlyContinue; if ($null -eq $kerminalParent) { break }; try { if ($kerminalParent.StartTime.ToFileTimeUtc() -ne ");
        script.push(expected_filetime.to_string());
        script.push(") { break } } catch { break }; if ([DateTime]::UtcNow -ge $kerminalDeadline) { exit 1 }; Start-Sleep -Milliseconds 100 }; Start-Sleep -Milliseconds 200; ");
    }
    script.push("Start-Process -FilePath ");
    script.push(powershell_single_quoted(executable));
    if !installer_args.is_empty() {
        script.push(" -ArgumentList @(");
        for (index, argument) in installer_args.iter().enumerate() {
            if index > 0 {
                script.push(", ");
            }
            let native_argument = if is_nsis_install_directory_argument(argument) {
                (*argument).to_owned()
            } else {
                windows_process_argument(argument)
            };
            script.push(powershell_single_quoted(std::ffi::OsStr::new(
                &native_argument,
            )));
        }
        script.push(")");
    }

    Ok(script)
}
/// Install modes for the Windows update.
#[derive(Debug, PartialEq, Eq, Clone, Default, Deserialize, Serialize)]
pub enum WindowsUpdateInstallMode {
    /// Specifies there's a basic UI during the installation process, including a final dialog box at the end.
    BasicUi,
    /// The quiet mode means there's no user interaction required.
    /// Requires admin privileges if the installer does.
    Quiet,
    /// Specifies unattended mode, which means the installation only shows a progress bar.
    #[default]
    Passive,
}

impl WindowsUpdateInstallMode {
    /// Returns the associated `msiexec.exe` arguments.
    pub fn msiexec_args(&self) -> &'static [&'static str] {
        match self {
            Self::BasicUi => &["/qb+"],
            Self::Quiet => &["/quiet"],
            Self::Passive => &["/passive"],
        }
    }

    /// Returns the associated nsis arguments.
    pub fn nsis_args(&self) -> &'static [&'static str] {
        match self {
            Self::Passive => &["/P", "/R"],
            Self::Quiet => &["/S", "/R"],
            _ => &[],
        }
    }
}

/// The updater configuration for Windows.
#[derive(Debug, Default, PartialEq, Eq, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WindowsConfig {
    /// Additional arguments given to the NSIS or WiX installer.
    pub installer_args: Option<Vec<String>>,
    /// The installation mode for the update on Windows. Defaults to `passive`.
    pub install_mode: Option<WindowsUpdateInstallMode>,
}

/// Updater configuration.
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Config {
    /// The updater endpoints.
    ///
    /// Each endpoint optionally could have `{{arch}}`, `{{target}}` or `{{current_version}}`
    /// which will be detected and replaced with the appropriate value before making a request to the endpoint.
    ///
    /// - `{{current_version}}`: The version of the app that is requesting the update.
    /// - `{{target}}`: The operating system name (one of `linux`, `windows` or `macos`).
    /// - `{{arch}}`: The architecture of the machine (one of `x86_64`, `i686`, `aarch64` or `armv7`).
    pub endpoints: Vec<Url>,
    /// Signature public key.
    pub pubkey: String,
    /// The Windows configuration for the updater.
    pub windows: Option<WindowsConfig>,
}

/// Supported update format
#[derive(Debug, Serialize, Copy, Clone)]
pub enum UpdateFormat {
    /// The NSIS installer (.exe).
    Nsis,
    /// The Microsoft Software Installer (.msi) through WiX Toolset.
    Wix,
    /// The Linux AppImage package (.AppImage).
    AppImage,
    /// The macOS application bundle (.app).
    App,
}

impl std::fmt::Display for UpdateFormat {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{}",
            match self {
                UpdateFormat::Nsis => "nsis",
                UpdateFormat::Wix => "wix",
                UpdateFormat::AppImage => "appimage",
                UpdateFormat::App => "app",
            }
        )
    }
}

/// Information about a release
#[derive(Debug, Deserialize, Serialize, Clone)]
pub struct ReleaseManifestPlatform {
    /// Download URL for the platform
    pub url: Url,
    /// Signature for the platform
    pub signature: String,
    /// Update format
    pub format: UpdateFormat,
}

/// Information about a release data.
#[derive(Debug, Deserialize, Serialize, Clone)]
#[serde(untagged)]
pub enum RemoteReleaseData {
    /// Dynamic release data based on the platform the update has been requested from.
    Dynamic(ReleaseManifestPlatform),
    /// A map of release data for each platform, where the key is `<platform>-<arch>`.
    Static {
        /// A map of release data for each platform, where the key is `<platform>-<arch>`.
        platforms: HashMap<String, ReleaseManifestPlatform>,
    },
}

/// Information about a release returned by the remote update server.
///
/// This type can have one of two shapes: Server Format (Dynamic Format) and Static Format.
#[derive(Debug, Clone)]
pub struct RemoteRelease {
    /// Version to install.
    pub version: Version,
    /// Release notes.
    pub notes: Option<String>,
    /// Release date.
    pub pub_date: Option<OffsetDateTime>,
    /// Release data.
    pub data: RemoteReleaseData,
}

impl RemoteRelease {
    /// The release's download URL for the given target.
    pub fn download_url(&self, target: &str) -> Result<&Url> {
        match self.data {
            RemoteReleaseData::Dynamic(ref platform) => Ok(&platform.url),
            RemoteReleaseData::Static { ref platforms } => platforms
                .get(target)
                .map_or(Err(Error::TargetNotFound(target.to_string())), |p| {
                    Ok(&p.url)
                }),
        }
    }

    /// The release's signature for the given target.
    pub fn signature(&self, target: &str) -> Result<&String> {
        match self.data {
            RemoteReleaseData::Dynamic(ref platform) => Ok(&platform.signature),
            RemoteReleaseData::Static { ref platforms } => platforms
                .get(target)
                .map_or(Err(Error::TargetNotFound(target.to_string())), |platform| {
                    Ok(&platform.signature)
                }),
        }
    }

    /// The release's update format for the given target.
    pub fn format(&self, target: &str) -> Result<UpdateFormat> {
        match self.data {
            RemoteReleaseData::Dynamic(ref platform) => Ok(platform.format),
            RemoteReleaseData::Static { ref platforms } => platforms
                .get(target)
                .map_or(Err(Error::TargetNotFound(target.to_string())), |platform| {
                    Ok(platform.format)
                }),
        }
    }
}

/// An [`Updater`] builder.
pub struct UpdaterBuilder {
    current_version: Version,
    config: Config,
    version_comparator: Option<Box<dyn Fn(Version, RemoteRelease) -> bool + Send + Sync>>,
    executable_path: Option<PathBuf>,
    target: Option<String>,
    headers: HeaderMap,
    timeout: Option<Duration>,
}

impl UpdaterBuilder {
    /// Create a new updater builder request.
    pub fn new(current_version: Version, config: crate::Config) -> Self {
        Self {
            current_version,
            config,
            version_comparator: None,
            executable_path: None,
            target: None,
            headers: Default::default(),
            timeout: None,
        }
    }

    /// A custom function to compare whether a new version exists or not.
    pub fn version_comparator<F: Fn(Version, RemoteRelease) -> bool + Send + Sync + 'static>(
        mut self,
        f: F,
    ) -> Self {
        self.version_comparator = Some(Box::new(f));
        self
    }

    /// Specify a public key to use when checking if the update is valid.
    pub fn pub_key(mut self, pub_key: impl Into<String>) -> Self {
        self.config.pubkey = pub_key.into();
        self
    }

    /// Specify the target to request an update for.
    pub fn target(mut self, target: impl Into<String>) -> Self {
        self.target.replace(target.into());
        self
    }

    /// Specify the endpoints where an update will be requested from.
    pub fn endpoints(mut self, endpoints: Vec<Url>) -> Self {
        self.config.endpoints = endpoints;
        self
    }

    /// Specify the path to the current executable where the updater will try to update in the same directory.
    pub fn executable_path<P: AsRef<Path>>(mut self, p: P) -> Self {
        self.executable_path.replace(p.as_ref().into());
        self
    }

    /// Add a header to the updater request.
    pub fn header<K, V>(mut self, key: K, value: V) -> Result<Self>
    where
        HeaderName: TryFrom<K>,
        <HeaderName as TryFrom<K>>::Error: Into<http::Error>,
        HeaderValue: TryFrom<V>,
        <HeaderValue as TryFrom<V>>::Error: Into<http::Error>,
    {
        let key: std::result::Result<HeaderName, http::Error> = key.try_into().map_err(Into::into);
        let value: std::result::Result<HeaderValue, http::Error> =
            value.try_into().map_err(Into::into);
        self.headers.insert(key?, value?);

        Ok(self)
    }

    /// Specify a timeout for the updater request.
    pub fn timeout(mut self, timeout: Duration) -> Self {
        self.timeout = Some(timeout);
        self
    }

    /// Specify custom installer args on Windows.
    pub fn installer_args<I, S>(mut self, args: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        if self.config.windows.is_none() {
            self.config.windows.replace(Default::default());
        }
        self.config
            .windows
            .as_mut()
            .unwrap()
            .installer_args
            .replace(args.into_iter().map(Into::into).collect());
        self
    }

    /// Build the updater.
    pub fn build(self) -> Result<Updater> {
        if self.config.endpoints.is_empty() {
            return Err(Error::EmptyEndpoints);
        };

        let arch = get_updater_arch().ok_or(Error::UnsupportedArch)?;
        let (target, json_target) = if let Some(target) = self.target {
            (target.clone(), target)
        } else {
            let target = get_updater_target().ok_or(Error::UnsupportedOs)?;
            (target.to_string(), format!("{target}-{arch}"))
        };

        let executable_path = match self.executable_path {
            Some(p) => p,
            #[cfg(not(any(windows, target_os = "macos")))]
            None => {
                if let Some(appimage) = std::env::var_os("APPIMAGE").map(PathBuf::from) {
                    appimage
                } else {
                    current_exe()?
                }
            }
            #[cfg(any(windows, target_os = "macos"))]
            _ => current_exe()?,
        };

        // Get the extract_path from the provided executable_path
        #[cfg(any(windows, target_os = "macos"))]
        let extract_path = extract_path_from_executable(&executable_path)?;
        #[cfg(not(any(windows, target_os = "macos")))]
        let extract_path = executable_path;

        Ok(Updater {
            config: self.config,
            current_version: self.current_version,
            version_comparator: self.version_comparator,
            timeout: self.timeout,
            arch,
            target,
            json_target,
            headers: self.headers,
            extract_path,
        })
    }
}

/// A type that can check for updates and created by [`UpdaterBuilder`].
pub struct Updater {
    config: Config,
    current_version: Version,
    version_comparator: Option<Box<dyn Fn(Version, RemoteRelease) -> bool + Send + Sync>>,
    timeout: Option<Duration>,
    arch: &'static str,
    // The `{{target}}` variable we replace in the endpoint
    target: String,
    // The value we search if the updater server returns a JSON with the `platforms` object
    json_target: String,
    headers: HeaderMap,
    extract_path: PathBuf,
}

impl Updater {
    /// Check for an update. Returns `None` if an update was not found, otherwise it will be `Some`.
    pub fn check(&self) -> Result<Option<Update>> {
        // we want JSON only
        let mut headers = self.headers.clone();
        if !headers.contains_key(ACCEPT) {
            headers.insert(ACCEPT, HeaderValue::from_str("application/json").unwrap());
        }

        // Set SSL certs for linux if they aren't available.
        #[cfg(target_os = "linux")]
        {
            if std::env::var_os("SSL_CERT_FILE").is_none() {
                std::env::set_var("SSL_CERT_FILE", "/etc/ssl/certs/ca-certificates.crt");
            }
            if std::env::var_os("SSL_CERT_DIR").is_none() {
                std::env::set_var("SSL_CERT_DIR", "/etc/ssl/certs");
            }
        }

        let mut remote_release: Option<RemoteRelease> = None;
        let mut last_error: Option<Error> = None;

        let version = self.current_version.to_string();
        let version = version.as_bytes();
        const CONTROLS_ADD: &AsciiSet = &CONTROLS.add(b'+');
        let encoded_version = percent_encoding::percent_encode(version, CONTROLS_ADD);
        let encoded_version = encoded_version.to_string();

        for url in &self.config.endpoints {
            // replace {{current_version}}, {{target}} and {{arch}} in the provided URL
            // this is useful if we need to query example
            // https://releases.myapp.com/update/{{target}}/{{arch}}/{{current_version}}
            // will be translated into ->
            // https://releases.myapp.com/update/macos/aarch64/1.0.0
            // The main objective is if the update URL is defined via the Cargo.toml
            // the URL will be generated dynamically
            let url: Url = url
                .to_string()
                // url::Url automatically url-encodes the path components
                .replace("%7B%7Bcurrent_version%7D%7D", &encoded_version)
                .replace("%7B%7Btarget%7D%7D", &self.target)
                .replace("%7B%7Barch%7D%7D", self.arch)
                // but not query parameters
                .replace("{{current_version}}", &encoded_version)
                .replace("{{target}}", &self.target)
                .replace("{{arch}}", self.arch)
                .parse()?;

            log::debug!("checking for updates {url}");

            let mut request = Client::new().get(url).headers(headers.clone());
            if let Some(timeout) = self.timeout {
                request = request.timeout(timeout);
            }
            let response = request.send();

            match response {
                Ok(res) => {
                    if res.status().is_success() {
                        // no updates found!
                        if StatusCode::NO_CONTENT == res.status() {
                            log::debug!("update endpoint returned 204 No Content");
                            return Ok(None);
                        };

                        let update_response: serde_json::Value = res.json()?;
                        log::debug!("update response: {update_response:?}");

                        match serde_json::from_value::<RemoteRelease>(update_response)
                            .map_err(Into::into)
                        {
                            Ok(release) => {
                                log::debug!("parsed release response {release:?}");
                                last_error = None;
                                remote_release = Some(release);
                                // we found a relase, break the loop
                                break;
                            }
                            Err(err) => {
                                log::error!("failed to deserialize update response: {err}");
                                last_error = Some(err)
                            }
                        }
                    } else {
                        log::error!(
                            "update endpoint did not respond with a successful status code"
                        );
                    }
                }
                Err(err) => {
                    log::error!("failed to check for updates: {err}");
                    last_error = Some(err.into());
                }
            }
        }

        // Last error is cleaned on success.
        // Shouldn't be triggered if we had a successfull call
        if let Some(error) = last_error {
            return Err(error);
        }

        // Extracted remote metadata
        let release = remote_release.ok_or(Error::ReleaseNotFound)?;

        let should_update = match self.version_comparator.as_ref() {
            Some(comparator) => comparator(self.current_version.clone(), release.clone()),
            None => release.version > self.current_version,
        };

        let update = if should_update {
            Some(Update {
                current_version: self.current_version.to_string(),
                config: self.config.clone(),
                target: self.target.clone(),
                extract_path: self.extract_path.clone(),
                version: release.version.to_string(),
                date: release.pub_date,
                download_url: release.download_url(&self.json_target)?.to_owned(),
                body: release.notes.clone(),
                signature: release.signature(&self.json_target)?.to_owned(),
                timeout: self.timeout,
                headers: self.headers.clone(),
                format: release.format(&self.json_target)?,
            })
        } else {
            None
        };

        Ok(update)
    }
}

/// Information about an update and associted methods to perform the update.
#[derive(Debug, Clone)]
pub struct Update {
    /// Config used to check for this update.
    pub config: Config,
    /// Update description
    pub body: Option<String>,
    /// Version used to check for update
    pub current_version: String,
    /// Version announced
    pub version: String,
    /// Update publish date
    pub date: Option<OffsetDateTime>,
    /// Target
    pub target: String,
    /// Extract path
    pub extract_path: PathBuf,
    /// Download URL announced
    pub download_url: Url,
    /// Signature announced
    pub signature: String,
    /// Request timeout
    pub timeout: Option<Duration>,
    /// Request headers
    pub headers: HeaderMap,
    /// Update format
    pub format: UpdateFormat,
}

/// 在目标父目录内暂存并替换 AppImage，避免跨文件系统重命名和直接截断当前文件。
///
/// 新文件先完成写入、同步及权限设置，再与原文件交换位置；第二次重命名失败时尝试恢复
/// 备份。若恢复本身也失败，保留暂存目录中的唯一备份供人工恢复，而不是在 drop 时删除。
// @author kongweiguang
#[cfg(any(unix, test))]
fn replace_appimage_atomically(extract_path: &Path, bytes: &[u8]) -> Result<()> {
    replace_appimage_atomically_with(extract_path, bytes, |source, destination| {
        std::fs::rename(source, destination)
    })
}

/// 把重命名操作收敛到可注入边界，以便跨平台测试失败回滚而不依赖目标操作系统权限。
#[cfg(any(unix, test))]
fn replace_appimage_atomically_with<F>(extract_path: &Path, bytes: &[u8], rename: F) -> Result<()>
where
    F: Fn(&Path, &Path) -> std::io::Result<()>,
{
    use std::io::Write;

    let parent = extract_path
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .ok_or(Error::FailedToDetermineExtractPath)?;
    let metadata = std::fs::metadata(extract_path)?;
    let mut staging_dir = tempfile::Builder::new()
        .prefix(".kerminal-update-")
        .tempdir_in(parent)?;

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;

        let mut permissions = staging_dir.path().metadata()?.permissions();
        permissions.set_mode(0o700);
        std::fs::set_permissions(staging_dir.path(), permissions)?;
    }

    let staged_path = staging_dir.path().join("new.AppImage");
    let mut staged_file = std::fs::File::create(&staged_path)?;
    staged_file.write_all(bytes)?;
    staged_file.sync_all()?;

    #[cfg(unix)]
    let permissions = {
        use std::os::unix::fs::PermissionsExt;

        let mut permissions = metadata.permissions();
        let mode = permissions.mode();
        permissions.set_mode((mode & 0o7777) | 0o100);
        permissions
    };
    #[cfg(not(unix))]
    let permissions = metadata.permissions();
    staged_file.set_permissions(permissions)?;
    staged_file.sync_all()?;
    drop(staged_file);

    let backup_path = staging_dir.path().join("old.AppImage");
    rename(extract_path, &backup_path)?;

    if let Err(error) = rename(&staged_path, extract_path) {
        if let Err(restore_error) = rename(&backup_path, extract_path) {
            log::error!(
                "failed to restore AppImage backup {} after replacement error {}; restore error: {}",
                backup_path.display(),
                error,
                restore_error
            );
            // 恢复失败时不能让 TempDir 删除唯一备份，保留整个暂存目录供人工恢复。
            staging_dir.disable_cleanup(true);
        }
        return Err(error.into());
    }

    // 目录同步仅尽力而为；部分 Unix 文件系统对目录 sync_all 返回 EINVAL 或不支持。
    #[cfg(unix)]
    let _ = std::fs::File::open(parent).and_then(|directory| directory.sync_all());

    Ok(())
}

impl Update {
    /// Downloads the updater package, verifies it then return it as bytes.
    ///
    /// Use [`Update::install`] to install it
    pub fn download(&self) -> Result<Vec<u8>> {
        self.download_extended_inner(
            None::<Box<dyn Fn(usize, Option<u64>)>>,
            None::<Box<dyn FnOnce()>>,
        )
    }

    /// Downloads the updater package, verifies it then return it as bytes.
    ///
    /// Takes two callbacks, the first will be excuted when receiveing each chunk
    /// while the second will be called only once when the download finishes.
    ///
    /// Use [`Update::install`] to install it
    pub fn download_extended<C: Fn(usize, Option<u64>), D: FnOnce()>(
        &self,
        on_chunk: C,
        on_download_finish: D,
    ) -> Result<Vec<u8>> {
        self.download_extended_inner(Some(on_chunk), Some(on_download_finish))
    }

    fn download_extended_inner<C: Fn(usize, Option<u64>), D: FnOnce()>(
        &self,
        on_chunk: Option<C>,
        on_download_finish: Option<D>,
    ) -> Result<Vec<u8>> {
        // set our headers
        let mut headers = self.headers.clone();
        if !headers.contains_key(ACCEPT) {
            headers.insert(
                ACCEPT,
                HeaderValue::from_str("application/octet-stream").unwrap(),
            );
        }
        if !headers.contains_key(USER_AGENT) {
            headers.insert(
                USER_AGENT,
                HeaderValue::from_str("cargo-packager-updater").unwrap(),
            );
        }

        let mut request = Client::new()
            .get(self.download_url.clone())
            .headers(headers);
        if let Some(timeout) = self.timeout {
            request = request.timeout(timeout);
        }

        struct DownloadProgress<R, C: Fn(usize, Option<u64>)> {
            content_length: Option<u64>,
            inner: R,
            on_chunk: Option<C>,
        }

        impl<R: Read, C: Fn(usize, Option<u64>)> Read for DownloadProgress<R, C> {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                self.inner.read(buf).inspect(|&n| {
                    if let Some(on_chunk) = &self.on_chunk {
                        (on_chunk)(n, self.content_length);
                    }
                })
            }
        }

        let response = request.send()?;

        if !response.status().is_success() {
            return Err(Error::Network(format!(
                "Download request failed with status: {}",
                response.status()
            )));
        }

        let mut source = DownloadProgress {
            content_length: response
                .headers()
                .get("Content-Length")
                .and_then(|value| value.to_str().ok())
                .and_then(|value| value.parse().ok()),
            inner: response,
            on_chunk,
        };

        let mut buffer = Vec::new();

        let _ = std::io::copy(&mut source, &mut buffer)?;
        if let Some(on_download_finish) = on_download_finish {
            on_download_finish();
        }

        let mut update_buffer = Cursor::new(&buffer);

        verify_signature(&mut update_buffer, &self.signature, &self.config.pubkey)?;

        Ok(buffer)
    }

    /// Installs the updater package downloaded by [`Update::download`]
    pub fn install(&self, bytes: Vec<u8>) -> Result<()> {
        self.install_inner(bytes)
    }

    /// Downloads and installs the updater package
    pub fn download_and_install(&self) -> Result<()> {
        let bytes = self.download()?;
        self.install(bytes)
    }

    /// Downloads and installs the updater package
    ///
    /// Takes two callbacks, the first will be excuted when receiveing each chunk
    /// while the second will be called only once when the download finishes.
    pub fn download_and_install_extended<C: Fn(usize, Option<u64>), D: FnOnce()>(
        &self,
        on_chunk: C,
        on_download_finish: D,
    ) -> Result<()> {
        let bytes = self.download_extended(on_chunk, on_download_finish)?;
        self.install(bytes)
    }

    // Windows
    //
    // ### Expected installers:
    // │── [AppName]_[version]_x64.msi           # Application MSI
    // │── [AppName]_[version]_x64-setup.exe           # NSIS installer
    // └── ...
    /// 保留 SDK 安装器流程，同时向 PowerShell 传入完整、可正确解析的命令字符串。
    ///
    /// 分散传入命令令牌会被 `powershell.exe` 当作启动参数处理并自然退出，因此这里仅调整启动适配，不改安装器和验签路径。
    /// NSIS 先等待父进程身份退出；安装器启动后返回 `Ok(())`，由调用方在主线程完成退出，避免 worker 线程直接终止进程。
    #[cfg(windows)]
    fn install_inner(&self, bytes: Vec<u8>) -> Result<()> {
        use std::{io::Write, os::windows::process::CommandExt, process::Command};

        let extension = match self.format {
            UpdateFormat::Nsis => ".exe",
            UpdateFormat::Wix => ".msi",
            _ => return Err(crate::Error::UnsupportedUpdateFormat),
        };

        let mut temp_file = tempfile::Builder::new().suffix(extension).tempfile()?;
        temp_file.write_all(&bytes)?;
        let (f, path) = temp_file.keep()?;
        drop(f);

        let system_root = std::env::var("SYSTEMROOT");
        let powershell_path = system_root.as_ref().map_or_else(
            |_| "powershell.exe".to_string(),
            |p| format!("{p}\\System32\\WindowsPowerShell\\v1.0\\powershell.exe"),
        );

        const CREATE_NO_WINDOW: u32 = 0x08000000;

        // we support 2 type of files exe & msi for now
        // If it's an `exe` we expect an installer not a runtime.
        match self.format {
            UpdateFormat::Nsis => {
                let installer_args = self
                    .config
                    .windows
                    .as_ref()
                    .and_then(|w| w.installer_args.clone())
                    .unwrap_or_default();
                let installer_args = [
                    self.config
                        .windows
                        .as_ref()
                        .and_then(|w| w.install_mode.clone())
                        .unwrap_or_default()
                        .nsis_args(),
                    installer_args
                        .iter()
                        .map(AsRef::as_ref)
                        .collect::<Vec<_>>()
                        .as_slice(),
                ]
                .concat();

                // Run the installer
                let mut cmd = Command::new(powershell_path);
                cmd.creation_flags(CREATE_NO_WINDOW)
                    .args(["-NoProfile", "-WindowStyle", "Hidden", "-Command"])
                    .arg(nsis_start_process_script_with_parent_wait(
                        path.as_os_str(),
                        &installer_args,
                        current_process_identity(),
                        15,
                    )?);
                cmd.spawn()?;
                Ok(())
            }
            UpdateFormat::Wix => {
                {
                    // we need to wrap the current exe path in quotes for Start-Process
                    let mut current_exe_arg = std::ffi::OsString::new();
                    current_exe_arg.push("\"");
                    current_exe_arg.push(current_exe()?);
                    current_exe_arg.push("\"");

                    let mut mis_path = std::ffi::OsString::new();
                    mis_path.push("\"\"\"");
                    mis_path.push(&path);
                    mis_path.push("\"\"\"");

                    let installer_args = self
                        .config
                        .windows
                        .as_ref()
                        .and_then(|w| w.installer_args.clone())
                        .unwrap_or_default();
                    let installer_args = [
                        self.config
                            .windows
                            .as_ref()
                            .and_then(|w| w.install_mode.clone())
                            .unwrap_or_default()
                            .msiexec_args(),
                        installer_args
                            .iter()
                            .map(AsRef::as_ref)
                            .collect::<Vec<_>>()
                            .as_slice(),
                    ]
                    .concat();

                    // run the installer and relaunch the application
                    let powershell_install_res = Command::new(powershell_path)
                        .creation_flags(CREATE_NO_WINDOW)
                        .args(["-NoProfile", "-WindowStyle", "Hidden"])
                        .args([
                            "Start-Process",
                            "-Wait",
                            "-FilePath",
                            "$env:SYSTEMROOT\\System32\\msiexec.exe",
                            "-ArgumentList",
                        ])
                        .arg("/i,")
                        .arg(&mis_path)
                        .arg(format!(", {}, /promptrestart;", installer_args.join(", ")))
                        .arg("Start-Process")
                        .arg(current_exe_arg)
                        .spawn();
                    if powershell_install_res.is_err() {
                        // fallback to running msiexec directly - relaunch won't be available
                        // we use this here in case powershell fails in an older machine somehow
                        let msiexec_path = system_root.as_ref().map_or_else(
                            |_| "msiexec.exe".to_string(),
                            |p| format!("{p}\\System32\\msiexec.exe"),
                        );
                        // 回退同样必须报告启动失败，不能在返回 Ok(()) 前吞掉错误。
                        Command::new(msiexec_path)
                            .arg("/i")
                            .arg(mis_path)
                            .args(installer_args)
                            .arg("/promptrestart")
                            .spawn()?;
                    }

                    Ok(())
                }
            }
            _ => unreachable!(),
        }
    }

    // Linux (AppImage)
    //
    // ### Expected structure:
    // ├── [AppName]_[version]_amd64.AppImage.tar.gz    # GZ generated by cargo-packager
    // │   └──[AppName]_[version]_amd64.AppImage        # Application AppImage
    // └── ...
    /// AppImage 的暂存目录固定建于目标父目录，写入失败或父目录不可写时原文件保持不动。
    #[cfg(any(
        target_os = "linux",
        target_os = "dragonfly",
        target_os = "freebsd",
        target_os = "netbsd",
        target_os = "openbsd"
    ))]
    fn install_inner(&self, bytes: Vec<u8>) -> Result<()> {
        match self.format {
            UpdateFormat::AppImage => {}
            _ => return Err(crate::Error::UnsupportedUpdateFormat),
        };

        replace_appimage_atomically(&self.extract_path, &bytes)
    }

    // MacOS
    //
    // ### Expected structure:
    // ├── [AppName]_[version]_x64.app.tar.gz       # GZ generated by cargo-packager
    // │   └──[AppName].app                         # Main application
    // │      └── Contents                          # Application contents...
    // │          └── ...
    // └── ...
    /// macOS 优先在目标父目录暂存；普通替换失败会恢复原 app，提权替换使用同目录备份。
    // @author kongweiguang
    #[cfg(target_os = "macos")]
    fn install_inner(&self, bytes: Vec<u8>) -> Result<()> {
        use flate2::read::GzDecoder;

        let parent = self
            .extract_path
            .parent()
            .filter(|path| !path.as_os_str().is_empty())
            .ok_or(Error::FailedToDetermineExtractPath)?;
        let cursor = Cursor::new(bytes);
        let mut extracted_files: Vec<PathBuf> = Vec::new();

        // 父目录不可写时才退回系统临时目录，后续提权分支另行使用目标同目录备份。
        let mut tmp_backup_dir = macos_staging_dir(parent, "packager_current_app")?;
        let tmp_extract_dir = macos_staging_dir(parent, "packager_updated_app")?;

        let decoder = GzDecoder::new(cursor);
        let mut archive = tar::Archive::new(decoder);

        // Extract files to temporary directory
        for entry in archive.entries()? {
            let mut entry = entry?;
            let collected_path: PathBuf = entry.path()?.iter().skip(1).collect();
            let extraction_path = tmp_extract_dir.path().join(&collected_path);

            // Ensure parent directories exist
            if let Some(parent) = extraction_path.parent() {
                std::fs::create_dir_all(parent)?;
            }

            if let Err(err) = entry.unpack(&extraction_path) {
                return Err(err.into());
            }
            extracted_files.push(extraction_path);
        }

        // 先尝试把当前 app 移入备份目录；权限不足时保留原位置并进入提权分支。
        let backup_app = tmp_backup_dir.path().join("current_app");
        let need_authorization = match std::fs::rename(&self.extract_path, &backup_app) {
            Ok(()) => false,
            Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => true,
            Err(error) => return Err(error.into()),
        };

        if need_authorization {
            log::debug!("app installation needs admin privileges");
            let unique_suffix =
                match std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH) {
                    Ok(duration) => duration.as_nanos(),
                    Err(_) => 0,
                };
            let backup_path =
                macos_elevated_backup_path(&self.extract_path, &unique_suffix.to_string())?;

            // 三个路径均通过独立 argv 传递；失败时保留同目录备份，不删除无法确认的恢复材料。
            match macos_elevated_install_command(
                &self.extract_path,
                tmp_extract_dir.path(),
                &backup_path,
            )
            .status()
            {
                Ok(status) if status.success() => {}
                Ok(status) => {
                    log::error!(
                        "failed to install update using AppleScript with status {status}; backup: {}",
                        backup_path.display()
                    );
                    return Err(Error::Io(std::io::Error::new(
                        std::io::ErrorKind::PermissionDenied,
                        "Failed to move the new app into place",
                    )));
                }
                Err(error) => {
                    log::error!(
                        "failed to run AppleScript installer: {error}; backup: {}",
                        backup_path.display()
                    );
                    return Err(error.into());
                }
            }
        } else if let Err(error) = std::fs::rename(tmp_extract_dir.path(), &self.extract_path) {
            // 目标已移到 backup_app，不能在此处删除 extract_path；失败时必须移回原 app。
            if let Err(restore_error) = std::fs::rename(&backup_app, &self.extract_path) {
                log::error!(
                    "failed to restore macOS app backup {} after replacement error {}; restore error: {}",
                    backup_app.display(),
                    error,
                    restore_error
                );
                // 恢复失败时保留备份目录，避免 TempDir drop 删除唯一可恢复副本。
                tmp_backup_dir.disable_cleanup(true);
            }
            return Err(error.into());
        }

        let _ = std::process::Command::new("touch")
            .arg(&self.extract_path)
            .status();

        Ok(())
    }
}

/// 优先在 app 的父目录创建暂存目录，只有权限不足时才退回系统临时目录。
#[cfg(any(target_os = "macos", test))]
fn macos_staging_dir(parent: &Path, prefix: &str) -> Result<tempfile::TempDir> {
    match tempfile::Builder::new().prefix(prefix).tempdir_in(parent) {
        Ok(directory) => Ok(directory),
        Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => {
            Ok(tempfile::Builder::new().prefix(prefix).tempdir()?)
        }
        Err(error) => Err(error.into()),
    }
}

/// 构造目标同目录的唯一提权备份路径，脚本会拒绝覆盖已经存在的路径。
#[cfg(any(target_os = "macos", test))]
fn macos_elevated_backup_path(source: &Path, unique_suffix: &str) -> Result<PathBuf> {
    let parent = source
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .ok_or(Error::FailedToDetermineExtractPath)?;
    Ok(parent.join(format!(
        ".kerminal-backup-{}-{unique_suffix}.app",
        std::process::id()
    )))
}

// 固定脚本从 argv 读取三个路径，并在进入 shell 前通过 AppleScript `quoted form of` 引用。
#[cfg(any(target_os = "macos", test))]
const MACOS_ELEVATED_INSTALL_SCRIPT: &str = r#"on run argv
    set quotedSource to quoted form of (item 1 of argv)
    set quotedStaged to quoted form of (item 2 of argv)
    set quotedBackup to quoted form of (item 3 of argv)
    set installCommand to "[ ! -e " & quotedBackup & " ] && mv -f " & quotedSource & " " & quotedBackup & " && (mv -f " & quotedStaged & " " & quotedSource & " || { mv -f " & quotedBackup & " " & quotedSource & "; exit 1; }) && rm -rf " & quotedBackup
    do shell script installCommand with administrator privileges
end run"#;

/// 构造固定 AppleScript 命令，source、staged、backup 全部留在独立 argv 中。
///
/// 脚本先确认备份路径不存在，再移动原 app；新 app 移动失败时恢复备份，成功后才清理备份。
/// 引号、换行和 shell 元字符不会进入脚本文本，也不会改变参数边界。
// @author kongweiguang
#[cfg(any(target_os = "macos", test))]
fn macos_elevated_install_command(
    source: &Path,
    staged: &Path,
    backup: &Path,
) -> std::process::Command {
    let mut command = std::process::Command::new("osascript");
    command
        .arg("-e")
        .arg(MACOS_ELEVATED_INSTALL_SCRIPT)
        .arg("--")
        .arg(source)
        .arg(staged)
        .arg(backup);
    command
}

/// Check for an update using the provided
pub fn check_update(current_version: Version, config: crate::Config) -> Result<Option<Update>> {
    UpdaterBuilder::new(current_version, config)
        .build()?
        .check()
}

/// Get the updater target for the current platform.
#[doc(hidden)]
pub fn target() -> Option<String> {
    if let (Some(target), Some(arch)) = (get_updater_target(), get_updater_arch()) {
        Some(format!("{target}-{arch}"))
    } else {
        None
    }
}

pub(crate) fn get_updater_target() -> Option<&'static str> {
    if cfg!(target_os = "linux") {
        Some("linux")
    } else if cfg!(target_os = "macos") {
        Some("macos")
    } else if cfg!(target_os = "windows") {
        Some("windows")
    } else {
        None
    }
}

pub(crate) fn get_updater_arch() -> Option<&'static str> {
    if cfg!(target_arch = "x86") {
        Some("i686")
    } else if cfg!(target_arch = "x86_64") {
        Some("x86_64")
    } else if cfg!(target_arch = "arm") {
        Some("armv7")
    } else if cfg!(target_arch = "aarch64") {
        Some("aarch64")
    } else if cfg!(target_arch = "riscv64") {
        Some("riscv64")
    } else {
        None
    }
}

#[cfg(any(windows, target_os = "macos"))]
fn extract_path_from_executable(executable_path: &Path) -> Result<PathBuf> {
    // Return the path of the current executable by default
    // Example C:\Program Files\My App\
    let extract_path = executable_path
        .parent()
        .map(PathBuf::from)
        .ok_or(Error::FailedToDetermineExtractPath)?;

    // MacOS example binary is in /Applications/TestApp.app/Contents/MacOS/myApp
    // We need to get /Applications/<app>.app
    // TODO(lemarier): Need a better way here
    // Maybe we could search for <*.app> to get the right path
    #[cfg(target_os = "macos")]
    if extract_path
        .display()
        .to_string()
        .contains("Contents/MacOS")
    {
        return extract_path
            .parent()
            .map(PathBuf::from)
            .ok_or(Error::FailedToDetermineExtractPath)?
            .parent()
            .map(PathBuf::from)
            .ok_or(Error::FailedToDetermineExtractPath);
    }

    Ok(extract_path)
}

// Validate signature
// need to be public because its been used
// by our tests in the bundler
//
// NOTE: The buffer position is not reset.
fn verify_signature<R>(
    archive_reader: &mut R,
    release_signature: &str,
    pub_key: &str,
) -> Result<bool>
where
    R: Read,
{
    // we need to convert the pub key
    let pub_key_decoded = base64_to_string(pub_key)?;
    let public_key = PublicKey::decode(&pub_key_decoded)?;
    let signature_base64_decoded = base64_to_string(release_signature)?;
    let signature = Signature::decode(&signature_base64_decoded)?;

    // read all bytes until EOF in the buffer
    let mut data = Vec::new();
    archive_reader.read_to_end(&mut data)?;

    // Validate signature or bail out
    public_key.verify(&data, &signature, true)?;
    Ok(true)
}

fn base64_to_string(base64_string: &str) -> Result<String> {
    let decoded_string = &base64::engine::general_purpose::STANDARD.decode(base64_string)?;
    let result = std::str::from_utf8(decoded_string)
        .map_err(|_| Error::SignatureUtf8(base64_string.into()))?
        .to_string();
    Ok(result)
}

#[cfg(all(test, windows))]
#[path = "../tests/support/windows_install_script_unit.rs"]
mod windows_install_script_unit;

#[cfg(test)]
#[path = "../tests/support/macos_install_script_unit.rs"]
mod macos_install_script_unit;
