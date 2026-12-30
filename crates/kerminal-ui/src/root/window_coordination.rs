//! 跨窗口事务只传递稳定身份及唯一资源所有权，关闭门禁与桌面宿主解耦。
//!
//! @author kongweiguang

use std::{cell::RefCell, collections::BTreeSet, fmt, rc::Rc};

use gpui_kit::{
    Context, Window,
    component::{
        WindowExt as _,
        button::{Button, ButtonVariants as _},
    },
    div,
    prelude::*,
};
use kerminal_application::{
    AppError,
    sessions::{SessionSubscription, UiSessionBinding},
    workspace::{WorkspaceSessionTab, WorkspaceTargetRef},
};
use kerminal_domain::{
    identity::{PaneId, SessionId, TabId},
    sessions::{SessionOwner, SessionTarget},
};
use kerminal_terminal::snapshot::RenderSnapshot;
use tokio_util::sync::CancellationToken;

use super::{
    RootView, RootViewEvent,
    workspace_runtime::{DetachedRuntimeTab, RuntimePanePhase},
};
use crate::features::workspace_controller::DetachedWorkspaceTab;

/// 主窗口拥有唯一持久工作区，副窗口的 ID 只在当前应用运行期有效。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum WindowRole {
    Primary,
    Secondary { window_id: u64 },
}

/// pane 的可观察身份随载荷冻结，运行态本体另按值保存以保留租约与快照门禁。
#[derive(Clone, Debug)]
pub struct DetachedPaneRuntime {
    pane_id: PaneId,
    session_id: Option<SessionId>,
    session_generation: Option<u64>,
    target: Option<SessionTarget>,
    latest_snapshot: Option<RenderSnapshot>,
}

impl DetachedPaneRuntime {
    /// 身份来自布局叶子，不依赖窗口内的视图顺序。
    ///
    /// @author kongweiguang
    pub fn pane_id(&self) -> &PaneId {
        &self.pane_id
    }

    /// 没有会话的未恢复 pane 保留空值，不能伪造已创建资源。
    ///
    /// @author kongweiguang
    pub fn session_id(&self) -> Option<&SessionId> {
        self.session_id.as_ref()
    }

    /// 代次只取已核实的 UI binding，缺失时不能推断为零。
    ///
    /// @author kongweiguang
    pub fn session_generation(&self) -> Option<u64> {
        self.session_generation
    }

    /// 实际目标保留为类型化引用，避免通过标题重新解析连接。
    ///
    /// @author kongweiguang
    pub fn target(&self) -> Option<&SessionTarget> {
        self.target.as_ref()
    }

    /// 快照可在新订阅首帧前展示，但不能代替当前会话的后续回执。
    ///
    /// @author kongweiguang
    pub fn latest_snapshot(&self) -> Option<&RenderSnapshot> {
        self.latest_snapshot.as_ref()
    }
}

/// 只允许一次消费的事务内容；窗口创建失败前由源窗口和宿主共同持有同一个槽位。
pub(super) struct DetachedTabPayload {
    pub(super) metadata: DetachedWorkspaceTab,
    pub(super) runtime: DetachedRuntimeTab,
    pub(super) panes: Vec<DetachedPaneRuntime>,
    pub(super) bindings: Vec<UiSessionBinding>,
    pub(super) subscriptions: Vec<(SessionId, SessionSubscription)>,
}

/// 校验载荷内的所有身份与布局在同一次预订中一致，防止局部 pane 被重复接管。
///
/// @author kongweiguang
fn transfer_payload_is_complete(payload: &DetachedTabPayload) -> bool {
    let Some(layout) = payload.metadata.tab.terminal_layout() else {
        return false;
    };
    if payload.metadata.tab.id() != &payload.runtime.tab_id
        || layout != &payload.runtime.layout
        || payload.metadata.panes.len() != payload.runtime.panes.len()
    {
        return false;
    }
    let mut expected_sessions = BTreeSet::new();
    for (pane_id, pane) in &payload.runtime.panes {
        if !payload
            .metadata
            .panes
            .iter()
            .any(|persisted| persisted == &pane.persisted)
            || &pane.persisted.id != pane_id
        {
            return false;
        }
        if let Some(session_id) = &pane.session_id {
            if !expected_sessions.insert(session_id.clone()) {
                return false;
            }
            let owner = SessionOwner::Ui {
                tab_id: payload.runtime.tab_id.clone(),
                pane_id: pane_id.clone(),
            };
            if !payload
                .bindings
                .iter()
                .any(|binding| binding.session_id == *session_id && binding.owner == owner)
            {
                return false;
            }
        }
    }
    let subscribed = payload
        .subscriptions
        .iter()
        .map(|(id, _)| id.clone())
        .collect::<BTreeSet<_>>();
    subscribed.len() == payload.subscriptions.len()
        && payload.bindings.len() == expected_sessions.len()
        && subscribed == expected_sessions
}

/// GPUI 事件按引用广播，因此克隆句柄共享唯一可消费槽位，不克隆底层会话 owner。
#[derive(Clone)]
pub struct DetachedTabTransfer(Rc<RefCell<Option<DetachedTabPayload>>>);

