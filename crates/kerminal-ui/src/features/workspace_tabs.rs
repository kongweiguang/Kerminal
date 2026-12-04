//! 工作区标签与标签组的纯投影视图，只向 Root 发布用户交互事件。
//!
//! @author kongweiguang

use std::{
    cell::Cell,
    collections::{HashMap, HashSet},
    rc::Rc,
};

use gpui_kit::{
    AppContext as _, Bounds, Context, Entity, EventEmitter, ParentElement as _, Pixels, Point,
    ScrollHandle, SharedString, Styled as _, Subscription, Task, Window,
    component::{
        Disableable as _, Sizable as _, WindowExt as _,
        button::ButtonVariant,
        checkbox::Checkbox,
        input::{InputEvent, InputState},
    },
    div,
    prelude::FluentBuilder as _,
    px,
};
use kerminal_application::workspace::{WorkspaceTabGroupColor, WorkspaceTargetRef};
use kerminal_domain::{identity::TabId, workspace::TerminalLayoutNode};

use crate::{features::connections::HostNavigation, theme::ThemeTokens};

/// Root 提供稳定 Tab 身份、名称、分组、选中态与布局树；组件不持有会话资源。
#[derive(Clone, Debug, PartialEq)]
pub struct WorkspaceTabProjection {
    pub id: TabId,
    pub title: SharedString,
    pub group_id: Option<String>,
    pub active: bool,
    pub kind: WorkspaceTabKind,
    pub layout: Option<TerminalLayoutNode>,
}

/// 标签组只读投影让空组也有可见且可拖放的目标，不在 UI 维护第二份领域状态。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WorkspaceTabGroupProjection {
    pub id: String,
    pub title: SharedString,
    pub color: Option<WorkspaceTabGroupColor>,
    pub collapsed: bool,
    pub order: usize,
}

/// 组件仅展示已知 tab 类型；未来类型保留名称而不伪装成终端或文件标签。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WorkspaceTabKind {
    Terminal,
    SftpTransfer,
    SftpWorkbench,
    /// 宿主不代表某个可变的活动文档，文件操作必须由内部标签冻结身份。
    FileWorkspace,
    WorkspaceFile,
    /// 单例窗口临时设置标签；只存在于当前窗口投影，不持久化至工作区快照。
    Preferences,
    Extension(SharedString),
    Unsupported(SharedString),
}

impl WorkspaceTabKind {
    /// 统一标识仅存活于当前窗口投影的临时标签，约束其不可拖拽、不可分组、不可重命名与不拆出新窗口。
    ///
    /// @author kongweiguang
    pub(crate) fn is_transient(&self) -> bool {
        matches!(self, Self::SftpWorkbench | Self::Preferences)
    }
}

/// 自动滚动任务绑定真实拖拽源；源失效、拖动终止或窗口失焦时即可停止唯一计时循环。
///
/// @author kongweiguang
#[derive(Clone, Debug, Eq, PartialEq)]
enum WorkspaceTabDragSource {
    Tab(TabId),
    Group(String),
}

/// Tab 拖放相对目标项的插入方向；由视图按目标边界计算，controller 再按稳定 ID 校验提交。
///
/// @author kongweiguang
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TabDropPlacement {
    Before,
    After,
}

/// 文件标签菜单只发出瞬时 UI 意图，操作目标始终是菜单打开时捕获的稳定 TabId。
///
/// @author kongweiguang
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum WorkspaceFileTabAction {
    CopyFullPath,
    Reload,
}

/// 标签组件只描述用户意图；Root 验证并通过 WorkspaceService 修改真实工作区。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WorkspaceTabEvent {
    FileAction {
        tab_id: TabId,
        action: WorkspaceFileTabAction,
    },
    Activate(TabId),
    /// 固定右键时的终端标签身份，窗口角色由 Root 决定目标。
    TransferWindow(TabId),
    Close(TabId),
    CloseBatch(WorkspaceCloseBatchIntent),
    Reorder {
        tab_id: TabId,
        target_index: usize,
    },
    DropOnTab {
        tab_id: TabId,
        target_tab_id: TabId,
        placement: TabDropPlacement,
    },
    MoveToUngroupedEnd(TabId),
    MoveWithinGroup {
        tab_id: TabId,
        group_id: String,
        direction: GroupTabMoveDirection,
    },
    MoveToGroup {
        tab_id: TabId,
        group_id: Option<String>,
    },
    CreateGroupForTab {
        tab_id: TabId,
        title: String,
    },
    RenameTab {
        tab_id: TabId,
        title: String,
    },
    RenameGroup {
        group_id: String,
        title: String,
    },
    SetGroupColor {
        group_id: String,
        color: Option<WorkspaceTabGroupColor>,
    },
    SetGroupCollapsed {
        group_id: String,
        collapsed: bool,
    },
    MoveGroup {
        group_id: String,
        before_group_id: Option<String>,
    },
    MoveGroupStep {
        group_id: String,
        direction: GroupTabMoveDirection,
    },
    DropGroupOnTab {
        group_id: String,
        target_tab_id: TabId,
        placement: TabDropPlacement,
    },
    Ungroup(String),
}

/// 单标签确认在弹层打开前捕获原焦点，随后只确认或撤销同一请求票据。
///
/// @author kongweiguang
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum WorkspaceTabCloseConfirmationFocusPhase {
    Requested,
    Confirmed,
    Cancelled,
}

/// Close confirmation binds focus capture to either one tab or the batch's frozen target list.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum WorkspaceTabCloseConfirmationFocusTarget {
    Tab(TabId),
    Batch(WorkspaceCloseBatchIntent),
}

/// 同步回调把确认生命周期交给 Root，避免依赖 GPUI 事件在弹层打开前完成派发；可变 Window 用于真实 dialog 门禁。
pub(crate) type WorkspaceTabCloseConfirmationFocusHook = Rc<
    dyn Fn(
        WorkspaceTabCloseConfirmationFocusPhase,
        &WorkspaceTabCloseConfirmationFocusTarget,
        u64,
        &mut Window,
        &mut Context<WorkspaceTabs>,
    ),
>;

/// 关闭确认弹框内“不再提示”钩子；权限检查只读独立偏好实体，写入在确认退出借用后执行，避免重入 Root 或标签实体。
///
/// @author kongweiguang
#[derive(Clone)]
pub(crate) struct WorkspaceTabCloseConfirmationPreferenceHook {
    pub(crate) can_disable: Rc<dyn Fn(&gpui_kit::App) -> bool>,
    pub(crate) disable: Rc<dyn Fn(&mut gpui_kit::App)>,
}

/// 当前在屏关闭确认的代次化状态；绑定请求代次、焦点目标与“不再提示”勾选态，
/// 保证确认、取消或外部关闭最多结算一次，不会留下卡死门禁。
///
/// @author kongweiguang
#[derive(Clone, Debug, Eq, PartialEq)]
struct ActiveCloseConfirmation {
    request_id: u64,
    target: Option<WorkspaceTabCloseConfirmationFocusTarget>,
    dont_ask_again: bool,
}

/// 追加窗口级临时标签投影；激活时独占选中态而不改写持久快照，重复 ID 直接忽略。
///
/// @author kongweiguang
fn append_transient_tab_projection(
    projections: &mut Vec<WorkspaceTabProjection>,
    tab_id: &TabId,
    title: SharedString,
    kind: WorkspaceTabKind,
    active: bool,
) -> bool {
    if projections.iter().any(|tab| &tab.id == tab_id) {
        return false;
    }
    if active {
        for tab in projections.iter_mut() {
            tab.active = false;
        }
    }
    projections.push(WorkspaceTabProjection {
        id: tab_id.clone(),
        title,
        group_id: None,
        active,
        kind,
        layout: None,
    });
    true
}

/// 共享 SFTP 工作台只属于当前窗口视图；激活时它必须独占选中态，不能连带改写持久快照。
///
/// @author kongweiguang
pub(crate) fn append_shared_sftp_workbench_projection(
    projections: &mut Vec<WorkspaceTabProjection>,
    tab_id: &TabId,
    active: bool,
) -> bool {
    append_transient_tab_projection(
        projections,
        tab_id,
        crate::locale::text("SFTP 工作台", "SFTP Workbench"),
        WorkspaceTabKind::SftpWorkbench,
        active,
    )
}

/// 设置页以当前窗口的单例临时标签呈现；激活时独占选中态，不持久化至工作区快照。
///
/// @author kongweiguang
pub(crate) fn append_preferences_tab_projection(
    projections: &mut Vec<WorkspaceTabProjection>,
    tab_id: &TabId,
    active: bool,
) -> bool {
    append_transient_tab_projection(
        projections,
        tab_id,
        crate::locale::text("设置", "Settings"),
        WorkspaceTabKind::Preferences,
        active,
    )
}

