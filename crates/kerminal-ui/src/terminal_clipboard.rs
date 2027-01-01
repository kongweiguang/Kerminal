//! Convert the GPUI clipboard items into text that can be pasted in the terminal. Also, specify the file path for the target shell to use.
//!
//! The session-related priority is still based on the original GPUI settings. Only when
//! `ExternalPaths` is involved, will the actual shell dialect be used to encode the session,
//! thereby avoiding confusion between the local system type and the remote shell.
//!
//! @author kongweiguang

use gpui_kit::{ClipboardEntry, ClipboardItem};
use kerminal_core::model::connections::RemoteShellDialect;

use crate::shell_arguments::quote_shell_argument;

/// The stable reason for returning an error message when the file path cannot be safely projected to the current terminal. This information can be used by Root to determine whether the mapping is visible.
///
/// @author kongweiguang
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum TerminalClipboardError {
    UnknownShellDialect,
    NonUnicodePath,
    ControlCharacterInPath,
}

impl TerminalClipboardError {
    /// Returns a prompt without the target path or clipboard content, preventing users’ file names from being included in the status bar logs.
    ///
    /// @author kongweiguang
    pub(crate) const fn message(self) -> &'static str {
        match self {
            Self::UnknownShellDialect => "无法确认当前终端的 shell 类型，不能安全粘贴文件路径",
            Self::NonUnicodePath => "剪贴板中的文件路径不是有效 Unicode，未粘贴",
            Self::ControlCharacterInPath => "剪贴板中的文件路径含终端控制字符，未粘贴",
        }
    }
}

/// Determine whether the clipboard should use shell path encoding, so that the Root can asynchronously read session metadata for file paths.
///
/// For GPUI's `ClipboardItem::text()`, first combine any non-empty strings, then concatenate the
/// paths when the result is empty. The order of execution remains the same as before; this approach
/// allows for simultaneous processing of various path branches, thereby avoiding delays caused by
/// waiting for shell metadata to be processed after normal text is pasted into the system.
///
/// @author kongweiguang
pub(crate) fn requires_shell_dialect(item: &ClipboardItem) -> bool {
    let has_text = item
        .entries
        .iter()
        .any(|entry| matches!(entry, ClipboardEntry::String(value) if !value.text.is_empty()));
    if has_text {
        return false;
    }

    item.entries
        .iter()
        .any(|entry| matches!(entry, ClipboardEntry::ExternalPaths(paths) if !paths.0.is_empty()))
}

/// Keep the priority of clipboard text intact. File paths should be escaped according to the actual target shell, and then concatenated using spaces.
///
/// `ClipboardItem::text()` of GPUI is not called, because in version 0.3.9, multiple ExternalPaths
/// are concatenated without any separators. Unknown dialects, non-Unicode paths, and special
/// characters all cause failures during closing processes. Plaintext strings, however, do not
/// depend on dialects and remain unchanged.
///
/// @author kongweiguang
pub(crate) fn terminal_paste_text(
    item: &ClipboardItem,
    dialect: RemoteShellDialect,
) -> Result<Option<String>, TerminalClipboardError> {
    let mut text = String::new();
    for entry in &item.entries {
        if let ClipboardEntry::String(value) = entry {
            text.push_str(&value.text);
        }
    }
    if !text.is_empty() {
        return Ok(Some(text));
    }

    let mut quoted_paths = Vec::new();
    for entry in &item.entries {
        let ClipboardEntry::ExternalPaths(paths) = entry else {
            continue;
        };
        for path in &paths.0 {
            let path = path
                .to_str()
                .ok_or(TerminalClipboardError::NonUnicodePath)?;
            if path.chars().any(|character| character.is_control()) {
                return Err(TerminalClipboardError::ControlCharacterInPath);
            }
            quoted_paths.push(
                quote_shell_argument(path, dialect)
                    .ok_or(TerminalClipboardError::UnknownShellDialect)?,
            );
        }
    }

    if quoted_paths.is_empty() {
        Ok(None)
    } else {
        Ok(Some(quoted_paths.join(" ")))
    }
}

#[cfg(test)]
#[path = "../tests/unit/terminal_clipboard.rs"]
mod tests;
