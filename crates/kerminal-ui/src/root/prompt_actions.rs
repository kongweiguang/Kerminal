//! Shell 提示符导航与最近命令输出复制使用真实集成标记，不从屏幕文本推测边界。
//!
//! @author kongweiguang

use gpui_kit::{ClipboardItem, Context};
use kerminal_application::{AppError, sessions::UiSessionBinding};

use super::RootView;

#[cfg(test)]
#[path = "../../tests/unit/root_prompt_actions_wp3b.rs"]
mod tests;

/// 输出拷贝有界，避免大型结果无限占用界面进程和系统剪贴板。
const MAX_COMMAND_OUTPUT_BYTES: usize = 1024 * 1024;

/// 从同一快照的全部有效提示符计算相邻视口，滚动提交仍走 binding 的会话队列。
///
/// @author kongweiguang
fn adjacent_prompt_offset(
    markers: &[kerminal_terminal::snapshot::TerminalPromptMarker],
    current: usize,
    previous: bool,
) -> Option<usize> {
    if previous {
        markers
            .iter()
            .filter_map(|marker| usize::try_from(-i128::from(marker.absolute_line)).ok())
            .filter(|offset| *offset > current)
            .min()
    } else if current == 0 {
        None
    } else {
        markers
            .iter()
            .filter_map(|marker| usize::try_from((-i128::from(marker.absolute_line)).max(0)).ok())
            .filter(|offset| *offset < current)
            .max()
            .or(Some(0))
    }
}

impl RootView {
    /// 提示符位置只取同代快照，实际滚动通过带 binding 的 FIFO 入队，避免跳到重连后的新会话。
    ///
    /// @author kongweiguang
    pub(super) fn jump_to_adjacent_prompt(&mut self, previous: bool, cx: &mut Context<Self>) {
        let Some(binding) = self.logical_focused_terminal_view_binding(cx) else {
            return;
        };
        let offset = self
            .terminal_snapshot_for_binding(&binding)
            .and_then(|snapshot| {
                adjacent_prompt_offset(
                    &snapshot.prompt_markers,
                    snapshot.scrollback_offset,
                    previous,
                )
            });
        if let Some(offset) = offset {
            self.handle_terminal_viewport_scroll(binding, offset, cx);
        } else {
            self.status = Some(crate::locale::text(
                "没有找到相邻提示符。",
                "No adjacent prompt was found.",
            ));
            cx.notify();
        }
    }

    /// 读取前后核对 session generation，回执再核对原焦点，避免复制重连后新会话的输出。
    ///
    /// @author kongweiguang
    pub(super) fn copy_last_command_output(&mut self, cx: &mut Context<Self>) {
        let Some(binding) = self.logical_focused_terminal_view_binding(cx) else {
            return;
        };
        if self.terminal_snapshot_for_binding(&binding).is_none() {
            return;
        }
        let sessions = self.services.sessions.clone();
        let executor = self.services.executor.clone();
        let callback_binding = binding.clone();
        cx.spawn(async move |root, cx| {
            let result = executor
                .run(move |cancel| async move {
                    let context = sessions
                        .terminal_command_context(binding.session_id.clone())
                        .await?;
                    if cancel.is_cancelled() {
                        return Err(AppError::cancelled("终端操作已取消"));
                    }
                    if !binding_matches_context(&binding, &context) {
                        return Err(AppError::conflict("终端已重连，请重新执行操作"));
                    }
                    let text = sessions
                        .last_command_output(binding.session_id.clone(), MAX_COMMAND_OUTPUT_BYTES)
                        .await?;
                    let current = sessions
                        .terminal_command_context(binding.session_id.clone())
                        .await?;
                    if !binding_matches_context(&binding, &current) {
                        return Err(AppError::conflict("终端已重连，请重新执行操作"));
                    }
                    Ok(text)
                })
                .await;
            let _ = root.update(cx, |root, cx| {
                if root.logical_focused_terminal_view_binding(cx).as_ref()
                    != Some(&callback_binding)
                    || root
                        .terminal_snapshot_for_binding(&callback_binding)
                        .is_none()
                {
                    return;
                }
                match result {
                    Ok(Some(text)) => cx.write_to_clipboard(ClipboardItem::new_string(text)),
                    Ok(None) => {
                        root.status = Some(crate::locale::text(
                            "没有可复制的完整命令输出。",
                            "There is no completed command output to copy.",
                        ))
                    }
                    Err(error) => root.status = Some(error.public_message().to_owned().into()),
                }
                cx.notify();
            });
        })
        .detach();
    }
}

/// 只有服务返回的上下文完整匹配才使用结果；相同 session ID 不代表重连前的目标仍有效。
///
/// @author kongweiguang
fn binding_matches_context(
    binding: &UiSessionBinding,
    context: &kerminal_application::sessions::TerminalCommandContext,
) -> bool {
    binding.session_id == context.session_id
        && binding.owner == context.owner
        && binding.session_generation == context.session_generation
}
