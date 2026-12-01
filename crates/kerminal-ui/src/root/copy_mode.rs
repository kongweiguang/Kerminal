//! Vi 复制模式只持有当前会话的快照状态，滚动和选择继续使用带 binding 的应用端口。
//!
//! @author kongweiguang

use gpui_kit::{
    AnyElement, ClipboardItem, Context, IntoElement as _, KeyDownEvent, ParentElement as _,
    SharedString, Styled as _, Window, div,
};
use kerminal_application::sessions::UiSessionBinding;
use kerminal_domain::{identity::SessionId, sessions::SessionOwner};
use kerminal_terminal::{
    copy_mode::{
        CopyModeAction, CopyModeExitReason, CopyModeKey, CopyModeSelectionMode, CopyModeState,
    },
    snapshot::{RenderSnapshot, TerminalPoint, TerminalSelection},
};

use super::{
    RootView,
    terminal_tools_runtime::{
        TerminalToolsRequestKind, TerminalToolsRequestPolicy, owner_is_current, resolve_owner,
    },
    terminal_viewport::{copy_frame_matches, verify_live_copy_frame},
};
use crate::theme::ThemeTokens;

/// 等待滚动回执时禁止继续推进词运动，直到同一 binding 的新视口被接受。
pub(super) struct KeyboardCopyMode {
    binding: UiSessionBinding,
    state: CopyModeState,
    pending_offset: Option<usize>,
}

impl KeyboardCopyMode {
    /// 角标从原绑定的选区状态直接取文案，分屏或重连后沿用的会话名不足以识别目标。
    ///
    /// @author kongweiguang
    fn overlay_label(&self, binding: &UiSessionBinding) -> Option<SharedString> {
        if &self.binding != binding {
            return None;
        }
        Some(match self.state.selection_mode() {
            CopyModeSelectionMode::None => crate::locale::text("复制", "COPY"),
            CopyModeSelectionMode::Character => crate::locale::text("字符选区", "CHAR"),
            CopyModeSelectionMode::Line => crate::locale::text("行选区", "LINE"),
            CopyModeSelectionMode::Block => crate::locale::text("块选区", "BLOCK"),
        })
    }
}

impl RootView {
    /// 只在原画布右上角绘制只读提示，保留终端网格尺寸和复制模式的键盘焦点。
    ///
    /// @author kongweiguang
    pub(super) fn render_keyboard_copy_overlay(
        &self,
        binding: &UiSessionBinding,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let label = self.copy_mode.as_ref()?.overlay_label(binding)?;
        let theme = ThemeTokens::current(window, cx);
        Some(
            div()
                .absolute()
                .cursor_default()
                .top(theme.metrics.gap)
                .right(theme.metrics.gap)
                .max_w_full()
                .flex()
                .items_center()
                .gap_2()
                .px_2()
                .py_1()
                .rounded_full()
                .border_1()
                .border_color(theme.border)
                .bg(theme.floating_surface)
                .whitespace_nowrap()
                .text_size(theme.text_xs)
                .child(div().flex_shrink_0().text_color(theme.accent).child(label))
                .child(
                    div()
                        .min_w_0()
                        .truncate()
                        .text_color(theme.muted)
                        .child("hjkl · v/V/Ctrl+V · y · Esc"),
                )
                .into_any_element(),
        )
    }

    /// 进入或退出当前 pane 的复制状态（含断开/退出后的只读历史终端）；重连和换焦点不能复用旧网格坐标。
    ///
    /// @author kongweiguang
    pub(super) fn toggle_keyboard_copy_mode(&mut self, cx: &mut Context<Self>) {
        let Some(binding) = self
            .logical_focused_pane_binding(cx)
            .or_else(|| self.logical_focused_terminal_view_binding(cx))
        else {
            return;
        };
        if self
            .copy_mode
            .as_ref()
            .is_some_and(|mode| mode.binding == binding)
        {
            self.copy_mode = None;
            if let Some(snapshot) = self.terminal_snapshot_for_binding(&binding).cloned() {
                self.update_keyboard_copy_selection(&binding, &snapshot, None, false, cx);
            }
        } else if let Some(snapshot) = self.terminal_snapshot_for_binding(&binding) {
            let state = CopyModeState::new(snapshot);
            self.quick_select = None;
            self.copy_mode = Some(KeyboardCopyMode {
                binding,
                state,
                pending_offset: None,
            });
        }
        self.refresh_transient_terminal(cx);
    }

