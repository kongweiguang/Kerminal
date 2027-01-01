//! System file drag-and-drop coordinates and feedback for the RDP canvas.
//!
//! @author kongweiguang

use gpui_kit::{Context, ExternalPaths, Window};
use kerminal_application::connections::rdp_session::RdpInputCommand;

use super::{RdpSessionView, map_pointer};

/// File drop positions share geometry with the viewport scaling; falls back to the latest pointer or desktop center when over the black bars or before measurement.

pub(super) fn drop_files(
    view: &mut RdpSessionView,
    paths: &ExternalPaths,
    window: &mut Window,
    cx: &mut Context<RdpSessionView>,
) {
    if !view.is_connected() || view.metadata.resolution.0 == 0 || view.metadata.resolution.1 == 0 {
        return;
    }
    let paths = paths
        .paths()
        .iter()
        .filter(|path| !path.as_os_str().is_empty())
        .cloned()
        .collect::<Vec<_>>();
    if paths.is_empty() {
        return;
    }
    let (x, y) = map_pointer(view, window.mouse_position())
        .or(view.last_pointer)
        .unwrap_or((
            view.metadata.resolution.0 / 2,
            view.metadata.resolution.1 / 2,
        ));
    let (x, y) = (
        x.min(view.metadata.resolution.0 - 1),
        y.min(view.metadata.resolution.1 - 1),
    );
    let count = paths.len();
    let result = view
        .session
        .as_ref()
        .map(|session| session.try_send_input(RdpInputCommand::DropLocalFiles { paths, x, y }));
    match result {
        Some(Ok(())) => {
            view.invalidate_clipboard_digest(cx);
            window.focus(&view.focus, cx);
            view.clipboard_notice(
                crate::locale::text(
                    format!("正在发送 {count} 个文件到远端桌面…"),
                    format!("Sending {count} file(s) to remote desktop…"),
                ),
                cx,
            );
        }
        Some(Err(error)) => view.clipboard_notice(
            crate::locale::text(
                format!("发送文件失败：{}", error.public_message()),
                format!("Could not send files: {}", error.public_message()),
            ),
            cx,
        ),
        None => {}
    }
}
