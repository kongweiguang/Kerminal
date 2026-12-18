//! 关键词动作从同代会话快照读取；标签提示与桌面通知共享有界去重。
//!
//! @author kongweiguang

use std::collections::HashMap;

use gpui_kit::Context;
use kerminal_application::{
    platform::DesktopNotificationEvent,
    preferences::{TerminalKeywordHighlightSettings, settings::TerminalKeywordTriggerAction},
    sessions::{RenderSnapshotRequest, TerminalCommandContext, UiSessionBinding},
};
use kerminal_domain::{
    identity::{PaneId, SessionId, TabId},
    sessions::SessionOwner,
};
use kerminal_terminal::snapshot::RenderSnapshot;

use super::RootView;
use crate::features::terminal_tools::keywords::{KeywordTrigger, KeywordTriggerTracker};

/// 同一会话重连后 binding 代次递增；迟到的旧代快照不能覆盖新基线或触发幽灵通知。
fn snapshot_binding_is_stale(
    current: Option<&UiSessionBinding>,
    incoming: &UiSessionBinding,
) -> bool {
    current.is_some_and(|current| {
        current != incoming && incoming.session_generation < current.session_generation
    })
}

/// 同一会话的屏幕状态；`grid_epoch` 为 None 表示运行时上下文不提供网格水位。
#[derive(Clone, Debug, Eq, PartialEq)]
struct KeywordScreenState {
    session_id: SessionId,
    screen_epoch: u64,
    grid_epoch: Option<u64>,
    alternate_screen: bool,
}

impl KeywordScreenState {
    /// 会话、屏幕/网格代次与备用屏状态一致；普通输出 revision 不参与身份比较。
    fn matches(&self, current: &Self) -> bool {
        self.session_id == current.session_id
            && self.screen_epoch == current.screen_epoch
            && self.alternate_screen == current.alternate_screen
            && match (self.grid_epoch, current.grid_epoch) {
                (Some(expected), Some(current)) => expected == current,
                _ => true,
            }
    }
}

/// 已冻结的关键词屏幕身份；预期目标与当前权威状态共享同一值对象比较规则。
#[derive(Clone, Debug, Eq, PartialEq)]
struct KeywordScreenIdentity {
    owner: SessionOwner,
    session_generation: u64,
    screen: KeywordScreenState,
}

impl KeywordScreenIdentity {
    /// 从已校验绑定与快照冻结屏幕目标；异步通知闭包复制同一份身份。
    fn from_binding_snapshot(binding: &UiSessionBinding, snapshot: &RenderSnapshot) -> Self {
        Self::from_parts(
            binding,
            KeywordScreenState {
                session_id: binding.session_id.clone(),
                screen_epoch: snapshot.modes.screen_epoch,
                grid_epoch: Some(snapshot.grid_epoch),
                alternate_screen: snapshot.modes.alternate_screen,
            },
        )
    }

    /// 从已接受水位冻结屏幕目标；同步投递与异步通知共享同一份事件产生身份。
    fn from_binding_watermark(
        binding: &UiSessionBinding,
        watermark: &KeywordScreenWatermark,
    ) -> Self {
        Self::from_parts(
            binding,
            KeywordScreenState {
                session_id: watermark.session_id.clone(),
                screen_epoch: watermark.screen_epoch,
                grid_epoch: Some(watermark.grid_epoch),
                alternate_screen: watermark.alternate_screen,
            },
        )
    }

    /// 从可见快照水位构造当前身份；会话归属与重连代次来自已校验绑定。
    fn from_watermark(watermark: &KeywordScreenWatermark, binding: &UiSessionBinding) -> Self {
        Self::from_binding_watermark(binding, watermark)
    }

    /// 从终端运行时权威上下文构造当前身份；上下文没有网格代次，因此忽略该项比较。
    fn from_terminal_context(context: &TerminalCommandContext) -> Self {
        Self {
            owner: context.owner.clone(),
            session_generation: context.session_generation,
            screen: KeywordScreenState {
                session_id: context.session_id.clone(),
                screen_epoch: context.screen_epoch,
                grid_epoch: None,
                alternate_screen: context.alternate_screen,
            },
        }
    }

    /// 绑定提供 owner 与重连代次，快照/水位只提供屏幕状态。
    fn from_parts(binding: &UiSessionBinding, screen: KeywordScreenState) -> Self {
        Self {
            owner: binding.owner.clone(),
            session_generation: binding.session_generation,
            screen,
        }
    }

