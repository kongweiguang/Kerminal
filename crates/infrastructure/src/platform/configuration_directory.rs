//! Safe resolution of the fixed user configuration directory and its operating-system opener.
//!
//! @author kongweiguang

use std::{
    ffi::OsString,
    fs, io,
    path::{Path, PathBuf},
    process::Stdio,
};

use async_trait::async_trait;
use kerminal_application::{
    AppError, AppResult,
    configuration_directory::{ConfigurationDirectoryKind, ConfigurationDirectoryPort},
};
use tokio_util::sync::CancellationToken;

/// Holds only the data root already resolved by the desktop composition root; never accepts paths supplied by the UI.
#[derive(Clone, Debug)]
pub struct SystemConfigurationDirectoryOpener {
    config_root: PathBuf,
}

impl SystemConfigurationDirectoryOpener {
    /// Injects the fixed configuration root into the platform adapter so directory resolution does not depend on the current working directory or user environment variables.
    pub fn new(config_root: impl Into<PathBuf>) -> Self {
        Self {
            config_root: config_root.into(),
        }
    }
}

#[async_trait]
impl ConfigurationDirectoryPort for SystemConfigurationDirectoryOpener {
    /// Directory creation and canonicalization run on the blocking pool; the short-lived opener process is reaped by Tokio and cancellation is only honored before it starts.
    async fn request_open(
        &self,
        kind: ConfigurationDirectoryKind,
        cancellation: CancellationToken,
    ) -> AppResult<()> {
        if cancellation.is_cancelled() {
            return Err(AppError::cancelled("配置目录打开请求已取消"));
        }

        let config_root = self.config_root.clone();
        let resolution_cancellation = cancellation.clone();
        let directory = tokio::task::spawn_blocking(move || {
            if resolution_cancellation.is_cancelled() {
                return Err(AppError::cancelled("配置目录打开请求已取消"));
            }

            resolve_configuration_directory(&config_root, kind)
        })
        .await
        .map_err(|source| {
            AppError::infrastructure_with_source("配置目录打开任务意外终止", source)
        })??;
        if cancellation.is_cancelled() {
            return Err(AppError::cancelled("配置目录打开请求已取消"));
        }
        spawn_directory_opener(&directory).await
    }

    /// Validates that a single-segment recording file name stays inside the fixed `logs/sessions` directory, then asks the system file manager to reveal that file.
    ///
    /// @author kongweiguang
    async fn request_reveal_session_log(
        &self,
        file_name: String,
        cancellation: CancellationToken,
    ) -> AppResult<()> {
        if cancellation.is_cancelled() {
            return Err(AppError::cancelled("定位录制文件请求已取消"));
        }

        let config_root = self.config_root.clone();
        let resolution_cancellation = cancellation.clone();
        let file_path = tokio::task::spawn_blocking(move || {
            if resolution_cancellation.is_cancelled() {
                return Err(AppError::cancelled("定位录制文件请求已取消"));
            }

            resolve_session_log_file(&config_root, &file_name)
        })
        .await
        .map_err(|source| {
            AppError::infrastructure_with_source("定位录制文件任务意外终止", source)
        })??;
        if cancellation.is_cancelled() {
            return Err(AppError::cancelled("定位录制文件请求已取消"));
        }
        spawn_file_revealer(&file_path).await
    }
}

