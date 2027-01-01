//! 将共享会话宿主信号投影到所属窗口；系统通知继续由桌面桥独立处理。
//!
//! @author kongweiguang

use std::collections::HashMap;

use gpui_kit::{ClipboardItem, Context, Window};
use kerminal_application::{
    preferences::{SettingsSnapshot, settings::TerminalBellMode},
    sessions::TerminalHostSignal,
};
use kerminal_domain::identity::SessionId;

use super::{RootView, RuntimePanePhase};

impl RootView {
    /// 监听任务由窗口持有，接收器只保存有界广播；窗口释放时停止等待，不建立额外运行时。
    ///
    /// @author kongweiguang
    pub(super) fn start_host_signal_listener(&mut self, window: &Window, cx: &mut Context<Self>) {
        if self.host_signal_task.is_some() {
            return;
        }
        let mut signals = self.services.sessions.subscribe_host_signals();
        let sessions = self.services.sessions.clone();
        let executor = self.services.executor.clone();
        self.host_signal_task = Some(cx.spawn_in(window, async move |root, cx| {
            loop {
                let signal = match signals.recv().await {
                    Ok(signal) => signal,
                    Err(error) => {
                        if signals.is_closed() && signals.is_empty() {
                            break;
                        }
                        tracing::warn!(event = "UI_TERMINAL_HOST_SIGNALS_LAGGED", %error);
                        continue;
                    }
                };
                // 读取运行时真实代次后再投回窗口，避免队列中的旧连接信号命中重连后的 pane。
                let (session_id, _) = signal.session_identity();
                let session_id = session_id.clone();
                let sessions = sessions.clone();
                match executor
                    .run(
                        move |_| async move { sessions.terminal_command_context(session_id).await },
                    )
                    .await
                {
                    Ok(context) if signal.matches_session_context(&context) => {}
                    Ok(_) => continue,
                    Err(error) => {
                        tracing::warn!(
                            event = "UI_TERMINAL_SIGNAL_GENERATION_UNAVAILABLE",
                            code = error.public_code().as_str()
                        );
                        continue;
                    }
                }
                let active = cx.update(|window, app| {
                    root.update(app, |root, cx| {
                        if root.host_shutdown_requested {
                            return false;
                        }
                        root.handle_host_signal(signal, true, window, cx);
                        true
                    })
                });
                if !matches!(active, Ok(Ok(true))) {
                    break;
                }
            }
        }));
    }

    /// 仅消费本窗口仍拥有的活动会话；区分是否已通过 `SessionService::terminal_command_context` 核实权威代次，
    /// 已核实权威代次的后台标签即使尚未挂载前景 `terminal_view_bindings`，仍可正常触发后台提醒点与 OSC 52。
    ///
    /// @author kongweiguang
    fn handle_host_signal(
        &mut self,
        signal: TerminalHostSignal,
        context_verified: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let (session_id, session_generation) = signal.session_identity();
        if !self.owns_active_host_signal_session(session_id, session_generation, context_verified) {
            return;
        }
        let bell_enabled = self
            .settings_snapshot
            .as_ref()
            .is_some_and(|settings| settings.terminal.bell_mode != TerminalBellMode::None);
        if (matches!(&signal, TerminalHostSignal::CommandCompleted { .. })
            || (matches!(&signal, TerminalHostSignal::Bell { .. }) && bell_enabled))
            && let Some(tab_id) = self
                .workspace_runtime
                .pane_for_session(session_id)
                .and_then(|pane_id| self.workspace_runtime.pane(pane_id))
                .map(|pane| pane.tab_id.clone())
        {
            self.workspace_tabs_view
                .update(cx, |tabs, cx| tabs.mark_background_attention(&tab_id, cx));
        }
        match signal {
            TerminalHostSignal::ClipboardWrite { text, .. } => {
                if allows_clipboard_write(self.settings_snapshot.as_ref()) {
                    cx.write_to_clipboard(ClipboardItem::new_string(text));
                    self.status = Some(crate::locale::text(
                        "终端内容已复制到剪贴板。",
                        "Terminal content copied to the clipboard.",
                    ));
                    cx.notify();
                }
            }
            TerminalHostSignal::Bell { session_id, .. } => {
                let Some(settings) = self.settings_snapshot.as_ref() else {
                    return;
                };
                match settings.terminal.bell_mode {
                    TerminalBellMode::Visual
                        if crate::ui_motion::motion_allowed(cx.reduce_motion()) =>
                    {
                        self.activate_visual_bell(session_id, window, cx);
                    }
                    TerminalBellMode::Sound => window.play_system_bell(),
                    TerminalBellMode::None
                    | TerminalBellMode::Visual
                    | TerminalBellMode::Notification => {}
                }
            }
            // 桌面通知桥已有唯一订阅，不在每个窗口重复发送。
            TerminalHostSignal::DesktopNotification { .. }
            | TerminalHostSignal::CommandCompleted { .. } => {}
        }
    }

