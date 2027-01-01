//! Bounded parsing of iTerm2 XML plists and Kerminal terminal palette files.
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

/// Keep the pure parse result; unique IDs are assigned by the settings draft owner, and parsing never reads system state.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct ParsedTheme {
    name: String,
    foreground: String,
    background: String,
    cursor: String,
    ansi: [String; 16],
}

impl ParsedTheme {
    /// Attach identity at the draft boundary, avoiding a shared deletion target when the same file is imported repeatedly.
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

/// Decide the parse format and fallback name before reading; only inspect the path to reject unsupported files.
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

/// Input length, encoding, and format are validated in one pure boundary; file extensions must not mask corrupt content.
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

/// The name is display-only; empty values, control characters, and overlong text are excluded to protect the list view and config persistence.
/// @author kongweiguang
fn theme_name(name: &str) -> AppResult<String> {
    let name = name.trim();
    if name.is_empty() || name.chars().count() > 128 || name.chars().any(char::is_control) {
        return Err(AppError::invalid("主题名称必须为 1 到 128 个可见字符"));
    }
    Ok(name.to_owned())
}

/// RGB is always stored as a full uppercase hex string; implicit alpha or shorthand forms are not accepted.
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
