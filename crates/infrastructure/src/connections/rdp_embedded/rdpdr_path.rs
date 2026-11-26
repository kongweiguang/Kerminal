//! RDPDR 路径语法与已授权根目录的校验。
//!
//! @author kongweiguang

use std::path::{Path, PathBuf};

use kerminal_application::{AppError, AppResult};

/// 已解析路径只含普通名称；绝对路径、设备路径和父目录均不能进入后续操作。
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RelativePath {
    components: Vec<String>,
}

impl RelativePath {
    /// 同时识别两种分隔符，防止跨平台路径把 `..` 藏在另一种斜杠中。
    pub fn parse(path: &str) -> AppResult<Self> {
        if path.starts_with(['/', '\\'])
            || path.contains('\0')
            || path.encode_utf16().count() > 32_767
        {
            return Err(AppError::invalid("RDP 共享路径必须是相对路径"));
        }
        if path.is_empty() {
            return Ok(Self {
                components: Vec::new(),
            });
        }
        let mut components = Vec::new();
        for component in path.split(['/', '\\']) {
            if component.is_empty()
                || matches!(component, "." | "..")
                || component.ends_with([' ', '.'])
                || component.encode_utf16().count() > 255
                || component.chars().any(|ch| {
                    ch.is_control() || matches!(ch, ':' | '<' | '>' | '"' | '|' | '?' | '*')
                })
                || is_windows_device_name(component)
            {
                return Err(AppError::invalid("RDP 共享路径包含无效名称"));
            }
            components.push(component.to_owned());
        }
        Ok(Self { components })
    }

    /// RDPDR 协议允许一个反斜杠表示共享根；只剥离这个协议前缀，不接受 UNC 或主机绝对路径。
    pub fn parse_wire(path: &str) -> AppResult<Self> {
        if path.starts_with("\\\\") || path.starts_with('/') {
            return Err(AppError::invalid("RDP 共享路径包含主机根前缀"));
        }
        Self::parse(path.strip_prefix('\\').unwrap_or(path))
    }

    /// 只暴露已经验证的单个名称，供平台句柄逐级解析。
    pub fn components(&self) -> impl DoubleEndedIterator<Item = &str> + ExactSizeIterator {
        self.components.iter().map(String::as_str)
    }

    /// 构造仅供诊断与预检的相对路径；实际读写仍须使用目录句柄避免竞态。
    pub fn as_path_buf(&self) -> PathBuf {
        self.components.iter().collect()
    }
}

/// 拒绝 Windows 设备别名，避免跨平台配置在 Windows 上访问系统设备。
fn is_windows_device_name(name: &str) -> bool {
    let stem = name
        .split('.')
        .next()
        .unwrap_or_default()
        .trim_end_matches([' ', '.']);
    if ["CON", "PRN", "AUX", "NUL", "CLOCK$", "CONIN$", "CONOUT$"]
        .iter()
        .any(|reserved| stem.eq_ignore_ascii_case(reserved))
    {
        return true;
    }
    let mut chars = stem.chars();
    let prefix: String = chars.by_ref().take(3).collect();
    if !prefix.eq_ignore_ascii_case("COM") && !prefix.eq_ignore_ascii_case("LPT") {
        return false;
    }
    matches!(chars.next(), Some('1'..='9' | '¹' | '²' | '³')) && chars.next().is_none()
}

/// 规范化根目录并确认它存在；该路径检查不是实际打开文件的权限边界。
pub fn canonical_root(path: &Path) -> AppResult<PathBuf> {
    if !path.is_absolute() {
        return Err(AppError::invalid("RDP 共享目录必须是绝对路径"));
    }
    let root = std::fs::canonicalize(path)
        .map_err(|error| AppError::infrastructure_with_source("解析 RDP 共享目录失败", error))?;
    let metadata = std::fs::metadata(&root)
        .map_err(|error| AppError::infrastructure_with_source("读取 RDP 共享目录失败", error))?;
    if !metadata.is_dir() {
        return Err(AppError::invalid("RDP 共享根不是目录"));
    }
    Ok(root)
}

/// 预检已有目标或待创建目标的父目录；仅供提前报错，不能替代句柄相对操作。
pub fn check_canonical_containment(
    root: &Path,
    path: &RelativePath,
    creating: bool,
) -> AppResult<()> {
    let candidate = root.join(path.as_path_buf());
    let checked = if creating {
        candidate
            .parent()
            .ok_or_else(|| AppError::invalid("RDP 共享路径缺少父目录"))?
    } else {
        candidate.as_path()
    };
    let canonical = std::fs::canonicalize(checked)
        .map_err(|error| AppError::infrastructure_with_source("解析 RDP 共享路径失败", error))?;
    if !canonical_is_within_root(root, &canonical) {
        return Err(AppError::invalid("RDP 共享路径超出根目录"));
    }
    Ok(())
}

/// 只比较规范路径的完整组件，避免共享名同前缀的兄弟目录被放行。
pub fn canonical_is_within_root(root: &Path, candidate: &Path) -> bool {
    candidate.starts_with(root)
}