    /// 完整身份一致：owner、重连代次与普通屏身份同时匹配。
    fn matches(&self, current: &Self) -> bool {
        self.owner == current.owner
            && self.session_generation == current.session_generation
            && self.screen.matches(&current.screen)
    }
}

/// 桌面通知最终投递复核：必须仍处于事件产生时的同一会话与普通屏代次。
///
/// @author kongweiguang
fn keyword_notification_screen_is_current(
    target: &KeywordScreenIdentity,
    current: &TerminalCommandContext,
) -> bool {
    target.matches(&KeywordScreenIdentity::from_terminal_context(current))
}

/// 从当前可见快照提取最小屏幕水位，避免持有 Root 借用同时更新关键词会话。
#[derive(Clone)]
struct KeywordScreenWatermark {
    session_id: SessionId,
    #[allow(
        dead_code,
        reason = "保留普通输出 revision 水位供回归核对，不参与屏幕身份失效判断"
    )]
    revision: u64,
    grid_epoch: u64,
    screen_epoch: u64,
    alternate_screen: bool,
}

impl KeywordScreenWatermark {
    /// 冻结最新已观察快照的屏幕身份，用于拒绝已经落后于当前屏幕的迟到关键词结果。
    fn from_snapshot(snapshot: &RenderSnapshot) -> Self {
        Self {
            session_id: snapshot.session_id.clone(),
            revision: snapshot.revision,
            grid_epoch: snapshot.grid_epoch,
            screen_epoch: snapshot.modes.screen_epoch,
            alternate_screen: snapshot.modes.alternate_screen,
        }
    }

    /// 判断当前已观察快照是否已越过候选快照的屏幕身份，覆盖备用屏切换与屏幕/网格代次变化。
    ///
    /// 同一普通屏的普通输出只推进 revision，不再把候选快照判定为过期；后续刷新由 dirty 合并调度。
    #[allow(
        dead_code,
        reason = "供水位回归直接验证同一普通屏的 revision 推进不作废候选快照"
    )]
    fn supersedes(&self, incoming: &RenderSnapshot) -> bool {
        self.supersedes_watermark(&Self::from_snapshot(incoming))
    }

    /// 复用统一屏幕身份规则比较两份已冻结水位；任何一方缺少网格或身份不同均视为已越过。
    #[allow(
        dead_code,
        reason = "供水位回归直接验证屏幕身份比较，生产路径复用同一底层函数"
    )]
    fn supersedes_watermark(&self, incoming: &Self) -> bool {
        if self.session_id != incoming.session_id {
            return false;
        }
        let incoming_state = KeywordScreenState {
            session_id: incoming.session_id.clone(),
            screen_epoch: incoming.screen_epoch,
            grid_epoch: Some(incoming.grid_epoch),
            alternate_screen: incoming.alternate_screen,
        };
        let current_state = KeywordScreenState {
            session_id: self.session_id.clone(),
            screen_epoch: self.screen_epoch,
            grid_epoch: Some(self.grid_epoch),
            alternate_screen: self.alternate_screen,
        };
        !incoming_state.matches(&current_state)
    }
}

/// 在 UI 线程接受异步关键词结果前冻结的权威上下文；全部为值类型，避免跨 Root 字段借用。
struct KeywordResultContext {
    settings_changed: bool,
    session_current: bool,
    observed_newer_output: bool,
    installed_binding: Option<UiSessionBinding>,
    latest_observed: Option<KeywordScreenWatermark>,
}

/// 迟到关键词快照的最终处理；Retry 触发一次新票据读取，Drop 等待下一次输出或绑定同步。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum KeywordSnapshotDisposition {
    Accept,
    Drop,
    Retry,
}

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

impl KeywordSession {
    /// 申请唯一读取票据；已有在途读取时只标记新输出水位，不覆盖已有票据。
    fn begin_request(&mut self, request: u64) -> bool {
        if self.request.is_some() {
            self.dirty = true;
            return false;
        }
        self.request = Some(request);
        self.dirty = false;
        true
    }

    /// 读取期间观察到任何终端输出都推进脏位，迟到结果必须重新取最新状态后才能投递事件。
    fn observe_new_output(&mut self) {
        self.dirty = true;
    }

    /// 仅当前票据可清除在途状态，并报告请求发起后是否又有输出到达。
    fn complete_request(&mut self, request: u64) -> Option<bool> {
        if self.request != Some(request) {
            return None;
        }
        self.request = None;
        Some(std::mem::take(&mut self.dirty))
    }

