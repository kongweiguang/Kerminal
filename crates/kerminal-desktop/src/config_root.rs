//! 正式版与开发版在同一入口选择数据根；预发布包不接管正式配置。
//!
//! @author kongweiguang

use std::{
    env,
    error::Error,
    ffi::OsString,
    fmt,
    path::{Component, Path, PathBuf},
};

pub(crate) const CONFIG_ROOT_ENV: &str = "KERMINAL_CONFIG_ROOT";

/// 已解析的数据根；保留类型边界，避免调用方把工作目录误当成持久化目录。
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ConfigRoot(PathBuf);

impl ConfigRoot {
    /// 桌面与维护工具共用发布身份和显式覆盖规则，避免预检与启动落入不同的根。
    ///
    /// @author kongweiguang
    pub fn resolve() -> Result<Self, ConfigRootError> {
        let override_path = env::var_os(CONFIG_ROOT_ENV);
        let formal_build = Self::uses_formal_default();
        let home = override_path.is_none().then(|| {
            if formal_build {
                dirs::home_dir()
            } else {
                development_home_dir()
            }
        });
        let path = resolve_from_inputs(override_path, home.flatten(), formal_build)?;
        Ok(Self(path))
    }

    /// 普通开发构建和任何预发布包都不触碰旧版正式根；是否安装不依赖可执行文件路径猜测。
    pub(crate) const fn uses_formal_default() -> bool {
        !cfg!(debug_assertions) && env!("CARGO_PKG_VERSION_PRE").is_empty()
    }

    /// 供配置、vault 与数据库 adapter 共用同一个已解析根目录。
    pub fn as_path(&self) -> &Path {
        &self.0
    }

    /// 显式路径也可能经由 junction 或符号链接指向正式根；身份检查只解析现存路径，不创建目录。
    ///
    /// @author kongweiguang
    pub(crate) fn points_to_formal_default(path: &Path) -> bool {
        points_to_formal_default_from_inputs(path, dirs::home_dir(), env::current_dir().ok())
    }
}

/// 显式覆盖优先；正式构建复用旧版根，以便迁移同一份数据而不是创建空工作区。
///
/// @author kongweiguang
fn resolve_from_inputs(
    override_path: Option<OsString>,
    home_dir: Option<PathBuf>,
    formal_build: bool,
) -> Result<PathBuf, ConfigRootError> {
    if let Some(path) = override_path {
        if path.is_empty() {
            return Err(ConfigRootError::EmptyOverride);
        }
        return Ok(PathBuf::from(path));
    }

    if formal_build {
        formal_default_root(home_dir)
    } else {
        home_dir
            .map(|home| home.join(".kerminal-gpui"))
            .ok_or(ConfigRootError::HomeDirectoryUnavailable)
    }
}

/// 使用与 0.3 相同的系统主目录拼接规则，不受 Windows `USERPROFILE` 自定义值影响。
///
/// @author kongweiguang
fn formal_default_root(home_dir: Option<PathBuf>) -> Result<PathBuf, ConfigRootError> {
    home_dir
        .map(|home| home.join(".kerminal"))
        .ok_or(ConfigRootError::HomeDirectoryUnavailable)
}

/// 只有能证明为不同目录才略过旧实例检查；home、cwd 或平台路径身份不明时保守启用检查。
///
/// @author kongweiguang
fn points_to_formal_default_from_inputs(
    path: &Path,
    home_dir: Option<PathBuf>,
    current_dir: Option<PathBuf>,
) -> bool {
    let Ok(formal_root) = formal_default_root(home_dir) else {
        return true;
    };
    // 相对 home 无法证明与旧版使用的正式目录相同。
    if !formal_root.is_absolute() {
        return true;
    }
    let Some(path) = resolved_path_identity(path, current_dir.as_deref()) else {
        return true;
    };
    let Some(formal_root) = resolved_path_identity(&formal_root, current_dir.as_deref()) else {
        return true;
    };
    paths_may_match_formal_root(&path, &formal_root)
}