/// Maps restricted configuration-directory identities only to the data root or fixed subdirectories, rejecting escapes and root-directory aliases.
///
/// @author kongweiguang
fn resolve_configuration_directory(
    config_root: &Path,
    kind: ConfigurationDirectoryKind,
) -> AppResult<PathBuf> {
    let canonical_root = fs::canonicalize(config_root).map_err(|source| {
        AppError::infrastructure_with_source("无法访问 Kerminal 配置目录", source)
    })?;
    if kind == ConfigurationDirectoryKind::Root {
        // Root only opens the already-existing data directory; it is isolated from the first-time subdirectory creation branch to avoid a race that would recreate the user root.
        let metadata = fs::symlink_metadata(&canonical_root).map_err(|source| {
            AppError::infrastructure_with_source("无法检查 Kerminal 配置目录", source)
        })?;
        if metadata.file_type().is_symlink() {
            return Err(AppError::invalid("Kerminal 配置目录不能是符号链接"));
        }
        if !metadata.is_dir() {
            return Err(AppError::invalid("Kerminal 配置路径不是目录"));
        }
        return Ok(canonical_root);
    }

    let segments: &[&str] = match kind {
        ConfigurationDirectoryKind::Root => unreachable!(),
        ConfigurationDirectoryKind::Snippets => &["snippets"],
        ConfigurationDirectoryKind::SessionLogs => &["logs", "sessions"],
    };

    let mut current = canonical_root;
    for segment in segments {
        current = current.join(segment);
        match fs::symlink_metadata(&current) {
            Ok(metadata) if metadata.is_dir() && !metadata.file_type().is_symlink() => {}
            Ok(metadata) if metadata.file_type().is_symlink() => {
                return Err(AppError::invalid(match kind {
                    ConfigurationDirectoryKind::Snippets => "片段配置目录不能是符号链接",
                    ConfigurationDirectoryKind::SessionLogs => "终端录制目录不能是符号链接",
                    ConfigurationDirectoryKind::Root => "Kerminal 配置目录不能是符号链接",
                }));
            }
            Ok(_) => {
                return Err(AppError::invalid(match kind {
                    ConfigurationDirectoryKind::Snippets => "片段配置路径不是目录",
                    ConfigurationDirectoryKind::SessionLogs => "终端录制路径不是目录",
                    ConfigurationDirectoryKind::Root => "Kerminal 配置路径不是目录",
                }));
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => match fs::create_dir(&current)
            {
                Ok(()) => {}
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
                Err(source) => {
                    return Err(AppError::infrastructure_with_source(
                        if kind == ConfigurationDirectoryKind::Snippets {
                            "无法创建片段配置目录"
                        } else {
                            "无法创建终端录制目录"
                        },
                        source,
                    ));
                }
            },
            Err(source) => {
                return Err(AppError::infrastructure_with_source(
                    if kind == ConfigurationDirectoryKind::Snippets {
                        "无法检查片段配置目录"
                    } else {
                        "无法检查终端录制目录"
                    },
                    source,
                ));
            }
        }
    }

    let canonical_directory = fs::canonicalize(&current).map_err(|source| {
        AppError::infrastructure_with_source(
            if kind == ConfigurationDirectoryKind::Snippets {
                "无法解析片段配置目录"
            } else {
                "无法解析终端录制目录"
            },
            source,
        )
    })?;
    let metadata = fs::metadata(&canonical_directory).map_err(|source| {
        AppError::infrastructure_with_source(
            if kind == ConfigurationDirectoryKind::Snippets {
                "无法检查片段配置目录"
            } else {
                "无法检查终端录制目录"
            },
            source,
        )
    })?;
    if canonical_directory != current || !metadata.is_dir() {
        return Err(AppError::invalid(
            if kind == ConfigurationDirectoryKind::Snippets {
                "片段配置目录必须是配置根下的真实 snippets 目录"
            } else {
                "终端录制目录必须是配置根下的真实 logs/sessions 目录"
            },
        ));
    }
    Ok(canonical_directory)
}

/// Strictly validates a single-segment file name and a non-symlink regular file, preventing arbitrary path escape out of `logs/sessions`.
///
/// @author kongweiguang
fn resolve_session_log_file(config_root: &Path, file_name: &str) -> AppResult<PathBuf> {
    let mut components = Path::new(file_name).components();
    let valid_name = matches!(
        (components.next(), components.next()),
        (Some(std::path::Component::Normal(_)), None)
    ) && (file_name.ends_with(".log") || file_name.ends_with(".cast"));
    if !valid_name {
        return Err(AppError::invalid("无效的终端录制文件名"));
    }
    let directory =
        resolve_configuration_directory(config_root, ConfigurationDirectoryKind::SessionLogs)?;
    let candidate = directory.join(file_name);
    let metadata = fs::symlink_metadata(&candidate).map_err(|error| {
        if error.kind() == io::ErrorKind::NotFound {
            AppError::not_found("终端录制文件不存在")
        } else {
            AppError::infrastructure_with_source("无法检查终端录制文件", error)
        }
    })?;
    if metadata.file_type().is_symlink() || !metadata.is_file() {
        return Err(AppError::invalid("目标不是有效的终端录制文件"));
    }
    let canonical = fs::canonicalize(&candidate)
        .map_err(|source| AppError::infrastructure_with_source("无法解析终端录制文件", source))?;
    if canonical.parent() != Some(directory.as_path()) {
        return Err(AppError::invalid("终端录制文件超出允许目录范围"));
    }
    Ok(canonical)
}

/// Launches the directory request with the system default file manager and reaps the short command process, without claiming the window has been shown.
async fn spawn_directory_opener(directory: &Path) -> AppResult<()> {
    let invocation = opener_invocation(directory)?;
    spawn_opener_invocation(invocation).await
}

/// Selects the target recording file in the system file manager (Windows `/select,`, macOS `-R`, Linux opens the containing directory).
///
/// @author kongweiguang
async fn spawn_file_revealer(file_path: &Path) -> AppResult<()> {
    let invocation = reveal_file_invocation(file_path)?;
    spawn_opener_invocation(invocation).await
}

/// Runs the platform file-manager short process uniformly and reaps the child handle asynchronously.
///
/// @author kongweiguang
async fn spawn_opener_invocation(invocation: OpenerInvocation) -> AppResult<()> {
    let mut child = tokio::process::Command::new(&invocation.program)
        .args(&invocation.arguments)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|source| {
            AppError::infrastructure_with_source("操作系统未能接受目录打开请求", source)
        })?;
    tokio::spawn(async move {
        let _ = child.wait().await;
    });
    Ok(())
}