impl DetachedTabTransfer {
    /// 视图身份与 runtime 一起冻结；会话及代次只取与 pane 一致的已有 binding。
    ///
    /// @author kongweiguang
    pub(super) fn new(
        metadata: DetachedWorkspaceTab,
        runtime: DetachedRuntimeTab,
        bindings: Vec<UiSessionBinding>,
        subscriptions: Vec<(SessionId, SessionSubscription)>,
    ) -> Self {
        let panes = runtime
            .panes
            .iter()
            .map(|(pane_id, pane)| {
                let binding = pane.session_id.as_ref().and_then(|session_id| {
                    bindings
                        .iter()
                        .find(|binding| &binding.session_id == session_id)
                });
                DetachedPaneRuntime {
                    pane_id: pane_id.clone(),
                    session_id: pane.session_id.clone(),
                    session_generation: binding.map(|binding| binding.session_generation),
                    target: pane.target.clone(),
                    latest_snapshot: pane.snapshot.clone(),
                }
            })
            .collect();
        Self(Rc::new(RefCell::new(Some(DetachedTabPayload {
            metadata,
            runtime,
            panes,
            bindings,
            subscriptions,
        }))))
    }

    /// 标签身份用于路由确认，不暴露或复制持有会话的内部槽位。
    ///
    /// @author kongweiguang
    pub fn tab_id(&self) -> Option<TabId> {
        self.0
            .borrow()
            .as_ref()
            .map(|payload| payload.metadata.tab.id().clone())
    }

    /// 返回只读标签元数据副本；实际 owner 仍只能从槽位取走一次。
    ///
    /// @author kongweiguang
    pub fn tab(&self) -> Option<WorkspaceSessionTab> {
        self.0
            .borrow()
            .as_ref()
            .map(|payload| payload.metadata.tab.clone())
    }

    /// pane 投影不持有连接关闭权；只有内部事务载荷持有实际运行态。
    ///
    /// @author kongweiguang
    pub fn panes(&self) -> Vec<DetachedPaneRuntime> {
        self.0
            .borrow()
            .as_ref()
            .map(|payload| payload.panes.clone())
            .unwrap_or_default()
    }

    /// 单次摘取防止事件广播或重试同时把同一 session 接入两个窗口。
    ///
    /// @author kongweiguang
    pub(super) fn take(&self) -> Option<DetachedTabPayload> {
        self.0.borrow_mut().take()
    }

    /// 接收失败时归还原槽位，让源窗口仍能恢复同一批运行资源；异常冲突时装箱保留原载荷。
    ///
    /// @author kongweiguang
    pub(super) fn put_back(
        &self,
        payload: DetachedTabPayload,
    ) -> Result<(), Box<DetachedTabPayload>> {
        let mut slot = self.0.borrow_mut();
        if slot.is_some() {
            return Err(Box::new(payload));
        }
        *slot = Some(payload);
        Ok(())
    }
}

impl fmt::Debug for DetachedTabTransfer {
    /// 调试输出只展示事务状态，不展开终端内容或连接目标。
    ///
    /// @author kongweiguang
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("DetachedTabTransfer")
            .field("pending", &self.0.borrow().is_some())
            .finish()
    }
}

impl PartialEq for DetachedTabTransfer {
    /// 事件相等性比较唯一事务槽位，不能把两份相似快照视为同一资源所有权。
    ///
    /// @author kongweiguang
    fn eq(&self, other: &Self) -> bool {
        Rc::ptr_eq(&self.0, &other.0)
    }
}
impl Eq for DetachedTabTransfer {}

/// 外部插件只归属主窗口，禁止把依赖插件主机的分屏送入未装配插件的副窗口。
///
/// @author kongweiguang
pub(super) fn secondary_plugin_target_blocked(
    role: WindowRole,
    target: Option<&WorkspaceTargetRef>,
) -> bool {
    matches!(role, WindowRole::Primary)
        && matches!(target, Some(WorkspaceTargetRef::PluginHost { .. }))
}

/// 副窗口关闭保留原退出轮次和待移回标签，直到所有资源真实收尾或用户取消。
pub(super) struct SecondaryCloseState {
    round_id: Option<u64>,
    remaining_tabs: std::collections::VecDeque<TabId>,
    merging: bool,
}

/// 只在桌面事件线程维护窗口集合和一轮退出门禁；具体窗口句柄由宿主持有。
#[derive(Default)]
pub struct WindowCoordinator {
    next_id: u64,
    next_close_round: u64,
    secondaries: BTreeSet<u64>,
    pending_close: Option<CloseRound>,
}

/// 退出轮次独立分代，取消后同一窗口的迟到回执不能完成下一次退出。
struct CloseRound {
    id: u64,
    pending: BTreeSet<u64>,
}

impl WindowCoordinator {
    /// 递增身份不复用已关闭窗口，迟到事件无法误命中新窗口。
    ///
    /// @author kongweiguang
    pub fn reserve_secondary(&mut self) -> Option<u64> {
        if self.pending_close.is_some() {
            return None;
        }
        let id = self.next_id.checked_add(1)?;
        self.next_id = id;
        self.secondaries.insert(id);
        Some(id)
    }

    /// 建窗失败或确认关闭后撤销窗口；退出轮次也只消费同一个身份。
    ///
    /// @author kongweiguang
    pub fn remove_secondary(&mut self, id: u64) -> bool {
        let removed = self.secondaries.remove(&id);
        if let Some(round) = self.pending_close.as_mut() {
            round.pending.remove(&id);
        }
        removed
    }

    /// 冻结本轮窗口集合，期间不接纳新窗口以免绕过退出门禁。
    ///
    /// @author kongweiguang
    pub fn begin_global_close(&mut self) -> Option<(u64, Vec<u64>)> {
        if self.pending_close.is_some() {
            return None;
        }
        let round_id = self.next_close_round.checked_add(1)?;
        self.next_close_round = round_id;
        let pending = self.secondaries.clone();
        let ids = pending.iter().copied().collect();
        self.pending_close = Some(CloseRound {
            id: round_id,
            pending,
        });
        Some((round_id, ids))
    }

