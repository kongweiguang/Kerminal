//! 关键词动作从同代会话快照读取；标签提示与桌面通知共享有界去重。
//!
//! @author kongweiguang

use std::collections::HashMap;

use gpui_kit::Context;
use kerminal_application::{
    platform::DesktopNotificationEvent,
    preferences::settings::TerminalKeywordTriggerAction,
    sessions::{RenderSnapshotRequest, UiSessionBinding},
};
use kerminal_domain::{
    identity::{PaneId, SessionId, TabId},
    sessions::SessionOwner,
};

use super::RootView;
use crate::features::terminal_tools::keywords::{KeywordTrigger, KeywordTriggerTracker};

/// 一个会话最多一个在途读取；新输出只置 dirty，避免高频输出积累任务。
#[derive(Default)]
pub(super) struct KeywordTriggerRuntime {
    sessions: HashMap<SessionId, KeywordSession>,
    next_request: u64,
}

#[derive(Default)]
pub(super) struct KeywordSession {
    binding: Option<UiSessionBinding>,
    tracker: KeywordTriggerTracker,
    request: Option<u64>,
    dirty: bool,
}

impl RootView {
    /// 首帧建立历史基线，随后输出即使发生在后台标签也能被识别为新命中。
    ///
    /// @author kongweiguang
    pub(super) fn seed_keyword_trigger_snapshot(
        &mut self,
        session_id: &SessionId,
        snapshot: &kerminal_terminal::snapshot::RenderSnapshot,
        cx: &mut Context<Self>,
    ) {
        let Some(settings) = self
            .settings_snapshot
            .as_ref()
            .map(|settings| &settings.terminal.keyword_highlights)
        else {
            return;
        };
        if !settings.enabled
            || !settings.rules.iter().any(|rule| {
                rule.enabled && rule.trigger_action != TerminalKeywordTriggerAction::None
            })
        {
            return;
        }
        let state = self
            .keyword_triggers
            .sessions
            .entry(session_id.clone())
            .or_default();
        if let Err(error) = state.tracker.observe(settings, snapshot) {
            self.status = Some(error.into());
            cx.notify();
        }
    }

    /// 后台标签即使尚未创建输入实体也能读取同 owner 的快照；每次请求重新取得服务代次。
    ///
    /// @author kongweiguang
    pub(super) fn request_keyword_trigger_snapshot(
        &mut self,
        tab_id: TabId,
        pane_id: PaneId,
        session_id: SessionId,
        cx: &mut Context<Self>,
    ) {
        let Some(settings) = self
            .settings_snapshot
            .as_ref()
            .map(|settings| settings.terminal.keyword_highlights.clone())
        else {
            return;
        };
        if !settings.enabled
            || !settings.rules.iter().any(|rule| {
                rule.enabled && rule.trigger_action != TerminalKeywordTriggerAction::None
            })
            || self.workspace_runtime.session_for_pane(&pane_id) != Some(&session_id)
        {
            return;
        }
        let state = self
            .keyword_triggers
            .sessions
            .entry(session_id.clone())
            .or_default();
        if state.request.is_some() {
            state.dirty = true;
            return;
        }
        self.keyword_triggers.next_request =
            self.keyword_triggers.next_request.wrapping_add(1).max(1);
        let request = self.keyword_triggers.next_request;
        state.request = Some(request);
        let sessions = self.services.sessions.clone();
        let executor = self.services.executor.clone();
        let query_session = session_id.clone();
        let owner = SessionOwner::Ui {
            tab_id: tab_id.clone(),
            pane_id: pane_id.clone(),
        };
        cx.spawn(async move |root, cx| {
            let result = executor
                .run(move |_| async move {
                    let context = sessions
                        .terminal_command_context(query_session.clone())
                        .await?;
                    if context.session_id != query_session || context.owner != owner {
                        return Err(kerminal_application::AppError::conflict(
                            "终端关键词目标已变化",
                        ));
                    }
                    let binding = UiSessionBinding {
                        session_id: query_session,
                        owner,
                        session_generation: context.session_generation,
                    };
                    let snapshot = sessions
                        .render_snapshot_ui(binding.clone(), RenderSnapshotRequest::default())
                        .await?;
                    Ok((binding, snapshot))
                })
                .await;
            let _ = root.update(cx, |root, cx| {
                if root.workspace_runtime.session_for_pane(&pane_id) != Some(&session_id) {
                    root.keyword_triggers.sessions.remove(&session_id);
                    return;
                }
                let Some(state) = root
                    .keyword_triggers
                    .sessions
                    .get_mut(&session_id)
                    .filter(|state| state.request == Some(request))
                else {
                    return;
                };
                state.request = None;
                let settings_changed = root
                    .settings_snapshot
                    .as_ref()
                    .map(|current| &current.terminal.keyword_highlights)
                    != Some(&settings);
                let mut dirty = std::mem::take(&mut state.dirty) || settings_changed;
                let mut accepted_binding = None;
                let events = match result {
                    Ok((binding, _))
                        if root
                            .terminal_view_bindings
                            .get(&session_id)
                            .is_some_and(|current| current != &binding) =>
                    {
                        // 等待绑定同步或下一次输出，不能在旧代次仍安装时形成即时重试环。
                        dirty = false;
                        Vec::new()
                    }
                    Ok((binding, snapshot)) if !settings_changed => {
                        if state
                            .binding
                            .as_ref()
                            .is_some_and(|current| current != &binding)
                        {
                            state.tracker = KeywordTriggerTracker::default();
                        }
                        state.binding = Some(binding.clone());
                        accepted_binding = Some(binding);
                        match state.tracker.observe(&settings, &snapshot) {
                            Ok(events) => events,
                            Err(error) => {
                                root.status = Some(error.into());
                                Vec::new()
                            }
                        }
                    }
                    Ok(_) => Vec::new(),
                    Err(error)
                        if matches!(
                            error.public_code(),
                            kerminal_application::PublicErrorCode::Cancelled
                                | kerminal_application::PublicErrorCode::Conflict
                                | kerminal_application::PublicErrorCode::NotFound
                        ) =>
                    {
                        tracing::debug!(
                            event = "KEYWORD_SNAPSHOT_STALE",
                            code = error.public_code().as_str()
                        );
                        Vec::new()
                    }
                    Err(error) => {
                        root.status = Some(error.public_message().to_owned().into());
                        Vec::new()
                    }
                };
                if let Some(binding) = accepted_binding {
                    root.deliver_keyword_triggers(&tab_id, &binding, events, cx);
                }
                if dirty {
                    root.request_keyword_trigger_snapshot(tab_id, pane_id, session_id, cx);
                }
            });
        })
        .detach();
    }