/// 批量关闭可包含多个窗口级临时标签，但持久 reducer 只接收持久标签；
/// 临时标签既不能作为 ToRight / Others / GroupOthers / OutsideGroup 的保留锚点，也不能归属 Group / GroupOthers。
/// 从持久关闭意图中精确剔除命中的临时标签，并按原顺序返回被剔除的临时 TabId 列表。
///
/// @author kongweiguang
pub(crate) fn partition_transient_tabs_close_batch(
    intent: &WorkspaceCloseBatchIntent,
    transient_ids: &[&TabId],
) -> Option<(Vec<TabId>, WorkspaceCloseBatchIntent)> {
    if transient_ids.is_empty() {
        return Some((Vec::new(), intent.clone()));
    }
    let is_transient_id = |candidate: &TabId| transient_ids.contains(&candidate);
    let invalid_anchor = match intent {
        WorkspaceCloseBatchIntent::Group { .. } => false,
        WorkspaceCloseBatchIntent::ToRight { anchor_tab_id, .. } => is_transient_id(anchor_tab_id),
        WorkspaceCloseBatchIntent::Others { keep_tab_id, .. }
        | WorkspaceCloseBatchIntent::GroupOthers { keep_tab_id, .. } => {
            is_transient_id(keep_tab_id)
        }
        WorkspaceCloseBatchIntent::OutsideGroup { keep_tab_ids, .. } => {
            keep_tab_ids.iter().any(is_transient_id)
        }
    };
    let mut removed_transient_ids = Vec::new();
    for tab_id in intent.tab_ids() {
        if is_transient_id(tab_id) && !removed_transient_ids.contains(tab_id) {
            removed_transient_ids.push(tab_id.clone());
        }
    }
    if invalid_anchor
        || (!removed_transient_ids.is_empty()
            && matches!(
                intent,
                WorkspaceCloseBatchIntent::Group { .. }
                    | WorkspaceCloseBatchIntent::GroupOthers { .. }
            ))
    {
        return None;
    }
    if removed_transient_ids.is_empty() {
        return Some((Vec::new(), intent.clone()));
    }

    let remaining = intent
        .tab_ids()
        .iter()
        .filter(|tab_id| !is_transient_id(tab_id))
        .cloned()
        .collect::<Vec<_>>();
    let filtered = match intent {
        WorkspaceCloseBatchIntent::Group { group_id, .. } => WorkspaceCloseBatchIntent::Group {
            group_id: group_id.clone(),
            tab_ids: remaining,
        },
        WorkspaceCloseBatchIntent::ToRight { anchor_tab_id, .. } => {
            WorkspaceCloseBatchIntent::ToRight {
                anchor_tab_id: anchor_tab_id.clone(),
                tab_ids: remaining,
            }
        }
        WorkspaceCloseBatchIntent::Others { keep_tab_id, .. } => {
            WorkspaceCloseBatchIntent::Others {
                keep_tab_id: keep_tab_id.clone(),
                tab_ids: remaining,
            }
        }
        WorkspaceCloseBatchIntent::GroupOthers {
            group_id,
            keep_tab_id,
            ..
        } => WorkspaceCloseBatchIntent::GroupOthers {
            group_id: group_id.clone(),
            keep_tab_id: keep_tab_id.clone(),
            tab_ids: remaining,
        },
        WorkspaceCloseBatchIntent::OutsideGroup {
            group_id,
            keep_tab_ids,
            ..
        } => WorkspaceCloseBatchIntent::OutsideGroup {
            group_id: group_id.clone(),
            keep_tab_ids: keep_tab_ids.clone(),
            tab_ids: remaining,
        },
    };
    Some((removed_transient_ids, filtered))
}

/// 批量关闭可以包含临时工作台，但 reducer 只接收持久标签；分组成员和锚点仍必须真实存在。
///
/// @author kongweiguang
#[allow(dead_code)]
pub(crate) fn partition_shared_sftp_workbench_close_batch(
    intent: &WorkspaceCloseBatchIntent,
    workbench_tab_id: &TabId,
) -> Option<(bool, WorkspaceCloseBatchIntent)> {
    let (removed, filtered) = partition_transient_tabs_close_batch(intent, &[workbench_tab_id])?;
    Some((!removed.is_empty(), filtered))
}

/// 标识需要由 Root 临时视图处理的事件目标，避免 reducer 对 synthetic Tab 伪报成功或无关失败。
///
/// @author kongweiguang
pub(crate) fn workspace_tab_event_targets(event: &WorkspaceTabEvent, tab_id: &TabId) -> bool {
    match event {
        WorkspaceTabEvent::FileAction { tab_id: target, .. }
        | WorkspaceTabEvent::Activate(target)
        | WorkspaceTabEvent::TransferWindow(target)
        | WorkspaceTabEvent::Close(target)
        | WorkspaceTabEvent::Reorder { tab_id: target, .. }
        | WorkspaceTabEvent::MoveWithinGroup { tab_id: target, .. }
        | WorkspaceTabEvent::MoveToGroup { tab_id: target, .. }
        | WorkspaceTabEvent::MoveToUngroupedEnd(target)
        | WorkspaceTabEvent::CreateGroupForTab { tab_id: target, .. }
        | WorkspaceTabEvent::RenameTab { tab_id: target, .. } => target == tab_id,
        WorkspaceTabEvent::DropOnTab {
            tab_id: source,
            target_tab_id,
            ..
        } => source == tab_id || target_tab_id == tab_id,
        WorkspaceTabEvent::CloseBatch(intent) => {
            intent.tab_ids().contains(tab_id)
                || match intent {
                    WorkspaceCloseBatchIntent::ToRight { anchor_tab_id, .. } => {
                        anchor_tab_id == tab_id
                    }
                    WorkspaceCloseBatchIntent::Others { keep_tab_id, .. }
                    | WorkspaceCloseBatchIntent::GroupOthers { keep_tab_id, .. } => {
                        keep_tab_id == tab_id
                    }
                    WorkspaceCloseBatchIntent::OutsideGroup { keep_tab_ids, .. } => {
                        keep_tab_ids.contains(tab_id)
                    }
                    WorkspaceCloseBatchIntent::Group { .. } => false,
                }
        }
        WorkspaceTabEvent::DropGroupOnTab { target_tab_id, .. } => target_tab_id == tab_id,
        WorkspaceTabEvent::RenameGroup { .. }
        | WorkspaceTabEvent::SetGroupColor { .. }
        | WorkspaceTabEvent::SetGroupCollapsed { .. }
        | WorkspaceTabEvent::MoveGroup { .. }
        | WorkspaceTabEvent::MoveGroupStep { .. }
        | WorkspaceTabEvent::Ungroup(_) => false,
    }
}

/// 新建终端意图单独于工作区 reducer 事件，Root 可先复核导航快照再准入资源创建。
///
/// @author kongweiguang
#[derive(Clone, Debug, PartialEq)]
pub enum WorkspaceTabsCreateEvent {
    Local,
    Target(WorkspaceTargetRef),
}

/// 只为文件标签生成路径操作事件，避免终端或未来未知标签伪装成文件目标。
///
/// @author kongweiguang
pub(super) fn workspace_file_context_action_events(
    kind: &WorkspaceTabKind,
    tab_id: &TabId,
) -> Vec<WorkspaceTabEvent> {
    if !matches!(kind, WorkspaceTabKind::WorkspaceFile) {
        return Vec::new();
    }

    [
        WorkspaceFileTabAction::CopyFullPath,
        WorkspaceFileTabAction::Reload,
    ]
    .into_iter()
    .map(|action| WorkspaceTabEvent::FileAction {
        tab_id: tab_id.clone(),
        action,
    })
    .collect()
}

/// 组内菜单只表达相邻移动方向，不携带会因拖动或异步刷新而过期的数组索引。
///
/// @author kongweiguang
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum GroupTabMoveDirection {
    Earlier,
    Later,
}

/// 批量关闭携带用户点击时的目标快照，异步确认和重试都不会扩大范围。
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum WorkspaceCloseBatchIntent {
    Group {
        group_id: String,
        tab_ids: Vec<TabId>,
    },
    ToRight {
        anchor_tab_id: TabId,
        tab_ids: Vec<TabId>,
    },
    Others {
        keep_tab_id: TabId,
        tab_ids: Vec<TabId>,
    },
    GroupOthers {
        group_id: String,
        keep_tab_id: TabId,
        tab_ids: Vec<TabId>,
    },
    OutsideGroup {
        group_id: String,
        keep_tab_ids: Vec<TabId>,
        tab_ids: Vec<TabId>,
    },
}

impl WorkspaceCloseBatchIntent {
    /// 返回事件携带的原始目标快照，controller 仅按这些 ID 逐项执行关闭。
    ///
    /// @author kongweiguang
    pub fn tab_ids(&self) -> &[TabId] {
        match self {
            Self::Group { tab_ids, .. }
            | Self::ToRight { tab_ids, .. }
            | Self::Others { tab_ids, .. }
            | Self::GroupOthers { tab_ids, .. }
            | Self::OutsideGroup { tab_ids, .. } => tab_ids,
        }
    }
}

/// 标签视图只保存 Root 的只读投影和临时表单，不复制 active tab 或持久化业务状态。
pub struct WorkspaceTabs {
    projection: Vec<WorkspaceTabProjection>,
    /// 仅存本窗口后台标签的临时提示，不进入工作区持久化。
    attention_tabs: HashSet<TabId>,
    groups: Vec<WorkspaceTabGroupProjection>,
    host_navigation: Option<Entity<HostNavigation>>,
    create_target_picker_open: bool,
    create_target_query: String,
    create_target_search_input: Option<Entity<InputState>>,
    create_target_search_subscription: Option<Subscription>,
    show_tab_numbers: bool,
    name_input: Option<Entity<InputState>>,
    name_subscription: Option<Subscription>,
    name_key_subscription: Option<Subscription>,
    name_key_snapshot: Rc<Cell<Option<WorkspaceNameEditKeySnapshot>>>,
    name_error: Option<SharedString>,
    name_edit_target: Option<WorkspaceNameEditTarget>,
    name_edit_generation: u64,
    confirm_terminal_close: bool,
    /// 菜单只消费窗口角色，不自行推断活动工作区的所有权。
    secondary_window: bool,
    active_close_confirmation: Option<ActiveCloseConfirmation>,
    close_confirmation_generation: u64,
    close_confirmation_focus_hook: Option<WorkspaceTabCloseConfirmationFocusHook>,
    close_confirmation_preference_hook: Option<WorkspaceTabCloseConfirmationPreferenceHook>,
    /// 稳定焦点句柄与 TabId 一一对应，重绘和重排不会把键盘焦点转移给另一会话。
    tab_focus_handles: HashMap<TabId, gpui_kit::FocusHandle>,
    /// 组头折叠按钮使用按组 ID 绑定的稳定焦点句柄，保证整块组头胶囊原生支持键盘聚焦与 Enter/Space 切换。
    group_focus_handles: HashMap<String, gpui_kit::FocusHandle>,
    /// 键盘导航焦点独立于活动 Tab；仅影响 roving tab stop，不发布业务切换事件。
    roving_focus_tab_id: Option<TabId>,
    /// 用于让悬停标签两侧的分隔线与当前面板底色衔接。
    hovered_tab_id: Option<TabId>,
    /// 同一拖动只保留一个边缘滚动任务，换源/取消时丢弃句柄并增加代次。
    drag_scroll_task: Option<Task<()>>,
    drag_scroll_generation: u64,
    drag_scroll_source: Option<WorkspaceTabDragSource>,
    scroll_handle: ScrollHandle,
    show_tab_picker: bool,
    tab_reveal_generation: u64,
    pending_tab_reveal: Option<PendingTabReveal>,
}

