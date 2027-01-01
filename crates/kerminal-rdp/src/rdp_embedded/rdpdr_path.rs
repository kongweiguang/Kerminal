//! RDPDR path syntax and verification of authorized root directory.
//!
//! @author kongweiguang

use std::path::{Path, PathBuf};

use kerminal_application::{AppError, AppResult};

/// The parsed path only contains ordinary names; absolute paths, device paths, and parent directories cannot be used for subsequent operations.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RelativePath {
    components: Vec<String>,
}

impl RelativePath {
    /// It can identify both types of separators, thereby preventing situations where `..` is hidden behind another slash symbol across different platforms.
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

    /// The RDPDR protocol allows an escape character to indicate a shared root directory. Only this prefix should be used; UNC or absolute host paths are not supported.
    pub fn parse_wire(path: &str) -> AppResult<Self> {
        if path.starts_with("\\\\") || path.starts_with('/') {
            return Err(AppError::invalid("RDP 共享路径包含主机根前缀"));
        }
        Self::parse(path.strip_prefix('\\').unwrap_or(path))
    }

    /// Only the individually verified names are exposed, allowing for step-by-step parsing of the platform handles.
    pub fn components(&self) -> impl DoubleEndedIterator<Item = &str> + ExactSizeIterator {
        self.components.iter().map(String::as_str)
    }

    /// Construct relative paths for diagnostic and pre-checking purposes only; actual reading and writing still require the use of directory handles to avoid race conditions.
    pub fn as_path_buf(&self) -> PathBuf {
        self.components.iter().collect()
    }
}

/// Reject Windows device aliases to avoid cross-platform configurations that could allow access to system devices from Windows systems.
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

/// Standardized the root directory and confirmed that it exists. This path validation does not involve actual permissions to open files.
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

/// Pre-check the parent directory of existing targets or targets to be created. This is only for early error reporting purposes and cannot replace relative operations related to handles.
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

/// Only the complete paths are compared to ensure that sibling directories with the same name and prefix are excluded from the comparison.
pub fn canonical_is_within_root(root: &Path, candidate: &Path) -> bool {
    candidate.starts_with(root)
}