    /// 复制模式拥有所有按键；无效按键也不得穿透到 PTY，Escape 随时允许取消滚动等待。
    ///
    /// @author kongweiguang
    pub(super) fn handle_keyboard_copy_key(
        &mut self,
        binding: &UiSessionBinding,
        event: &KeyDownEvent,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(mut mode) = self.copy_mode.take() else {
            return false;
        };
        if &mode.binding != binding {
            self.refresh_transient_terminal(cx);
            return false;
        }
        let Some(snapshot) = self.terminal_snapshot_for_binding(binding).cloned() else {
            self.refresh_transient_terminal(cx);
            return true;
        };
        let key = copy_key(event);
        if mode.pending_offset.is_some() && key != Some(CopyModeKey::Escape) {
            self.copy_mode = Some(mode);
            return true;
        }
        let action = key.map_or(CopyModeAction::None, |key| {
            mode.state.handle_key(key, &snapshot)
        });
        self.finish_keyboard_copy_step(mode, &snapshot, action, cx);
        true
    }

    /// 已接受的同代快照用于恢复跨视口词运动；滚动失败时 Escape 仍能退出等待。
    ///
    /// @author kongweiguang
    pub(super) fn resume_keyboard_copy_after_snapshot(
        &mut self,
        binding: &UiSessionBinding,
        cx: &mut Context<Self>,
    ) {
        let Some(mut mode) = self.copy_mode.take() else {
            return;
        };
        if &mode.binding != binding {
            self.copy_mode = Some(mode);
            return;
        }
        let Some(snapshot) = self.terminal_snapshot_for_binding(binding).cloned() else {
            return;
        };
        if mode
            .pending_offset
            .is_some_and(|offset| snapshot.scrollback_offset != offset)
        {
            self.copy_mode = Some(mode);
            return;
        }
        mode.pending_offset = None;
        let action = mode.state.resume(&snapshot);
        self.finish_keyboard_copy_step(mode, &snapshot, action, cx);
    }

    /// 按键和异步快照都可能发现可见行已替换，须先消费退出原因再决定是否向引擎提交选择。
    ///
    /// @author kongweiguang
    fn finish_keyboard_copy_step(
        &mut self,
        mode: KeyboardCopyMode,
        snapshot: &RenderSnapshot,
        action: CopyModeAction,
        cx: &mut Context<Self>,
    ) {
        if copy_witness_expired(&mode.state) {
            self.copy_mode = None;
            self.status = Some(expired_copy_notice());
        } else {
            let binding = mode.binding.clone();
            self.copy_mode = Some(mode);
            self.apply_keyboard_copy_action(&binding, snapshot, action, cx);
        }
        self.refresh_transient_terminal(cx);
    }

    /// 光标仅对同一可见绑定投影，不能从旧 pane 获取当前坐标。
    ///
    /// @author kongweiguang
    pub(super) fn keyboard_copy_cursor(
        &self,
        binding: Option<&UiSessionBinding>,
    ) -> Option<TerminalPoint> {
        self.copy_mode
            .as_ref()
            .filter(|mode| Some(&mode.binding) == binding)
            .map(|mode| mode.state.cursor())
    }

    /// 选区在本地快照中即时显示；只有确认复制时才提交引擎，避免快速移动时旧异步选择覆盖新位置。
    ///
    /// @author kongweiguang
    pub(super) fn keyboard_copy_snapshot(
        &self,
        binding: Option<&UiSessionBinding>,
        mut snapshot: RenderSnapshot,
    ) -> RenderSnapshot {
        if let Some(mode) = self
            .copy_mode
            .as_ref()
            .filter(|mode| Some(&mode.binding) == binding)
        {
            snapshot.selection = mode.state.selection();
        }
        snapshot
    }

    /// 消息与失焦处理共用绑定门禁，避免平台文本绕过复制模式的键盘拦截。
    ///
    /// @author kongweiguang
    pub(super) fn keyboard_copy_blocks_input(&self, binding: &UiSessionBinding) -> bool {
        self.copy_mode
            .as_ref()
            .is_some_and(|mode| &mode.binding == binding)
    }

