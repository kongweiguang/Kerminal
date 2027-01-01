//! Session binding and shell escaping boundaries for file drops onto the canvas.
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

/// The remote handler receives the raw local path and the pinned binding; before execution the host re-verifies the session generation and performs the upload or remote action.
pub(crate) type RemoteFileDropCallback =
    Arc<dyn Fn(&ExternalPaths, &UiSessionBinding, &mut Window, &mut App) + 'static>;

/// The host must provide a confirmed local shell dialect or a remote handler; the shell must never be guessed from the operating system.
#[allow(
    dead_code,
    reason = "wired to real session dialects and the SSH drop menu by follow-up workspace work"
)]
pub(crate) enum ExternalFileDropHandler {
    Local(RemoteShellDialect),
    Remote(RemoteFileDropCallback),
}

/// Input invalidation and path encoding failure are returned separately; callers must surface visible feedback to the user.
#[derive(Debug)]
pub(crate) enum ExternalFileDropError {
    Unavailable,
    Clipboard(terminal_clipboard::TerminalClipboardError),
}

impl ExternalFileDropError {
    /// Does not echo local file names back, avoiding sensitive paths in the status bar.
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

/// May only be called after the caller has confirmed the target is a local shell; reuses clipboard encoding and the pane-pinned binding.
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