/// 按文件系统顺序解析正式根身份，避免把 symlink/junction 后面的 `..` 错当作纯词法路径。
///
/// 逐段 canonicalize 仍存在的前缀；缺失后缀被 `..` 抵消后，继续解析后续目录别名。
/// 无法确定身份时调用方会保守启用旧实例探测；此函数只查元数据，不创建根目录或迁移文件。
/// Component 的 Prefix 变体在所有平台都存在；匹配保持穷尽，平台专有的前缀检查单独限定为 Windows。
///
/// @author kongweiguang
pub(crate) fn resolved_path_identity(path: &Path, current_dir: Option<&Path>) -> Option<PathBuf> {
    #[cfg(windows)]
    if let Some(Component::Prefix(prefix)) = path.components().next()
        && !matches!(
            prefix.kind(),
            std::path::Prefix::Disk(_)
                | std::path::Prefix::VerbatimDisk(_)
                | std::path::Prefix::UNC(_, _)
                | std::path::Prefix::VerbatimUNC(_, _)
        )
    {
        return None;
    }
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        #[cfg(windows)]
        if path.has_root() || matches!(path.components().next(), Some(Component::Prefix(_))) {
            return None;
        }
        let current_dir = current_dir.filter(|directory| directory.is_absolute())?;
        current_dir.join(path)
    };

    let mut resolved = PathBuf::new();
    let mut unresolved_suffix = PathBuf::new();
    for component in absolute.components() {
        match component {
            Component::Prefix(_) => {
                resolved.push(component.as_os_str());
            }
            Component::RootDir => {
                resolved.push(component.as_os_str());
            }
            Component::CurDir => {}
            Component::ParentDir => {
                // 缺失后缀被 `..` 抵消后，后续组件必须重新尝试解析链接身份。
                if !unresolved_suffix.pop() {
                    resolved.pop();
                }
            }
            Component::Normal(name) if !unresolved_suffix.as_os_str().is_empty() => {
                unresolved_suffix.push(name);
            }
            Component::Normal(name) => {
                let candidate = resolved.join(name);
                match std::fs::symlink_metadata(&candidate) {
                    Ok(_) => {
                        // 每个现存组件都先解析链接；后续 `..` 才能遵守文件系统路径语义。
                        resolved = std::fs::canonicalize(candidate).ok()?;
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                        unresolved_suffix.push(name);
                    }
                    Err(_) => return None,
                }
            }
        }
    }

    if !unresolved_suffix.as_os_str().is_empty() {
        resolved.push(unresolved_suffix);
    }
    // 此时 ParentDir 已按真实已解析前缀处理，normalization 仅统一 Windows verbatim 前缀。
    Some(normalize_path(&resolved))
}

/// 单实例身份与迁移来源判断共用现有词法规则；Windows 只统一 disk/UNC 前缀，不访问或重开路径。
///
/// @author kongweiguang
pub(crate) fn normalize_path(path: &Path) -> PathBuf {
    let mut normalized = PathBuf::new();
    for component in path.components() {
        match component {
            #[cfg(windows)]
            Component::Prefix(prefix) => match prefix.kind() {
                std::path::Prefix::VerbatimDisk(drive) => {
                    normalized.push(format!("{}:", char::from(drive)));
                }
                std::path::Prefix::VerbatimUNC(server, share) => {
                    let mut unc = OsString::from(r"\\");
                    unc.push(server);
                    unc.push(r"\");
                    unc.push(share);
                    normalized.push(unc);
                }
                _ => normalized.push(prefix.as_os_str()),
            },
            Component::CurDir => {}
            Component::ParentDir => {
                normalized.pop();
            }
            other => normalized.push(other.as_os_str()),
        }
    }
    normalized
}

/// Windows 的 ASCII 大小写按目录身份比较；不自行折叠 Unicode，不能证明相等或不等时交回保守门禁。
///
/// @author kongweiguang
#[cfg(windows)]
fn paths_may_match_formal_root(left: &Path, right: &Path) -> bool {
    let left: Vec<_> = left.components().collect();
    let right: Vec<_> = right.components().collect();
    if left.len() != right.len() {
        return false;
    }
    for (left, right) in left.into_iter().zip(right) {
        let left = left.as_os_str().as_encoded_bytes();
        let right = right.as_os_str().as_encoded_bytes();
        if left == right || left.eq_ignore_ascii_case(right) {
            continue;
        }
        if left.is_ascii() && right.is_ascii() {
            return false;
        }
    }
    true
}

/// Unix 保留文件系统大小写语义，不为匹配 Windows 的默认根策略修改目录名称。
///
/// @author kongweiguang
#[cfg(not(windows))]
fn paths_may_match_formal_root(left: &Path, right: &Path) -> bool {
    left == right
}

/// 开发构建保留环境选根，供隔离调试启动；正式根不从可改写的 Windows 环境值推断。
fn development_home_dir() -> Option<PathBuf> {
    #[cfg(windows)]
    let key = "USERPROFILE";
    #[cfg(not(windows))]
    let key = "HOME";

    env::var_os(key).map(PathBuf::from)
}

/// 启动目录解析失败时保留错误原因，便于桌面启动器显示可操作的诊断。
#[derive(Debug)]
pub enum ConfigRootError {
    EmptyOverride,
    HomeDirectoryUnavailable,
}

impl fmt::Display for ConfigRootError {
    /// 只展示可操作的原因，不在目录解析失败时回显用户路径。
    ///
    /// @author kongweiguang
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::EmptyOverride => formatter.write_str("KERMINAL_CONFIG_ROOT cannot be empty"),
            Self::HomeDirectoryUnavailable => {
                formatter.write_str("user home directory is unavailable")
            }
        }
    }
}

impl Error for ConfigRootError {}

#[cfg(test)]
#[path = "../tests/support/config_root_unit.rs"]
mod tests;