    /// 从仍待关闭的集合取队首，独立关闭的窗口已由 remove_secondary 同步移除。
    ///
    /// @author kongweiguang
    pub fn next_secondary_to_close(&self, round_id: u64) -> Option<u64> {
        self.pending_close
            .as_ref()
            .filter(|round| round.id == round_id)?
            .pending
            .first()
            .copied()
    }

    /// 仅队首可应答当前询问，避免尚未被询问的窗口推进下一步。
    ///
    /// @author kongweiguang
    pub fn secondary_close_ready(&mut self, round_id: u64, id: u64) -> bool {
        self.pending_close.as_mut().is_some_and(|round| {
            round.id == round_id && round.pending.first() == Some(&id) && round.pending.remove(&id)
        })
    }

    /// 所有真实窗口都回执后才能交给主窗口继续已有关闭和宿主收尾。
    ///
    /// @author kongweiguang
    pub fn global_close_ready(&self, round_id: u64) -> bool {
        self.pending_close
            .as_ref()
            .is_some_and(|round| round.id == round_id && round.pending.is_empty())
    }

    /// 取消只撤销尚未提交的协调轮次；之后迟到回执不再拥有退出资格。
    ///
    /// @author kongweiguang
    pub fn cancel_global_close(&mut self, round_id: u64) -> bool {
        if !self
            .pending_close
            .as_ref()
            .is_some_and(|round| round.id == round_id)
        {
            return false;
        }
        self.pending_close = None;
        true
    }

    /// 确认该副窗口身份仍在协调器登记中，供异步建窗落地前识别已被取消的预留。
    ///
    /// @author kongweiguang
    pub fn contains_secondary(&self, id: u64) -> bool {
        self.secondaries.contains(&id)
    }

    /// 普通运行路径只判断当前真实副窗口数量，不从视图标签推断窗口存活。
    ///
    /// @author kongweiguang
    pub fn has_secondaries(&self) -> bool {
        !self.secondaries.is_empty()
    }
}

impl RootView {
    /// 关闭最后一个标签后延迟回到原生窗口关闭入口，让草稿和工具仍经过相同门禁。
    ///
    /// @author kongweiguang
    pub(super) fn maybe_close_empty_secondary(&mut self, cx: &mut Context<Self>) {
        if !matches!(self.window_role, WindowRole::Secondary { .. })
            || self.secondary_close.is_some()
            || self.sftp_workbench_tab_open
            || self.preferences_tab_open
            || self.workspace_controller.as_ref().is_none_or(|controller| {
                !controller.snapshot().terminal_tabs.is_empty()
                    || controller.pending_resource_operation().is_some()
                    || controller.pending_close_batch_remaining_count().is_some()
            })
        {
            return;
        }
        let handle = self.window_handle;
        cx.spawn(async move |this, cx| {
            let _ = cx.update_window(handle, |_, window, app| {
                let _ = this.update(app, |root, cx| {
                    if root.secondary_close.is_none()
                        && !root.sftp_workbench_tab_open
                        && !root.preferences_tab_open
                        && root
                            .workspace_controller
                            .as_ref()
                            .is_some_and(|controller| {
                                controller.snapshot().terminal_tabs.is_empty()
                            })
                    {
                        root.request_secondary_window_close(None, window, cx);
                    }
                });
            });
        })
        .detach();
    }

    /// 副窗口先处理自己的资源与草稿；存在终端时由用户选择移回、关闭或取消。
    ///
    /// @author kongweiguang
    pub fn request_secondary_window_close(
        &mut self,
        round_id: Option<u64>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let WindowRole::Secondary { .. } = self.window_role else {
            return;
        };
        // 副窗口已进入 StopFailed / Stopping 停止页时直接走本窗口重试关闭，不再弹出“移回主窗口”对话框。
        if self.host_shutdown_requested {
            if self.host_lifecycle == super::RootHostLifecycle::StopFailed {
                self.retry_host_shutdown(cx);
            }
            return;
        }
        if self.secondary_close.is_some()
            || self.window_transfer_preparing.is_some()
            || self.pending_window_transfer.is_some()
            || self.is_creating_session
            || self
                .workspace_runtime
                .orphan_cleanup_sessions()
                .next()
                .is_some()
            || self.workspace_controller.as_ref().is_none_or(|controller| {
                controller.pending_resource_operation().is_some()
                    || controller.pending_close_batch_remaining_count().is_some()
            })
        {
            self.status = Some("请先完成当前窗口的资源操作或清理。".into());
            self.emit_secondary_close_cancelled(round_id, cx);
            cx.notify();
            return;
        }
        if self.window_close_unscoped_agent_blocked(cx) {
            self.status =
                Some("请先结束未关联标签的 Agent 会话并处理面板草稿或未完成操作。".into());
            self.emit_secondary_close_cancelled(round_id, cx);
            cx.notify();
            return;
        }
        if let Some(message) = self.window_tool_blocker(None, cx) {
            self.status = Some(message.into());
            self.emit_secondary_close_cancelled(round_id, cx);
            cx.notify();
            return;
        }
        if let Some(controller) = self.workspace_controller.as_ref() {
            let tabs = controller
                .snapshot()
                .terminal_tabs
                .iter()
                .map(|tab| tab.id().clone())
                .collect::<Vec<_>>();
            for tab_id in tabs {
                if let Some(message) = self.window_close_associated_blocker(&tab_id, cx) {
                    self.status = Some(message.into());
                    self.emit_secondary_close_cancelled(round_id, cx);
                    cx.notify();
                    return;
                }
            }
        }
        self.secondary_close = Some(SecondaryCloseState {
            round_id,
            remaining_tabs: Default::default(),
            merging: false,
        });
        if !self
            .workspace_runtime
            .panes()
            .any(|(_, pane)| pane.session_id.is_some())
        {
            self.begin_secondary_quit(cx);
            return;
        }
        let has_non_terminal_tabs = self
            .workspace_controller
            .as_ref()
            .is_some_and(|controller| {
                controller
                    .snapshot()
                    .terminal_tabs
                    .iter()
                    .any(|tab| !matches!(tab, WorkspaceSessionTab::Terminal { .. }))
            });
        let description = if has_non_terminal_tabs {
            crate::locale::text(
                "此窗口仍有终端与其他标签。选择“移回主窗口”将仅移回终端会话并关闭其余非终端标签。",
                "This window has terminal and other tabs. Moving to the main window transfers terminal sessions and closes non-terminal tabs.",
            )
        } else {
            crate::locale::text(
                "此窗口仍有终端会话。选择移回主窗口或关闭这些会话。",
                "This window still has terminal sessions. Move them to the main window or close them.",
            )
        };
        let root = cx.entity();
        window.open_alert_dialog(cx, move |alert, _, _| {
            let merge_root = root.clone();
            let close_root = root.clone();
            let cancel_root = root.clone();
            let escape_root = root.clone();
            alert
                .title(crate::locale::text("关闭窗口？", "Close window?"))
                .description(description.clone())
                .footer(
                    div()
                        .flex()
                        .gap_2()
                        .child(
                            Button::new("secondary-close-cancel")
                                .label(crate::locale::text("取消", "Cancel"))
                                .on_click(move |_, window, app| {
                                    window.close_dialog(app);
                                    cancel_root
                                        .update(app, |root, cx| root.cancel_secondary_close(cx));
                                }),
                        )
                        .child(
                            Button::new("secondary-close-merge")
                                .label(crate::locale::text("移回主窗口", "Move to main window"))
                                .on_click(move |_, window, app| {
                                    window.close_dialog(app);
                                    merge_root
                                        .update(app, |root, cx| root.begin_secondary_merge(cx));
                                }),
                        )
                        .child(
                            Button::new("secondary-close-sessions")
                                .danger()
                                .label(crate::locale::text(
                                    "关闭会话并关闭窗口",
                                    "Close sessions and window",
                                ))
                                .on_click(move |_, window, app| {
                                    window.close_dialog(app);
                                    close_root
                                        .update(app, |root, cx| root.begin_secondary_quit(cx));
                                }),
                        ),
                )
                .on_cancel(move |_, _, app| {
                    escape_root.update(app, |root, cx| root.cancel_secondary_close(cx));
                    true
                })
        });
        cx.notify();
    }