    /// 在结果被接受或投递前校验会话、绑定代次、规则代次与最新权威屏幕身份。
    ///
    /// 普通输出只置 dirty 并推进 revision，同一普通屏的快照仍必须被消费，否则持续输出时
    /// 每次快照都被拒，命中滚出视口后永久漏报。只有屏幕/网格代次、备用屏、规则或会话身份
    /// 真正变化时才拒绝旧结果并按需重取或重建基线。
    fn snapshot_disposition(
        &self,
        context: &KeywordResultContext,
        binding: &UiSessionBinding,
        snapshot: &RenderSnapshot,
    ) -> KeywordSnapshotDisposition {
        if !context.session_current || snapshot.session_id != binding.session_id {
            return KeywordSnapshotDisposition::Drop;
        }
        if let Some(installed) = context.installed_binding.as_ref()
            && installed != binding
        {
            if installed.session_id != binding.session_id || installed.owner != binding.owner {
                return KeywordSnapshotDisposition::Drop;
            }
            return if installed.session_generation > binding.session_generation {
                KeywordSnapshotDisposition::Retry
            } else {
                KeywordSnapshotDisposition::Drop
            };
        }
        if snapshot_binding_is_stale(self.binding.as_ref(), binding) {
            return KeywordSnapshotDisposition::Drop;
        }
        if context.settings_changed {
            return KeywordSnapshotDisposition::Retry;
        }
        let target = KeywordScreenIdentity::from_binding_snapshot(binding, snapshot);
        if let Some(latest) = context.latest_observed.as_ref() {
            let current = KeywordScreenIdentity::from_watermark(latest, binding);
            if !target.matches(&current) {
                return KeywordSnapshotDisposition::Retry;
            }
        } else if context.observed_newer_output {
            // 无可见水位时无法证明仍是同一屏幕；dirty 保守要求重取一次，避免后台旧屏结果误消费。
            return KeywordSnapshotDisposition::Retry;
        }
        KeywordSnapshotDisposition::Accept
    }

