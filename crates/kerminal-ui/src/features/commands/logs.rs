//! 终端工具栏中的独立命令历史视图，不复用命令工作区的 Entity 状态。
//!
//! @author kongweiguang

use std::{collections::HashMap, sync::Arc, time::Instant};

use gpui_kit::{
    AppContext as _, ClipboardItem, Context, Entity, EventEmitter, FocusHandle, SharedString,
    Subscription, Window,
    component::{
        WindowExt as _,
        button::ButtonVariant,
        input::{InputEvent, InputState},
    },
    div,
    prelude::*,
    px,
};
use kerminal_application::{
    AppError, ApplicationTaskExecutor, PublicErrorCode,
    commands::{
        CommandHistoryAvailability, CommandsService, SnippetExecutionService, SnippetRenderResult,
    },
    preferences::ThemeMode,
    sessions::UiSessionBinding,
};
use kerminal_domain::{
    commands::{CommandHistoryEntry, CommandHistorySource, CommandHistoryTarget},
    identity::{HostId, PaneId},
    sessions::{SessionInfo, SessionOwner, SessionTarget},
};
use tokio_util::sync::CancellationToken;

#[cfg(test)]
use super::history_query::history_timestamp;
use super::history_query::{
    HistoryScope, PAGE_SIZE, page_window as logs_page_window, target_label,
};
use crate::theme::{ThemeTokens, UiMetrics};
use crate::ui_motion::{TargetDataEntrance, motion_allowed};

#[path = "logs/recordings.rs"]
mod recordings;
#[path = "logs/render_history.rs"]
mod render_history;

#[cfg(feature = "right-rail-acceptance")]
#[path = "logs/right_rail_acceptance.rs"]
pub(super) mod right_rail_acceptance;

use recordings::RecordingsTabState;
pub(crate) use recordings::{LogsPanelTab, LogsRecordingEvent, format_byte_size};
#[cfg(test)]
use render_history::{
    format_history_metadata, history_count_label, history_entry_context,
    history_entry_context_detail, history_page_size, history_range_label, pagination_visible,
    source_options,
};

pub(super) const HISTORY_LIMIT: usize = 100;

/// 隐藏期间收敛的写操作结果暂存上限；只覆盖快速跨目标切换的少数在途写入，
/// 超出即淘汰最旧，避免长会话无界积累。同一时刻在途写操作入口互相门禁，
/// 实际并发量远低于该值。
const DEFERRED_MUTATION_LIMIT: usize = 4;

/// 列表绘制与分页测量共用同一份密度投影，避免文字放大后沿用旧的固定行容量。
#[derive(Clone, Copy)]
pub(super) struct HistoryGeometry {
    pub(super) row_height: gpui_kit::Pixels,
    pub(super) header_height: gpui_kit::Pixels,
    pub(super) pagination_height: gpui_kit::Pixels,
}

impl HistoryGeometry {
    /// 控件、留白与物理边线分别取自共享度量和单像素边界，紧凑默认保持原有可见容量。
    ///
    /// @author kongweiguang
    pub(super) fn from_metrics(metrics: UiMetrics) -> Self {
        Self {
            row_height: metrics.control_height + metrics.panel_padding + metrics.gap,
            header_height: metrics.control_height + metrics.gap / 2. + px(1.),
            pagination_height: metrics.control_height + metrics.panel_padding + px(1.),
        }
    }
}

/// Logs 当前绑定的 pane、目标和可信 host；session generation 只用于迟到响应保护。
#[derive(Clone, Debug)]
pub struct LogsTarget {
    binding: UiSessionBinding,
    scope: HistoryScope,
    target: CommandHistoryTarget,
    detail: String,
}

impl PartialEq for LogsTarget {
    /// 展示标题不属于历史请求身份，pane 改名不能使在途查询或清理回执失效。
    ///
    /// @author kongweiguang
    fn eq(&self, other: &Self) -> bool {
        self.binding == other.binding && self.scope == other.scope && self.target == other.target
    }
}

impl Eq for LogsTarget {}

impl LogsTarget {
    /// Root 复用已验证的历史目标绑定，为片段预填冻结同一 pane/session 身份。
    ///
    /// @author kongweiguang
    pub(crate) fn binding(&self) -> &UiSessionBinding {
        &self.binding
    }

    /// 将真实 UI binding 与会话快照匹配后冻结历史 scope；HostId 只接受组合根提供的可信引用。
    ///
    /// Telnet 与 Serial 的 SessionTarget 不包含 HostId，因此缺少配置映射时省略该筛选，
    /// 不从网络地址或设备路径推导主机身份。
    ///
    /// @author kongweiguang
    pub fn from_ui_session(
        binding: UiSessionBinding,
        session: &SessionInfo,
        remote_host_id: Option<HostId>,
    ) -> Option<Self> {
        if binding.session_id != session.session_id || binding.owner != session.owner {
            return None;
        }
        Self::from_ui_target(binding, &session.target, remote_host_id)
    }

    /// 从 Root pane 投影的强类型目标构造 scope，不要求伪造或补查完整 SessionInfo。
    ///
    /// SSH 的 HostId 必须与目标内的 HostId 一致；Telnet/Serial 没有 HostId 字段，
    /// 只接收调用方按该 pane 的权威保存目标解析出的可信 HostId，不使用当前选中主机。
    /// Local/Container 沿用旧 Logs 的目标范围，不继承无关的远端 HostId。
    ///
    /// @author kongweiguang
    pub fn from_ui_target(
        binding: UiSessionBinding,
        target: &SessionTarget,
        trusted_host: Option<HostId>,
    ) -> Option<Self> {
        let pane_id = match &binding.owner {
            SessionOwner::Ui { pane_id, .. } => pane_id.clone(),
            SessionOwner::Agent { .. } | SessionOwner::Mcp | SessionOwner::Service { .. } => {
                return None;
            }
        };
        if let SessionTarget::Ssh(ssh_target) = target
            && trusted_host
                .as_ref()
                .is_some_and(|host_id| host_id != &ssh_target.host_id)
        {
            return None;
        }
        Some(Self::from_session_parts(
            binding,
            target,
            pane_id,
            trusted_host,
        ))
    }

    /// 把会话目标映射为冻结 0.3.45 历史筛选，不把一次 session ID 写进 pane 级查询；detail 仅用于目标展示。
    ///
    /// @author kongweiguang
    fn from_session_parts(
        binding: UiSessionBinding,
        session_target: &SessionTarget,
        pane_id: PaneId,
        remote_host_id: Option<HostId>,
    ) -> Self {
        let detail = match session_target {
            SessionTarget::Local(target) => target.program.to_string_lossy().into_owned(),
            SessionTarget::Ssh(target) => target.host_id.to_string(),
            SessionTarget::Telnet(target) => remote_host_id.as_ref().map_or_else(
                || format!("{}:{}", target.host, target.port),
                ToString::to_string,
            ),
            SessionTarget::Serial(target) => remote_host_id
                .as_ref()
                .map_or_else(|| target.device.display().to_string(), ToString::to_string),
            SessionTarget::Container(target) => target.container_id.clone(),
        };
        let (target, remote_host_id) = match session_target {
            SessionTarget::Local(_) => (CommandHistoryTarget::Local, None),
            SessionTarget::Ssh(target) => (
                CommandHistoryTarget::Ssh,
                remote_host_id.or_else(|| Some(target.host_id.clone())),
            ),
            SessionTarget::Telnet(_) => (CommandHistoryTarget::Telnet, remote_host_id),
            SessionTarget::Serial(_) => (CommandHistoryTarget::Serial, remote_host_id),
            SessionTarget::Container(_) => (CommandHistoryTarget::Container, None),
        };
        let scope = HistoryScope::pane(target, pane_id, remote_host_id);
        Self {
            binding,
            scope,
            target,
            detail,
        }
    }