    /// 全局退出只消费同一轮次的取消回执；普通窗口关闭取消不影响其他窗口。
    ///
    /// @author kongweiguang
    fn emit_secondary_close_cancelled(&self, round_id: Option<u64>, cx: &mut Context<Self>) {
        let WindowRole::Secondary { window_id } = self.window_role else {
            return;
        };
        match round_id {
            Some(round_id) => cx.emit(RootViewEvent::SecondaryWindowCloseCancelledForRound {
                window_id,
                round_id,
            }),
            None => cx.emit(RootViewEvent::SecondaryWindowCloseCancelled { window_id }),
        }
    }

    /// 关闭插件内容失败时撤销当前全局轮次，原失败状态仍由窗口保留供用户重试。
    ///
    /// @author kongweiguang
    pub fn cancel_failed_secondary_close(&mut self, cx: &mut Context<Self>) {
        if self.host_lifecycle == super::RootHostLifecycle::StopFailed {
            self.cancel_secondary_close(cx);
        }
    }

    /// 取消只撤销本次窗口关闭；尚未完成的其他窗口和共享服务保持原有生命周期。
    ///
    /// @author kongweiguang
    pub(super) fn cancel_secondary_close(&mut self, cx: &mut Context<Self>) {
        let Some(state) = self.secondary_close.take() else {
            return;
        };
        self.emit_secondary_close_cancelled(state.round_id, cx);
        cx.notify();
    }

    /// 先冻结所有终端标签的身份；每一项只有主窗口确认接收后才继续下一项。
    ///
    /// @author kongweiguang
    fn begin_secondary_merge(&mut self, cx: &mut Context<Self>) {
        let tabs = self
            .workspace_controller
            .as_ref()
            .map(|controller| {
                controller
                    .snapshot()
                    .terminal_tabs
                    .iter()
                    .filter(|tab| matches!(tab, WorkspaceSessionTab::Terminal { .. }))
                    .map(|tab| tab.id().clone())
                    .collect()
            })
            .unwrap_or_default();
        let Some(state) = self.secondary_close.as_mut() else {
            return;
        };
        state.remaining_tabs = tabs;
        state.merging = true;
        self.continue_secondary_merge(cx);
    }

    /// 同一批次只允许一个在途转移；全部接收后再走已有草稿和内容关闭门禁。
    ///
    /// @author kongweiguang
    fn continue_secondary_merge(&mut self, cx: &mut Context<Self>) {
        let Some(state) = self.secondary_close.as_mut() else {
            return;
        };
        if !state.merging {
            return;
        }
        if let Some(tab_id) = state.remaining_tabs.pop_front() {
            if !self.request_window_transfer(tab_id, cx) {
                self.cancel_secondary_close(cx);
            }
        } else {
            state.merging = false;
            self.begin_secondary_quit(cx);
        }
    }

    /// 草稿确认仍由原 Root 退出门禁负责；未受理的关闭立即通知桌面撤销全局轮次。
    ///
    /// @author kongweiguang
    fn begin_secondary_quit(&mut self, cx: &mut Context<Self>) {
        let accepted = self.request_quit(super::QuitIntent::Exit, cx);
        if !accepted && self.pending_quit_intent.is_none() && !self.host_shutdown_requested {
            self.cancel_secondary_close(cx);
        }
    }