/// 将活动项或键盘焦点的显式可见请求绑定稳定 TabId、代次与起始偏移。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum TabRevealReason {
    ActiveSelection,
    KeyboardFocus,
}

/// 将显式可见请求绑定目标、原因与起始偏移，迟到回调不能覆盖新选择或用户滚动。
#[derive(Clone)]
struct PendingTabReveal {
    tab_id: TabId,
    generation: u64,
    expected_offset: Point<Pixels>,
    reason: TabRevealReason,
}

/// 共用单一名称草稿编辑组和标签，避免切换操作时留下多个不可见输入实体。
#[derive(Clone, Debug, Eq, PartialEq)]
enum WorkspaceNameEditTarget {
    CreateGroup { tab_id: TabId },
    RenameTab { tab_id: TabId },
    RenameGroup { group_id: String },
}

/// 编辑快捷键只在输入处理前捕获组合状态，避免 IME 先清除标记后误触发表单动作。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct WorkspaceNameEditKeySnapshot {
    generation: u64,
    action: WorkspaceNameEditKeyAction,
    was_composing: bool,
}

/// 单行重命名仅将 Enter/Escape 解释为保存/取消，其余键仍完全交给输入组件。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum WorkspaceNameEditKeyAction {
    Submit,
    Cancel,
}

/// 把 key listener 收到的键名映射成有限编辑动作，不改变输入组件的按键分发。
///
/// @author kongweiguang
fn workspace_name_edit_key_action(key: &str) -> Option<WorkspaceNameEditKeyAction> {
    match key.to_ascii_lowercase().as_str() {
        "enter" => Some(WorkspaceNameEditKeyAction::Submit),
        "escape" => Some(WorkspaceNameEditKeyAction::Cancel),
        _ => None,
    }
}

/// 在全局 action 分发前记录焦点输入的组合状态；interceptor 只观察、不消费按键。
///
/// @author kongweiguang
fn capture_workspace_name_edit_key(
    snapshot: &Cell<Option<WorkspaceNameEditKeySnapshot>>,
    generation: u64,
    key: &str,
    input_is_focused: bool,
    was_composing: bool,
) {
    let Some(action) = workspace_name_edit_key_action(key) else {
        snapshot.set(None);
        return;
    };
    snapshot.set(input_is_focused.then_some(WorkspaceNameEditKeySnapshot {
        generation,
        action,
        was_composing,
    }));
}

/// 仅让同一编辑代次中、非组合态按下的 Enter/Escape 结束名称编辑。
///
/// @author kongweiguang
fn take_workspace_name_edit_key_action(
    snapshot: &Cell<Option<WorkspaceNameEditKeySnapshot>>,
    generation: u64,
    key: &str,
) -> Option<WorkspaceNameEditKeyAction> {
    let captured = snapshot.take()?;
    let action = workspace_name_edit_key_action(key)?;
    (captured.generation == generation && captured.action == action && !captured.was_composing)
        .then_some(action)
}

/// 将编辑目标与已验证名称绑定成原始操作意图，避免编辑期间投影刷新时改到另一标签。
///
/// @author kongweiguang
fn workspace_name_edit_event(target: WorkspaceNameEditTarget, title: String) -> WorkspaceTabEvent {
    match target {
        WorkspaceNameEditTarget::CreateGroup { tab_id } => {
            WorkspaceTabEvent::CreateGroupForTab { tab_id, title }
        }
        WorkspaceNameEditTarget::RenameTab { tab_id } => {
            WorkspaceTabEvent::RenameTab { tab_id, title }
        }
        WorkspaceNameEditTarget::RenameGroup { group_id } => {
            WorkspaceTabEvent::RenameGroup { group_id, title }
        }
    }
}

/// 将拖放两端都绑定到捕获时的稳定身份，避免投影重排后用旧数组索引猜目标。
///
/// @author kongweiguang
fn tab_drop_event(
    tab_id: TabId,
    target_tab_id: TabId,
    placement: TabDropPlacement,
) -> WorkspaceTabEvent {
    WorkspaceTabEvent::DropOnTab {
        tab_id,
        target_tab_id,
        placement,
    }
}

/// 末尾空白只携带源身份，避免把合成临时标签误当持久化落点或拆成两次保存。
/// 过期投影或临时标签源静默忽略；只携带源身份，避免临时标签成为不可持久化的落点。
///
/// @author kongweiguang
pub(super) fn trailing_tab_drop_event(
    tab_id: &TabId,
    projection: &[WorkspaceTabProjection],
) -> Option<WorkspaceTabEvent> {
    if !projection
        .iter()
        .any(|tab| &tab.id == tab_id && !tab.kind.is_transient())
    {
        return None;
    }
    if projection
        .last()
        .is_some_and(|last| &last.id == tab_id && last.group_id.is_none())
    {
        return None;
    }
    Some(WorkspaceTabEvent::MoveToUngroupedEnd(tab_id.clone()))
}

/// 将指针映射到目标标签的前后半区，左右边界都由该帧实测 bounds 决定。
///
/// @author kongweiguang
pub(super) fn tab_drop_placement(
    position: Point<Pixels>,
    bounds: Bounds<Pixels>,
) -> TabDropPlacement {
    if position.x < bounds.left() + bounds.size.width / 2. {
        TabDropPlacement::Before
    } else {
        TabDropPlacement::After
    }
}

/// 组头拖放到其它组头时统一翻译为 `DropGroupOnTab`：左半区落到目标组首成员前，右半区落到末成员后，
/// 避免穿插模式中跨越中间未分组标签或命中遗留空组导致位置跳变/拒绝。
///
/// @author kongweiguang
pub(super) fn group_header_drop_event(
    dragged_group_id: &str,
    target_group_id: &str,
    target_first_tab_id: Option<&TabId>,
    target_last_tab_id: Option<&TabId>,
    placement: TabDropPlacement,
) -> Option<WorkspaceTabEvent> {
    if dragged_group_id == target_group_id {
        return None;
    }
    let target_tab_id = match placement {
        TabDropPlacement::Before => target_first_tab_id?,
        TabDropPlacement::After => target_last_tab_id?,
    };
    Some(WorkspaceTabEvent::DropGroupOnTab {
        group_id: dragged_group_id.to_owned(),
        target_tab_id: target_tab_id.clone(),
        placement,
    })
}

/// 键盘方向键只移动焦点，Enter/Space 仍由标签事件单独激活当前目标。
///
/// @author kongweiguang
pub(super) fn workspace_tab_keyboard_target_index(
    ordered_tab_ids: &[TabId],
    current_tab_id: &TabId,
    key: &str,
) -> Option<usize> {
    if ordered_tab_ids.is_empty() {
        return None;
    }
    let current = ordered_tab_ids
        .iter()
        .position(|tab_id| tab_id == current_tab_id)?;
    match key.to_ascii_lowercase().as_str() {
        "left" | "arrowleft" => Some(if current == 0 {
            ordered_tab_ids.len() - 1
        } else {
            current - 1
        }),
        "right" | "arrowright" => Some((current + 1) % ordered_tab_ids.len()),
        "home" => Some(0),
        "end" => Some(ordered_tab_ids.len() - 1),
        _ => None,
    }
}

/// 在滚动视口两侧按指针距离分级推进偏移，并夹在 GPUI 的有效负向滚动范围内。
/// 每个计时步只推进有限距离；指针离开视口、拖动结束或窗口失焦都会停止推进。
///
/// @author kongweiguang
pub(super) fn next_tab_drag_scroll_offset(
    pointer: Point<Pixels>,
    viewport: Bounds<Pixels>,
    current_offset: Point<Pixels>,
    max_offset: Point<Pixels>,
) -> Option<Point<Pixels>> {
    const EDGE_ZONE: f32 = 28.;
    const MAX_STEP: f32 = 8.;

    if !viewport.contains(&pointer) {
        return None;
    }
    let pointer_x = pointer.x;
    let distance_from_left = (pointer_x - viewport.left()).as_f32();
    let distance_from_right = (viewport.right() - pointer_x).as_f32();
    let mut next = current_offset;
    if (0.0..EDGE_ZONE).contains(&distance_from_left) {
        let proximity = 1.0 - distance_from_left / EDGE_ZONE;
        next.x += px(MAX_STEP * proximity);
    } else if (0.0..EDGE_ZONE).contains(&distance_from_right) {
        let proximity = 1.0 - distance_from_right / EDGE_ZONE;
        next.x -= px(MAX_STEP * proximity);
    } else {
        return None;
    }

    next.x = next.x.clamp(-max_offset.x, px(0.));
    (next != current_offset).then_some(next)
}

/// 以实测标签与视口 bounds 计算刚好露出 active tab 的水平偏移，不猜组宽、不滚到末尾。
/// 每个标签的 bounds 由所在行的 GPUI prepaint 回调提供，避免 ScrollHandle 只测到外层 wrapper。
///
/// @author kongweiguang
fn minimal_active_tab_reveal_offset(
    current_offset: Point<Pixels>,
    viewport: Bounds<Pixels>,
    tab: Bounds<Pixels>,
) -> Point<Pixels> {
    let delta = if tab.size.width > viewport.size.width || tab.left() < viewport.left() {
        viewport.left() - tab.left()
    } else if tab.right() > viewport.right() {
        viewport.right() - tab.right()
    } else {
        px(0.)
    };
    gpui_kit::point(current_offset.x + delta, current_offset.y)
}

