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

#[cfg(windows)]
use std::ffi::OsStr;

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

    /// 返回当前构建未受环境变量影响时的默认根，供导出配置比较实际生效根。
    ///
    /// @author kongweiguang
    #[allow(dead_code)] // 仅桌面组合根使用，维护 bin 共享编译此模块。
    pub(crate) fn default_root() -> Result<PathBuf, ConfigRootError> {
        let formal_build = Self::uses_formal_default();
        let home = if formal_build {
            dirs::home_dir()
        } else {
            development_home_dir()
        };
        resolve_from_inputs(None, home, formal_build)
    }

    /// 普通开发构建和任何预发布包都不触碰旧版正式根；是否安装不依赖可执行文件路径猜测。
    pub(crate) const fn uses_formal_default() -> bool {
        !cfg!(debug_assertions) && env!("CARGO_PKG_VERSION_PRE").is_empty()
    }

    /// 供配置、vault 与数据库 adapter 共用同一个已解析根目录。
    pub fn as_path(&self) -> &Path {
        &self.0
    }

    /// 恢复成功后切换到隔离根时保留同一类型边界，不把任意路径隐式当成已验证配置。
    ///
    /// @author kongweiguang
    #[allow(dead_code)] // 仅主程序恢复隔离根时使用，维护 bin 共享编译此模块。
    pub(crate) fn from_path(path: PathBuf) -> Self {
        Self(path)
    }

    /// 显式路径也可能经由 junction 或符号链接指向正式根；身份检查只解析现存路径，不创建目录。
    ///
    /// @author kongweiguang
    pub(crate) fn points_to_formal_default(path: &Path) -> bool {
        points_to_formal_default_from_inputs(path, dirs::home_dir(), env::current_dir().ok())
    }

    /// 备份策略使用严格身份匹配：无法解析或无法证明相等时返回 false，不为任意外部目录开放整根改名。
    /// 正式与开发默认根都认可，且整个过程只读取现存路径元数据。
    ///
    /// @author kongweiguang
    #[allow(dead_code)] // 备份策略仅由桌面主程序消费。
    pub(crate) fn points_to_default(path: &Path) -> bool {
        let current_dir = env::current_dir().ok();
        points_to_named_default(path, dirs::home_dir(), current_dir.as_deref(), ".kerminal")
            || points_to_named_default(
                path,
                if Self::uses_formal_default() {
                    dirs::home_dir()
                } else {
                    development_home_dir()
                },
                current_dir.as_deref(),
                ".kerminal-gpui",
            )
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

/// 严格比较某个命名默认根；与旧实例检查的保守 true 分支不同，这里不确定就禁止高风险操作。
///
/// @author kongweiguang
#[allow(dead_code)]
fn points_to_named_default(
    path: &Path,
    home_dir: Option<PathBuf>,
    current_dir: Option<&Path>,
    directory_name: &str,
) -> bool {
    let Some(home_dir) = home_dir else {
        return false;
    };
    let default_root = home_dir.join(directory_name);
    if !default_root.is_absolute() {
        return false;
    }
    let Some(path) = resolved_path_identity(path, current_dir) else {
        return false;
    };
    let Some(default_root) = resolved_path_identity(&default_root, current_dir) else {
        return false;
    };
    paths_strictly_match_default(&path, &default_root)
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

/// 单实例身份在普通路径解析之上保留文件系统的大小写语义。
/// 已存在组件继续 canonicalize；缺失后缀按最近既有父目录的 case flag 归一，避免首次创建前后换身份。
///
/// @author kongweiguang
#[allow(dead_code)] // 桌面主程序使用；维护 bin 共享编译此模块。
pub(crate) fn resolved_instance_identity(
    path: &Path,
    current_dir: Option<&Path>,
) -> Option<PathBuf> {
    let resolved = resolved_path_identity(path, current_dir)?;
    #[cfg(windows)]
    let resolved = match normalize_windows_instance_identity(&resolved) {
        Some(identity) => identity,
        None => normalize_instance_prefix(resolved),
    };
    Some(resolved)
}

/// 最终哈希前统一前缀；解析失败时也只做保守的词法归一，不猜测目录大小写。
///
/// @author kongweiguang
#[allow(dead_code)] // 桌面主程序使用；维护 bin 共享编译此模块。
pub(crate) fn normalize_instance_identity(path: PathBuf) -> PathBuf {
    #[cfg(windows)]
    {
        normalize_instance_prefix(path)
    }
    #[cfg(not(windows))]
    {
        normalize_path(&path)
    }
}

/// 输入已经经过 `resolved_path_identity` 的逐段 canonicalize；这里只做大小写投影。
/// 若文件系统在两次读取间改变了父目录，返回保守原文，不追赶不断变化的链接。
///
/// @author kongweiguang
#[allow(dead_code)] // 仅桌面单实例身份调用。
#[cfg(windows)]
fn normalize_windows_instance_identity(path: &Path) -> Option<PathBuf> {
    let mut current = PathBuf::new();
    let mut identity = PathBuf::new();
    let mut missing_case_sensitive = None;

    for component in path.components() {
        match component {
            Component::Prefix(_) | Component::RootDir => {
                if missing_case_sensitive.is_some() {
                    return None;
                }
                current.push(component.as_os_str());
                identity.push(component.as_os_str());
            }
            Component::CurDir => {}
            Component::ParentDir => return None,
            Component::Normal(name) => {
                if let Some(case_sensitive) = missing_case_sensitive {
                    identity.push(identity_component(name, case_sensitive));
                    continue;
                }
                let candidate = current.join(name);
                match std::fs::symlink_metadata(&candidate) {
                    Ok(_) => {
                        let canonical = std::fs::canonicalize(&candidate).ok()?;
                        if canonical.parent().map(normalize_path) != Some(normalize_path(&current))
                        {
                            return None;
                        }
                        let case_sensitive = directory_case_sensitive(&current).unwrap_or(true);
                        let actual_name = canonical.file_name()?;
                        identity.push(identity_component(actual_name, case_sensitive));
                        current = canonical;
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                        // 缺失目录继承最近既有父目录的规则；查询失败宁可拆分也不误合并。
                        let case_sensitive = directory_case_sensitive(&current).unwrap_or(true);
                        missing_case_sensitive = Some(case_sensitive);
                        identity.push(identity_component(name, case_sensitive));
                    }
                    Err(_) => return None,
                }
            }
        }
    }
    Some(normalize_instance_prefix(identity))
}

/// 以只读方式打开目录并读取 Windows 的逐目录大小写标志；不创建文件、不修改重解析点。
///
/// @author kongweiguang
#[allow(dead_code)] // 仅桌面单实例身份调用。
#[cfg(windows)]
fn directory_case_sensitive(path: &Path) -> Option<bool> {
    use std::{
        mem::size_of,
        os::windows::{fs::OpenOptionsExt, io::AsRawHandle},
    };
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_CASE_SENSITIVE_INFO, FILE_FLAG_BACKUP_SEMANTICS, FileCaseSensitiveInfo,
        GetFileInformationByHandleEx,
    };

    let file = std::fs::OpenOptions::new()
        .access_mode(0)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
        .open(path)
        .ok()?;
    let mut info = FILE_CASE_SENSITIVE_INFO::default();
    // SAFETY: `info` 是可写且长度准确的输出缓冲，`file` 在调用期间保持有效句柄。
    let result = unsafe {
        GetFileInformationByHandleEx(
            file.as_raw_handle(),
            FileCaseSensitiveInfo,
            (&mut info as *mut FILE_CASE_SENSITIVE_INFO).cast(),
            size_of::<FILE_CASE_SENSITIVE_INFO>() as u32,
        )
    };
    // 未知 flag 也按保守的“区分大小写”处理，不假设未来位的含义。
    (result != 0).then_some(info.Flags != 0)
}

/// 只折叠已证明不区分大小写的组件。Unicode 使用 Windows 不变量大写，并用 Ordinal 比较回查；
/// 映射无法证明时保留原文，避免把 Windows 认为不同的名称合并。
///
/// @author kongweiguang
#[allow(dead_code)] // 仅桌面单实例身份调用。
#[cfg(windows)]
fn identity_component(component: &OsStr, case_sensitive: bool) -> OsString {
    if case_sensitive {
        return component.to_os_string();
    }
    if let Some(value) = component.to_str().filter(|value| value.is_ascii()) {
        return OsString::from(value.to_ascii_uppercase());
    }
    windows_case_key(component).unwrap_or_else(|| component.to_os_string())
}

/// 生成大写候选后，只接受 Windows Ordinal 忽略大小写比较确认等价的映射。
///
/// @author kongweiguang
#[allow(dead_code)] // 仅桌面单实例身份调用。
#[cfg(windows)]
fn windows_case_key(component: &OsStr) -> Option<OsString> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Globalization::{CSTR_EQUAL, CompareStringOrdinal};

    let source: Vec<u16> = component.encode_wide().collect();
    let mapped = component.to_str()?.to_uppercase();
    let mapped_wide: Vec<u16> = mapped.encode_utf16().collect();
    if source.is_empty()
        || source.contains(&0)
        || mapped_wide.is_empty()
        || mapped_wide.contains(&0)
    {
        return None;
    }
    let source_len = i32::try_from(source.len()).ok()?;
    let mapped_len = i32::try_from(mapped_wide.len()).ok()?;
    // SAFETY: 两个 UTF-16 缓冲均在调用期间有效，显式长度不依赖 NUL 终止。
    let comparison = unsafe {
        CompareStringOrdinal(
            source.as_ptr(),
            source_len,
            mapped_wide.as_ptr(),
            mapped_len,
            1,
        )
    };
    (comparison == CSTR_EQUAL).then(|| OsString::from(mapped))
}