    /// 微点只标记非活动标签；桌面通知复用共享窗口状态和终端冷却策略。
    ///
    /// @author kongweiguang
    fn deliver_keyword_triggers(
        &mut self,
        tab_id: &TabId,
        binding: &UiSessionBinding,
        events: Vec<KeywordTrigger>,
        cx: &mut Context<Self>,
    ) {
        for event in events {
            match event.action {
                TerminalKeywordTriggerAction::TabBadge => self
                    .workspace_tabs_view
                    .update(cx, |tabs, cx| tabs.mark_background_attention(tab_id, cx)),
                TerminalKeywordTriggerAction::Notify => {
                    let Some(notifications) = self.services.notifications.clone() else {
                        continue;
                    };
                    let executor = self.services.executor.clone();
                    let sessions = self.services.sessions.clone();
                    let binding = binding.clone();
                    let rule_id = event.rule_id;
                    let title = crate::locale::text("终端关键词", "Terminal keyword").to_string();
                    let body = crate::locale::text(
                        format!("终端输出命中关键词规则 {rule_id}。"),
                        format!("Terminal output matched keyword rule {rule_id}."),
                    )
                    .to_string();
                    cx.spawn(async move |_, _| {
                        let result = executor
                            .run(move |_| async move {
                                let current = sessions
                                    .terminal_command_context(binding.session_id.clone())
                                    .await?;
                                if current.session_id != binding.session_id
                                    || current.owner != binding.owner
                                    || current.session_generation != binding.session_generation
                                {
                                    return Err(kerminal_application::AppError::cancelled(
                                        "终端关键词目标已变化",
                                    ));
                                }
                                let visibility = notifications.window_visibility()?;
                                notifications
                                    .notify(
                                        DesktopNotificationEvent::TerminalNotification {
                                            session_id: binding.session_id,
                                            title: Some(title),
                                            body,
                                        },
                                        visibility,
                                    )
                                    .await?;
                                Ok(())
                            })
                            .await;
                        if let Err(error) = result {
                            tracing::warn!(
                                event = "KEYWORD_NOTIFICATION_FAILED",
                                code = error.public_code().as_str()
                            );
                        }
                    })
                    .detach();
                }
                TerminalKeywordTriggerAction::None => {}
            }
        }
    }

    /// 初次安装输入实体时保留同代后台基线；换代时丢弃旧快照和在途票据。
    ///
    /// @author kongweiguang
    pub(super) fn take_keyword_state_for_binding(
        &mut self,
        binding: &UiSessionBinding,
    ) -> Option<KeywordSession> {
        self.keyword_triggers
            .sessions
            .remove(&binding.session_id)
            .filter(|state| {
                state
                    .binding
                    .as_ref()
                    .is_none_or(|current| current == binding)
            })
    }

    /// 将同代基线放回会话表；后续读取仍使用原请求票据防止迟到结果交叉。
    ///
    /// @author kongweiguang
    pub(super) fn restore_keyword_state(
        &mut self,
        session_id: SessionId,
        state: Option<KeywordSession>,
    ) {
        if let Some(state) = state {
            self.keyword_triggers.sessions.insert(session_id, state);
        }
    }

    /// 重连或关闭时清除本会话的触发水位及在途结果，不能沿用旧代次。
    ///
    /// @author kongweiguang
    pub(super) fn invalidate_keyword_triggers(&mut self, session_id: &SessionId) {
        self.keyword_triggers.sessions.remove(session_id);
    }
}