    /// 内容门禁完成后只关闭本窗口登记的会话，并以原绝对截止时间等待真实回执。
    ///
    /// @author kongweiguang
    pub fn begin_secondary_session_shutdown(
        &mut self,
        deadline: std::time::Instant,
        cx: &mut Context<Self>,
    ) {
        if !matches!(self.window_role, WindowRole::Secondary { .. }) {
            return;
        }
        // StopFailed 后点击重试关闭时，secondary_close 可能已被前次失败清理；只要已进入本窗口关闭态就地重建。
        if self.secondary_close.is_none() {
            if !self.host_shutdown_requested {
                return;
            }
            self.secondary_close = Some(SecondaryCloseState {
                round_id: None,
                remaining_tabs: Default::default(),
                merging: false,
            });
        }
        let requests = self
            .workspace_runtime
            .panes()
            .filter_map(|(pane_id, pane)| {
                pane.session_id
                    .as_ref()
                    .map(|session_id| (pane_id.clone(), session_id.clone(), pane.phase))
            })
            .collect::<Vec<_>>();
        if requests.iter().any(|(_, _, phase)| {
            !matches!(
                phase,
                RuntimePanePhase::Ready | RuntimePanePhase::CloseFailed
            )
        }) {
            self.report_quit_failure(
                super::QuitIntent::Exit,
                "终端资源仍在处理，窗口未关闭。",
                cx,
            );
            self.cancel_secondary_close(cx);
            return;
        }
        let mut closing = Vec::with_capacity(requests.len());
        for (pane_id, session_id, _) in requests {
            match self.workspace_runtime.begin_close(&pane_id) {
                Ok(current) if current == session_id => {
                    self.cancel_workspace_session_input_for_close(&session_id, cx);
                    closing.push((pane_id, session_id));
                }
                _ => {
                    for (pane_id, session_id) in &closing {
                        let _ = self
                            .workspace_runtime
                            .mark_close_failed(pane_id, session_id);
                    }
                    self.report_quit_failure(
                        super::QuitIntent::Exit,
                        "终端关闭所有权已变化，窗口未关闭。",
                        cx,
                    );
                    self.cancel_secondary_close(cx);
                    return;
                }
            }
        }
        let sessions = self.services.sessions.clone();
        let executor = self.services.executor.clone();
        let retained = closing.clone();
        cx.spawn(async move |this, cx| {
            let result = executor
                .run(move |_| async move {
                    let mut results = Vec::with_capacity(closing.len());
                    let deadline =
                        kerminal_application::sessions::SessionDeadline::from_std(deadline);
                    for (pane_id, session_id) in closing {
                        let outcome = sessions
                            .close_until(session_id.clone(), deadline)
                            .await
                            .map_err(|error| error.public_message().to_owned());
                        results.push((pane_id, session_id, outcome));
                    }
                    Ok(results)
                })
                .await;
            let _ = this.update(cx, |root, cx| {
                let results = match result {
                    Ok(results) => results,
                    Err(error) => {
                        for (pane_id, session_id) in &retained {
                            let _ = root
                                .workspace_runtime
                                .mark_close_failed(pane_id, session_id);
                        }
                        root.report_quit_failure(
                            super::QuitIntent::Exit,
                            error.public_message().to_owned(),
                            cx,
                        );
                        root.cancel_secondary_close(cx);
                        return;
                    }
                };
                let mut failure = None;
                for (pane_id, session_id, outcome) in results {
                    match outcome {
                        Ok(()) => {
                            if let Some(watch) =
                                root.session_watch_cancellations.remove(&session_id)
                            {
                                watch.cancel();
                            }
                            if !matches!(
                                root.workspace_runtime
                                    .remove_closed_session(&pane_id, &session_id),
                                Ok(true)
                            ) {
                                failure = Some("终端已关闭，但窗口资源状态未能清理。".to_owned());
                            }
                        }
                        Err(message) => {
                            let _ = root
                                .workspace_runtime
                                .mark_close_failed(&pane_id, &session_id);
                            failure = Some(message);
                        }
                    }
                }
                if let Some(message) = failure {
                    root.report_quit_failure(super::QuitIntent::Exit, message, cx);
                    root.cancel_secondary_close(cx);
                    return;
                }
                let Some(state) = root.secondary_close.take() else {
                    return;
                };
                let WindowRole::Secondary { window_id } = root.window_role else {
                    return;
                };
                match state.round_id {
                    Some(round_id) => cx.emit(RootViewEvent::SecondaryWindowCloseReadyForRound {
                        window_id,
                        round_id,
                    }),
                    None => cx.emit(RootViewEvent::SecondaryWindowCloseReady { window_id }),
                }
            });
        })
        .detach();
    }

    /// 桌面成功创建目标后原子安装控制器与运行态；任何预检失败都把唯一载荷留给源窗口。
    ///
    /// @author kongweiguang
    pub fn accept_window_transfer(
        &mut self,
        transfer: &DetachedTabTransfer,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        self.install_window_transfer(transfer, false, window, cx)
    }

    /// 源窗口只在同一事务失败时恢复原顺序和焦点，避免迟到失败回滚更新的事务。
    ///
    /// @author kongweiguang
    pub fn rollback_window_transfer(
        &mut self,
        transfer: &DetachedTabTransfer,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if self.pending_window_transfer.as_ref() != Some(transfer) {
            return false;
        }
        if !self.install_window_transfer(transfer, true, window, cx) {
            return false;
        }
        self.pending_window_transfer = None;
        self.status = Some(crate::locale::text(
            "无法移动标签，原终端已保留。",
            "The tab could not be moved; the original terminal was retained.",
        ));
        self.persist_workspace_snapshot(cx);
        if self
            .secondary_close
            .as_ref()
            .is_some_and(|state| state.merging)
        {
            self.cancel_secondary_close(cx);
        }
        true
    }