/// 盘符和 UNC 服务器/共享名本身不随目录 case flag 变化，单独统一其 ASCII 大小写与前缀形式。
///
/// @author kongweiguang
#[allow(dead_code)] // 仅桌面单实例身份调用。
#[cfg(windows)]
fn normalize_instance_prefix(path: PathBuf) -> PathBuf {
    let normalized = normalize_path(&path);
    let mut identity = PathBuf::new();
    for component in normalized.components() {
        match component {
            Component::Prefix(prefix) => match prefix.kind() {
                std::path::Prefix::Disk(drive) => {
                    identity.push(format!("{}:", char::from(drive).to_ascii_uppercase()));
                }
                std::path::Prefix::UNC(server, share) => {
                    let mut unc = OsString::from(r"\\");
                    unc.push(identity_component(server, false));
                    unc.push(r"\");
                    unc.push(identity_component(share, false));
                    identity.push(unc);
                }
                _ => identity.push(prefix.as_os_str()),
            },
            other => identity.push(other.as_os_str()),
        }
    }
    identity
}

/// 只在能够证明两个路径身份相同时返回 true；未知身份按不同路径处理，导出时保守携带实际根。
///
/// @author kongweiguang
#[allow(dead_code)] // 仅桌面组合根使用，维护 bin 共享编译此模块。
pub(crate) fn paths_match(left: &Path, right: &Path) -> bool {
    let current_dir = env::current_dir().ok();
    let Some(left) = resolved_path_identity(left, current_dir.as_deref()) else {
        return false;
    };
    let Some(right) = resolved_path_identity(right, current_dir.as_deref()) else {
        return false;
    };
    paths_strictly_match_default(&left, &right)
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

/// 备份授权不复用旧实例检查的“不确定也算匹配”分支；非 ASCII 大小写无法证明时直接拒绝。
///
/// @author kongweiguang
#[cfg(windows)]
fn paths_strictly_match_default(left: &Path, right: &Path) -> bool {
    let left: Vec<_> = left.components().collect();
    let right: Vec<_> = right.components().collect();
    if left.len() != right.len() {
        return false;
    }
    left.into_iter().zip(right).all(|(left, right)| {
        let left = left.as_os_str().as_encoded_bytes();
        let right = right.as_os_str().as_encoded_bytes();
        left == right || (left.is_ascii() && right.is_ascii() && left.eq_ignore_ascii_case(right))
    })
}

/// Unix 的严格比较与正式根比较相同，均按大小写敏感路径相等。
///
/// @author kongweiguang
#[cfg(not(windows))]
fn paths_strictly_match_default(left: &Path, right: &Path) -> bool {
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
