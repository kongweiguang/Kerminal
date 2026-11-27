//! 有界解析 iTerm2 XML plist 与 Kerminal 终端色盘文件。
//!
//! @author kongweiguang

use std::path::Path;

use kerminal_application::{
    AppError, AppResult,
    preferences::{MAX_THEME_IMPORT_BYTES, settings::CustomTerminalColorScheme},
};

#[path = "theme_import_toml.rs"]
mod toml;
#[path = "theme_import_xml.rs"]
mod xml;

const MAX_XML_DEPTH: usize = 32;
const MAX_XML_NODES: usize = 8192;
const INVALID_XML: &str = "主题 XML 格式无效或包含不支持的内容";
const INVALID_TOML: &str = "主题 TOML 格式无效或包含不支持的字段";
const INVALID_COLORS: &str = "主题必须包含前景、背景、光标和完整的 16 个有效颜色";

/// 保留纯解析结果；唯一 ID 由设置草稿所有者分配，解析过程不读取系统状态。
#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct ParsedTheme {
    name: String,
    foreground: String,
    background: String,
    cursor: String,
    ansi: [String; 16],
}

impl ParsedTheme {
    /// 在草稿边界附加身份，避免同一文件重复导入时共享删除目标。
    /// @author kongweiguang
    pub(super) fn into_scheme(self, id: String) -> CustomTerminalColorScheme {
        CustomTerminalColorScheme {
            id,
            name: self.name,
            foreground: self.foreground,
            background: self.background,
            cursor: self.cursor,
            ansi: self.ansi,
        }
    }
}

/// 在读取前确定解析格式和备用名称，仅检查路径以便拒绝不支持的文件。
/// @author kongweiguang
pub(super) fn validate_theme_path(path: &Path) -> AppResult<(&'static str, String)> {
    let suffix = path
        .extension()
        .and_then(|value| value.to_str())
        .unwrap_or("");
    let extension = ["itermcolors", "toml"]
        .into_iter()
        .find(|format| suffix.eq_ignore_ascii_case(format))
        .ok_or_else(|| AppError::invalid("请选择 .itermcolors 或 .toml 主题文件"))?;
    let name = path
        .file_stem()
        .and_then(|value| value.to_str())
        .unwrap_or("Imported theme");
    Ok((extension, name.to_owned()))
}

/// 输入长度、编码和格式在同一纯边界检查，不能依赖文件后缀掩盖损坏内容。
/// @author kongweiguang
pub(super) fn parse_theme(
    extension: &str,
    bytes: &[u8],
    fallback_name: &str,
) -> AppResult<ParsedTheme> {
    if bytes.len() > MAX_THEME_IMPORT_BYTES {
        return Err(AppError::invalid("主题文件不能超过 256 KiB"));
    }
    let source = std::str::from_utf8(bytes)
        .map_err(|_| AppError::invalid("主题文件必须使用 UTF-8 编码"))?
        .trim_start_matches('\u{feff}');
    if extension.eq_ignore_ascii_case("itermcolors") {
        xml::parse_itermcolors(source, fallback_name)
    } else if extension.eq_ignore_ascii_case("toml") {
        toml::parse_toml(source, fallback_name)
    } else {
        Err(AppError::invalid("请选择 .itermcolors 或 .toml 主题文件"))
    }
}

/// 名称只用于展示，排除空值、控制字符与超长文本以保护列表和配置持久化。
/// @author kongweiguang
fn theme_name(name: &str) -> AppResult<String> {
    let name = name.trim();
    if name.is_empty() || name.chars().count() > 128 || name.chars().any(char::is_control) {
        return Err(AppError::invalid("主题名称必须为 1 到 128 个可见字符"));
    }
    Ok(name.to_owned())
}

/// RGB 统一保存为完整的大写十六进制，不接受隐式透明度或缩写。
/// @author kongweiguang
fn color(value: &str) -> AppResult<String> {
    if value.len() != 7
        || !value.starts_with('#')
        || !value.as_bytes()[1..].iter().all(u8::is_ascii_hexdigit)
    {
        return Err(AppError::invalid(INVALID_COLORS));
    }
    Ok(value.to_ascii_uppercase())
}

#[cfg(test)]
#[path = "../../../tests/unit/theme_import_tests.rs"]
mod tests;