/// Passes the path as a separate OS argument so the shell never interprets spaces, quotes or control characters.
fn opener_invocation(directory: &Path) -> AppResult<OpenerInvocation> {
    let program = if cfg!(windows) {
        OsString::from("explorer.exe")
    } else if cfg!(target_os = "macos") {
        OsString::from("open")
    } else if cfg!(target_os = "linux") {
        OsString::from("xdg-open")
    } else {
        return Err(AppError::unsupported(
            "当前平台没有配置目录文件管理器适配器",
        ));
    };
    Ok(OpenerInvocation {
        program,
        arguments: vec![normalize_explorer_path(directory)],
    })
}

/// Builds the platform-native "reveal file in file manager" arguments, stripping the Windows extended-path prefix so Explorer does not ignore the selection.
///
/// @author kongweiguang
fn reveal_file_invocation(file_path: &Path) -> AppResult<OpenerInvocation> {
    if cfg!(windows) {
        let mut arg = OsString::from("/select,");
        arg.push(normalize_explorer_path(file_path));
        Ok(OpenerInvocation {
            program: OsString::from("explorer.exe"),
            arguments: vec![arg],
        })
    } else if cfg!(target_os = "macos") {
        Ok(OpenerInvocation {
            program: OsString::from("open"),
            arguments: vec![OsString::from("-R"), file_path.as_os_str().to_owned()],
        })
    } else if cfg!(target_os = "linux") {
        let parent = file_path.parent().unwrap_or(file_path);
        Ok(OpenerInvocation {
            program: OsString::from("xdg-open"),
            arguments: vec![parent.as_os_str().to_owned()],
        })
    } else {
        Err(AppError::unsupported(
            "当前平台没有录制文件管理器定位适配器",
        ))
    }
}

/// `fs::canonicalize` returns the `\\?\` extended prefix on Windows, and `explorer.exe` often fails to locate paths carrying that prefix.
///
/// @author kongweiguang
fn normalize_explorer_path(path: &Path) -> OsString {
    #[cfg(windows)]
    {
        let raw = path.to_string_lossy();
        if let Some(stripped) = raw.strip_prefix(r"\\?\") {
            return OsString::from(stripped);
        }
    }
    path.as_os_str().to_owned()
}

struct OpenerInvocation {
    program: OsString,
    arguments: Vec<OsString>,
}

#[cfg(test)]
#[path = "../../tests/unit/configuration_directory.rs"]
mod tests;