    /// 宿主确认目标接收后源窗口才释放事务句柄并保存自己的持久化投影。
    ///
    /// @author kongweiguang
    pub fn finish_window_transfer(
        &mut self,
        transfer: &DetachedTabTransfer,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if self.pending_window_transfer.as_ref() != Some(transfer) || transfer.tab_id().is_some() {
            return false;
        }
        if !self
            .workspace_controller
            .as_mut()
            .is_some_and(|controller| controller.finish_terminal_tab_transfer())
        {
            self.status = Some("终端已交给目标窗口，但源工作区转移门禁未能解除。".into());
            cx.notify();
            return false;
        }
        self.pending_window_transfer = None;
        self.persist_workspace_snapshot(cx);
        self.refresh_workspace_views(cx);
        if self
            .secondary_close
            .as_ref()
            .is_some_and(|state| state.merging)
        {
            self.continue_secondary_merge(cx);
        } else if matches!(self.window_role, WindowRole::Secondary { .. })
            && self
                .workspace_controller
                .as_ref()
                .is_some_and(|controller| controller.snapshot().terminal_tabs.is_empty())
            && !self.sftp_workbench_tab_open
            && !self.preferences_tab_open
        {
            self.request_secondary_window_close(None, window, cx);
        }
        true
    }

    /// 控制器和 runtime 的候选都先预检；失败返回同一载荷，不销毁会话或租约。
    ///
    /// @author kongweiguang
    fn install_window_transfer(
        &mut self,
        transfer: &DetachedTabTransfer,
        rollback: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(payload) = transfer.take() else {
            return false;
        };
        if self.host_shutdown_requested
            || self.workspace_controller.is_none()
            || !transfer_payload_is_complete(&payload)
            || !self
                .workspace_runtime
                .can_insert_detached_terminal_tab(&payload.runtime)
        {
            let _ = transfer.put_back(payload);
            return false;
        }
        let DetachedTabPayload {
            metadata,
            runtime,
            panes,
            bindings,
            subscriptions,
        } = payload;
        let tab_id = metadata.tab.id().clone();
        let original_snapshot = self
            .workspace_controller
            .as_ref()
            .map(|controller| controller.snapshot().clone());
        let accepted = self
            .workspace_controller
            .as_mut()
            .is_some_and(|controller| {
                controller
                    .insert_detached_terminal_tab(&metadata, rollback)
                    .is_ok()
            });
        if !accepted {
            let _ = transfer.put_back(DetachedTabPayload {
                metadata,
                runtime,
                panes,
                bindings,
                subscriptions,
            });
            return false;
        }
        if let Err((_, runtime)) = self.workspace_runtime.insert_detached_terminal_tab(runtime) {
            let runtime = *runtime;
            if let (Some(controller), Some(snapshot)) =
                (self.workspace_controller.as_mut(), original_snapshot)
            {
                let _ = controller.synchronize_snapshot(snapshot);
            }
            let _ = transfer.put_back(DetachedTabPayload {
                metadata,
                runtime,
                panes,
                bindings,
                subscriptions,
            });
            return false;
        }
        for binding in &bindings {
            let retired = self
                .workspace_runtime
                .pane_for_session(&binding.session_id)
                .and_then(|pane_id| self.workspace_runtime.pane(pane_id))
                .is_some_and(|pane| pane.retired_history_binding.as_ref() == Some(binding));
            if retired {
                self.terminal_view_bindings
                    .insert(binding.session_id.clone(), binding.clone());
            }
        }
        for (session_id, subscription) in subscriptions {
            let Some(pane_id) = self
                .workspace_runtime
                .pane_for_session(&session_id)
                .cloned()
            else {
                continue;
            };
            self.start_transferred_session_watch(
                tab_id.clone(),
                pane_id.clone(),
                session_id.clone(),
                subscription,
                cx,
            );
            self.restore_kept_workspace_pane_input(&tab_id, &pane_id, cx);
            self.refresh_session_reconnect_state(tab_id.clone(), pane_id, cx);
        }
        self.refresh_workspace_views(cx);
        let active = self
            .workspace_controller
            .as_ref()
            .and_then(|controller| controller.snapshot().active_tab_id.as_ref())
            == Some(&tab_id);
        // 回滚必须保留源窗口原有焦点；普通接收才主动激活新标签并选择可输入 pane。
        if active && !rollback {
            self.activate_workspace_tab(&tab_id, window, cx);
        }
        if !rollback {
            self.persist_workspace_snapshot(cx);
        }
        cx.notify();
        true
    }

    /// 接收预订阅时重用创建路径的完整生命周期处理，避免两个窗口观察到不同事件语义。
    ///
    /// @author kongweiguang
    fn start_transferred_session_watch(
        &mut self,
        tab_id: TabId,
        pane_id: PaneId,
        session_id: SessionId,
        subscription: SessionSubscription,
        cx: &mut Context<Self>,
    ) {
        let cancellation = CancellationToken::new();
        if let Some(previous) = self
            .session_watch_cancellations
            .insert(session_id.clone(), cancellation.clone())
        {
            previous.cancel();
        }
        self.watch_workspace_terminal_session(
            super::terminal_open::WorkspaceTerminalWatchRequest {
                tab_id,
                pane_id,
                session_id,
                subscription,
                cancellation,
                #[cfg(feature = "acceptance-metrics")]
                fresh_terminal_probe_pending: std::sync::Arc::new(
                    std::sync::atomic::AtomicBool::new(false),
                ),
            },
            cx,
        );
    }