    /// 会话关闭、重连或失焦立即撤销本地模式，但不推测当前新会话。
    ///
    /// @author kongweiguang
    pub(super) fn cancel_keyboard_copy_for_session(
        &mut self,
        session_id: &SessionId,
        cx: &mut Context<Self>,
    ) {
        if self
            .copy_mode
            .as_ref()
            .is_some_and(|mode| &mode.binding.session_id == session_id)
        {
            self.copy_mode = None;
            self.refresh_transient_terminal(cx);
        }
    }

    /// 滚动排入既有 FIFO；选择提交使用引擎 revision 复核，复制仅在同代回执后改剪贴板。
    ///
    /// @author kongweiguang
    fn apply_keyboard_copy_action(
        &mut self,
        binding: &UiSessionBinding,
        snapshot: &RenderSnapshot,
        action: CopyModeAction,
        cx: &mut Context<Self>,
    ) {
        match action {
            CopyModeAction::None | CopyModeAction::MoveCursor => {}
            CopyModeAction::ScrollTo(offset) => {
                if self.handle_terminal_viewport_scroll(binding.clone(), offset, cx) {
                    if let Some(mode) = self.copy_mode.as_mut() {
                        mode.pending_offset = Some(offset);
                    }
                } else {
                    self.copy_mode = None;
                    self.status = Some(crate::locale::text(
                        "终端视口已变化，复制模式已退出。",
                        "The terminal viewport changed; Copy Mode exited.",
                    ));
                }
            }
            CopyModeAction::UpdateSelection(_) => {}
            CopyModeAction::CopyAndExit(selection) => {
                self.copy_mode = None;
                self.update_keyboard_copy_selection(binding, snapshot, Some(selection), true, cx);
            }
            CopyModeAction::Exit => {
                self.copy_mode = None;
                self.update_keyboard_copy_selection(binding, snapshot, None, false, cx);
            }
        }
    }

    /// 选择与复制按同一 owner 串行，取消或新网格 revision 会阻止旧结果覆盖用户剪贴板。
    ///
    /// @author kongweiguang
    fn update_keyboard_copy_selection(
        &mut self,
        binding: &UiSessionBinding,
        snapshot: &RenderSnapshot,
        selection: Option<TerminalSelection>,
        copy: bool,
        cx: &mut Context<Self>,
    ) {
        let source = match &binding.owner {
            SessionOwner::Ui { .. } => self.workspace_tools.get(&binding.session_id).cloned(),
            SessionOwner::Agent { .. } => self.agent_terminal_tools.clone(),
            SessionOwner::Mcp | SessionOwner::Service { .. } => None,
        };
        let Some(source) = source else {
            return;
        };
        let Some(owner) = resolve_owner(self, &source, &binding.session_id, cx) else {
            return;
        };
        self.terminal_tools_runtime
            .cancel(&owner, TerminalToolsRequestKind::Copy);
        let Some(ticket) = self.terminal_tools_runtime.begin(
            owner,
            TerminalToolsRequestKind::Selection,
            None,
            TerminalToolsRequestPolicy::ReplaceCancellable,
        ) else {
            return;
        };
        let Some(cancel) = self.terminal_tools_runtime.cancellation_token(&ticket) else {
            return;
        };
        let sessions = self.services.sessions.clone();
        let executor = self.services.executor.clone();
        let binding = binding.clone();
        let callback_binding = binding.clone();
        let callback_ticket = ticket.clone();
        let revision = snapshot.revision;
        let captured = snapshot.clone();
        let query_frame = captured.clone();
        let task = cx.spawn(async move |root, cx| {
            let result = executor
                .run_cancellable(cancel, move |cancel| async move {
                    if copy {
                        verify_live_copy_frame(sessions.as_ref(), &binding, &query_frame).await?;
                    }
                    sessions
                        .set_ui_selection_cancellable_with_revision(
                            binding.clone(),
                            selection,
                            None,
                            Some(revision),
                            cancel.clone(),
                        )
                        .await?;
                    if copy {
                        let text = sessions.selected_text_ui(binding.clone()).await?;
                        verify_live_copy_frame(sessions.as_ref(), &binding, &query_frame).await?;
                        Ok(text)
                    } else {
                        Ok(None)
                    }
                })
                .await;
            let _ = root.update(cx, |root, cx| {
                if !root.terminal_tools_runtime.is_current(&callback_ticket) {
                    return;
                }
                let current = owner_is_current(root, &callback_ticket.owner, cx)
                    && root
                        .terminal_view_bindings
                        .get(&callback_binding.session_id)
                        == Some(&callback_binding);
                root.terminal_tools_runtime
                    .finish_selection(&callback_ticket, current && result.is_ok());
                if !current {
                    return;
                }
                if result.is_ok() {
                    root.terminal_tools_runtime.set_confirmed_selection_present(
                        &callback_ticket.owner,
                        selection.is_some(),
                    );
                    root.request_visible_snapshot_for_session(&callback_binding.session_id, cx);
                }
                match result {
                    Ok(Some(text))
                        if copy
                            && root.logical_focused_pane_binding(cx).as_ref()
                                == Some(&callback_binding) =>
                    {
                        if root
                            .terminal_snapshot_for_binding(&callback_binding)
                            .is_some_and(|frame| copy_frame_matches(&captured, frame))
                        {
                            cx.write_to_clipboard(ClipboardItem::new_string(text));
                        } else {
                            root.status = Some(expired_copy_notice());
                        }
                    }
                    Err(error)
                        if error.public_code()
                            != kerminal_application::PublicErrorCode::Cancelled =>
                    {
                        root.status = Some(
                            if copy
                                && error.public_code()
                                    == kerminal_application::PublicErrorCode::Conflict
                            {
                                expired_copy_notice()
                            } else {
                                error.public_message().to_owned().into()
                            },
                        );
                    }
                    _ => {}
                }
                cx.notify();
            });
        });
        self.terminal_tools_runtime.install_task(&ticket, task);
    }
}