    /// 返回当前 pane 级请求范围，清理确认和搜索始终从同一 target 快照创建。
    ///
    /// @author kongweiguang
    fn scope(&self) -> &HistoryScope {
        &self.scope
    }

    /// 片段管理器按 main 只限定 pane，避免额外 target/host 筛选漏掉该分屏的历史。
    ///
    /// @author kongweiguang
    pub(crate) fn snippet_history_request(
        &self,
        limit: usize,
    ) -> kerminal_domain::commands::CommandHistoryListRequest {
        let scoped = self.scope.list_request(String::new(), None, limit);
        kerminal_domain::commands::CommandHistoryListRequest {
            pane_id: scoped.pane_id,
            limit: Some(limit),
            ..Default::default()
        }
    }

    /// 构造与 main 一致的简短目标类型标签；具体身份由单独的 detail 展示。
    ///
    /// @author kongweiguang
    pub(super) fn label(&self) -> SharedString {
        target_label(self.target)
    }

    /// 提供稳定的会话目标身份，不从筛选文字或当前选择推断 HostId。
    ///
    /// @author kongweiguang
    pub(super) fn detail(&self) -> &str {
        &self.detail
    }

    /// 只接受同一 UI pane 的展示标题，避免焦点切换期间错配到冻结的历史目标。
    ///
    /// @author kongweiguang
    pub(crate) fn with_pane_detail(mut self, pane_id: &PaneId, detail: String) -> Self {
        let matches_pane = matches!(
            &self.binding.owner,
            SessionOwner::Ui {
                pane_id: target_pane,
                ..
            } if target_pane == pane_id
        );
        if matches_pane && !detail.trim().is_empty() {
            self.detail = detail;
        }
        self
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct HistoryReadKey {
    target: LogsTarget,
    query: String,
    source: Option<CommandHistorySource>,
}

/// 终端写入结果携带点击时的 binding 和焦点，Root 仍需确认当前视图及焦点后再归还终端。
///
/// @author kongweiguang
#[derive(Clone, Debug)]
pub(crate) struct LogsTerminalFillCompleted {
    pub(crate) binding: UiSessionBinding,
    pub(crate) expected_focus: Option<FocusHandle>,
    pub(crate) generation: u64,
}

/// 单次填入独占写入槽，切换目标只请求取消并等待原 writer 的真实回执。
pub(super) struct HistoryFillOperation {
    generation: u64,
    pub(super) entry_id: String,
    target: LogsTarget,
    cancellation: CancellationToken,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum HistoryFillStatus {
    Confirmed(String),
    Problem(String),
}

/// 回读结果如何对待 `status`：普通刷新可能对应已被取代的旧提示，删除/清理成功后的
/// 权威回读则只刷新列表，不能让刚写入的确认文案在下一帧消失。
/// Preserve 携带发起写操作时的交互代次，回读落盘时若代次已变，说明新交互已经接管提示，
/// 此时既不能清掉也不能保留旧确认，只能不动当前提示。
///
/// @author kongweiguang
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum HistoryStatusPolicy {
    Replace,
    Preserve(u64),
}

/// 写操作在面板隐藏或目标暂时离开后收敛的结果；按发起目标保存，
/// 只有原目标重新成为当前可见视图时才交还提示，避免被无关目标冒领。
/// 不携带交互代次：回执已经发生，重显时按当前可见视图重新归属，
/// 之后的用户交互仍通过既有 status/error 清理规则接管。
///
/// @author kongweiguang
#[derive(Clone, Debug)]
struct DeferredMutationOutcome {
    target: LogsTarget,
    message: MutationMessage,
}

/// 写操作结果的展示类别；成功确认需要列表回读配合，失败必须让用户看到。
///
/// @author kongweiguang
#[derive(Clone, Debug)]
enum MutationMessage {
    Confirmed(String),
    Failed(String),
}

/// 将焦点票据和反馈状态放在一起，使列表交互只能丢弃已确认的提示。
#[derive(Default)]
pub(super) struct HistoryFillFeedback {
    pub(super) generation: u64,
    pub(super) status: Option<HistoryFillStatus>,
    pub(super) unknown_target: Option<LogsTarget>,
}

impl HistoryFillFeedback {
    /// 用户开始新的列表交互后，旧成功与焦点票据失效；未解决结果仍须等待用户处理。
    ///
    /// @author kongweiguang
    pub(super) fn begin_interaction(&mut self) -> u64 {
        self.generation = self.generation.wrapping_add(1).max(1);
        if matches!(self.status, Some(HistoryFillStatus::Confirmed(_))) {
            self.status = None;
        }
        self.generation
    }

    /// 只展示仍属于当前交互的成功；过期回执不能恢复提示或触发焦点转移。
    ///
    /// @author kongweiguang
    fn confirm(&mut self, generation: u64, message: String) -> bool {
        if generation != self.generation {
            return false;
        }
        self.status = Some(HistoryFillStatus::Confirmed(message));
        true
    }

    /// 失败即使迟到也要告知用户，不能因为列表变化而丢弃。
    ///
    /// @author kongweiguang
    fn fail(&mut self, message: String) {
        self.status = Some(HistoryFillStatus::Problem(message));
    }

    /// 未知结果独立保留原目标和重试门禁，避免列表交互造成重复写入。
    ///
    /// @author kongweiguang
    fn outcome_unknown(&mut self, target: LogsTarget) {
        self.unknown_target = Some(target);
        self.status = None;
    }
}

/// 独立 Logs Entity；只持有筛选与展示状态，所有历史数据仍由共享 CommandsService 读取。
pub struct LogsView {
    pub(super) commands: Arc<CommandsService>,
    executor: ApplicationTaskExecutor,
    pub(super) terminal_fill_service: Option<Arc<SnippetExecutionService>>,
    pub(super) query: Entity<InputState>,
    pub(super) query_value: String,
    pub(super) target: Option<LogsTarget>,
    /// 仅用于历史卡片的友好标签；请求和清理仍以 entry 中的 HostId 为准。
    pub(super) host_display_names: HashMap<HostId, SharedString>,
    theme_mode: ThemeMode,
    pub(super) active: bool,
    /// 数据区入场只响应“目标变化 + 首个已接纳结果”，普通刷新与迟到响应不重放。
    pub(super) data_entrance: TargetDataEntrance,
    /// 测试只替换系统侧动效结论，应用内 reduce_motion 仍由生产门禁优先判定。
    /// 常驻字段配合 `cfg!(test)` 读取，避免 `src` 出现测试专属属性；生产构建恒为 None。
    #[cfg_attr(not(test), allow(dead_code))]
    motion_allowed_for_test: Option<bool>,
    /// 记录 `ready` 真正启动入场的次数，避免用时序或渲染采样碰运气。
    /// 生产不读取该计数，保留常驻字段只为让外置测试能直接观察真实分支。
    #[cfg_attr(not(test), allow(dead_code))]
    started_entrances_for_test: usize,
    /// 记录旧代次/旧目标回执真正走到拒绝分支的次数；测试据此确认回执已被处理，
    /// 而不是只证明仓储 future 已完成或固定次数泵循环碰巧跑完。
    #[cfg_attr(not(test), allow(dead_code))]
    stale_responses_rejected_for_test: usize,
    pub(super) source: Option<CommandHistorySource>,
    pub(super) page: usize,
    pub(super) page_size: usize,
    entries: Vec<CommandHistoryEntry>,
    /// 成功结果对应的完整 target/query/source；只有它与当前筛选一致时，空态和计数才可信。
    /// 用 key 而不是布尔值，避免新筛选等待期沿用旧结果；LogsTarget 比较忽略展示 detail。
    history_snapshot_key: Option<HistoryReadKey>,
    pub(super) loading: bool,
    pub(super) error: Option<String>,
    pub(super) status: Option<String>,
    /// 最近一次复制成功的历史行 ID，用于原地局部图标反馈，避免插入状态条挤动列表。
    pub(super) copied_entry_id: Option<String>,
    /// 待用户二次确认清空的历史目标快照；切目标、切页签或隐藏面板时立即作废。
    pub(super) pending_clear_confirmation: Option<LogsTarget>,
    /// 写入反馈与历史查询分开保存，避免刷新结果覆盖待用户检查的操作结果。
    pub(super) fill_feedback: HistoryFillFeedback,
    pub(super) fill_operation: Option<HistoryFillOperation>,
    pub(super) clear_target_in_flight: Option<LogsTarget>,
    /// 隐藏或目标离开期间收敛的删除/清理结果；每个目标最多一条，超过上限淘汰最旧，
    /// 既保证结果不被静默丢弃，也避免长会话跨多个 pane 切换时无界积累。
    deferred_mutations: Vec<DeferredMutationOutcome>,
    generation: u64,
    read_key: Option<HistoryReadKey>,
    /// 接受性 readiness 要区分“成功返回空列表”和“尚未返回”；不进入普通运行构建。
    /// 它只服务 acceptance 的读取完成判定，展示可信快照仍由 history_snapshot_key 独立维护。
    #[cfg(feature = "right-rail-acceptance")]
    loaded_read_key: Option<HistoryReadKey>,
    #[cfg(feature = "right-rail-acceptance")]
    acceptance: right_rail_acceptance::LogsAcceptanceState,
    read_cancellation: Option<CancellationToken>,
    active_tab: LogsPanelTab,
    recordings: RecordingsTabState,
    _query_subscription: Subscription,
}

impl EventEmitter<LogsTerminalFillCompleted> for LogsView {}
impl EventEmitter<LogsRecordingEvent> for LogsView {}

impl LogsView {
    /// 在 Root 单独创建工具 Entity 并订阅输入变化；搜索变更使旧成功反馈和焦点票据失效。
    ///
    /// @author kongweiguang
    pub fn new(
        commands: Arc<CommandsService>,
        executor: ApplicationTaskExecutor,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let query = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(crate::locale::text("搜索命令", "Search commands"))
        });
        let query_subscription =
            cx.subscribe_in(&query, window, |view, _, event: &InputEvent, _, cx| {
                if matches!(event, InputEvent::Change)
                    && view.query_value != view.query.read(cx).value()
                {
                    let query = view.query.read(cx).value().to_string();
                    view.set_query(query, cx);
                }
            });
        Self {
            commands,
            executor,
            terminal_fill_service: None,
            query,
            query_value: String::new(),
            target: None,
            host_display_names: HashMap::new(),
            theme_mode: ThemeMode::System,
            active: false,
            data_entrance: TargetDataEntrance::default(),
            motion_allowed_for_test: None,
            started_entrances_for_test: 0,
            stale_responses_rejected_for_test: 0,
            source: None,
            page: 1,
            page_size: PAGE_SIZE,
            entries: Vec::new(),
            history_snapshot_key: None,
            loading: false,
            error: None,
            status: None,
            copied_entry_id: None,
            pending_clear_confirmation: None,
            fill_feedback: HistoryFillFeedback::default(),
            fill_operation: None,
            clear_target_in_flight: None,
            deferred_mutations: Vec::new(),
            generation: 0,
            read_key: None,
            #[cfg(feature = "right-rail-acceptance")]
            loaded_read_key: None,
            #[cfg(feature = "right-rail-acceptance")]
            acceptance: right_rail_acceptance::LogsAcceptanceState::default(),
            read_cancellation: None,
            active_tab: LogsPanelTab::History,
            recordings: RecordingsTabState::default(),
            _query_subscription: query_subscription,
        }
    }

    /// 注入组合根持有的终端填入用例；日志视图不自行创建会话服务或绕过 writer。
    ///
    /// @author kongweiguang
    pub(crate) fn set_terminal_fill_service(
        &mut self,
        service: Option<Arc<SnippetExecutionService>>,
        cx: &mut Context<Self>,
    ) {
        self.terminal_fill_service = service;
        cx.notify();
    }

    /// 焦点票据必须仍属于相同活动视图及目标，避免异步完成后抢占新导航。
    ///
    /// @author kongweiguang
    pub(crate) fn terminal_fill_completion_is_current(
        &self,
        event: &LogsTerminalFillCompleted,
    ) -> bool {
        history_fill_completion_matches(
            self.active,
            self.fill_feedback.generation,
            self.target.as_ref(),
            self.fill_operation.is_some(),
            self.fill_feedback.unknown_target.is_some(),
            event,
        )
    }

    /// 同步 Root 已加载的主机名投影，仅改变历史上下文的可读标签，不触碰冻结筛选目标。
    ///
    /// @author kongweiguang
    pub fn set_host_display_names(
        &mut self,
        names: HashMap<HostId, SharedString>,
        cx: &mut Context<Self>,
    ) {
        if self.host_display_names != names {
            self.host_display_names = names;
            cx.notify();
        }
    }

    /// 语言切换只刷新搜索占位，不重建输入实体或清空当前查询与焦点。
    ///
    /// @author kongweiguang
    pub fn refresh_locale(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.query.update(cx, |input, cx| {
            input.set_placeholder(
                crate::locale::text("搜索命令", "Search commands"),
                window,
                cx,
            )
        });
        cx.notify();
    }

    /// pane/session generation 改变时取消旧查询与待接纳的填入，并保留仍在收敛或待核对的写入结果；
    /// 数据区入场只登记目标代次和中断采样，待该目标的首个有效结果消费，仅在可见时播放，不缓存旧列表。
    ///
    /// @author kongweiguang
    pub fn set_target(&mut self, target: Option<LogsTarget>, cx: &mut Context<Self>) {
        if self.target == target {
            let detail_changed = self
                .target
                .as_ref()
                .zip(target.as_ref())
                .is_some_and(|(current, next)| current.detail != next.detail);
            if detail_changed {
                self.target = target;
                cx.notify();
            }
            return;
        }
        self.cancel_read();
        self.cancel_terminal_fill();
        self.fill_feedback.begin_interaction();
        // 目标离开后，该目标隐藏期间收敛的删除/清理结果不再属于任何可见视图，
        // 一次性作废且不补投：保留会在切换回来时展示过期的操作反馈，属于冒领。
        self.deferred_mutations.clear();
        #[cfg(feature = "right-rail-acceptance")]
        self.acceptance
            .invalidate_pending("Logs target changed during acceptance seeding");
        self.generation = self.generation.wrapping_add(1).max(1);
        self.target = target;
        self.entries.clear();
        self.history_snapshot_key = None;
        #[cfg(feature = "right-rail-acceptance")]
        {
            self.loaded_read_key = None;
        }
        self.page = 1;
        self.loading = false;
        self.error = None;
        self.status = None;
        self.copied_entry_id = None;
        self.pending_clear_confirmation = None;
        let has_target = self.target.is_some();
        // 先完成对 self 的只读动效判断，再可变借用入场状态，避免参数求值期间重叠借用。
        // 无目标时 armed 恒为假，allow_motion 不会被消费；跳过系统偏好查询省一次 SPI。
        let allow_motion = has_target && self.data_motion_allowed(cx.reduce_motion());
        self.data_entrance
            .target_changed(has_target, allow_motion, Instant::now());
        if self.active {
            self.reload_history(cx);
        }
        cx.notify();
    }

    /// 主题变化只触发重绘；颜色由 Window 当前主题令牌提供，不保留硬编码主题副本。
    ///
    /// @author kongweiguang
    pub fn set_theme_mode(&mut self, mode: ThemeMode, cx: &mut Context<Self>) {
        if self.theme_mode != mode {
            self.theme_mode = mode;
            cx.notify();
        }
    }

    /// 隐藏时允许读取收敛，并协作取消尚未接纳的填入；返回后不能沿用旧成功提示或焦点票据。
    /// 数据区入场立即落位并停止帧请求；仅当没有成功结果时才保留等待，隐藏期间的成功会静默消费，
    /// 重显后的同目标刷新不再重放入场。隐藏期间收敛的删除/清理结果进入暂存区，
    /// 重显时按原目标交还给用户，不在隐藏瞬间写入提示。
    ///
    /// @author kongweiguang
    pub fn set_active(&mut self, active: bool, cx: &mut Context<Self>) {
        if self.active == active {
            return;
        }
        self.active = active;
        if active {
            // 重显先清掉过期的等待状态，再交还本目标隐藏期间收敛的删除/清理结果；
            // 交还只改展示，权威回读由原异步任务完成，交还成功后由 Preserve 规则保留提示。
            self.loading = false;
            self.deliver_deferred_mutations(cx);
            self.reload_history(cx);
            if self.recordings.service.is_some()
                && (self.active_tab == LogsPanelTab::Recordings || !self.recordings.loaded)
            {
                self.reload_recordings(cx);
            }
        } else {
            self.cancel_terminal_fill();
            self.fill_feedback.begin_interaction();
            self.copied_entry_id = None;
            self.pending_clear_confirmation = None;
            self.recordings.clear_transient_state();
            self.data_entrance.settle();
            #[cfg(feature = "right-rail-acceptance")]
            if self
                .acceptance
                .invalidate_pending("Logs panel was hidden during acceptance seeding")
            {
                self.loading = false;
            }
        }
        cx.notify();
    }

    /// 把暂存的删除/清理结果交给当前可见目标：成功写回确认（其后的权威回读按
    /// Preserve 保留），失败写入 error；不属于当前目标的结果继续等待，不冒领。
    ///
    /// @author kongweiguang
    fn deliver_deferred_mutations(&mut self, cx: &mut Context<Self>) {
        let Some(target) = self.target.clone() else {
            return;
        };
        let delivered = self
            .deferred_mutations
            .iter()
            .position(|outcome| outcome.target == target)
            .map(|index| self.deferred_mutations.remove(index));
        let Some(outcome) = delivered else {
            return;
        };
        match outcome.message {
            MutationMessage::Confirmed(text) => {
                // 交还属于新的可见结果：先开启新的交互上下文，避免旧代次规则拦截；
                // 其后的权威回读用该代次 Preserve，确认不会被同帧刷新清掉。
                let interaction = self.fill_feedback.begin_interaction();
                self.status = Some(text.clone());
                self.fill_feedback.confirm(interaction, text);
            }
            MutationMessage::Failed(error) => {
                self.error = Some(error);
            }
        }
        cx.notify();
    }

    /// 动效判断始终让应用内 reduce_motion 优先；测试注入只替换系统侧结论，
    /// 既不改变生产分支，也不能据此宣称真实 Windows SPI 或原生视觉已经验证。
    ///
    /// @author kongweiguang
    fn data_motion_allowed(&self, reduce_motion: bool) -> bool {
        if reduce_motion {
            return false;
        }
        // 生产构建该字段恒为 None；用 cfg! 常量分支而非条件编译属性，保持 src 无测试专属项。
        if cfg!(test)
            && let Some(allowed) = self.motion_allowed_for_test
        {
            return allowed;
        }
        motion_allowed(false)
    }

    /// 根据当前已确认的记录与 pane 范围取正文，避免旧行点击复制另一个目标的数据；有效操作使旧成功提示失效。
    ///
    /// @author kongweiguang
    pub(super) fn copy_entry(&mut self, entry_id: &str, cx: &mut Context<Self>) {
        if !self.history_snapshot_is_current() {
            return;
        }
        let Some(target) = self.target.as_ref().filter(|_| self.active) else {
            return;
        };
        let Some(command) = self
            .entries
            .iter()
            .find(|entry| entry.id == entry_id && target.scope().contains_entry(entry))
            .map(|entry| entry.command.clone())
        else {
            return;
        };
        self.fill_feedback.begin_interaction();
        cx.write_to_clipboard(ClipboardItem::new_string(command));
        self.copied_entry_id = Some(entry_id.to_owned());
        self.status = Some(crate::locale::text("命令已复制", "Command copied").to_string());
        cx.notify();
    }

    /// 校验历史行仍属于当前已确认快照后，通过类型化事件交由 Root 打开新建片段表单并预填命令。
    ///
    /// @author kongweiguang
    pub(super) fn save_entry_as_snippet(&mut self, entry_id: &str, cx: &mut Context<Self>) -> bool {
        if !self.history_snapshot_is_current() {
            return false;
        }
        let Some(target) = self.target.as_ref().filter(|_| self.active) else {
            return false;
        };
        let Some(command) = self
            .entries
            .iter()
            .find(|entry| entry.id == entry_id && target.scope().contains_entry(entry))
            .map(|entry| entry.command.clone())
            .filter(|command| !command.trim().is_empty())
        else {
            return false;
        };
        cx.emit(LogsRecordingEvent::SaveCommandAsSnippet { command });
        true
    }

    /// 关闭历史填入错误提示，不影响未知结果的核对门禁。
    ///
    /// @author kongweiguang
    pub(super) fn dismiss_fill_problem(&mut self, cx: &mut Context<Self>) {
        if matches!(
            self.fill_feedback.status,
            Some(HistoryFillStatus::Problem(_))
        ) {
            self.fill_feedback.status = None;
            cx.notify();
        }
    }

    /// 仅向点击时冻结的可见终端写入单行 Paste；不追加回车，并保留迟到的失败或未知回执。
    ///
    /// @author kongweiguang
    pub(super) fn fill_entry(
        &mut self,
        entry_id: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.active
            || self.loading
            || !self.history_snapshot_is_current()
            || self.clear_target_in_flight.is_some()
            || self.fill_operation.is_some()
            || self.fill_feedback.unknown_target.is_some()
        {
            return;
        }
        let (Some(target), Some(service)) =
            (self.target.clone(), self.terminal_fill_service.clone())
        else {
            return;
        };
        let Some(command) = self
            .entries
            .iter()
            .find(|entry| entry.id == entry_id && target.scope().contains_entry(entry))
            .map(|entry| entry.command.clone())
            .filter(|command| history_fill_command_is_valid(command))
        else {
            return;
        };

        let generation = self.fill_feedback.begin_interaction();
        let binding = target.binding().clone();
        let expected_focus = window.focused(cx);
        let cancellation = CancellationToken::new();
        self.fill_operation = Some(HistoryFillOperation {
            generation,
            entry_id: entry_id.to_owned(),
            target: target.clone(),
            cancellation: cancellation.clone(),
        });
        let executor = self.executor.clone();
        cx.spawn_in(window, async move |this, cx| {
            let fill_binding = binding.clone();
            let result = executor
                .run_cancellable(cancellation, move |operation_cancellation| async move {
                    service
                        .fill_direct(
                            SnippetRenderResult {
                                command,
                                sensitive: false,
                            },
                            fill_binding,
                            operation_cancellation,
                        )
                        .await
                        .map(|_| ())
                })
                .await;
            let _ = cx.update(|_, app| {
                let _ = this.update(app, |view, cx| {
                    if !view.fill_operation.as_ref().is_some_and(|operation| {
                        operation.generation == generation && operation.target == target
                    }) {
                        return;
                    }
                    view.fill_operation = None;
                    let same_target = view.target.as_ref() == Some(&target);
                    match result {
                        Ok(()) => {
                            let current = view.fill_feedback.confirm(
                                generation,
                                crate::locale::text(
                                    "已向原终端填入命令，可在终端编辑",
                                    "Command filled in the original terminal; you can keep editing",
                                )
                                .to_string(),
                            );
                            if same_target && view.active && current {
                                cx.emit(LogsTerminalFillCompleted {
                                    binding,
                                    expected_focus,
                                    generation,
                                });
                            }
                        }
                        Err(error) if error.public_code() == PublicErrorCode::OutcomeUnknown => {
                            view.fill_feedback.outcome_unknown(target);
                        }
                        Err(error) if error.public_code() == PublicErrorCode::Cancelled => {
                            view.fill_feedback.fail(
                                crate::locale::text("终端填入已取消", "Terminal fill cancelled")
                                    .to_string(),
                            );
                        }
                        Err(error) => {
                            view.fill_feedback.fail(error.public_message().to_owned());
                        }
                    }
                    cx.notify();
                });
            });
        })
        .detach();
        cx.notify();
    }

    /// 切换目标只通知用例停止尚未提交的写入；在途操作保留到收到明确或未知回执。
    ///
    /// @author kongweiguang
    fn cancel_terminal_fill(&mut self) {
        if let Some(operation) = self.fill_operation.as_ref() {
            operation.cancellation.cancel();
        }
    }

    /// 暂存隐藏/目标离开期间收敛的删除/清理结果。每个目标只保留最新一条：
    /// 同一目标不可能同时有两个合法在途写操作（入口互相门禁），重复到达只会是
    /// 已被取代的旧结果；上限淘汰最旧条目，防止跨目标反复切换造成无界积累。
    ///
    /// @author kongweiguang
    fn defer_mutation_outcome(&mut self, outcome: DeferredMutationOutcome) {
        if let Some(existing) = self
            .deferred_mutations
            .iter_mut()
            .find(|existing| existing.target == outcome.target)
        {
            *existing = outcome;
            return;
        }
        if self.deferred_mutations.len() >= DEFERRED_MUTATION_LIMIT {
            self.deferred_mutations.remove(0);
        }
        self.deferred_mutations.push(outcome);
    }

    /// 仅接受当前活动 UI binding 的成功查询；空历史是有效的实际回执，未完成或失败则不通过。
    ///
    /// @author kongweiguang
    #[cfg(feature = "right-rail-acceptance")]
    pub(crate) fn right_rail_acceptance_history_ready(&self, binding: &UiSessionBinding) -> bool {
        let Some(target) = self.target.as_ref() else {
            return false;
        };
        let expected_key = HistoryReadKey {
            target: target.clone(),
            query: self.query_value.clone(),
            source: self.source,
        };
        self.active
            && target.binding() == binding
            && !self.loading
            && self.error.is_none()
            && self.loaded_read_key.as_ref() == Some(&expected_key)
    }

    /// 只有成功结果仍对应当前 target/query/source 时，旧空态和范围计数才是已确认数据。
    /// 同筛选刷新继续可信，避免等待期内容消失；新目标或新筛选不能借用旧快照。
    ///
    /// @author kongweiguang
    pub(super) fn history_snapshot_is_current(&self) -> bool {
        let Some(target) = self.target.as_ref() else {
            return false;
        };
        self.history_snapshot_key.as_ref().is_some_and(|trusted| {
            trusted.target == *target
                && trusted.query == self.query_value
                && trusted.source == self.source
        })
    }

    /// 新筛选或失败等待期间旧 entries 仍留在内存，但不能作为当前列表展示或开放动作。
    /// 只有 key 仍匹配时才返回真实行；同筛选刷新因此保留可信内容，目标切换因 key 清空而隐藏。
    ///
    /// @author kongweiguang
    pub(super) fn displayed_entries(&self) -> &[CommandHistoryEntry] {
        if self.history_snapshot_is_current() {
            &self.entries
        } else {
            &[]
        }
    }

    /// 只查询明确 pane 目标的最近一百条；权威刷新不改变填入反馈，空结果也能证明读取完成。
    /// 请求发起时捕获目标代次，迟到结果既受 generation 拒绝，也不能消费新目标的入场机会。
    /// 普通刷新不承诺保留 `status`：它可能描述的是已被新交互取代的旧结果。
    ///
    /// @author kongweiguang
    pub(super) fn reload_history(&mut self, cx: &mut Context<Self>) {
        self.reload_history_with(cx, HistoryStatusPolicy::Replace);
    }

    /// 删除/清理成功后的权威回读只更新列表，不抹除刚产生的确认文案。
    /// 记录发起时的交互代次，使回读期间发生的新交互仍能接管提示。
    ///
    /// @author kongweiguang
    fn reload_history_after_mutation(&mut self, interaction: u64, cx: &mut Context<Self>) {
        self.reload_history_with(cx, HistoryStatusPolicy::Preserve(interaction));
    }

    /// 回读共用实现：同一请求身份、代次和入场规则，只在结果落盘时按策略处理操作提示。
    ///
    /// @author kongweiguang
    fn reload_history_with(&mut self, cx: &mut Context<Self>, status_policy: HistoryStatusPolicy) {
        let Some(target) = self.target.clone() else {
            self.cancel_read();
            self.entries.clear();
            self.history_snapshot_key = None;
            self.loading = false;
            #[cfg(feature = "right-rail-acceptance")]
            {
                self.loaded_read_key = None;
            }
            return;
        };
        let request_key = HistoryReadKey {
            target,
            query: self.query_value.clone(),
            source: self.source,
        };
        #[cfg(feature = "right-rail-acceptance")]
        if self
            .loaded_read_key
            .as_ref()
            .is_some_and(|loaded| loaded != &request_key)
        {
            self.loaded_read_key = None;
        }
        if !self.active {
            if self
                .read_key
                .as_ref()
                .is_some_and(|current| current != &request_key)
            {
                self.cancel_read();
                self.generation = self.generation.wrapping_add(1).max(1);
                self.loading = false;
                #[cfg(feature = "right-rail-acceptance")]
                {
                    self.loaded_read_key = None;
                }
            }
            return;
        }
        if self.clear_target_in_flight.as_ref() == Some(&request_key.target) {
            self.loading = true;
            cx.notify();
            return;
        }
        if self.read_key.as_ref() == Some(&request_key)
            && self
                .read_cancellation
                .as_ref()
                .is_some_and(|cancellation| !cancellation.is_cancelled())
        {
            return;
        }

        self.cancel_read();
        self.generation = self.generation.wrapping_add(1).max(1);
        let generation = self.generation;
        let cancellation = CancellationToken::new();
        self.read_cancellation = Some(cancellation.clone());
        self.read_key = Some(request_key.clone());
        #[cfg(feature = "right-rail-acceptance")]
        {
            self.loaded_read_key = None;
        }
        let request = request_key.target.scope().list_request(
            request_key.query.clone(),
            request_key.source,
            HISTORY_LIMIT,
        );
        let commands = self.commands.clone();
        let executor = self.executor.clone();
        let entrance_epoch = self.data_entrance.epoch();
        self.loading = true;
        self.error = None;
        cx.spawn(async move |this, cx| {
            let result = executor
                .run_cancellable(cancellation, move |operation_cancellation| async move {
                    if operation_cancellation.is_cancelled() {
                        return Err(AppError::cancelled("命令历史查询已取消"));
                    }
                    let result = commands.list_history(request).await;
                    if operation_cancellation.is_cancelled() {
                        return Err(AppError::cancelled("命令历史查询已取消"));
                    }
                    result
                })
                .await;
            let _ = this.update(cx, |view, cx| {
                if !view.response_is_current(generation, &request_key) {
                    // 测试用可观察计数确认旧回执确实被拒绝，而不是固定泵次数下的假通过。
                    // 用 cfg! 常量分支代替条件编译属性，生产构建不会执行该计数。
                    if cfg!(test) {
                        view.stale_responses_rejected_for_test =
                            view.stale_responses_rejected_for_test.saturating_add(1);
                    }
                    return;
                }
                view.loading = false;
                view.read_key = None;
                view.read_cancellation = None;
                match result {
                    Ok(entries) => {
                        view.entries = entries.into_iter().take(HISTORY_LIMIT).collect();
                        view.history_snapshot_key = Some(request_key.clone());
                        view.page =
                            logs_page_window(view.page, view.entries.len(), view.page_size).0;
                        // 只有删除/清理成功触发的这次权威回读保留刚写入的确认；
                        // 其它刷新仍按原语义清掉可能已被新交互取代的旧提示。
                        if status_policy == HistoryStatusPolicy::Replace {
                            view.status = None;
                        }
                        // 成功结果当前就必须消费入场，隐藏读取也一样：否则等待会跨越隐藏期，
                        // 重显后的同目标刷新会把已可见的数据再次压暗。active 只决定是否播放，
                        // 隐藏成功以 animate=false 静默落位；尚无成功结果的等待才继续保留。
                        // 已知禁动效的缓存先于 Windows SPI 复查，避免不必要的系统查询。
                        // Windows 没有系统偏好实时事件，已启动的短入场可能自然完成；
                        // 应用内 reduce_motion 变化仍会在下一帧由 render 立即落位。
                        let animate = view.active
                            && view.data_entrance.awaiting_result()
                            && view.data_entrance.allows_motion()
                            && view.data_motion_allowed(cx.reduce_motion());
                        let entrance_started =
                            view.data_entrance
                                .ready(entrance_epoch, Instant::now(), animate);
                        // 计数只在测试构建生效；cfg! 常量分支让生产代码保持普通语句。
                        if cfg!(test) && entrance_started {
                            view.started_entrances_for_test =
                                view.started_entrances_for_test.saturating_add(1);
                        }
                        #[cfg(feature = "right-rail-acceptance")]
                        {
                            view.loaded_read_key = Some(request_key.clone());
                        }
                    }
                    Err(error) => {
                        view.error = Some(error.public_message().to_owned());
                        // 删除/清理后的权威回读失败时，列表已不可信：刚写入的确认不能让用户误以为
                        // 列表已被核对，相关错误必须替换它，避免“已删除”和查询失败同时出现。
                        // 只有仍属于同一次交互才清理，避免误删用户新操作产生的提示。
                        if let HistoryStatusPolicy::Preserve(interaction) = status_policy
                            && view.fill_feedback.generation == interaction
                        {
                            view.status = None;
                        }
                        #[cfg(feature = "right-rail-acceptance")]
                        {
                            view.loaded_read_key = None;
                        }
                    }
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    /// 删除时重新校验行与 pane scope，并使此前的成功提示失效；后台权威刷新不会重复作废反馈。
    ///
    /// @author kongweiguang
    pub(super) fn delete_entry(&mut self, requested_entry_id: &str, cx: &mut Context<Self>) {
        if !self.active
            || self.loading
            || !self.history_snapshot_is_current()
            || self.clear_target_in_flight.is_some()
        {
            return;
        }
        let Some(target) = self.target.clone() else {
            return;
        };
        let Some(entry_id) = self
            .entries
            .iter()
            .find(|entry| entry.id == requested_entry_id && target.scope().contains_entry(entry))
            .map(|entry| entry.id.clone())
        else {
            return;
        };
        self.fill_feedback.begin_interaction();
        self.copied_entry_id = None;
        self.pending_clear_confirmation = None;
        let interaction = self.fill_feedback.generation;
        let commands = self.commands.clone();
        let executor = self.executor.clone();
        self.loading = true;
        self.error = None;
        self.status =
            Some(crate::locale::text("正在删除历史记录…", "Deleting history entry…").to_string());
        cx.spawn(async move |this, cx| {
            let result = executor
                .run(move |cancellation| async move {
                    if cancellation.is_cancelled() {
                        return Err(AppError::cancelled("命令历史删除已取消"));
                    }
                    let result = commands.delete_history(entry_id).await;
                    if cancellation.is_cancelled() {
                        return Err(AppError::cancelled("命令历史删除结果未确认"));
                    }
                    result
                })
                .await;
            let _ = this.update(cx, |view, cx| {
                if !view.operation_target_is_current(&target) {
                    // 面板已隐藏或目标暂时离开：结果不得写入其它目标的视图，
                    // 暂存到发起目标名下，待原目标重显时交还；目标被替换时整体作废。
                    let message = match result {
                        Ok(true) => MutationMessage::Confirmed(
                            crate::locale::text("历史记录已删除", "History entry deleted")
                                .to_string(),
                        ),
                        Ok(false) => MutationMessage::Confirmed(
                            crate::locale::text(
                                "历史记录已不存在",
                                "History entry no longer exists",
                            )
                            .to_string(),
                        ),
                        Err(error) => MutationMessage::Failed(error.public_message().to_owned()),
                    };
                    view.defer_mutation_outcome(DeferredMutationOutcome { target, message });
                    return;
                }
                match result {
                    Ok(true) => {
                        // 成功提示只属于发起删除时的交互：用户已换筛选或开始其它操作时，
                        // 回执仍须刷新列表，但不能把旧确认写回，也不能抹掉新交互产生的提示。
                        if view.fill_feedback.generation == interaction {
                            view.status = Some(
                                crate::locale::text("历史记录已删除", "History entry deleted")
                                    .to_string(),
                            );
                        }
                        // 删除成功后的回读只同步列表；否则紧随其后的成功结果会立即清空确认文案。
                        view.reload_history_after_mutation(interaction, cx);
                    }
                    Ok(false) => {
                        if view.fill_feedback.generation == interaction {
                            view.status = Some(
                                crate::locale::text(
                                    "历史记录已不存在",
                                    "History entry no longer exists",
                                )
                                .to_string(),
                            );
                        }
                        view.reload_history_after_mutation(interaction, cx);
                    }
                    Err(error) => {
                        view.loading = false;
                        view.status = None;
                        view.error = Some(error.public_message().to_owned());
                    }
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    /// 冻结当前可清理的终端目标，供模态二次确认对话框与状态机测试共用。
    ///
    /// @author kongweiguang
    pub(super) fn arm_clear_history_confirmation(
        &mut self,
        cx: &mut Context<Self>,
    ) -> Option<LogsTarget> {
        let available = matches!(
            self.commands.history_availability(),
            CommandHistoryAvailability::Available
        );
        if !self.active
            || !available
            || self.loading
            || self.clear_target_in_flight.is_some()
            || !self.history_snapshot_is_current()
            || self.entries.is_empty()
        {
            return None;
        }
        let target = self.target.clone()?;
        self.pending_clear_confirmation = Some(target.clone());
        cx.notify();
        Some(target)
    }

    /// 右栏“清空命令历史”二次确认弹层：不改变卡片高度，明确提示不受搜索筛选影响且不可撤销。
    ///
    /// @author kongweiguang
    pub(super) fn request_clear_history_confirmation(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(target) = self.arm_clear_history_confirmation(cx) else {
            return false;
        };
        let theme = ThemeTokens::current(window, cx).for_tool_panel();
        let entity = cx.entity().clone();
        let target_label = target.label();
        let target_detail = target.detail().to_owned();
        let expected_target = target;
        window.open_alert_dialog(cx, move |alert, _, _| {
            let confirm_entity = entity.clone();
            let cancel_entity = entity.clone();
            let close_entity = entity.clone();
            let confirm_target = expected_target.clone();
            alert
                .backdrop_blur(theme.modal_blur_radius)
                .surface_backdrop_filter(theme.floating_blur_radius, theme.floating_saturation)
                .bg(theme.floating_surface)
                .rounded(theme.radius_dialog)
                .title(crate::locale::text(
                    "清空命令历史？",
                    "Clear command history?",
                ))
                .description(crate::locale::text(
                    "将清空当前终端的全部命令历史（不受当前搜索筛选影响），此操作无法撤销。",
                    "This will clear all command history for the current terminal regardless of active search filters. This action cannot be undone.",
                ))
                .child(
                    div()
                        .w_full()
                        .px(theme.metrics.panel_padding)
                        .py(theme.metrics.gap)
                        .rounded(theme.radius)
                        .border_1()
                        .border_color(theme.border)
                        .bg(theme.secondary)
                        .flex()
                        .items_center()
                        .gap(theme.metrics.gap)
                        .child(
                            div()
                                .flex_shrink_0()
                                .text_size(theme.text_xs)
                                .font_weight(gpui_kit::FontWeight::MEDIUM)
                                .text_color(theme.foreground)
                                .child(target_label.clone()),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w(px(0.))
                                .truncate()
                                .text_size(theme.text_xs)
                                .text_color(theme.muted)
                                .child(target_detail.clone()),
                        ),
                )
                .confirm()
                .cancel_text(crate::locale::text("取消", "Cancel"))
                .ok_text(crate::locale::text("清空历史", "Clear history"))
                .ok_variant(ButtonVariant::Danger)
                .on_ok(move |_, _, app| {
                    confirm_entity.update(app, |view, cx| {
                        view.confirm_clear_history(&confirm_target, cx);
                    });
                    true
                })
                .on_cancel(move |_, _, app| {
                    cancel_entity.update(app, |view, cx| {
                        view.cancel_clear_history_confirmation(cx);
                    });
                    true
                })
                .on_close(move |_, _, app| {
                    close_entity.update(app, |view, cx| {
                        view.cancel_clear_history_confirmation(cx);
                    });
                })
        });
        true
    }

    /// 取消清空命令历史二次确认，不修改列表数据或查询条件。
    ///
    /// @author kongweiguang
    pub(super) fn cancel_clear_history_confirmation(&mut self, cx: &mut Context<Self>) {
        if self.pending_clear_confirmation.take().is_some() {
            cx.notify();
        }
    }

    /// 仅在确认目标仍与冻结目标和当前活动终端完全一致时执行清空，防止切终端后误删新目标历史。
    ///
    /// @author kongweiguang
    pub(super) fn confirm_clear_history(
        &mut self,
        expected_target: &LogsTarget,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(pending) = self.pending_clear_confirmation.take() else {
            return false;
        };
        if pending != *expected_target || self.target.as_ref() != Some(&pending) {
            cx.notify();
            return false;
        }
        self.clear_history(cx);
        true
    }

    /// 清空使用点击时冻结的 pane scope 并作废旧成功提示；重复点击在异步清理收敛前被合并。
    /// 保留直调入口以兼容 `right_rail_acceptance_clear_history` 验收与确认回调复用。
    ///
    /// @author kongweiguang
    fn clear_history(&mut self, cx: &mut Context<Self>) {
        let Some(target) = self.target.clone() else {
            return;
        };
        if self.loading
            || !self.history_snapshot_is_current()
            || self.clear_target_in_flight.is_some()
            || !self.active
        {
            return;
        }
        self.fill_feedback.begin_interaction();
        self.copied_entry_id = None;
        self.pending_clear_confirmation = None;
        let interaction = self.fill_feedback.generation;
        let scope = target.scope().clone();
        let request = scope.clear_request();
        let commands = self.commands.clone();
        let executor = self.executor.clone();
        self.clear_target_in_flight = Some(target.clone());
        self.cancel_read();
        self.generation = self.generation.wrapping_add(1).max(1);
        self.loading = true;
        self.error = None;
        self.status =
            Some(crate::locale::text("正在清理历史记录…", "Clearing history…").to_string());
        cx.spawn(async move |this, cx| {
            let result = executor
                .run(move |cancellation| async move {
                    if cancellation.is_cancelled() {
                        return Err(AppError::cancelled("命令历史清理已取消"));
                    }
                    let result = commands.clear_history(request).await;
                    if cancellation.is_cancelled() {
                        return Err(AppError::cancelled("命令历史清理结果未确认"));
                    }
                    result
                })
                .await;
            let _ = this.update(cx, |view, cx| {
                if view.clear_target_in_flight.as_ref() != Some(&target) {
                    return;
                }
                view.clear_target_in_flight = None;
                if view.operation_target_is_current(&target) {
                    match result {
                        Ok(count) => {
                            view.loading = false;
                            if view.fill_feedback.generation == interaction {
                                view.status = Some(
                                    crate::locale::text(
                                        format!("已清理 {count} 条历史记录"),
                                        format!("Cleared {count} history entries"),
                                    )
                                    .to_string(),
                                );
                            }
                            // 与删除一致：成功确认由本次权威回读保留，避免下一帧闪退；
                            // 若用户已换筛选，Preserve 代次不匹配时同样不会改写当前提示。
                            view.reload_history_after_mutation(interaction, cx);
                        }
                        Err(error) => {
                            view.loading = false;
                            view.status = None;
                            view.error = Some(error.public_message().to_owned());
                        }
                    }
                } else {
                    // 面板隐藏或目标暂时离开：清理结果同样暂存到发起目标名下，
                    // 原目标重显时交还；目标被替换时随暂存区整体作废，不冒领新视图。
                    view.loading = false;
                    let message = match result {
                        Ok(count) => MutationMessage::Confirmed(
                            crate::locale::text(
                                format!("已清理 {count} 条历史记录"),
                                format!("Cleared {count} history entries"),
                            )
                            .to_string(),
                        ),
                        Err(error) => MutationMessage::Failed(error.public_message().to_owned()),
                    };
                    view.defer_mutation_outcome(DeferredMutationOutcome { target, message });
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    /// 搜索输入和原生验收共用同一变更入口，避免缓存提前更新绕过成功反馈及焦点失效规则。
    /// 新搜索开启新的交互上下文，旧操作提示立即失效，不能搭新查询的等待窗口继续显示。
    ///
    /// @author kongweiguang
    fn set_query(&mut self, query: String, cx: &mut Context<Self>) {
        if self.query_value == query {
            return;
        }
        self.fill_feedback.begin_interaction();
        self.status = None;
        self.copied_entry_id = None;
        self.query_value = query;
        self.page = 1;
        self.reload_history(cx);
    }

    /// 改变来源时复位分页并作废旧成功反馈；旧查询会协作取消并检查 generation。
    /// 来源与搜索同属查询身份，切换即让旧操作提示过期。
    ///
    /// @author kongweiguang
    pub(super) fn set_source(
        &mut self,
        source: Option<CommandHistorySource>,
        cx: &mut Context<Self>,
    ) {
        if self.source == source {
            return;
        }
        self.fill_feedback.begin_interaction();
        self.status = None;
        self.copied_entry_id = None;
        self.source = source;
        self.page = 1;
        self.reload_history(cx);
    }

    /// 判断当前是否启用了搜索词或非默认来源筛选，用于在 0 条结果时区分“空历史”与“无匹配”。
    ///
    /// @author kongweiguang
    pub(super) fn has_active_filters(&self) -> bool {
        !self.query_value.trim().is_empty() || self.source.is_some()
    }

    /// 只清除搜索词并保留来源筛选；先作废旧反馈并同步缓存，避免订阅重复查询。
    /// 清空搜索同样开启新的查询身份，旧操作提示不能继续代表当前结果。
    ///
    /// @author kongweiguang
    pub(super) fn clear_search(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.fill_feedback.begin_interaction();
        self.status = None;
        self.copied_entry_id = None;
        self.query_value.clear();
        self.page = 1;
        self.query.update(cx, |input, cx| {
            input.set_value(String::new(), window, cx);
        });
        self.reload_history(cx);
        cx.notify();
    }

    /// 一键清除搜索词与来源筛选并重新加载当前目标的全部命令历史。
    ///
    /// @author kongweiguang
    pub(super) fn clear_filters(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.query_value.is_empty() && self.source.is_none() {
            return;
        }
        self.fill_feedback.begin_interaction();
        self.status = None;
        self.copied_entry_id = None;
        self.query_value.clear();
        self.source = None;
        self.page = 1;
        self.query.update(cx, |input, cx| {
            input.set_value(String::new(), window, cx);
        });
        self.reload_history(cx);
        cx.notify();
    }

    /// 分页只调整现有查询结果的本地投影，同时使旧成功提示与焦点票据失效。
    /// 翻页属于新的用户交互，删除/清理确认不能跨页继续代表当前视图。
    ///
    /// @author kongweiguang
    pub(super) fn set_page(&mut self, page: usize, cx: &mut Context<Self>) {
        if !self.history_snapshot_is_current() {
            return;
        }
        let (page, _, _) = logs_page_window(page, self.entries.len(), self.page_size);
        if self.page != page {
            self.fill_feedback.begin_interaction();
            self.status = None;
            self.copied_entry_id = None;
            self.page = page;
            cx.notify();
        }
    }

    /// 查询结果按 generation 和完整目标及筛选身份校验；面板是否可见不丢弃当前请求回执。
    ///
    /// @author kongweiguang
    fn response_is_current(&self, generation: u64, request: &HistoryReadKey) -> bool {
        response_matches_request(self.generation, generation, self.read_key.as_ref(), request)
    }

    /// 写操作按已确认的原 scope 完成；同一 pane 搜索变化不能吞掉结果后的刷新。
    ///
    /// @author kongweiguang
    fn operation_target_is_current(&self, target: &LogsTarget) -> bool {
        operation_matches_target(self.active, self.target.as_ref(), target)
    }

    /// 目标或筛选身份变化时取消协作式查询；已确认写操作使用独立的捕获范围。
    ///
    /// @author kongweiguang
    fn cancel_read(&mut self) {
        if let Some(cancellation) = self.read_cancellation.take() {
            cancellation.cancel();
        }
        self.read_key = None;
    }
}

/// 迟到结果只有同时匹配请求代次、目标与筛选才可更新视图；隐藏状态不改变请求有效性。
///
/// @author kongweiguang
fn response_matches_request(
    current_generation: u64,
    request_generation: u64,
    current_request: Option<&HistoryReadKey>,
    request: &HistoryReadKey,
) -> bool {
    current_generation == request_generation && current_request == Some(request)
}

/// 已确认的历史写操作只看 pane binding；同一 pane 的搜索代次变化不改变其写入范围。
///
/// @author kongweiguang
fn operation_matches_target(
    active: bool,
    current_target: Option<&LogsTarget>,
    request_target: &LogsTarget,
) -> bool {
    active && current_target == Some(request_target)
}

/// 粘贴遵循片段填入的单行约束，避免历史中的换行在终端隐式执行前一行。
///
/// @author kongweiguang
pub(super) fn history_fill_command_is_valid(command: &str) -> bool {
    let command = command.trim();
    !command.is_empty() && !command.contains(['\r', '\n'])
}

/// 写入完成不等于焦点授权；视图、目标和代次均未变化且结果已收敛才可归还焦点。
///
/// @author kongweiguang
fn history_fill_completion_matches(
    active: bool,
    generation: u64,
    target: Option<&LogsTarget>,
    operation_pending: bool,
    outcome_unknown: bool,
    event: &LogsTerminalFillCompleted,
) -> bool {
    active
        && generation == event.generation
        && !operation_pending
        && !outcome_unknown
        && target.is_some_and(|target| target.binding() == &event.binding)
}

#[cfg(test)]
#[path = "../../../tests/unit/command_logs.rs"]
mod tests;