/// 拓扑或活动身份变化使旧 prepaint 测量失效；只有 active TabId 改变才创建活动项 reveal。
/// 同一拓扑的标题等元数据更新会递增代次并保留有效请求，让新帧重新测量且旧回调失效。
///
/// @author kongweiguang
fn reconcile_active_tab_reveal_projection(
    current_projection: &[WorkspaceTabProjection],
    next_projection: &[WorkspaceTabProjection],
    generation: &mut u64,
    pending: &mut Option<PendingTabReveal>,
    expected_offset: Point<Pixels>,
) {
    if current_projection == next_projection {
        return;
    }

    let same_tab_topology = current_projection.len() == next_projection.len()
        && current_projection
            .iter()
            .zip(next_projection)
            .all(|(current, next)| {
                current.id == next.id
                    && current.group_id == next.group_id
                    && current.active == next.active
            });
    if same_tab_topology {
        if let Some(pending) = pending.as_mut() {
            *generation = (*generation).wrapping_add(1);
            pending.generation = *generation;
        }
        return;
    }

    let previous_active = current_projection
        .iter()
        .find(|tab| tab.active)
        .map(|tab| &tab.id);
    let next_active = next_projection
        .iter()
        .find(|tab| tab.active)
        .map(|tab| &tab.id);

    invalidate_tab_reveal(generation, pending);
    if previous_active != next_active {
        *pending = next_active.map(|tab_id| PendingTabReveal {
            tab_id: tab_id.clone(),
            generation: *generation,
            expected_offset,
            reason: TabRevealReason::ActiveSelection,
        });
    }
}

/// 分组拓扑变化会移动或隐藏标签行，所以清除旧测量且不新增自动滚动请求。
/// 调用方应先更新组投影再更新标签投影，使同一批次中的 active 变化最后建立新请求。
///
/// @author kongweiguang
fn invalidate_tab_reveal_for_group_change(
    current_groups: &[WorkspaceTabGroupProjection],
    next_groups: &[WorkspaceTabGroupProjection],
    generation: &mut u64,
    pending: &mut Option<PendingTabReveal>,
) {
    if current_groups != next_groups {
        invalidate_tab_reveal(generation, pending);
    }
}

/// 递增测量代次并丢弃请求；迟到 callback 必须同时匹配稳定 TabId 与此代次。
///
/// @author kongweiguang
fn invalidate_tab_reveal(generation: &mut u64, pending: &mut Option<PendingTabReveal>) {
    *generation = (*generation).wrapping_add(1);
    *pending = None;
}

impl EventEmitter<WorkspaceTabEvent> for WorkspaceTabs {}

impl EventEmitter<WorkspaceTabsCreateEvent> for WorkspaceTabs {}

mod render;

impl WorkspaceTabs {
    /// 初始视图不依赖窗口构建输入控件，避免 Root 的现有 constructor 需要第二种装配路径。
    ///
    /// @author kongweiguang
    pub fn new(projection: Vec<WorkspaceTabProjection>) -> Self {
        Self {
            projection,
            attention_tabs: HashSet::new(),
            groups: Vec::new(),
            host_navigation: None,
            create_target_picker_open: false,
            create_target_query: String::new(),
            create_target_search_input: None,
            create_target_search_subscription: None,
            show_tab_numbers: false,
            name_input: None,
            name_subscription: None,
            name_key_subscription: None,
            name_key_snapshot: Rc::new(Cell::new(None)),
            name_error: None,
            name_edit_target: None,
            name_edit_generation: 0,
            confirm_terminal_close: true,
            secondary_window: false,
            active_close_confirmation: None,
            close_confirmation_generation: 0,
            close_confirmation_focus_hook: None,
            close_confirmation_preference_hook: None,
            tab_focus_handles: HashMap::new(),
            group_focus_handles: HashMap::new(),
            roving_focus_tab_id: None,
            hovered_tab_id: None,
            drag_scroll_task: None,
            drag_scroll_generation: 0,
            drag_scroll_source: None,
            scroll_handle: ScrollHandle::new(),
            show_tab_picker: false,
            tab_reveal_generation: 0,
            pending_tab_reveal: None,
        }
    }

    /// 角色由 Root 在创建时注入，保证右键动作只描述本窗口的实际目标。
    ///
    /// @author kongweiguang
    pub(crate) fn set_secondary_window(&mut self, secondary: bool) {
        self.secondary_window = secondary;
    }

    /// 标签投影来自 controller；真实拓扑变化先使旧测量失效，只有 active ID 改变才请求一次 reveal。
    ///
    /// @author kongweiguang
    pub fn set_projection(
        &mut self,
        projection: Vec<WorkspaceTabProjection>,
        cx: &mut Context<Self>,
    ) {
        reconcile_active_tab_reveal_projection(
            &self.projection,
            &projection,
            &mut self.tab_reveal_generation,
            &mut self.pending_tab_reveal,
            self.scroll_handle.offset(),
        );
        self.attention_tabs
            .retain(|id| projection.iter().any(|tab| &tab.id == id && !tab.active));
        self.projection = projection;
        cx.notify();
    }

    /// 后台信号只点亮真实存在且未选中的标签，重复信号合并；激活或关闭在投影刷新时清除。
    ///
    /// @author kongweiguang
    pub(crate) fn mark_background_attention(&mut self, tab_id: &TabId, cx: &mut Context<Self>) {
        if self
            .projection
            .iter()
            .any(|tab| &tab.id == tab_id && !tab.active)
            && self.attention_tabs.insert(tab_id.clone())
        {
            cx.notify();
        }
    }

    /// 用 controller 的完整组投影刷新空组和组标题；实际组变化会让旧标签 bounds 测量失效。
    ///
    /// @author kongweiguang
    pub fn set_groups(&mut self, groups: Vec<WorkspaceTabGroupProjection>, cx: &mut Context<Self>) {
        invalidate_tab_reveal_for_group_change(
            &self.groups,
            &groups,
            &mut self.tab_reveal_generation,
            &mut self.pending_tab_reveal,
        );
        self.groups = groups;
        cx.notify();
    }

    /// 仅在用户明确用键盘移动焦点时请求同一套真实边界测量，普通重绘不改用户滚动位置。
    ///
    /// @author kongweiguang
    fn request_keyboard_tab_reveal(&mut self, tab_id: TabId) {
        invalidate_tab_reveal(
            &mut self.tab_reveal_generation,
            &mut self.pending_tab_reveal,
        );
        self.pending_tab_reveal = Some(PendingTabReveal {
            tab_id,
            generation: self.tab_reveal_generation,
            expected_offset: self.scroll_handle.offset(),
            reason: TabRevealReason::KeyboardFocus,
        });
    }

    /// 创建菜单在打开时读取同一个主机导航快照，避免 UI 复制主机目录或使用过期目标。
    ///
    /// @author kongweiguang
    pub fn set_host_navigation(
        &mut self,
        host_navigation: Option<Entity<HostNavigation>>,
        cx: &mut Context<Self>,
    ) {
        self.host_navigation = host_navigation;
        cx.notify();
    }