    /// 优先核对前景 `terminal_view_bindings` 代次；后台恢复或后台重连的标签有意不挂载前景绑定，
    /// 当外层监听已通过运行时 `terminal_command_context` 核实代次且会话归属本窗口 Ready pane/Agent 时放行。
    ///
    /// @author kongweiguang
    fn owns_active_host_signal_session(
        &self,
        session_id: &SessionId,
        session_generation: u64,
        context_verified: bool,
    ) -> bool {
        match self.terminal_view_bindings.get(session_id) {
            Some(binding) if binding.session_generation != session_generation => return false,
            Some(_) => {}
            None if !context_verified => return false,
            None => {}
        }
        let workspace = self
            .workspace_runtime
            .pane_for_session(session_id)
            .and_then(|pane_id| self.workspace_runtime.pane(pane_id))
            .is_some_and(|pane| {
                pane.phase == RuntimePanePhase::Ready
                    && pane.session_id.as_ref() == Some(session_id)
            });
        let agent = self.agent_terminal_session_id.as_ref() == Some(session_id);
        workspace || agent
    }

    /// 每次响铃延长自己的可见期，旧计时器不能提前清除新一轮反馈。
    ///
    /// @author kongweiguang
    fn activate_visual_bell(
        &mut self,
        session_id: SessionId,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        self.visual_bell_generation = self.visual_bell_generation.wrapping_add(1).max(1);
        let generation = self.visual_bell_generation;
        self.visual_bells.insert(session_id.clone(), generation);
        if !self.notify_terminal_pane_view_visual_bell(&session_id, true, cx) {
            cx.notify();
        }
        cx.spawn_in(window, async move |root, cx| {
            cx.background_executor()
                .timer(crate::theme::UI_TRANSITION_DURATION)
                .await;
            let _ = cx.update(|_, app| {
                root.update(app, |root, cx| {
                    if expire_visual_bell(&mut root.visual_bells, &session_id, generation)
                        && !root.notify_terminal_pane_view_visual_bell(&session_id, false, cx)
                    {
                        cx.notify();
                    }
                })
            });
        })
        .detach();
    }
}

/// 设置尚未加载或明确禁用时都拒绝剪贴板写入，避免启动期绕过用户选择。
///
/// @author kongweiguang
fn allows_clipboard_write(settings: Option<&SettingsSnapshot>) -> bool {
    settings.is_some_and(|settings| settings.terminal.osc52_clipboard_write)
}

/// 只清除计时器所属的那次响铃，避免较旧的回执截断新的视觉反馈。
///
/// @author kongweiguang
fn expire_visual_bell(
    bells: &mut HashMap<SessionId, u64>,
    session_id: &SessionId,
    generation: u64,
) -> bool {
    if bells.get(session_id) != Some(&generation) {
        return false;
    }
    bells.remove(session_id);
    true
}

#[cfg(test)]
#[path = "../../tests/unit/root_host_signals.rs"]
mod tests;
