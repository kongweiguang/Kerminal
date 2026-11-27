//! 终端快捷键的录制状态查询与格式选择，复用工具视图的日志用例门禁。
//!
//! @author kongweiguang

use gpui_kit::{
    App, Context, Entity, ParentElement as _, Styled as _, Window,
    component::{
        WindowExt as _,
        button::{Button, ButtonVariants as _},
    },
    div,
};
use kerminal_application::sessions::{UiSessionBinding, logging::SessionLogFormat};
use kerminal_domain::sessions::SessionOwner;

use crate::features::terminal_tools::TerminalToolsView;

use super::{
    RootView,
    terminal_tool_actions::{LogAction, run_log_action},
    terminal_tools_runtime::{
        TerminalToolsRequestKind, TerminalToolsRequestPolicy, owner_is_current, resolve_owner,
    },
};

impl RootView {
    /// 查询真实录制状态后再决定停止或选择格式；查询和确认均固定原 pane、实体及会话代次。
    ///
    /// @author kongweiguang
    pub(super) fn toggle_keyboard_session_log(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(binding) = self.logical_focused_pane_binding(cx) else {
            self.status = Some(crate::locale::text(
                "当前没有可录制的终端。",
                "There is no focused terminal to record.",
            ));
            cx.notify();
            return;
        };
        let source = match &binding.owner {
            SessionOwner::Ui { .. } => self.workspace_tools.get(&binding.session_id).cloned(),
            SessionOwner::Agent { .. } => self.agent_terminal_tools.clone(),
            SessionOwner::Mcp | SessionOwner::Service { .. } => None,
        };
        let Some(source) = source else {
            return;
        };
        let Some(logs) = self.services.session_logs.clone() else {
            self.status = Some(crate::locale::text(
                "终端录制不可用。",
                "Terminal recording is unavailable.",
            ));
            cx.notify();
            return;
        };
        if window.has_active_dialog(cx) || window.has_active_prompt() {
            return;
        }
        let Some(owner) = resolve_owner(self, &source, &binding.session_id, cx) else {
            return;
        };
        let Some(ticket) = self.terminal_tools_runtime.begin(
            owner,
            TerminalToolsRequestKind::LogMutation,
            None,
            TerminalToolsRequestPolicy::RejectWhileRunning,
        ) else {
            return;
        };
        let executor = self.services.executor.clone();
        let request_session = binding.session_id.clone();
        let callback_ticket = ticket.clone();
        let task = cx.spawn_in(window, async move |root, cx| {
            let result = executor
                .run(move |cancel| async move { logs.state(cancel, request_session).await })
                .await;
            let _ = cx.update(|window, app| {
                root.update(app, |root, cx| {
                    if !root.terminal_tools_runtime.is_current(&callback_ticket) {
                        return;
                    }
                    root.terminal_tools_runtime.finish(&callback_ticket);
                    if !owner_is_current(root, &callback_ticket.owner, cx)
                        || !log_target_is_current(root, &binding, &source, cx)
                    {
                        return;
                    }
                    match result {
                        Ok(state) if state.active => {
                            run_log_action(root, source, binding.session_id, LogAction::Stop, cx)
                        }
                        Ok(_) if !window.has_active_dialog(cx) && !window.has_active_prompt() => {
                            open_log_format_dialog(binding, source, window, cx);
                        }
                        Ok(_) => {}
                        Err(error) => {
                            root.status = Some(error.public_message().to_owned().into());
                            cx.notify();
                        }
                    }
                })
            });
        });
        self.terminal_tools_runtime.install_task(&ticket, task);
    }
}

/// 确认和异步回执只作用于发起时同一活动输入绑定及工具实体。
///
/// @author kongweiguang
fn log_target_is_current(
    root: &RootView,
    binding: &UiSessionBinding,
    source: &Entity<TerminalToolsView>,
    cx: &Context<RootView>,
) -> bool {
    root.logical_focused_pane_binding(cx).as_ref() == Some(binding)
        && root.terminal_snapshot_for_binding(binding).is_some()
        && resolve_owner(root, source, &binding.session_id, cx).is_some()
}

/// 选择格式只产生一次明确的启动意图；对话框关闭后由工具日志门禁处理错误与状态回读。
///
/// @author kongweiguang
fn open_log_format_dialog(
    binding: UiSessionBinding,
    source: Entity<TerminalToolsView>,
    window: &mut Window,
    cx: &mut Context<RootView>,
) {
    let root = cx.entity().downgrade();
    window.open_dialog(cx, move |dialog, _, _| {
        let text_root = root.clone();
        let cast_root = root.clone();
        let enter_root = root.clone();
        let text_binding = binding.clone();
        let cast_binding = binding.clone();
        let enter_binding = binding.clone();
        let text_source = source.clone();
        let cast_source = source.clone();
        let enter_source = source.clone();
        dialog
            .centered()
            .close_button(false)
            .overlay_closable(false)
            .title(crate::locale::text(
                "选择录制格式",
                "Choose recording format",
            ))
            .footer(
                div()
                    .flex()
                    .justify_end()
                    .gap_2()
                    .child(
                        Button::new("keyboard-log-cancel")
                            .label(crate::locale::text("取消", "Cancel"))
                            .on_click(|_, window, app| window.close_dialog(app)),
                    )
                    .child(
                        Button::new("keyboard-log-cast")
                            .label(crate::locale::text(
                                "终端回放 (.cast)",
                                "Terminal replay (.cast)",
                            ))
                            .on_click(move |_, window, app| {
                                start_selected_log(
                                    &cast_root,
                                    &cast_binding,
                                    &cast_source,
                                    SessionLogFormat::AsciicastV2,
                                    app,
                                );
                                window.close_dialog(app);
                            }),
                    )
                    .child(
                        Button::new("keyboard-log-text")
                            .primary()
                            .label(crate::locale::text("纯文本", "Plain text"))
                            .on_click(move |_, window, app| {
                                start_selected_log(
                                    &text_root,
                                    &text_binding,
                                    &text_source,
                                    SessionLogFormat::PlainText,
                                    app,
                                );
                                window.close_dialog(app);
                            }),
                    ),
            )
            .on_ok(move |_, window, app| {
                start_selected_log(
                    &enter_root,
                    &enter_binding,
                    &enter_source,
                    SessionLogFormat::PlainText,
                    app,
                );
                window.close_dialog(app);
                false
            })
            .on_cancel(|_, window, app| {
                window.close_dialog(app);
                false
            })
    });
}

/// 用户决定可能晚于换标签或重连，提交前拒绝过期目标而不转投当前终端。
///
/// @author kongweiguang
fn start_selected_log(
    root: &gpui_kit::WeakEntity<RootView>,
    binding: &UiSessionBinding,
    source: &Entity<TerminalToolsView>,
    format: SessionLogFormat,
    app: &mut App,
) {
    let Some(root) = root.upgrade() else {
        return;
    };
    root.update(app, |root, cx| {
        if log_target_is_current(root, binding, source, cx) {
            run_log_action(
                root,
                source.clone(),
                binding.session_id.clone(),
                LogAction::Start(format),
                cx,
            );
        } else {
            root.status = Some(crate::locale::text(
                "录制目标已变化，未开始录制。",
                "The recording target changed; recording was not started.",
            ));
            cx.notify();
        }
    });
}