    /// 窗口关闭前先保护活动 Agent，以及未确认操作和其他工具草稿。
    ///
    /// @author kongweiguang
    fn window_close_associated_blocker(
        &self,
        tab_id: &TabId,
        cx: &mut Context<Self>,
    ) -> Option<&'static str> {
        if self.window_close_agent_blocked(tab_id, cx) {
            return Some("请先结束此标签的 Agent 会话并处理面板草稿或未完成操作。");
        }
        if self.window_transfer_broadcast_blocked(tab_id) {
            return Some("请先处理此标签的群发草稿、同步输入或未确认结果。");
        }
        self.window_transfer_tool_blocker(tab_id, cx)
    }

    /// 活动面板和未确认草稿不能随干净的只读缓存一起释放，转移前重新核对。
    ///
    /// @author kongweiguang
    fn window_transfer_associated_blocker(
        &self,
        tab_id: &TabId,
        cx: &mut Context<Self>,
    ) -> Option<&'static str> {
        if self.window_transfer_agent_blocked(tab_id, cx) {
            return Some("请先结束此标签的 Agent 会话并处理面板草稿或未完成操作。");
        }
        if self.window_transfer_broadcast_blocked(tab_id) {
            return Some("请先处理此标签的群发草稿、同步输入或未确认结果。");
        }
        self.window_transfer_tool_blocker(tab_id, cx)
    }

    /// 先检查会话 FIFO、重连和恢复门禁；目标绑定必须来自固定 Tab/Pane，不能跟随当前焦点。
    ///
    /// @author kongweiguang
    fn window_transfer_sources(
        &self,
        tab_id: &TabId,
        cx: &mut Context<Self>,
    ) -> Result<Vec<(PaneId, SessionId)>, &'static str> {
        if let Some(message) = self.window_transfer_associated_blocker(tab_id, cx) {
            return Err(message);
        }
        if self.window_coordinator.is_none() {
            return Err("当前窗口尚未接入窗口协调器。");
        }
        if self.host_shutdown_requested
            || self.pending_quit_intent.is_some()
            || self.is_creating_session
            || self.pending_window_transfer.is_some()
        {
            return Err("请等待当前窗口操作完成后再移动标签。");
        }
        let controller = self
            .workspace_controller
            .as_ref()
            .ok_or("工作区尚未就绪。")?;
        if controller.pending_resource_operation().is_some()
            || controller.pending_close_batch_remaining_count().is_some()
            || matches!(controller.persistence_state(),
                crate::features::workspace_controller::WorkspacePersistenceState::Saving { .. }
                | crate::features::workspace_controller::WorkspacePersistenceState::Conflict { .. }
                | crate::features::workspace_controller::WorkspacePersistenceState::OutcomeUnknown { .. }
                | crate::features::workspace_controller::WorkspacePersistenceState::ReadbackConfirmedUncommitted { .. })
            || self.workspace_runtime.orphan_cleanup_for_tab(tab_id).next().is_some()
        {
            return Err("请先完成工作区保存、关闭或待清理操作。");
        }
        let layout = controller
            .snapshot()
            .terminal_tabs
            .iter()
            .find(|tab| tab.id() == tab_id)
            .and_then(WorkspaceSessionTab::terminal_layout)
            .ok_or("目标终端标签已不存在。")?;
        let mut sources = Vec::new();
        for pane_id in layout.pane_ids() {
            let pane = self
                .workspace_runtime
                .pane(&pane_id)
                .ok_or("终端分屏运行态已失效。")?;
            let snapshot_target = controller
                .snapshot()
                .terminal_panes
                .iter()
                .find(|candidate| candidate.id == pane_id)
                .and_then(|candidate| candidate.target.as_ref());
            if secondary_plugin_target_blocked(self.window_role, pane.persisted.target.as_ref())
                || secondary_plugin_target_blocked(self.window_role, snapshot_target)
            {
                return Err("该终端依赖外部插件主机，无法移到禁用插件的副窗口。");
            }
            if pane.tab_id != *tab_id
                || matches!(
                    pane.phase,
                    RuntimePanePhase::Closing | RuntimePanePhase::CloseFailed
                )
                || self.workspace_resource_operations.contains_key(&pane_id)
            {
                return Err("请先完成此终端的资源操作。");
            }
            if let Some(session_id) = &pane.session_id {
                if !self.session_commands.is_idle(session_id)
                    || self.pane_input_binding_requests.contains_key(session_id)
                    || self
                        .session_action_projection(&pane_id)
                        .is_none_or(|action| action.busy)
                {
                    return Err("终端正在处理输入或连接变化，请稍后重试。");
                }
                sources.push((pane_id, session_id.clone()));
            } else if self.workspace_restore_cancellations.contains_key(&pane_id) {
                return Err("终端正在恢复，请稍后重试。");
            }
        }
        Ok(sources)
    }

    /// 移动前先订阅每个原会话；只在全部订阅成功且身份仍一致时摘取源 owner。
    ///
    /// @author kongweiguang
    pub(super) fn request_window_transfer(
        &mut self,
        tab_id: TabId,
        cx: &mut Context<Self>,
    ) -> bool {
        if self.window_transfer_preparing.is_some() {
            self.status = Some("正在准备另一个标签的窗口转移。".into());
            cx.notify();
            return false;
        }
        let sources = match self.window_transfer_sources(&tab_id, cx) {
            Ok(sources) => sources,
            Err(message) => {
                self.status = Some(message.into());
                cx.notify();
                return false;
            }
        };
        self.window_transfer_preparing = Some(tab_id.clone());
        let sessions = self.services.sessions.clone();
        let executor = self.services.executor.clone();
        let expected = sources.clone();
        let requested_tab = tab_id.clone();
        let source_window = self.window_handle;
        cx.spawn(async move |this, cx| {
            let result = executor
                .run(move |cancellation| async move {
                    let mut prepared = Vec::with_capacity(sources.len());
                    for (pane_id, session_id) in sources {
                        if cancellation.is_cancelled() {
                            return Err(AppError::cancelled("窗口转移已取消"));
                        }
                        let context = sessions
                            .terminal_command_context(session_id.clone())
                            .await?;
                        let owner = SessionOwner::Ui {
                            tab_id: requested_tab.clone(),
                            pane_id,
                        };
                        if context.session_id != session_id || context.owner != owner {
                            return Err(AppError::conflict("终端转移目标已发生变化"));
                        }
                        let subscription = sessions.subscribe(session_id.clone()).await?;
                        prepared.push((
                            UiSessionBinding {
                                session_id,
                                owner,
                                session_generation: context.session_generation,
                            },
                            subscription,
                        ));
                    }
                    Ok(prepared)
                })
                .await;
            let _ = cx.update_window(source_window, |_, window, app| {
                let _ = this.update(app, |root, cx| {
                    if root.window_transfer_preparing.as_ref() != Some(&tab_id) {
                        return;
                    }
                    root.window_transfer_preparing = None;
                    let prepared = match result {
                        Ok(prepared) => prepared,
                        Err(error) => {
                            root.status = Some(error.public_message().to_owned().into());
                            if root
                                .secondary_close
                                .as_ref()
                                .is_some_and(|state| state.merging)
                            {
                                root.cancel_secondary_close(cx);
                            }
                            cx.notify();
                            return;
                        }
                    };
                    let current_sources = match root.window_transfer_sources(&tab_id, cx) {
                        Ok(sources) => sources,
                        Err(message) => {
                            root.status = Some(message.into());
                            if root
                                .secondary_close
                                .as_ref()
                                .is_some_and(|state| state.merging)
                            {
                                root.cancel_secondary_close(cx);
                            }
                            cx.notify();
                            return;
                        }
                    };
                    if current_sources != expected
                        || prepared.iter().any(|(binding, _)| {
                            root.terminal_view_bindings
                                .get(&binding.session_id)
                                .is_some_and(|current| current != binding)
                        })
                    {
                        root.status = Some("终端状态已变化，请重新移动标签。".into());
                        if root
                            .secondary_close
                            .as_ref()
                            .is_some_and(|state| state.merging)
                        {
                            root.cancel_secondary_close(cx);
                        }
                        cx.notify();
                        return;
                    }
                    let metadata = match root
                        .workspace_controller
                        .as_mut()
                        .ok_or_else(|| AppError::conflict("工作区已关闭"))
                        .and_then(|controller| controller.detach_terminal_tab(&tab_id))
                    {
                        Ok(metadata) => metadata,
                        Err(error) => {
                            root.status = Some(error.public_message().to_owned().into());
                            if root
                                .secondary_close
                                .as_ref()
                                .is_some_and(|state| state.merging)
                            {
                                root.cancel_secondary_close(cx);
                            }
                            cx.notify();
                            return;
                        }
                    };
                    let runtime = match root.workspace_runtime.detach_terminal_tab(&tab_id) {
                        Ok(runtime) => runtime,
                        Err(_) => {
                            let restored =
                                root.workspace_controller
                                    .as_mut()
                                    .is_some_and(|controller| {
                                        controller
                                            .insert_detached_terminal_tab(&metadata, true)
                                            .is_ok()
                                    });
                            root.status = Some(if restored {
                                "终端运行态无法安全转移，原标签已保留。".into()
                            } else {
                                "终端仍由原窗口持有，但标签状态恢复失败。".into()
                            });
                            root.refresh_workspace_views(cx);
                            if root
                                .secondary_close
                                .as_ref()
                                .is_some_and(|state| state.merging)
                            {
                                root.cancel_secondary_close(cx);
                            }
                            cx.notify();
                            return;
                        }
                    };
                    let mut bindings = Vec::with_capacity(prepared.len());
                    let mut subscriptions = Vec::with_capacity(prepared.len());
                    for (binding, subscription) in prepared {
                        if let Some(watch) =
                            root.session_watch_cancellations.remove(&binding.session_id)
                        {
                            watch.cancel();
                        }
                        if let kerminal_domain::sessions::SessionOwner::Ui { pane_id, .. } =
                            &binding.owner
                        {
                            root.session_reconnect.cancel_for_pane(pane_id);
                            root.terminal_link_discovery_caches.remove(pane_id);
                        }
                        root.invalidate_pane_input_handler(&binding.session_id, cx);
                        if let Some(tools) = root.workspace_tools.remove(&binding.session_id) {
                            root.terminal_tools_runtime.cancel_source(tools.entity_id());
                        }
                        root.workspace_tool_subscriptions
                            .remove(&binding.session_id);
                        subscriptions.push((binding.session_id.clone(), subscription));
                        bindings.push(binding);
                    }
                    root.workspace_renders.remove(&tab_id);
                    root.workspace_render_subscriptions.remove(&tab_id);
                    let transfer =
                        DetachedTabTransfer::new(metadata, runtime, bindings, subscriptions);
                    root.pending_window_transfer = Some(transfer.clone());
                    root.refresh_workspace_views(cx);
                    root.reconcile_agent_panel_for_tab(window, cx);
                    root.reconcile_tab_tool_contents(window, cx);
                    match root.window_role {
                        WindowRole::Primary => {
                            cx.emit(RootViewEvent::DetachTabToNewWindow(transfer))
                        }
                        WindowRole::Secondary { .. } => {
                            cx.emit(RootViewEvent::MergeTabToPrimaryWindow(transfer))
                        }
                    }
                    cx.notify();
                });
            });
        })
        .detach();
        true
    }
}