    /// 延迟创建一份持久搜索输入，避免标签栏重绘时丢失焦点、IME 组合态或筛选内容。
    ///
    /// @author kongweiguang
    pub(super) fn ensure_create_target_search_input(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Entity<InputState> {
        if let Some(input) = self.create_target_search_input.as_ref() {
            return input.clone();
        }
        let input = cx.new(|cx| {
            InputState::new(window, cx).placeholder(crate::locale::text(
                "搜索名称、地址、协议或分组",
                "Search names, addresses, protocols, or groups",
            ))
        });
        self.create_target_search_subscription =
            Some(cx.subscribe(&input, |tabs, input, event: &InputEvent, cx| {
                if matches!(event, InputEvent::Change) {
                    tabs.create_target_query = input.read(cx).value().to_string();
                    cx.notify();
                }
            }));
        self.create_target_search_input = Some(input.clone());
        input
    }

    /// 右键 popover 的受控状态由标签栏 owner 管理；关闭清空旧查询，重开时始终从完整目录开始。
    /// 焦点由 Popover 在真实开关时统一转移，避免键盘打开前先聚焦搜索框而丢失返回触发器的基线。
    ///
    /// @author kongweiguang
    pub(super) fn set_create_target_picker_open(
        &mut self,
        open: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.create_target_picker_open == open {
            return;
        }
        self.create_target_picker_open = open;
        self.create_target_query.clear();
        let input = if open {
            Some(self.ensure_create_target_search_input(window, cx))
        } else {
            self.create_target_search_input.clone()
        };
        if let Some(input) = input {
            input.update(cx, |input, cx| {
                input.set_value(String::new(), window, cx);
            });
        }
        cx.notify();
    }

    /// Root 需要识别此非模态输入面板，避免全局快捷键把搜索键送到背景终端。
    ///
    /// @author kongweiguang
    pub(crate) fn is_create_target_picker_open(&self) -> bool {
        self.create_target_picker_open
    }

    /// 关闭偏好来自 Root 已加载的设置快照；视图本身不再读取配置仓储。
    pub fn set_confirm_terminal_close(&mut self, enabled: bool, cx: &mut Context<Self>) {
        if self.confirm_terminal_close != enabled {
            self.confirm_terminal_close = enabled;
            cx.notify();
        }
    }

    /// Root 提供同步确认回调；弹层打开前捕获，确认/取消只更新同一请求的状态。
    ///
    /// @author kongweiguang
    pub(crate) fn set_close_confirmation_focus_hook(
        &mut self,
        hook: Option<WorkspaceTabCloseConfirmationFocusHook>,
        cx: &mut Context<Self>,
    ) {
        self.close_confirmation_focus_hook = hook;
        cx.notify();
    }

    /// Root 注入“关闭时不再提示”偏好钩子；弹框通过偏好单一写者落盘，不绕过 CAS 与只读门禁。
    ///
    /// @author kongweiguang
    pub(crate) fn set_close_confirmation_preference_hook(
        &mut self,
        hook: Option<WorkspaceTabCloseConfirmationPreferenceHook>,
        cx: &mut Context<Self>,
    ) {
        self.close_confirmation_preference_hook = hook;
        cx.notify();
    }

    /// 主题设置只控制展示，不改变 tab 顺序、快捷键或持久化快照。
    pub fn set_show_tab_numbers(&mut self, enabled: bool, cx: &mut Context<Self>) {
        if self.show_tab_numbers != enabled {
            self.show_tab_numbers = enabled;
            cx.notify();
        }
    }

    /// 按 Chrome/Edge 穿插顺序把连续同组标签聚成一段、普通未分组标签原地排布；
    /// 仅外部历史文件残留的空组按原序附于末尾，避免丢弃其可见清理入口。
    ///
    /// @author kongweiguang
    fn grouped_indices(&self) -> Vec<(Option<String>, Vec<usize>)> {
        let mut sections: Vec<(Option<String>, Vec<usize>)> = Vec::new();
        for (index, tab) in self.projection.iter().enumerate() {
            match tab.group_id.as_ref() {
                Some(group_id) => {
                    if let Some((_, indices)) = sections
                        .iter_mut()
                        .find(|(existing, _)| existing.as_ref() == Some(group_id))
                    {
                        indices.push(index);
                    } else {
                        sections.push((Some(group_id.clone()), vec![index]));
                    }
                }
                None => {
                    if let Some((None, indices)) = sections.last_mut() {
                        indices.push(index);
                    } else {
                        sections.push((None, vec![index]));
                    }
                }
            }
        }
        let mut ordered_groups = self.groups.iter().collect::<Vec<_>>();
        ordered_groups.sort_by_key(|group| group.order);
        for group in ordered_groups {
            if !sections
                .iter()
                .any(|(existing, _)| existing.as_deref() == Some(group.id.as_str()))
            {
                sections.push((Some(group.id.clone()), Vec::new()));
            }
        }
        sections
    }

    /// 计算分组在顶层块序列中能否继续向左或向右移动，与 controller 的 `MoveGroupStep` 判定完全一致。
    ///
    /// @author kongweiguang
    fn can_move_group_step(&self, group_id: &str) -> (bool, bool) {
        let mut blocks: Vec<Option<&str>> = Vec::new();
        for (section_group_id, indices) in self.grouped_indices() {
            match section_group_id {
                Some(id) if !indices.is_empty() => {
                    let group_ref = self
                        .groups
                        .iter()
                        .find(|group| group.id == id)
                        .map(|group| group.id.as_str());
                    if let Some(group_ref) = group_ref {
                        blocks.push(Some(group_ref));
                    }
                }
                None => {
                    for index in indices {
                        if !self.projection[index].kind.is_transient() {
                            blocks.push(None);
                        }
                    }
                }
                _ => {}
            }
        }
        let Some(position) = blocks.iter().position(|block| *block == Some(group_id)) else {
            return (false, false);
        };
        (position > 0, position + 1 < blocks.len())
    }

    /// 将显示序号附加在排序投影上，避免按分组或可见区域重新编号造成快捷操作歧义。
    fn display_title(&self, index: usize) -> SharedString {
        let title = &self.projection[index].title;
        if self.show_tab_numbers {
            SharedString::from(format!("{}  {}", index + 1, title))
        } else {
            title.clone()
        }
    }

    /// 为溢出标签列表补齐所属分组颜色投影，使折叠或屏外分组成员在下拉菜单中同样一眼可辨。
    ///
    /// @author kongweiguang
    pub(super) fn tab_picker_entries_with_groups(
        &self,
    ) -> Vec<(
        TabId,
        SharedString,
        bool,
        Option<Option<WorkspaceTabGroupColor>>,
    )> {
        self.grouped_indices()
            .into_iter()
            .flat_map(|(_, indices)| indices)
            .map(|index| {
                let tab = &self.projection[index];
                let group_color = tab.group_id.as_deref().map(|group_id| {
                    self.groups
                        .iter()
                        .find(|group| group.id == group_id)
                        .and_then(|group| group.color.clone())
                });
                (
                    tab.id.clone(),
                    self.display_title(index),
                    tab.active,
                    group_color,
                )
            })
            .collect()
    }

    /// 编辑目标从当前稳定投影捕获，后续保存由 controller 验证 ID 是否仍有效；临时标签不支持重命名。
    ///
    /// @author kongweiguang
    fn begin_tab_rename(&mut self, tab_id: TabId, window: &mut Window, cx: &mut Context<Self>) {
        let Some(tab) = self.projection.iter().find(|tab| tab.id == tab_id) else {
            self.name_error = Some(crate::locale::text(
                "标签已关闭，无法重命名。",
                "The tab is no longer available to rename.",
            ));
            cx.notify();
            return;
        };
        if tab.kind.is_transient() {
            return;
        }
        let title = tab.title.to_string();
        self.begin_name_edit(
            WorkspaceNameEditTarget::RenameTab { tab_id },
            title,
            crate::locale::text("标签名称", "Tab name"),
            window,
            cx,
        );
    }

    /// 组改名单独使用已选组 ID，编辑中投影变化时仍只提交原目标。
    fn begin_group_rename(
        &mut self,
        group_id: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(title) = self
            .groups
            .iter()
            .find(|group| group.id == group_id)
            .map(|group| group.title.to_string())
        else {
            self.name_error = Some(crate::locale::text(
                "分组已不存在，无法重命名。",
                "The group no longer exists to rename.",
            ));
            cx.notify();
            return;
        };
        self.begin_name_edit(
            WorkspaceNameEditTarget::RenameGroup { group_id },
            title,
            crate::locale::text("分组名称", "Group name"),
            window,
            cx,
        );
    }

    /// 名称输入固定替换 36px 标签行，避免在标题栏裁剪区下方追加不可见表单；键盘观察只绑定本次聚焦输入与编辑代次。
    ///
    /// @author kongweiguang
    fn begin_name_edit(
        &mut self,
        target: WorkspaceNameEditTarget,
        initial: String,
        placeholder: SharedString,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.name_edit_generation = self.name_edit_generation.wrapping_add(1);
        let generation = self.name_edit_generation;
        self.name_subscription = None;
        self.name_key_subscription = None;
        self.name_key_snapshot.set(None);
        let input = cx.new(|cx| {
            InputState::new(window, cx)
                .default_value(initial)
                .placeholder(placeholder)
        });
        self.name_input = Some(input.clone());
        self.name_subscription = Some(cx.subscribe(&input, |tabs, _, event: &InputEvent, cx| {
            if matches!(event, InputEvent::Change) && tabs.name_error.take().is_some() {
                cx.notify();
            }
        }));
        self.name_edit_target = Some(target);
        self.name_error = None;

        let input_focus_handle = input.read(cx).presentation().focus_handle().clone();
        let input_for_key_snapshot = input.clone();
        let tabs_for_key_snapshot = cx.weak_entity();
        let key_snapshot = self.name_key_snapshot.clone();
        self.name_key_subscription = Some(cx.intercept_keystrokes(move |event, window, cx| {
            let focused = input_focus_handle.is_focused(window)
                && tabs_for_key_snapshot.upgrade().is_some_and(|tabs| {
                    let tabs = tabs.read(cx);
                    tabs.name_edit_generation == generation && tabs.name_edit_target.is_some()
                });
            let was_composing = focused && input_for_key_snapshot.read(cx).is_composing();
            capture_workspace_name_edit_key(
                &key_snapshot,
                generation,
                &event.keystroke.key,
                focused,
                was_composing,
            );
        }));
        cx.notify();

        let tabs_entity = cx.entity().clone();
        window.on_next_frame(move |window, app| {
            tabs_entity.update(app, |tabs, cx| {
                if tabs.name_edit_generation != generation || tabs.name_edit_target.is_none() {
                    return;
                }
                input.update(cx, |state, cx| state.focus(window, cx));
            });
        });
    }

    /// 名称校验在发事件前完成；失败时保留焦点和草稿，实际组唯一性和过期 ID 仍由 controller 再验证。
    ///
    /// @author kongweiguang
    fn submit_name_edit(&mut self, cx: &mut Context<Self>) {
        let Some(input) = self.name_input.as_ref() else {
            return;
        };
        let title = input.read(cx).value().to_string();
        let Some(target) = self.name_edit_target.clone() else {
            return;
        };
        let validation = match &target {
            WorkspaceNameEditTarget::CreateGroup { .. } => {
                validate_group_title(&title, &self.groups, None)
            }
            WorkspaceNameEditTarget::RenameGroup { group_id } => {
                validate_group_title(&title, &self.groups, Some(group_id))
            }
            WorkspaceNameEditTarget::RenameTab { .. } => validate_workspace_title(&title),
        };
        let title = match validation {
            Ok(title) => title,
            Err(error) => {
                self.name_error = Some(workspace_name_error_text(error));
                cx.notify();
                return;
            }
        };
        let event = workspace_name_edit_event(target, title);
        self.name_input = None;
        self.name_subscription = None;
        self.name_key_subscription = None;
        self.name_key_snapshot.set(None);
        self.name_edit_target = None;
        self.name_error = None;
        self.name_edit_generation = self.name_edit_generation.wrapping_add(1);
        cx.emit(event);
        cx.notify();
    }

    /// 取消只释放名称草稿与快捷键观察，不发工作区事件，也不触碰已有标签组或标签。
    ///
    /// @author kongweiguang
    fn cancel_name_edit(&mut self, cx: &mut Context<Self>) {
        self.name_input = None;
        self.name_subscription = None;
        self.name_key_subscription = None;
        self.name_key_snapshot.set(None);
        self.name_edit_target = None;
        self.name_error = None;
        self.name_edit_generation = self.name_edit_generation.wrapping_add(1);
        cx.notify();
    }

    /// 当窗口已无活动弹层但内部仍残留旧确认状态时立即自愈并按需释放焦点票据，
    /// 避免外部关闭弹层导致后续所有终端标签永远无法关闭。
    ///
    /// @author kongweiguang
    fn reconcile_stale_close_confirmation(
        &mut self,
        notify_focus_hook: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.active_close_confirmation.is_none() || window.has_active_dialog(cx) {
            return;
        }
        let Some(stale) = self.active_close_confirmation.take() else {
            return;
        };
        if notify_focus_hook
            && let (Some(target), Some(hook)) = (
                stale.target.as_ref(),
                self.close_confirmation_focus_hook.clone(),
            )
        {
            hook(
                WorkspaceTabCloseConfirmationFocusPhase::Cancelled,
                target,
                stale.request_id,
                window,
                cx,
            );
        }
        cx.notify();
    }

    /// 只有精确匹配当前代次的弹层可以结算状态，保证确认、取消与外部关闭不会重复触发。
    ///
    /// @author kongweiguang
    fn settle_close_confirmation(&mut self, request_id: u64) -> Option<ActiveCloseConfirmation> {
        if self
            .active_close_confirmation
            .as_ref()
            .is_some_and(|active| active.request_id == request_id)
        {
            self.active_close_confirmation.take()
        } else {
            None
        }
    }

    /// 仅更新当前在屏确认框的“不再提示”勾选态；取消或关闭后自然丢弃，不提前写入设置。
    ///
    /// @author kongweiguang
    fn set_active_close_confirmation_dont_ask_again(
        &mut self,
        request_id: u64,
        dont_ask_again: bool,
    ) {
        if let Some(active) = self.active_close_confirmation.as_mut()
            && active.request_id == request_id
        {
            active.dont_ask_again = dont_ask_again;
        }
    }

    /// 仅在偏好草稿已加载且当前可写时开放弹框内“不再提示”，只读或冲突态不伪造可保存交互。
    ///
    /// @author kongweiguang
    fn can_disable_confirm_terminal_close(&self, app: &gpui_kit::App) -> bool {
        self.close_confirmation_preference_hook
            .as_ref()
            .is_some_and(|hook| (hook.can_disable)(app))
    }

    /// 终端关闭遵循偏好确认；批量焦点票据绑定冻结目标列表，并在 menu dismiss 后、alert 获取焦点前捕获。
    /// 确认由此入口同步关闭弹层，避免 Kit 延迟恢复旧输入焦点覆盖资源 ACK 的后续移交；
    /// 同时以代次化状态与 on_close 兜底防止弹层状态卡死或焦点票据泄漏。
    ///
    /// @author kongweiguang
    fn request_close_event(
        &mut self,
        event: WorkspaceTabEvent,
        tab_ids: Vec<TabId>,
        capture_focus_before_dialog: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<u64> {
        self.reconcile_stale_close_confirmation(capture_focus_before_dialog, window, cx);
        let focus_target = match &event {
            WorkspaceTabEvent::Close(tab_id) if tab_ids.len() == 1 => Some(
                WorkspaceTabCloseConfirmationFocusTarget::Tab(tab_id.clone()),
            ),
            WorkspaceTabEvent::CloseBatch(intent) => Some(
                WorkspaceTabCloseConfirmationFocusTarget::Batch(intent.clone()),
            ),
            _ => None,
        };
        let terminal_count = tab_ids
            .iter()
            .filter(|tab_id| {
                self.projection.iter().any(|tab| {
                    &tab.id == *tab_id && matches!(&tab.kind, WorkspaceTabKind::Terminal)
                })
            })
            .count();
        if !self.confirm_terminal_close || terminal_count == 0 {
            // A batch still needs its original focus intent when close confirmation is disabled;
            // synthesize the same one-shot acceptance before publishing the event.
            if !self.confirm_terminal_close
                && terminal_count > 0
                && capture_focus_before_dialog
                && let (
                    Some(target @ WorkspaceTabCloseConfirmationFocusTarget::Batch(_)),
                    Some(hook),
                ) = (
                    focus_target.as_ref(),
                    self.close_confirmation_focus_hook.clone(),
                )
            {
                self.close_confirmation_generation =
                    self.close_confirmation_generation.wrapping_add(1);
                let request_id = self.close_confirmation_generation;
                hook(
                    WorkspaceTabCloseConfirmationFocusPhase::Requested,
                    target,
                    request_id,
                    window,
                    cx,
                );
                hook(
                    WorkspaceTabCloseConfirmationFocusPhase::Confirmed,
                    target,
                    request_id,
                    window,
                    cx,
                );
            }
            cx.emit(event);
            return None;
        }
        if self.active_close_confirmation.is_some() {
            return None;
        }

        self.close_confirmation_generation = self.close_confirmation_generation.wrapping_add(1);
        let request_id = self.close_confirmation_generation;
        self.active_close_confirmation = Some(ActiveCloseConfirmation {
            request_id,
            target: focus_target.clone(),
            dont_ask_again: false,
        });
        let focus_hook = self.close_confirmation_focus_hook.clone();
        let show_dont_ask_again = self.can_disable_confirm_terminal_close(cx);
        if capture_focus_before_dialog
            && let (Some(target), Some(hook)) = (&focus_target, &focus_hook)
        {
            // Run directly before open_alert_dialog moves focus to its confirmation button.
            hook(
                WorkspaceTabCloseConfirmationFocusPhase::Requested,
                target,
                request_id,
                window,
                cx,
            );
        }
        cx.notify();
        let entity = cx.entity().clone();
        let total = tab_ids.len();
        let title = if total == 1 {
            crate::locale::text("关闭终端标签？", "Close terminal tab?")
        } else {
            crate::locale::text("关闭所选标签？", "Close selected tabs?")
        };
        let ok_text = if total == 1 {
            crate::locale::text("关闭标签", "Close tab")
        } else {
            crate::locale::text("关闭所选标签", "Close tabs")
        };
        let cancel_text = crate::locale::text("取消", "Cancel");
        let (zh_description, en_description) =
            self.close_confirmation_description(&tab_ids, terminal_count);
        let description = crate::locale::text(zh_description, en_description);
        window.open_alert_dialog(cx, move |alert, window, app| {
            let theme = ThemeTokens::current(window, app);
            let read_tabs = entity.read(app);
            let dont_ask_again = read_tabs
                .active_close_confirmation
                .as_ref()
                .is_some_and(|active| active.request_id == request_id && active.dont_ask_again);
            let can_disable_now = read_tabs.can_disable_confirm_terminal_close(app);
            let checkbox_entity = entity.clone();
            let confirm_entity = entity.clone();
            let cancel_entity = entity.clone();
            let close_entity = entity.clone();
            let confirmed_event = event.clone();
            let confirm_focus_hook = focus_hook.clone();
            let cancel_focus_hook = focus_hook.clone();
            let close_focus_hook = focus_hook.clone();
            alert
                .centered()
                .title(title.clone())
                .description(description.clone())
                .confirm()
                .ok_text(ok_text.clone())
                .ok_variant(ButtonVariant::Danger)
                .cancel_text(cancel_text.clone())
                .when(show_dont_ask_again, |alert| {
                    alert.child(
                        div()
                            .w_full()
                            .min_w(px(0.))
                            .pt_1()
                            .flex()
                            .flex_col()
                            .gap_1()
                            .child(
                                Checkbox::new("workspace-tab-close-dont-ask-again")
                                    .w_full()
                                    .small()
                                    .checked(dont_ask_again)
                                    .disabled(!can_disable_now)
                                    .label(crate::locale::text(
                                        "关闭时不再提示",
                                        "Don't ask again when closing",
                                    ))
                                    .on_change(move |checked, window, app| {
                                        let next = *checked;
                                        checkbox_entity.update(app, |tabs, cx| {
                                            tabs.set_active_close_confirmation_dont_ask_again(
                                                request_id, next,
                                            );
                                            cx.notify();
                                        });
                                        window.refresh();
                                    }),
                            )
                            .child(
                                div()
                                    .text_size(theme.text_xs)
                                    .text_color(theme.muted)
                                    .child(crate::locale::text(
                                        "可在「设置 → 终端 → 操作与连接」中重新开启。",
                                        "Re-enable anytime in Settings → Terminal → Interaction and connections.",
                                    )),
                            ),
                    )
                })
                .on_ok(move |_, window, app| {
                    // Close synchronously before publishing the resource operation: Kit otherwise
                    // restores this dialog's old focus after 250ms and can overwrite the ACK handoff.
                    window.close_dialog(app);
                    let disable_preference = confirm_entity.update(app, |tabs, cx| {
                        let settled = tabs.settle_close_confirmation(request_id)?;
                        if let (Some(target), Some(hook)) =
                            (settled.target.as_ref(), &confirm_focus_hook)
                        {
                            hook(
                                WorkspaceTabCloseConfirmationFocusPhase::Confirmed,
                                target,
                                request_id,
                                window,
                                cx,
                            );
                        }
                        let disable = settled
                            .dont_ask_again
                            .then(|| {
                                tabs.close_confirmation_preference_hook
                                    .as_ref()
                                    .map(|hook| hook.disable.clone())
                            })
                            .flatten();
                        cx.emit(confirmed_event.clone());
                        cx.notify();
                        disable
                    });
                    // 偏好写入必须在释放 WorkspaceTabs 借用后执行，避免 SettingsPreview 同步回写本实体引发重入借用。
                    if let Some(disable) = disable_preference {
                        disable(app);
                    }
                    // This callback owns dismissal; returning true would pop a second dialog.
                    false
                })
                .on_cancel(move |_, window, app| {
                    cancel_entity.update(app, |tabs, cx| {
                        let Some(settled) = tabs.settle_close_confirmation(request_id) else {
                            return;
                        };
                        if let (Some(target), Some(hook)) =
                            (settled.target.as_ref(), &cancel_focus_hook)
                        {
                            hook(
                                WorkspaceTabCloseConfirmationFocusPhase::Cancelled,
                                target,
                                request_id,
                                window,
                                cx,
                            );
                        }
                        cx.notify();
                    });
                    true
                })
                .on_close(move |_, window, app| {
                    close_entity.update(app, |tabs, cx| {
                        let Some(settled) = tabs.settle_close_confirmation(request_id) else {
                            return;
                        };
                        if let (Some(target), Some(hook)) =
                            (settled.target.as_ref(), &close_focus_hook)
                        {
                            hook(
                                WorkspaceTabCloseConfirmationFocusPhase::Cancelled,
                                target,
                                request_id,
                                window,
                                cx,
                            );
                        }
                        cx.notify();
                    });
                })
        });
        Some(request_id)
    }

    /// 确认说明按捕获 ID 区分终端、文件与临时标签；临时工作台和设置只关闭视图，不承诺终止传输或改动已保存设置。
    ///
    /// @author kongweiguang
    fn close_confirmation_description(
        &self,
        tab_ids: &[TabId],
        terminal_count: usize,
    ) -> (String, String) {
        let total = tab_ids.len();
        if total == 1 {
            if self
                .projection
                .iter()
                .any(|tab| tab.id == tab_ids[0] && tab.kind == WorkspaceTabKind::SftpWorkbench)
            {
                return (
                    "将关闭共享 SFTP 工作台视图，已有传输任务会继续运行。".to_owned(),
                    "This closes the shared SFTP workbench view; existing transfers keep running."
                        .to_owned(),
                );
            }
            if self
                .projection
                .iter()
                .any(|tab| tab.id == tab_ids[0] && tab.kind == WorkspaceTabKind::Preferences)
            {
                return (
                    "将关闭设置标签页，已保存的设置不会受影响。".to_owned(),
                    "This closes the settings tab; saved settings are not affected.".to_owned(),
                );
            }
            return (
                "将关闭此终端标签。关闭失败时，标签会保留。".to_owned(),
                "This terminal tab will close. If closing fails, the tab will stay open."
                    .to_owned(),
            );
        }
        if total == terminal_count {
            return (
                format!("将关闭 {terminal_count} 个终端标签。关闭失败的标签会保留。"),
                format!(
                    "This will close {terminal_count} terminal tabs. Tabs that fail to close will stay open."
                ),
            );
        }
        let file_count = tab_ids
            .iter()
            .filter(|tab_id| {
                self.projection.iter().any(|tab| {
                    &tab.id == *tab_id && matches!(&tab.kind, WorkspaceTabKind::WorkspaceFile)
                })
            })
            .count();
        let workbench_count = tab_ids
            .iter()
            .filter(|tab_id| {
                self.projection.iter().any(|tab| {
                    &tab.id == *tab_id && matches!(&tab.kind, WorkspaceTabKind::SftpWorkbench)
                })
            })
            .count();
        let terminal_label = if terminal_count == 1 {
            "terminal"
        } else {
            "terminals"
        };
        if workbench_count > 0 && terminal_count == 0 && file_count == 0 {
            return (
                format!(
                    "将关闭 {total} 个标签，其中 {workbench_count} 个共享 SFTP 工作台视图；已有传输任务会继续运行。"
                ),
                format!(
                    "This will close {total} tabs, including {workbench_count} shared SFTP workbench view(s); existing transfers keep running."
                ),
            );
        }
        if file_count == 0 {
            let workbench_note = if workbench_count > 0 {
                "工作台只会在其它标签全部关闭成功后移除；已有传输任务会继续运行。"
            } else {
                ""
            };
            let workbench_note_en = if workbench_count > 0 {
                " The workbench closes only after the other tabs close successfully; existing transfers keep running."
            } else {
                ""
            };
            return (
                format!(
                    "将关闭 {total} 个标签，其中 {terminal_count} 个终端。终端关闭失败时，标签会保留。{workbench_note}"
                ),
                format!(
                    "This will close {total} tabs, including {terminal_count} {terminal_label}. Terminal tabs that fail to close will stay open.{workbench_note_en}"
                ),
            );
        }
        let file_label = if file_count == 1 { "file" } else { "files" };
        (
            format!(
                "将关闭 {total} 个标签，包含 {terminal_count} 个终端和 {file_count} 个文件。未保存的文件会另行确认。终端关闭失败时，标签会保留。{}",
                if workbench_count > 0 {
                    "工作台只会在其它标签全部关闭成功后移除；已有传输任务会继续运行。"
                } else {
                    ""
                }
            ),
            format!(
                "This will close {total} tabs, including {terminal_count} {terminal_label} and {file_count} {file_label}. You'll be prompted about unsaved files. Terminal tabs that fail to close will stay open.{}",
                if workbench_count > 0 {
                    " The workbench closes only after the other tabs close successfully; existing transfers keep running."
                } else {
                    ""
                }
            ),
        )
    }

    /// UI 菜单路径在打开确认框前同步捕获焦点；Root 持有可变借用时必须调用 prepared-focus 入口，避免 hook 重入。
    ///
    /// @author kongweiguang
    fn request_close_tab(&mut self, tab_id: TabId, window: &mut Window, cx: &mut Context<Self>) {
        let _ = self.request_close_event(
            WorkspaceTabEvent::Close(tab_id.clone()),
            vec![tab_id],
            true,
            window,
            cx,
        );
    }

    /// Root 自身已可变借用时应先捕获焦点，再用返回代次关联弹层，避免同步重入 Root Entity。
    ///
    /// @author kongweiguang
    pub(crate) fn request_close_tab_from_root_with_prepared_focus(
        &mut self,
        tab_id: TabId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<u64> {
        self.request_close_event(
            WorkspaceTabEvent::Close(tab_id.clone()),
            vec![tab_id],
            false,
            window,
            cx,
        )
    }

    /// 批量关闭始终使用构造时捕获的目标列表，并在 menu dismiss 后先捕获焦点再打开确认框。
    ///
    /// @author kongweiguang
    fn request_close_batch(
        &mut self,
        intent: WorkspaceCloseBatchIntent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let tab_ids = intent.tab_ids().to_vec();
        let _ = self.request_close_event(
            WorkspaceTabEvent::CloseBatch(intent),
            tab_ids,
            true,
            window,
            cx,
        );
    }

    /// 获取当前标签栏按穿插排布后的稳定显示顺序，与 controller 的 `ordered_tab_indices` 一致。
    ///
    /// @author kongweiguang
    fn displayed_tab_ids(&self) -> Vec<TabId> {
        self.grouped_indices()
            .into_iter()
            .flat_map(|(_, indices)| {
                indices
                    .into_iter()
                    .map(|index| self.projection[index].id.clone())
            })
            .collect()
    }

    /// 将“关闭组”目标固定为该组当前成员的显示顺序快照。
    ///
    /// @author kongweiguang
    fn close_group_intent(&self, group_id: &str) -> Option<WorkspaceCloseBatchIntent> {
        let indices = self
            .grouped_indices()
            .into_iter()
            .find(|(candidate, _)| candidate.as_deref() == Some(group_id))?
            .1;
        Some(WorkspaceCloseBatchIntent::Group {
            group_id: group_id.to_owned(),
            tab_ids: indices
                .into_iter()
                .map(|index| self.projection[index].id.clone())
                .collect(),
        })
    }

    /// 固定组内保留锚点与其余成员，供既有批量关闭确认和逐项 ACK 流程复用；临时标签不可作为锚点。
    ///
    /// @author kongweiguang
    fn close_group_others_intent(&self, keep_tab_id: &TabId) -> Option<WorkspaceCloseBatchIntent> {
        let anchor_tab = self.projection.iter().find(|tab| &tab.id == keep_tab_id)?;
        if anchor_tab.kind.is_transient() {
            return None;
        }
        let group_id = anchor_tab.group_id.clone()?;
        if !self.groups.iter().any(|group| group.id == group_id) {
            return None;
        }
        Some(WorkspaceCloseBatchIntent::GroupOthers {
            group_id: group_id.clone(),
            keep_tab_id: keep_tab_id.clone(),
            tab_ids: self
                .projection
                .iter()
                .filter(|tab| tab.group_id.as_deref() == Some(group_id.as_str()))
                .map(|tab| tab.id.clone())
                .filter(|tab_id| tab_id != keep_tab_id)
                .collect(),
        })
    }

    /// 捕获完整保留组快照与组外关闭目标，防止确认期间组成员变化扩大或缩小范围。
    ///
    /// @author kongweiguang
    fn close_outside_group_intent(&self, group_id: &str) -> Option<WorkspaceCloseBatchIntent> {
        if !self.groups.iter().any(|group| group.id == group_id) {
            return None;
        }
        let keep_tab_ids = self
            .projection
            .iter()
            .filter(|tab| tab.group_id.as_deref() == Some(group_id))
            .map(|tab| tab.id.clone())
            .collect::<Vec<_>>();
        let displayed = self.displayed_tab_ids();
        Some(WorkspaceCloseBatchIntent::OutsideGroup {
            group_id: group_id.to_owned(),
            tab_ids: displayed
                .into_iter()
                .filter(|tab_id| !keep_tab_ids.contains(tab_id))
                .collect(),
            keep_tab_ids,
        })
    }

    /// 为固定锚点构造后续标签关闭意图，分组折叠状态不会改变其包含的标签集合；临时标签不可作为保留锚点。
    ///
    /// @author kongweiguang
    fn close_right_intent(&self, anchor_tab_id: &TabId) -> Option<WorkspaceCloseBatchIntent> {
        if self
            .projection
            .iter()
            .any(|tab| &tab.id == anchor_tab_id && tab.kind.is_transient())
        {
            return None;
        }
        let displayed = self.displayed_tab_ids();
        let anchor_index = displayed
            .iter()
            .position(|tab_id| tab_id == anchor_tab_id)?;
        Some(WorkspaceCloseBatchIntent::ToRight {
            anchor_tab_id: anchor_tab_id.clone(),
            tab_ids: displayed.into_iter().skip(anchor_index + 1).collect(),
        })
    }

    /// “关闭其他标签”排除被右键的锚点，并在操作前固定其余目标列表；临时标签不可作为保留锚点。
    ///
    /// @author kongweiguang
    fn close_others_intent(&self, keep_tab_id: &TabId) -> Option<WorkspaceCloseBatchIntent> {
        if self
            .projection
            .iter()
            .any(|tab| &tab.id == keep_tab_id && tab.kind.is_transient())
        {
            return None;
        }
        let displayed = self.displayed_tab_ids();
        displayed
            .iter()
            .any(|tab_id| tab_id == keep_tab_id)
            .then(|| WorkspaceCloseBatchIntent::Others {
                keep_tab_id: keep_tab_id.clone(),
                tab_ids: displayed
                    .into_iter()
                    .filter(|tab_id| tab_id != keep_tab_id)
                    .collect(),
            })
    }
}

/// 标签组名称校验只约束用户新建的名称，读取旧 v3 组仍由既有 codec 无损兼容。
fn validate_group_title(
    raw_title: &str,
    groups: &[WorkspaceTabGroupProjection],
    excluded_group_id: Option<&str>,
) -> Result<String, GroupTitleError> {
    let title = validate_workspace_title(raw_title)?;
    let normalized = title.to_lowercase();
    if groups.iter().any(|group| {
        Some(group.id.as_str()) != excluded_group_id
            && group.title.to_string().trim().to_lowercase() == normalized
    }) {
        return Err(GroupTitleError::Duplicate);
    }
    Ok(title)
}

/// 标签与分组名称共用空名和控制字符约束；标签标题本身允许重复。
fn validate_workspace_title(raw_title: &str) -> Result<String, GroupTitleError> {
    let title = raw_title.trim();
    if title.is_empty() {
        return Err(GroupTitleError::Empty);
    }
    if title.chars().any(char::is_control) {
        return Err(GroupTitleError::ControlCharacter);
    }
    Ok(title.to_owned())
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum GroupTitleError {
    Empty,
    ControlCharacter,
    Duplicate,
}

/// 将校验原因直接映射为本地化表单反馈，避免无效创建被静默忽略。
fn workspace_name_error_text(error: GroupTitleError) -> SharedString {
    match error {
        GroupTitleError::Empty => crate::locale::text("请填写名称。", "Enter a name."),
        GroupTitleError::ControlCharacter => crate::locale::text(
            "名称不能包含控制字符。",
            "Names cannot contain control characters.",
        ),
        GroupTitleError::Duplicate => crate::locale::text(
            "已有同名分组，请换一个名称。",
            "A group with that name already exists.",
        ),
    }
}

/// 将冻结 v3 预设色与自定义 `#rrggbb` 映射为浅深主题均可见的强调色，未知值仍保留中性外观。
///
/// @author kongweiguang
fn tab_group_color_tint(
    color: Option<&WorkspaceTabGroupColor>,
    theme: ThemeTokens,
) -> gpui_kit::Hsla {
    match color {
        Some(WorkspaceTabGroupColor::Blue) => gpui_kit::rgb(0x3b82f6).into(),
        Some(WorkspaceTabGroupColor::Pink) => gpui_kit::rgb(0xec4899).into(),
        Some(WorkspaceTabGroupColor::Purple) => gpui_kit::rgb(0x8b5cf6).into(),
        Some(WorkspaceTabGroupColor::Mint) => gpui_kit::rgb(0x10b981).into(),
        Some(WorkspaceTabGroupColor::Amber) => gpui_kit::rgb(0xf59e0b).into(),
        Some(WorkspaceTabGroupColor::Teal) => gpui_kit::rgb(0x14b8a6).into(),
        Some(WorkspaceTabGroupColor::Orange) => gpui_kit::rgb(0xf97316).into(),
        Some(custom @ WorkspaceTabGroupColor::Custom(_)) => custom
            .custom_rgb()
            .map(gpui_kit::rgb)
            .map(Into::into)
            .unwrap_or(theme.muted),
        Some(WorkspaceTabGroupColor::Gray | WorkspaceTabGroupColor::Unsupported(_)) | None => {
            theme.muted
        }
    }
}

/// 将取色器中的 HSLA 颜色规范化为 6 位小写十六进制 `#rrggbb`，供自定义分组颜色持久化。
///
/// @author kongweiguang
pub(super) fn hsla_to_custom_hex(color: gpui_kit::Hsla) -> String {
    let rgba = gpui_kit::Rgba::from(color);
    let r = (rgba.r.clamp(0., 1.) * 255.).round() as u8;
    let g = (rgba.g.clamp(0., 1.) * 255.).round() as u8;
    let b = (rgba.b.clamp(0., 1.) * 255.).round() as u8;
    format!("#{r:02x}{g:02x}{b:02x}")
}

/// 组颜色预设的单一定义源，供颜色圆点渲染、勾选态核对与持久化事件共用。
///
/// @author kongweiguang
pub(super) fn group_color_presets()
-> [(&'static str, &'static str, Option<WorkspaceTabGroupColor>); 9] {
    [
        ("默认", "Default", None),
        ("蓝", "Blue", Some(WorkspaceTabGroupColor::Blue)),
        ("粉", "Pink", Some(WorkspaceTabGroupColor::Pink)),
        ("紫", "Purple", Some(WorkspaceTabGroupColor::Purple)),
        ("薄荷", "Mint", Some(WorkspaceTabGroupColor::Mint)),
        ("琥珀", "Amber", Some(WorkspaceTabGroupColor::Amber)),
        ("青", "Teal", Some(WorkspaceTabGroupColor::Teal)),
        ("橙", "Orange", Some(WorkspaceTabGroupColor::Orange)),
        ("灰", "Gray", Some(WorkspaceTabGroupColor::Gray)),
    ]
}

/// 只有真实命名组才显示分组标题；未分组标签始终以普通标签呈现，不生成“未分组”伪组头。
///
/// @author kongweiguang
fn should_show_workspace_group_header(
    group_id: Option<&str>,
    _has_groups: bool,
    _has_tabs: bool,
    _has_active_drag: bool,
) -> bool {
    group_id.is_some()
}

/// 空白未分组区域只在存在命名组且任意拖拽期间扩展，防止空闲标签栏持续占空间。
/// GPUI 不暴露活动 drag payload 类型，因此实际 hover/drop handler 仍严格使用 TabId。
///
/// @author kongweiguang
fn should_enable_ungrouped_drop_target(has_groups: bool, has_active_drag: bool) -> bool {
    has_groups && has_active_drag
}

/// 描述滚动轨道宽度预算需要的可见组头、固定宽标签和末尾投放区。
///
/// @author kongweiguang
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct WorkspaceTabTrackSection {
    pub(super) header_text_units: Option<usize>,
    pub(super) collapsed_header: bool,
    pub(super) visible_tab_count: usize,
    pub(super) is_ungrouped_drop_target: bool,
}

/// 按标签实际固定宽度及组头保守预算设置内容轨道，避免后代溢出脱离 GPUI 的直接子项滚动测量。
/// 普通态预算完整可见内容，`min_w_full` 负责视口下限；仅活动拖拽把末尾 72px 投放区计入预算。
/// 组头预算按每 UTF-16 单元 16px 并含按钮/标记固定留量，覆盖宽字符且避免文本溢出截断末尾命中区。
/// 组内已移除横向留白，预算同步去掉旧的 16px，防止末端出现没有对应内容的滚动空槽。
///
/// @author kongweiguang
pub(super) fn workspace_tab_track_width_budget(sections: &[WorkspaceTabTrackSection]) -> f32 {
    const TAB_WIDTH: usize = 180;
    const TAB_GAP: usize = 1;
    const SECTION_GAP: usize = 4;
    const HEADER_GAP: usize = 4;
    const HEADER_CHROME: usize = 72;
    const COLLAPSED_HEADER_STATUS_WIDTH: usize = 24;
    const HEADER_CHAR_WIDTH: usize = 16;
    const DROP_TARGET_WIDTH: usize = 72;

    let mut track_width = 0usize;
    let mut rendered_sections = 0usize;
    for section in sections {
        let header_width = section.header_text_units.map_or(0, |text_units| {
            HEADER_CHROME
                .saturating_add(if section.collapsed_header {
                    COLLAPSED_HEADER_STATUS_WIDTH
                } else {
                    0
                })
                .saturating_add(text_units.saturating_mul(HEADER_CHAR_WIDTH))
        });
        let tabs_width = if section.visible_tab_count == 0 {
            0
        } else {
            section
                .visible_tab_count
                .saturating_mul(TAB_WIDTH)
                .saturating_add(
                    section
                        .visible_tab_count
                        .saturating_sub(1)
                        .saturating_mul(TAB_GAP),
                )
        };
        let mut section_width = header_width.saturating_add(tabs_width);
        if header_width > 0 && tabs_width > 0 {
            section_width = section_width.saturating_add(HEADER_GAP);
        }
        if section.is_ungrouped_drop_target {
            section_width = section_width.saturating_add(DROP_TARGET_WIDTH);
        }
        if section_width > 0 {
            if rendered_sections > 0 {
                track_width = track_width.saturating_add(SECTION_GAP);
            }
            track_width = track_width.saturating_add(section_width);
            rendered_sections += 1;
        }
    }
    track_width as f32
}

#[cfg(test)]
#[path = "../../tests/unit/workspace_tabs.rs"]
mod tests;

#[cfg(test)]
#[path = "../../tests/unit/workspace_tabs_drag.rs"]
mod drag_tests;