/// 网格变化、内容替换或坐标无法验证时提示；用户主动退出须继续处理对应的按键动作。
fn copy_witness_expired(state: &CopyModeState) -> bool {
    matches!(
        state.exit_reason(),
        Some(
            CopyModeExitReason::GridChanged
                | CopyModeExitReason::ContentChanged
                | CopyModeExitReason::UnverifiedPosition
        )
    )
}

/// 同一提示涵盖状态机检测与写入前的运行态复核，明确说明剪贴板结果。
fn expired_copy_notice() -> gpui_kit::SharedString {
    crate::locale::text(
        "可见终端内容已变化，复制模式已退出，未复制。",
        "Visible terminal content changed. Copy Mode exited without copying.",
    )
}

#[cfg(test)]
#[path = "../../tests/unit/root_copy_mode_wp3b.rs"]
mod tests;

/// 字符使用平台给出的大小写，控制组合只识别状态机支持的按键，其他组合保持本地消费。
///
/// @author kongweiguang
fn copy_key(event: &KeyDownEvent) -> Option<CopyModeKey> {
    let modifiers = event.keystroke.modifiers;
    if modifiers.alt || modifiers.platform {
        return None;
    }
    let key = event.keystroke.key.as_str();
    if key.eq_ignore_ascii_case("escape") && !modifiers.control {
        return Some(CopyModeKey::Escape);
    }
    if key.eq_ignore_ascii_case("enter") && !modifiers.control {
        return Some(CopyModeKey::Enter);
    }
    if !modifiers.control {
        match key.to_ascii_lowercase().as_str() {
            "left" => return Some(CopyModeKey::Left),
            "right" => return Some(CopyModeKey::Right),
            "up" => return Some(CopyModeKey::Up),
            "down" => return Some(CopyModeKey::Down),
            _ => {}
        }
    }
    let text = if modifiers.control {
        key
    } else {
        event.keystroke.key_char.as_deref().unwrap_or(key)
    };
    let mut chars = text.chars();
    let mut character = chars.next()?;
    if chars.next().is_some() {
        return None;
    }
    if modifiers.shift && character.is_ascii_lowercase() {
        character = character.to_ascii_uppercase();
    }
    Some(if modifiers.control {
        CopyModeKey::Control(character)
    } else {
        CopyModeKey::Character(character)
    })
}