    /// 统一消费一次异步快照：仅 Accept 时更新 binding、重建基线或产出事件。
    fn evaluate_snapshot(
        &mut self,
        settings: &TerminalKeywordHighlightSettings,
        context: &KeywordResultContext,
        binding: &UiSessionBinding,
        snapshot: &RenderSnapshot,
    ) -> Result<(KeywordSnapshotDisposition, Vec<KeywordTrigger>), String> {
        let disposition = self.snapshot_disposition(context, binding, snapshot);
        if disposition != KeywordSnapshotDisposition::Accept {
            return Ok((disposition, Vec::new()));
        }
        if self
            .binding
            .as_ref()
            .is_some_and(|current| current != binding)
        {
            self.tracker = KeywordTriggerTracker::default();
        }
        self.binding = Some(binding.clone());
        let events = self.tracker.observe(settings, snapshot)?;
        Ok((KeywordSnapshotDisposition::Accept, events))
    }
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
            state.observe_new_output();
            return;
        }
        self.keyword_triggers.next_request =
            self.keyword_triggers.next_request.wrapping_add(1).max(1);
        let request = self.keyword_triggers.next_request;
        if !state.begin_request(request) {
            return;
        }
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
                        session_id: query_session.clone(),
                        owner,
                        session_generation: context.session_generation,
                    };
                    let snapshot = sessions
                        .render_snapshot_ui(binding.clone(), RenderSnapshotRequest::default())
                        .await?;
                    // 快照生成后再次读取同会话实时上下文；若期间换代、换 owner 或切屏，
                    // 早于输出事件到达的旧普通屏快照也不能回到 UI 建立基线或投递通知。
                    let latest = sessions.terminal_command_context(query_session).await?;
                    let target = KeywordScreenIdentity::from_binding_snapshot(&binding, &snapshot);
                    if !target.matches(&KeywordScreenIdentity::from_terminal_context(&latest)) {
                        return Err(kerminal_application::AppError::conflict(
                            "终端关键词屏幕状态已变化",
                        ));
                    }
                    Ok((binding, snapshot))
                })
                .await;
            let _ = root.update(cx, |root, cx| {
                if root.workspace_runtime.session_for_pane(&pane_id) != Some(&session_id) {
                    root.keyword_triggers.sessions.remove(&session_id);
                    return;
                }
                let installed_binding = root.terminal_view_bindings.get(&session_id).cloned();
                let latest_observed = root
                    .snapshot_for_session(&session_id)
                    .map(KeywordScreenWatermark::from_snapshot);
                let session_current = root
                    .workspace_runtime
                    .snapshot_session_is_current(&pane_id, &session_id);
                let settings_changed = root
                    .settings_snapshot
                    .as_ref()
                    .map(|current| &current.terminal.keyword_highlights)
                    != Some(&settings);
                let Some(state) = root.keyword_triggers.sessions.get_mut(&session_id) else {
                    return;
                };
                let Some(observed_newer_output) = state.complete_request(request) else {
                    return;
                };
                // 同屏消费后仍 dirty 时只合并调度下一次读取，保持单请求在途并在停止输出后收敛。
                let mut dirty = observed_newer_output || settings_changed;
                let mut accepted_binding = None;
                let mut accepted_watermark = None;
                let events = match result {
                    Ok((binding, snapshot)) => {
                        let context = KeywordResultContext {
                            settings_changed,
                            session_current,
                            observed_newer_output,
                            installed_binding,
                            latest_observed,
                        };
                        match state.evaluate_snapshot(&settings, &context, &binding, &snapshot) {
                            Ok((KeywordSnapshotDisposition::Accept, events)) => {
                                accepted_watermark =
                                    Some(KeywordScreenWatermark::from_snapshot(&snapshot));
                                accepted_binding = Some(binding);
                                events
                            }
                            Ok((KeywordSnapshotDisposition::Retry, _)) => {
                                dirty = true;
                                Vec::new()
                            }
                            Ok((KeywordSnapshotDisposition::Drop, _)) => {
                                dirty = false;
                                Vec::new()
                            }
                            Err(error) => {
                                root.status = Some(error.into());
                                Vec::new()
                            }
                        }
                    }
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
                        // 会话关闭或取消是终态，立即终止 dirty 重试；冲突屏幕仍由输出脏位按需重取。
                        if matches!(
                            error.public_code(),
                            kerminal_application::PublicErrorCode::Cancelled
                                | kerminal_application::PublicErrorCode::NotFound
                        ) {
                            dirty = false;
                        }
                        Vec::new()
                    }
                    Err(error) => {
                        root.status = Some(error.public_message().to_owned().into());
                        Vec::new()
                    }
                };
                if let (Some(binding), Some(watermark)) = (accepted_binding, accepted_watermark) {
                    root.deliver_keyword_triggers(&tab_id, &binding, &watermark, events, cx);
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
    /// 同步投递前复用统一屏幕身份规则核对最新可见快照，防止同屏普通输出误拦合法命中，
    /// 同时拒绝刚被接受的普通屏事件在投递前遇到备用屏切换或屏幕代次变化。
    /// 后台桌面通知闭包冻结同一会话/普通屏目标，异步复核 generation 与 screen_epoch，
    /// 快速往返备用屏、RIS、重连及关闭后的旧通知一律拦截。
    /// Agent 终端当前只共用高亮绘制，不经过此后台触发入口。
    ///
    /// @author kongweiguang
    fn deliver_keyword_triggers(
        &mut self,
        tab_id: &TabId,
        binding: &UiSessionBinding,
        accepted: &KeywordScreenWatermark,
        events: Vec<KeywordTrigger>,
        cx: &mut Context<Self>,
    ) {
        let SessionOwner::Ui { pane_id, .. } = &binding.owner else {
            return;
        };
        if !self
            .workspace_runtime
            .snapshot_session_is_current(pane_id, &binding.session_id)
        {
            return;
        }
        let screen_target = KeywordScreenIdentity::from_binding_watermark(binding, accepted);
        if self
            .snapshot_for_session(&binding.session_id)
            .is_some_and(|current| {
                let current = KeywordScreenWatermark::from_snapshot(current);
                !screen_target.matches(&KeywordScreenIdentity::from_watermark(&current, binding))
            })
        {
            return;
        }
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
                    let screen_target = screen_target.clone();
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
                                    .terminal_command_context(
                                        screen_target.screen.session_id.clone(),
                                    )
                                    .await?;
                                if !keyword_notification_screen_is_current(&screen_target, &current)
                                {
                                    return Err(kerminal_application::AppError::cancelled(
                                        "终端关键词屏幕代次已变化",
                                    ));
                                }
                                let visibility = notifications.window_visibility()?;
                                notifications
                                    .notify(
                                        DesktopNotificationEvent::TerminalNotification {
                                            session_id: screen_target.screen.session_id,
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

#[cfg(test)]
#[path = "../../tests/unit/keyword_triggers_root.rs"]
mod tests;
