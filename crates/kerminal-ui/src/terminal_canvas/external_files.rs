//! 画布文件落放的会话绑定与 shell 转义边界。
//!
//! @author kongweiguang

#[path = "../terminal_clipboard.rs"]
mod terminal_clipboard;

use std::sync::Arc;

use gpui_kit::{App, ClipboardEntry, ClipboardItem, Entity, ExternalPaths, Window};
use kerminal_application::sessions::UiSessionBinding;
use kerminal_domain::connections::RemoteShellDialect;
use kerminal_terminal::input::TerminalInputEvent;

use crate::root::pane_input::PaneTerminalInputHandler;

/// 远端处理器接收原始本地路径和固定 binding；执行前由宿主复核会话代次并负责上传或远端动作。
pub(crate) type RemoteFileDropCallback =
    Arc<dyn Fn(&ExternalPaths, &UiSessionBinding, &mut Window, &mut App) + 'static>;

/// 必须由宿主提供已确认的本地 shell 方言或远端处理器；不能根据操作系统猜测 shell。
#[allow(dead_code, reason = "由后续工作区接入真实会话方言和 SSH 落放菜单")]
pub(crate) enum ExternalFileDropHandler {
    Local(RemoteShellDialect),
    Remote(RemoteFileDropCallback),
}

/// 输入失效与路径编码失败分开返回，调用方须给用户可见反馈。
#[derive(Debug)]
pub(crate) enum ExternalFileDropError {
    Unavailable,
    Clipboard(terminal_clipboard::TerminalClipboardError),
}

impl ExternalFileDropError {
    /// 不回显本地文件名，避免把敏感路径带入状态栏。
    ///
    /// @author kongweiguang
    pub(crate) fn message(&self) -> &'static str {
        match self {
            Self::Unavailable => "当前终端的文件拖放尚不可用，文件路径未写入。",
            Self::Clipboard(error) => match error {
                terminal_clipboard::TerminalClipboardError::UnknownShellDialect => error.message(),
                terminal_clipboard::TerminalClipboardError::NonUnicodePath => {
                    "拖入的文件路径不是有效 Unicode，未写入。"
                }
                terminal_clipboard::TerminalClipboardError::ControlCharacterInPath => {
                    "拖入的文件路径含终端控制字符，未写入。"
                }
            },
        }
    }
}

/// 只有调用方确认目标为本地 shell 后才能调用；复用剪贴板编码与 pane 固定 binding。
///
/// @author kongweiguang
pub(crate) fn paste_external_files(
    paths: &ExternalPaths,
    dialect: RemoteShellDialect,
    binding: &UiSessionBinding,
    input_handler: &Entity<PaneTerminalInputHandler>,
    cx: &mut App,
) -> Result<(), ExternalFileDropError> {
    let item = ClipboardItem {
        entries: vec![ClipboardEntry::ExternalPaths(paths.clone())],
    };
    if !terminal_clipboard::requires_shell_dialect(&item) {
        return Ok(());
    }
    let text = terminal_clipboard::terminal_paste_text(&item, dialect)
        .map_err(ExternalFileDropError::Clipboard)?;
    let Some(text) = text else {
        return Ok(());
    };
    let accepted = input_handler.update(cx, |handler, cx| {
        handler.binding() == binding
            && handler.emit_input_event(TerminalInputEvent::Paste(text), cx)
    });
    if accepted {
        Ok(())
    } else {
        Err(ExternalFileDropError::Unavailable)
    }
}
