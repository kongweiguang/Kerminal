//! 多级终端分屏投影与 GPUI Kit 原生比例拖拽组件。
//!
//! @author kongweiguang

use std::{
    cell::RefCell,
    collections::{BTreeSet, HashMap},
    rc::Rc,
};

use gpui_kit::base::ElementExt as _;
use gpui_kit::{
    Anchor, AnyElement, AppContext as _, Bounds, ClickEvent, Context, Entity, EventEmitter,
    FocusHandle, Hsla, InteractiveElement as _, IntoElement, MouseButton, Pixels, Render,
    SharedString, StatefulInteractiveElement as _, StyleRefinement, Window,
    assets::IconName,
    component::resizable::{ResizableState, h_resizable, resizable_panel, v_resizable},
    component::{
        Disableable as _,
        button::{Button, ButtonCustomVariant, ButtonVariants as _},
        checkbox::Checkbox,
        menu::{ContextMenuExt as _, DropdownMenu as _, PopupMenuItem},
        spinner::Spinner,
        tooltip::Tooltip,
    },
    div,
    prelude::*,
    px,
};
use kerminal_application::sessions::{UiSessionBinding, logging::SessionLogFormat};
use kerminal_domain::{
    identity::{PaneId, TabId},
    sessions::TerminalSize,
    workspace::{SplitDirection, SplitLayoutSizes, TerminalLayoutNode},
};

use crate::{
    features::{
        host_picker::{HostPickerPopoverConfig, HostPickerPopoverProjection, host_picker_popover},
        workspace_broadcast::PaneBroadcastProjection,
    },
    keybindings::KeybindingAction,
    theme::ThemeTokens,
};

/// 分屏叶子由 Root 注入真实终端画布；此组件不创建或销毁任何会话。
pub(crate) type PaneRenderer = dyn for<'a> Fn(
        &PaneId,
        Option<SplitCandidateProbeContext>,
        &mut Window,
        &mut Context<'a, WorkspacePanes>,
    ) -> gpui_kit::AnyElement
    + 'static;

/// Pane 标题与会话操作目标由 Root 统一投影，不在组件中猜测终端来源。
pub(crate) type PaneTitleRenderer = dyn Fn(&PaneId) -> PaneHeaderProjection + 'static;

/// 标题栏录制按钮的只读投影；活动态、忙碌态与格式均来自 Root 持有的真实日志服务状态。
///
/// @author kongweiguang
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) struct PaneRecordingProjection {
    pub(crate) available: bool,
    pub(crate) active: bool,
    pub(crate) pending: bool,
    pub(crate) format: Option<SessionLogFormat>,
}

/// 标题栏仅展示稳定标题和来自 Root 的精确会话操作，不自行推导会话身份。
///
/// @author kongweiguang
#[derive(Clone)]
pub(crate) struct PaneHeaderProjection {
    pub(crate) title: SharedString,
    pub(crate) split_enabled: bool,
    pub(crate) session_action: Option<PaneSessionActionProjection>,
    pub(crate) host_picker: Option<HostPickerPopoverProjection>,
    pub(crate) broadcast: PaneBroadcastProjection,
    pub(crate) recording: PaneRecordingProjection,
    /// 会话已断开时标题栏显示固定状态标记；正文不插入状态条，连接后自动消失。
    pub(crate) session_disconnected: bool,
    /// 候选分屏已进入失败态；标题徽标必须如实提示，不能继续宣称正在准备。
    pub(crate) candidate_failed: bool,
}

/// 标题栏会话操作来自当前服务观察；同一槽位切换重新连接或取消重新连接。
///
/// 断开状态不再占用一整行，避免终端正文被状态条挤压；无可用操作时仍保留
/// 按钮槽位，使工具栏在会话生命周期切换时不发生横向跳动。
///
/// @author kongweiguang
#[derive(Clone)]
pub(crate) struct PaneSessionActionProjection {
    pub(crate) binding: UiSessionBinding,
    pub(crate) kind: PaneSessionActionKind,
    pub(crate) enabled: bool,
    /// 仅用于区分“忙碌中”与“稳定可用”，不承载会话身份。
    pub(crate) busy: bool,
    /// 取消重连必须回传发起时的 attempt，避免迟到点击取消新尝试。
    pub(crate) attempt_id: Option<u64>,
    /// 后台自动重连是否活跃（含退避等待与建连阶段）。
    pub(crate) auto_reconnecting: bool,
    /// 自动重连当前尝试序号（从 1 开始；未开始为 0）。
    pub(crate) attempt: u8,
    /// 自动重连最大尝试次数。
    pub(crate) max_attempts: u8,
    /// 最近一次断线或重连失败的脱敏原因，用于悬停说明。
    pub(crate) last_error: Option<String>,
}

/// 标题栏唯一会话操作槽位的动作种类；运行和断开状态都表达“重新连接”。
///
/// @author kongweiguang
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum PaneSessionActionKind {
    Reconnect,
    CancelReconnect,
}

/// Root 对未提交 CreatePane 的只读身份投影；candidate 只改变画面，不取得 session owner。
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct SplitCandidatePreview {
    pub(crate) operation_id: String,
    pub(crate) tab_id: TabId,
    pub(crate) source_pane_id: PaneId,
    pub(crate) pane_id: PaneId,
}

/// Canvas 发回 Root 的精确同代测量回执；Root 仍需重验 controller 与运行态 owner。
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct SplitCandidateMeasurement {
    pub(crate) preview: SplitCandidatePreview,
    pub(crate) layout_generation: u64,
    pub(crate) size: TerminalSize,
}

/// Candidate Canvas 用从根到目标 split 的同帧几何路径确认可启动网格。
#[derive(Clone)]
pub(crate) struct SplitCandidateProbeContext {
    pub(crate) preview: SplitCandidatePreview,
    pub(crate) layout_generation: u64,
    pub(crate) ancestors: Vec<SplitResizerAncestorProbe>,
}

/// 每层 split 都携带 resizer 状态和全部直系 slot，供 Canvas defer 后统一核验同一帧。
#[derive(Clone)]
pub(crate) struct SplitResizerAncestorProbe {
    pub(crate) split_id: String,
    pub(crate) direction: SplitDirection,
    pub(crate) child_index: usize,
    pub(crate) state: Entity<ResizableState>,
    pub(crate) group_bounds: Rc<RefCell<Option<Bounds<Pixels>>>>,
    pub(crate) child_bounds: Rc<RefCell<Vec<Option<Bounds<Pixels>>>>>,
}

type PaneBoundsCache = Rc<RefCell<HashMap<PaneId, (u64, Bounds<Pixels>)>>>;

/// 仅保留 candidate 分支各层 split 的同帧几何快照；不持有布局或终端资源。
struct CandidateMeasureFrame {
    group_bounds: Rc<RefCell<Option<Bounds<Pixels>>>>,
    child_bounds: Rc<RefCell<Vec<Option<Bounds<Pixels>>>>>,
}

/// 纯用户交互意图由 Root 校验后交给 WorkspaceService 处理。
#[derive(Clone, Debug, PartialEq)]
pub enum WorkspacePaneEvent {
    Activate(PaneId),
    Split {
        pane_id: PaneId,
        direction: SplitDirection,
        before: bool,
    },
    ChooseSplitTarget {
        pane_id: PaneId,
        direction: SplitDirection,
        before: bool,
    },
    CancelSplitTarget {
        pane_id: PaneId,
        direction: SplitDirection,
        before: bool,
        request_generation: u64,
    },
    /// 目标选择由 Root 的当前 Tab 运行态维护，不写入持久分屏布局。
    ToggleBroadcastTarget {
        pane_id: PaneId,
    },
    /// 群发栏关闭后保留同一槽位的重新打开入口，避免窄分屏增加一组工具按钮。
    ShowBroadcast {
        pane_id: PaneId,
    },
    Close(PaneId),
    /// 只由关闭按钮自己的原生键盘 click 生成；瞬时焦点来源由 Root 核对后归一为 Close，不进入资源或持久模型。
    CloseFromKeyboard {
        pane_id: PaneId,
        close_focus: FocusHandle,
    },
    Swap {
        first: PaneId,
        second: PaneId,
    },
    Resize {
        split_id: String,
        sizes: SplitLayoutSizes,
    },
}

/// 顶栏会话动作冻结渲染时的 session 身份与 attempt，避免迟到点击作用于同 PaneId 的新会话。
///
/// @author kongweiguang
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct WorkspacePaneSessionActionEvent {
    pub(crate) pane_id: PaneId,
    pub(crate) binding: UiSessionBinding,
    pub(crate) kind: PaneSessionActionKind,
    pub(crate) attempt_id: Option<u64>,
}

/// 页头“更多终端操作”菜单的强类型动作；既复用统一快捷键分发，也承载导出和录制入口，不污染持久快捷键表。
///
/// @author kongweiguang
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum PaneMoreAction {
    Keybinding(KeybindingAction),
    Reconnect,
    ExportOutput,
    OpenRecordings,
}

/// 页头“更多终端操作”下拉菜单发出的类型化动作意图；固定触发时的 pane 身份，
/// 经 `WorkspaceRender` 直达 Root 统一分发，不侵入持久化布局 reducer。
///
/// @author kongweiguang
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct WorkspacePaneTerminalActionEvent {
    pub(crate) pane_id: PaneId,
    pub(crate) action: PaneMoreAction,
}

/// 页头录制按钮支持左键一键启停与右键选格式/管理记录，所有动作都绑定当前 pane 身份。
///
/// @author kongweiguang
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum PaneRecordingAction {
    ToggleDefault,
    Start(SessionLogFormat),
    Stop,
    OpenRecordings,
    OpenDirectory,
}

/// 页头录制按钮发出的类型化事件；由 Root 验证同代 session 绑定后调用日志与目录服务。
///
/// @author kongweiguang
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct WorkspacePaneRecordingEvent {
    pub(crate) pane_id: PaneId,
    pub(crate) action: PaneRecordingAction,
}

/// 多级布局组件只保留 Root 发布的结构、焦点投影与 terminal canvas renderer。
pub struct WorkspacePanes {
    layout: TerminalLayoutNode,
    layout_generation: u64,
    active_pane: PaneId,
    /// 放大只属于当前标签的运行态，绝不改变布局树或其它 pane 的会话。
    zoomed_pane: Option<PaneId>,
    resizable_states: HashMap<String, Entity<ResizableState>>,
    candidate_preview: Option<SplitCandidatePreview>,
    candidate_split_id: Option<String>,
    candidate_seed_extent: Option<Pixels>,
    /// 只在候选尚未测量完成时抑制分隔线拖拽；它不再屏蔽标题栏或取消入口，避免卡住后无法收尾。
    candidate_interaction_locked: bool,
    pane_bounds: PaneBoundsCache,
    pane_renderer: Box<PaneRenderer>,
    pane_title_renderer: Box<PaneTitleRenderer>,
}

impl EventEmitter<WorkspacePaneEvent> for WorkspacePanes {}
impl EventEmitter<WorkspacePaneSessionActionEvent> for WorkspacePanes {}
impl EventEmitter<WorkspacePaneTerminalActionEvent> for WorkspacePanes {}
impl EventEmitter<WorkspacePaneRecordingEvent> for WorkspacePanes {}

/// 分屏叶子表面样式集中解析，避免激活态在透明或壁纸窗口下重新铺出整块面板蒙版。
///
/// 所有分屏共用工作区材质，焦点只通过一圈低透明度强调色外框表达；
/// 外框在 render_pane 中固定为 1px，切换激活 pane 时终端网格与分屏比例不重排；
/// 拖拽落点反馈仍沿用既有的 2px 强调边框，不并入常态表面。
///
/// @author kongweiguang
/// 分屏描边样式由主色板投影；底色交由页头和终端正文各自绘制，避免透明窗口下重复累加。
///
/// @author kongweiguang
#[derive(Clone, Copy)]
struct PaneSurfaceStyle {
    border: Hsla,
}

impl PaneSurfaceStyle {
    /// 激活态只改变描边颜色而不是底色，避免 selected 实色在浅色板上过重、深色板上发灰。
    ///
    /// @author kongweiguang
    fn resolve(theme: ThemeTokens, active: bool) -> Self {
        Self {
            border: if active {
                theme.accent.opacity(0.55)
            } else {
                theme.border
            },
        }
    }
}

impl WorkspacePanes {
    /// 注入已校验布局、真实标题和画布 renderer；持久结构仍由 WorkspaceService 管理。
    ///
    /// @author kongweiguang
    pub(crate) fn new(
        layout: TerminalLayoutNode,
        active_pane: PaneId,
        pane_renderer: impl for<'a> Fn(
            &PaneId,
            Option<SplitCandidateProbeContext>,
            &mut Window,
            &mut Context<'a, WorkspacePanes>,
        ) -> gpui_kit::AnyElement
        + 'static,
        pane_title_renderer: impl Fn(&PaneId) -> PaneHeaderProjection + 'static,
    ) -> Self {
        Self {
            layout,
            layout_generation: 0,
            active_pane,
            zoomed_pane: None,
            resizable_states: HashMap::new(),
            candidate_preview: None,
            candidate_split_id: None,
            candidate_seed_extent: None,
            candidate_interaction_locked: false,
            pane_bounds: Rc::new(RefCell::new(HashMap::new())),
            pane_renderer: Box::new(pane_renderer),
            pane_title_renderer: Box::new(pane_title_renderer),
        }
    }

    /// 切换 committed 或 view-only candidate 投影；锁只抑制 pending 期分隔线拖拽，不参与 candidate 身份判断。
    ///
    /// source_bounds 必须来自切换前同一 layout generation 的实际 pane prepaint。
    ///
    /// @author kongweiguang
    pub(crate) fn set_projection(
        &mut self,
        layout: TerminalLayoutNode,
        active_pane: PaneId,
        preview: Option<SplitCandidatePreview>,
        source_bounds: Option<(u64, Bounds<Pixels>)>,
        candidate_interaction_locked: bool,
        cx: &mut Context<Self>,
    ) {
        let previous_generation = self.layout_generation;
        let structure_changed = !same_layout_structure(&self.layout, &layout);
        if structure_changed {
            // ResizableState 由 GPUI 按 element ID 缓存；拓扑变更时换 key，防止复用其他 Tab 的拖拽状态。
            self.layout_generation = self.layout_generation.wrapping_add(1);
            self.resizable_states.clear();
            self.pane_bounds.borrow_mut().clear();
        }
        self.layout = layout;
        self.active_pane = active_pane;
        self.zoomed_pane = zoom_for_projection(
            self.zoomed_pane.as_ref(),
            &self.layout,
            &self.active_pane,
            preview.is_some(),
        );
        self.candidate_interaction_locked = candidate_interaction_locked;

        if self.candidate_preview != preview {
            self.candidate_preview = preview.clone();
            self.candidate_split_id = preview.as_ref().and_then(|preview| {
                find_candidate_split_id(&self.layout, &preview.source_pane_id, &preview.pane_id)
            });
            self.candidate_seed_extent = preview.as_ref().and_then(|preview| {
                source_bounds
                    .filter(|(generation, _)| *generation == previous_generation)
                    .and_then(|(_, bounds)| {
                        candidate_split_direction(&self.layout, preview)
                            .map(|direction| axis_extent(bounds, direction))
                    })
            });
        } else if self.candidate_seed_extent.is_none() && preview.is_some() && !structure_changed {
            // A same-operation refresh may supply a prepaint measured before the preview began.
            self.candidate_seed_extent = preview.as_ref().and_then(|preview| {
                source_bounds
                    .filter(|(generation, _)| *generation == previous_generation)
                    .and_then(|(_, bounds)| {
                        candidate_split_direction(&self.layout, preview)
                            .map(|direction| axis_extent(bounds, direction))
                    })
            });
        }
        cx.notify();
    }

    /// 光标、临时字号或键盘覆盖层改变时只重绘 pane 内容，不重建布局或会话。
    ///
    /// @author kongweiguang
    pub(crate) fn invalidate_pane_contents(&mut self, cx: &mut Context<Self>) {
        cx.notify();
    }

    /// 只改变视图投影；候选分屏尚未提交时不能隐藏其测量与取消入口。
    ///
    /// @author kongweiguang
    pub(crate) fn toggle_pane_zoom(&mut self, pane_id: &PaneId, cx: &mut Context<Self>) -> bool {
        if self.candidate_preview.is_some()
            || self.candidate_interaction_locked
            || self.layout.pane_ids().len() <= 1
            || !self.layout.contains_pane(pane_id)
        {
            return false;
        }
        self.zoomed_pane = if self.zoomed_pane.as_ref() == Some(pane_id) {
            None
        } else {
            Some(pane_id.clone())
        };
        cx.notify();
        true
    }

    /// 键盘按领域比例提交后重建 Kit 的尺寸缓存，避免控件继续沿用旧拖拽像素。
    ///
    /// @author kongweiguang
    pub(crate) fn reset_resizable_after_keyboard(&mut self, cx: &mut Context<Self>) {
        self.layout_generation = self.layout_generation.wrapping_add(1);
        self.resizable_states.clear();
        self.pane_bounds.borrow_mut().clear();
        cx.notify();
    }

    /// 读取最后一次真实 pane card prepaint，Root 用于把 candidate seed 绑定到来源视口。
    pub(crate) fn measured_pane_bounds(&self, pane_id: &PaneId) -> Option<(u64, Bounds<Pixels>)> {
        self.pane_bounds.borrow().get(pane_id).copied()
    }

    /// 确认预览身份与拓扑代次仍一致，防止 pane ID 重用或迟到测量启动旧布局。
    pub(crate) fn candidate_matches(
        &self,
        preview: &SplitCandidatePreview,
        layout_generation: u64,
    ) -> bool {
        self.layout_generation == layout_generation
            && self.candidate_preview.as_ref() == Some(preview)
            && self.candidate_split_id.is_some()
    }

    /// 递归绘制 split 树并在候选分支逐层累加同帧探针；只测实际祖先路径，避免猜测 Kit 几何。
    /// 相邻分屏各留 2px 合成紧凑分隔带；嵌套布局不叠加外边距，确保与上方工具栏对齐。
    ///
    /// @author kongweiguang
    fn render_node(
        &mut self,
        node: &TerminalLayoutNode,
        pane_count: usize,
        theme: ThemeTokens,
        probe_context: Option<SplitCandidateProbeContext>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> gpui_kit::AnyElement {
        match node {
            TerminalLayoutNode::Pane { pane_id } => self
                .render_pane(pane_id, pane_count, theme, probe_context, window, cx)
                .into_any_element(),
            TerminalLayoutNode::Split {
                id,
                direction,
                children,
                sizes,
            } => {
                let child_ids = children.iter().map(layout_child_id).collect::<Vec<_>>();
                let initial_sizes = normalized_initial_sizes(&child_ids, sizes.as_ref());
                let split_id = id.clone();
                let resizer_key = format!("workspace-split-{}-{id}", self.layout_generation);
                let state = self
                    .resizable_states
                    .entry(resizer_key.clone())
                    .or_insert_with(|| cx.new(|_| ResizableState::default()))
                    .clone();
                let candidate_split = self.candidate_split_id.as_deref() == Some(id.as_str());
                let candidate_child_index = self
                    .candidate_preview
                    .as_ref()
                    .and_then(|preview| candidate_path_child_index(children, &preview.pane_id));
                let candidate_path =
                    candidate_child_index.is_some() && self.candidate_seed_extent.is_some();
                let measure_frame = candidate_path.then(|| CandidateMeasureFrame {
                    group_bounds: Rc::new(RefCell::new(None)),
                    child_bounds: Rc::new(RefCell::new(vec![None; children.len()])),
                });
                let seed_sizes = if candidate_split {
                    self.candidate_seed_extent
                        .map(|extent| initial_panel_sizes(extent, &initial_sizes))
                } else {
                    None
                };
                let resize_ids = child_ids.clone();
                let workspace = cx.weak_entity();
                let on_resize = move |state: &Entity<ResizableState>,
                                      _: &mut Window,
                                      app: &mut gpui_kit::App| {
                    let pixels = state.read(app).sizes().clone();
                    if let Some(sizes) = normalize_child_sizes(&resize_ids, &pixels) {
                        let event = WorkspacePaneEvent::Resize {
                            split_id: split_id.clone(),
                            sizes,
                        };
                        let _ = workspace.update(app, |_, cx| cx.emit(event));
                    }
                };
                let mut group = match direction {
                    SplitDirection::Horizontal => h_resizable(resizer_key),
                    SplitDirection::Vertical => v_resizable(resizer_key),
                }
                .with_state(&state);
                // Candidate resize 只允许临时改 Kit 视图；不能把 view-only preview 写回已提交布局。
                if !candidate_split
                    && self.candidate_preview.is_none()
                    && !self.candidate_interaction_locked
                {
                    group = group.on_resize(on_resize);
                }

                for (index, child) in children.iter().enumerate() {
                    let child_probe = match (
                        self.candidate_preview.as_ref(),
                        candidate_child_index,
                        measure_frame.as_ref(),
                    ) {
                        (Some(preview), Some(candidate_index), Some(frame))
                            if candidate_index == index =>
                        {
                            let mut ancestors = probe_context
                                .as_ref()
                                .filter(|probe| {
                                    &probe.preview == preview
                                        && probe.layout_generation == self.layout_generation
                                })
                                .map(|probe| probe.ancestors.clone())
                                .unwrap_or_default();
                            ancestors.push(SplitResizerAncestorProbe {
                                split_id: id.clone(),
                                direction: *direction,
                                child_index: index,
                                state: state.clone(),
                                group_bounds: frame.group_bounds.clone(),
                                child_bounds: frame.child_bounds.clone(),
                            });
                            Some(SplitCandidateProbeContext {
                                preview: preview.clone(),
                                layout_generation: self.layout_generation,
                                ancestors,
                            })
                        }
                        _ => None,
                    };
                    let child_view =
                        self.render_node(child, pane_count, theme, child_probe, window, cx);
                    let initial_size = seed_sizes
                        .as_ref()
                        .and_then(|sizes| sizes.get(index).copied())
                        .unwrap_or_else(|| {
                            let ratio = initial_sizes.get(index).copied().unwrap_or(1.0);
                            // Candidate topology must never inherit the Kit's 1000px placeholder basis.
                            px(if candidate_split {
                                100.0
                            } else {
                                (ratio * 1_000.0).max(120.0) as f32
                            })
                        });
                    let before = if index == 0 { 0. } else { 2. };
                    let after = if index + 1 == children.len() { 0. } else { 2. };
                    // 分屏之间 4px 间隔改用与终端卡片互不重叠的单层工作区边带填充，
                    // 避免透明窗口下露出无底色的空洞竖条/横条，同时保持 `measure_frame` 外框与子区域几何完全一致。
                    let mut panel_slot = match direction {
                        SplitDirection::Horizontal => div()
                            .size_full()
                            .flex()
                            .flex_row()
                            .when(before > 0., |slot| {
                                slot.child(
                                    div()
                                        .w(px(before))
                                        .h_full()
                                        .flex_shrink_0()
                                        .bg(theme.materials.workspace),
                                )
                            })
                            .child(
                                div()
                                    .flex_1()
                                    .min_w(px(0.))
                                    .h_full()
                                    .flex()
                                    .flex_col()
                                    .child(child_view),
                            )
                            .when(after > 0., |slot| {
                                slot.child(
                                    div()
                                        .w(px(after))
                                        .h_full()
                                        .flex_shrink_0()
                                        .bg(theme.materials.workspace),
                                )
                            }),
                        SplitDirection::Vertical => div()
                            .size_full()
                            .flex()
                            .flex_col()
                            .when(before > 0., |slot| {
                                slot.child(
                                    div()
                                        .h(px(before))
                                        .w_full()
                                        .flex_shrink_0()
                                        .bg(theme.materials.workspace),
                                )
                            })
                            .child(
                                div()
                                    .flex_1()
                                    .min_h(px(0.))
                                    .w_full()
                                    .flex()
                                    .flex_col()
                                    .child(child_view),
                            )
                            .when(after > 0., |slot| {
                                slot.child(
                                    div()
                                        .h(px(after))
                                        .w_full()
                                        .flex_shrink_0()
                                        .bg(theme.materials.workspace),
                                )
                            }),
                    };
                    if let Some(frame) = measure_frame.as_ref() {
                        let bounds = frame.child_bounds.clone();
                        panel_slot = panel_slot.on_prepaint(move |slot, _, _| {
                            if let Some(measured) = bounds.borrow_mut().get_mut(index) {
                                *measured = Some(slot);
                            }
                        });
                    }
                    group = group.child(resizable_panel().size(initial_size).child(panel_slot));
                }
                let element = group.into_any_element();
                if let Some(frame) = measure_frame {
                    let bounds = frame.group_bounds;
                    div()
                        .size_full()
                        .on_prepaint(move |group, _, _| {
                            *bounds.borrow_mut() = Some(group);
                        })
                        .child(element)
                        .into_any_element()
                } else {
                    element
                }
            }
        }
    }

    /// 每个叶子提供圆角终端卡片；标题只占剩余宽度并截断，避免窄分屏把控制区和正文挤变形。
    /// 关闭与目标勾选不冒泡激活 pane；群发勾选与重新打开入口共用固定槽位，保持窄分屏控制区可达。
    /// 键盘关闭只从按钮原生回调带回真实焦点来源，供 Root 在 ACK 后做受限交接。
    /// 重连和目录换代只禁用固定分屏槽位，不插入占位文字或改变终端几何。
    /// 候选创建期间同样保留整套标题按钮：只有分屏按钮临时禁用，启动状态用固定徽标表达，
    /// 这样工具栏不横跳，且关闭/取消分屏的入口始终可达，不会出现测量卡住后无法收尾的情况。
    ///
    /// @author kongweiguang
    fn render_pane(
        &self,
        pane_id: &PaneId,
        pane_count: usize,
        theme: ThemeTokens,
        probe_context: Option<SplitCandidateProbeContext>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let candidate_pane = self
            .candidate_preview
            .as_ref()
            .is_some_and(|preview| preview.pane_id == *pane_id);
        let preview_locked = self.candidate_preview.is_some();
        let pane_for_click = pane_id.clone();
        let pane_for_drag = pane_id.clone();
        let pane_for_swap = pane_id.clone();
        let pane_for_close = pane_id.clone();
        let header_projection = (self.pane_title_renderer)(pane_id);
        let title = header_projection.title;
        let tooltip_title = title.clone();
        let active = *pane_id == self.active_pane;
        let surface = PaneSurfaceStyle::resolve(theme, active);

        // 候选创建期间分屏入口只禁用、不消失：保持槽位不变可避免窄分屏横向跳动，
        // 同时关闭按钮继续可用，用户在测量或连接迟迟不收敛时始终能取消这次分屏。
        let split_enabled = header_projection.split_enabled && !preview_locked;
        let split_disabled_reason = if preview_locked {
            crate::locale::text(
                "分屏正在准备，请稍后再试",
                "A split is being prepared; retry shortly",
            )
        } else {
            crate::locale::text(
                "终端目录同步中，请稍后分屏",
                "Terminal directory syncing; split shortly",
            )
        };

        let mut header =
            div()
                .id(format!("workspace-pane-header-{}", pane_id.as_str()))
                .h(px(32.))
                .w_full()
                .min_w(px(0.))
                .px_2()
                .flex()
                .items_center()
                .gap(px(2.))
                .bg(theme.materials.terminal_header)
                .text_color(if active {
                    theme.foreground
                } else {
                    theme.muted
                })
                .text_size(px(12.))
                // 群发勾选属于已有会话的目标选择；候选 pane 尚无会话，只让其它 pane 的槽位保持不动。
                .children((pane_count >= 2 && !candidate_pane).then(|| {
                    pane_broadcast_control(pane_id.clone(), header_projection.broadcast, cx)
                }))
                .child(
                    div()
                        .id(format!("workspace-pane-title-{}", pane_id.as_str()))
                        .flex_1()
                        .min_w(px(0.))
                        .overflow_hidden()
                        .whitespace_nowrap()
                        .text_ellipsis()
                        .tooltip(move |window, cx| {
                            Tooltip::new(tooltip_title.clone()).build(window, cx)
                        })
                        .child(title.clone()),
                );

        let reconnecting = header_projection
            .session_action
            .as_ref()
            .is_some_and(|action| action.busy);
        if header_projection.session_disconnected || reconnecting {
            header = header.child(pane_connection_badge(
                pane_id,
                reconnecting,
                header_projection.session_action.as_ref(),
                theme,
            ));
        }

        if candidate_pane {
            // 用固定宽度的短徽标代替整句占位，避免提示语挤走右侧操作按钮。
            // 失败态继续显示“准备中”会误导用户等待，因此按真实运行阶段切换文案与颜色。
            let (badge_label, badge_color) = if header_projection.candidate_failed {
                (
                    crate::locale::text("启动失败", "Start failed"),
                    theme.warning,
                )
            } else {
                (crate::locale::text("准备中…", "Preparing…"), theme.muted)
            };
            header = header.child(
                div()
                    .id(format!("workspace-pane-prepare-{}", pane_id.as_str()))
                    .debug_selector(|| "rr-workspace-pane-prepare".into())
                    .flex_none()
                    .px(px(4.))
                    .text_size(px(11.))
                    .text_color(badge_color)
                    .child(badge_label),
            );
        }

        let reconnect_enabled = header_projection
            .session_action
            .as_ref()
            .is_some_and(|action| {
                action.enabled && action.kind == PaneSessionActionKind::Reconnect
            });
        let recording = header_projection.recording;

        header = header
            .child(pane_session_action_button(
                pane_id.clone(),
                header_projection.session_action,
                header_projection.session_disconnected,
                cx,
            ))
            .child(split_button(
                SplitButtonSpec {
                    id: format!("pane-split-horizontal-after-{}", pane_id.as_str()),
                    icon: split_button_icon(SplitDirection::Horizontal),
                    label: crate::locale::text("在右侧分屏", "Split right"),
                    tooltip: crate::locale::text(
                        "向右分屏；右键选择要加入的主机",
                        "Split right with a host selected by right-click",
                    ),
                    pane_id: pane_id.clone(),
                    enabled: split_enabled,
                    disabled_reason: split_disabled_reason.clone(),
                    primary: SplitDirectionIntent {
                        direction: SplitDirection::Horizontal,
                        before: false,
                    },
                },
                header_projection.host_picker.clone(),
                cx,
            ))
            .child(split_button(
                SplitButtonSpec {
                    id: format!("pane-split-vertical-after-{}", pane_id.as_str()),
                    icon: split_button_icon(SplitDirection::Vertical),
                    label: crate::locale::text("在下方分屏", "Split below"),
                    tooltip: crate::locale::text(
                        "向下分屏；右键选择要加入的主机",
                        "Split below with a host selected by right-click",
                    ),
                    pane_id: pane_id.clone(),
                    enabled: split_enabled,
                    disabled_reason: split_disabled_reason,
                    primary: SplitDirectionIntent {
                        direction: SplitDirection::Vertical,
                        before: false,
                    },
                },
                header_projection.host_picker,
                cx,
            ));

        if !candidate_pane {
            if recording.available {
                header = header.child(pane_recording_button(pane_id.clone(), recording, theme, cx));
            }
            let zoomed = self.zoomed_pane.as_ref() == Some(pane_id);
            header = header.child(pane_more_actions_button(
                pane_id.clone(),
                PaneMoreMenuState {
                    pane_count,
                    zoomed,
                    preview_locked,
                    reconnect_enabled,
                    recording_available: recording.available,
                },
                theme,
                cx,
            ));
        }

        if self.zoomed_pane.as_ref() == Some(pane_id) {
            let pane_for_restore = pane_id.clone();
            let label = crate::locale::text("还原分屏", "Restore panes");
            header = header.child(
                Button::new(format!("pane-restore-{}", pane_id.as_str()))
                    .compact()
                    .ghost()
                    .icon(IconName::Minimize)
                    .w(px(22.))
                    .h(px(22.))
                    .flex_none()
                    .accessibility_label(label.clone())
                    .tooltip(label)
                    .on_click(cx.listener(move |panes, _, _, cx| {
                        cx.stop_propagation();
                        panes.zoomed_pane = None;
                        cx.emit(WorkspacePaneEvent::Activate(pane_for_restore.clone()));
                        cx.notify();
                    })),
            );
        }

        // 候选 pane 的关闭就是撤销这次未提交的分屏；Root 会先取消创建再回收占位。
        let close_label = if candidate_pane {
            crate::locale::text("取消分屏", "Cancel split")
        } else if pane_count > 1 {
            crate::locale::text("关闭分屏", "Close pane")
        } else {
            crate::locale::text("关闭终端标签", "Close terminal tab")
        };
        header = header.child(
            Button::new(format!("pane-close-{}", pane_id.as_str()))
                .compact()
                .ghost()
                .icon(IconName::Close)
                .w(px(22.))
                .h(px(22.))
                // 窄分屏先压缩标题而不是按钮，保证关闭/取消入口始终留在标题栏内。
                .flex_none()
                .accessibility_label(close_label.clone())
                .tooltip(close_label)
                .tab_stop(true)
                .on_click(cx.listener(move |_, event: &ClickEvent, window, cx| {
                    cx.stop_propagation();
                    if event.is_keyboard() {
                        // GPUI 已核对按钮的按下/释放焦点代次；只在这个关闭回调读取来源，不接受 Root 对任意按钮的猜测。
                        if let Some(close_focus) = window.focused(cx) {
                            cx.emit(WorkspacePaneEvent::CloseFromKeyboard {
                                pane_id: pane_for_close.clone(),
                                close_focus,
                            });
                        }
                    } else {
                        cx.emit(WorkspacePaneEvent::Close(pane_for_close.clone()));
                    }
                })),
        );

        let renderer = (self.pane_renderer)(pane_id, probe_context, window, cx);
        let preview_title = title;

        let pane_bounds = self.pane_bounds.clone();
        let measured_pane_id = pane_id.clone();
        let pane_generation = self.layout_generation;
        let mut pane = div()
            .id(format!("workspace-pane-{}", pane_id.as_str()))
            .flex_1()
            .min_w(px(0.))
            .min_h(px(0.))
            .flex()
            .flex_col()
            .overflow_hidden()
            .rounded(theme.radius_panel)
            .border_1()
            .border_color(surface.border)
            .child(header)
            .child(
                div()
                    .id(format!("workspace-pane-content-{}", pane_id.as_str()))
                    .flex_1()
                    .min_h(px(0.))
                    .child(renderer),
            )
            .on_prepaint(move |bounds, _, _| {
                pane_bounds
                    .borrow_mut()
                    .insert(measured_pane_id.clone(), (pane_generation, bounds));
            });

        if !preview_locked {
            pane = pane
                .on_click(cx.listener(move |_, _: &ClickEvent, _, cx| {
                    cx.emit(WorkspacePaneEvent::Activate(pane_for_click.clone()));
                }))
                .on_drag(pane_for_drag, move |_, _, _, cx| {
                    cx.new(|_| PaneDragPreview {
                        title: preview_title.clone(),
                    })
                })
                .drag_over::<PaneId>(move |style, _, _, _| {
                    style.border_2().border_color(theme.accent)
                })
                .on_drop(cx.listener(move |_, dragged: &PaneId, _, cx| {
                    if dragged != &pane_for_swap {
                        cx.emit(WorkspacePaneEvent::Swap {
                            first: dragged.clone(),
                            second: pane_for_swap.clone(),
                        });
                    }
                }));
        }
        pane
    }
}

/// 页头“更多终端操作”菜单项描述，用于渲染与单元测试共享同一份分组定义。
///
/// @author kongweiguang
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct PaneMoreMenuEntry {
    action: PaneMoreAction,
    zh_label: &'static str,
    en_label: &'static str,
    enabled: bool,
}

/// 按“会话与查找 / 分屏与视图 / 保存与清理”三组生成精简且全闭环的分屏页头菜单项；
/// 单分屏或候选测量期仅禁用多分屏项而不增减菜单条目，保持菜单肌肉记忆稳定。
///
/// @author kongweiguang
fn pane_more_menu_groups(
    pane_count: usize,
    zoomed: bool,
    preview_locked: bool,
    reconnect_enabled: bool,
    recording_available: bool,
) -> [Vec<PaneMoreMenuEntry>; 3] {
    let (zoom_zh, zoom_en) = if zoomed {
        ("还原分屏", "Restore panes")
    } else {
        ("放大分屏", "Zoom pane")
    };
    let multi_pane_enabled = pane_count > 1 && !preview_locked;
    [
        vec![
            PaneMoreMenuEntry {
                action: PaneMoreAction::Keybinding(KeybindingAction::TerminalSearch),
                zh_label: "搜索终端",
                en_label: "Search terminal",
                enabled: true,
            },
            PaneMoreMenuEntry {
                action: PaneMoreAction::Keybinding(KeybindingAction::TerminalDuplicateTab),
                zh_label: "复制当前会话",
                en_label: "Duplicate session",
                enabled: true,
            },
            PaneMoreMenuEntry {
                action: PaneMoreAction::Reconnect,
                zh_label: "重新连接",
                en_label: "Reconnect",
                enabled: reconnect_enabled && !preview_locked,
            },
        ],
        vec![
            PaneMoreMenuEntry {
                action: PaneMoreAction::Keybinding(KeybindingAction::TerminalToggleBroadcast),
                zh_label: "同步输入",
                en_label: "Broadcast input",
                enabled: multi_pane_enabled,
            },
            PaneMoreMenuEntry {
                action: PaneMoreAction::Keybinding(KeybindingAction::TerminalTogglePaneZoom),
                zh_label: zoom_zh,
                en_label: zoom_en,
                enabled: multi_pane_enabled,
            },
            PaneMoreMenuEntry {
                action: PaneMoreAction::Keybinding(KeybindingAction::TerminalZoomReset),
                zh_label: "还原字号",
                en_label: "Reset font size",
                enabled: true,
            },
        ],
        vec![
            PaneMoreMenuEntry {
                action: PaneMoreAction::ExportOutput,
                zh_label: "导出终端输出",
                en_label: "Export terminal output",
                enabled: recording_available,
            },
            PaneMoreMenuEntry {
                action: PaneMoreAction::OpenRecordings,
                zh_label: "查看录制记录",
                en_label: "View recordings",
                enabled: recording_available,
            },
            PaneMoreMenuEntry {
                action: PaneMoreAction::Keybinding(KeybindingAction::TerminalClearScrollback),
                zh_label: "清空终端与历史",
                en_label: "Clear terminal and scrollback",
                enabled: true,
            },
        ],
    ]
}

/// 分屏页头右侧的独立录制控制位：未录制时为安静 22×22 图标按钮，左键一键开始 `.log` 录制；
/// 录制中切换为醒目红点胶囊，左键一键停止；右键始终提供格式选择、录制记录与目录入口。
///
/// @author kongweiguang
fn pane_recording_button(
    pane_id: PaneId,
    recording: PaneRecordingProjection,
    theme: ThemeTokens,
    cx: &mut Context<WorkspacePanes>,
) -> impl IntoElement {
    let panes_weak = cx.weak_entity();
    let click_pane_id = pane_id.clone();
    let menu_pane_id = pane_id.clone();
    let active_format_ext = match recording.format {
        Some(SessionLogFormat::AsciicastV2) => ".cast",
        _ => ".log",
    };
    let tooltip = if recording.pending {
        crate::locale::text("正在切换录制状态…", "Updating recording state…")
    } else if recording.active {
        crate::locale::text(
            format!("正在录制终端 ({active_format_ext}) · 点击停止；右键查看更多"),
            format!(
                "Recording terminal ({active_format_ext}) · click to stop; right-click for more"
            ),
        )
    } else {
        crate::locale::text(
            "开始录制终端 (.log)；右键选择格式或查看记录",
            "Start terminal recording (.log); right-click for format or recordings",
        )
    };
    let accessibility_label = if recording.active {
        crate::locale::text("停止录制终端", "Stop terminal recording")
    } else {
        crate::locale::text("开始录制终端", "Start terminal recording")
    };

    let mut trigger = Button::new(format!("pane-recording-{}", pane_id.as_str()))
        .compact()
        .ghost()
        .h(px(22.))
        .flex_none()
        .accessibility_label(accessibility_label)
        .tooltip(tooltip)
        .tab_stop(true)
        .disabled(recording.pending);

    if recording.pending {
        trigger = trigger.w(px(22.)).icon(Spinner::new());
    } else if recording.active {
        // 录制中胶囊通过 ButtonCustomVariant 声明 hover/active 颜色，避免在 Kit Button
        // 上直接调用 InteractiveElement::hover 占满 GPUI hover 槽，导致渲染期二次设置 panic。
        let recording_variant = ButtonCustomVariant::new(cx)
            .color(theme.error.opacity(0.38))
            .foreground(theme.error)
            .hover_foreground(theme.error)
            .hover(theme.error.opacity(0.22))
            .active(theme.error.opacity(0.28));
        trigger = trigger
            .custom(recording_variant)
            .px(px(6.))
            .rounded_full()
            .bg(theme.error.opacity(0.14))
            .border_1()
            .border_color(theme.error.opacity(0.38))
            .text_color(theme.error)
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(4.))
                    .child(
                        div()
                            .w(px(6.))
                            .h(px(6.))
                            .rounded_full()
                            .flex_shrink_0()
                            .bg(theme.error),
                    )
                    .child(
                        div()
                            .text_size(px(11.))
                            .font_weight(gpui_kit::FontWeight::MEDIUM)
                            .child(crate::locale::text("录制中", "REC")),
                    ),
            );
    } else {
        trigger = trigger.w(px(22.)).icon(IconName::CircleDot);
    }

    if !recording.pending {
        let action = if recording.active {
            PaneRecordingAction::Stop
        } else {
            PaneRecordingAction::ToggleDefault
        };
        trigger = trigger.on_click(cx.listener(move |_, _: &ClickEvent, _, cx| {
            cx.stop_propagation();
            cx.emit(WorkspacePaneRecordingEvent {
                pane_id: click_pane_id.clone(),
                action,
            });
        }));
    }

    let is_active = recording.active;
    let is_pending = recording.pending;
    div()
        .id(format!("pane-recording-slot-{}", pane_id.as_str()))
        .flex_none()
        .on_click(|_, _, cx| cx.stop_propagation())
        .child(trigger)
        .context_menu(move |menu, _, _| {
            let mut menu = crate::ui_popup::context_menu(menu, theme, Some(px(196.)));
            if is_active {
                let panes = panes_weak.clone();
                let pane_id = menu_pane_id.clone();
                let mut stop_item =
                    PopupMenuItem::new(crate::locale::text("停止录制", "Stop recording"))
                        .disabled(is_pending);
                if !is_pending {
                    stop_item = stop_item.on_click(move |_, _, app| {
                        let _ = panes.update(app, |_, cx| {
                            cx.emit(WorkspacePaneRecordingEvent {
                                pane_id: pane_id.clone(),
                                action: PaneRecordingAction::Stop,
                            });
                        });
                    });
                }
                menu = menu.item(stop_item);
            } else {
                let panes_log = panes_weak.clone();
                let pane_log = menu_pane_id.clone();
                let mut log_item = PopupMenuItem::new(crate::locale::text(
                    "录制纯文本 (.log)",
                    "Record plain text (.log)",
                ))
                .disabled(is_pending);
                if !is_pending {
                    log_item = log_item.on_click(move |_, _, app| {
                        let _ = panes_log.update(app, |_, cx| {
                            cx.emit(WorkspacePaneRecordingEvent {
                                pane_id: pane_log.clone(),
                                action: PaneRecordingAction::Start(SessionLogFormat::PlainText),
                            });
                        });
                    });
                }
                let panes_cast = panes_weak.clone();
                let pane_cast = menu_pane_id.clone();
                let mut cast_item = PopupMenuItem::new(crate::locale::text(
                    "录制终端回放 (.cast)",
                    "Record terminal replay (.cast)",
                ))
                .disabled(is_pending);
                if !is_pending {
                    cast_item = cast_item.on_click(move |_, _, app| {
                        let _ = panes_cast.update(app, |_, cx| {
                            cx.emit(WorkspacePaneRecordingEvent {
                                pane_id: pane_cast.clone(),
                                action: PaneRecordingAction::Start(SessionLogFormat::AsciicastV2),
                            });
                        });
                    });
                }
                menu = menu.item(log_item).item(cast_item);
            }
            let panes_history = panes_weak.clone();
            let pane_history = menu_pane_id.clone();
            let panes_dir = panes_weak.clone();
            let pane_dir = menu_pane_id.clone();
            menu.separator()
                .item(
                    PopupMenuItem::new(crate::locale::text("查看录制记录", "View recordings"))
                        .on_click(move |_, _, app| {
                            let _ = panes_history.update(app, |_, cx| {
                                cx.emit(WorkspacePaneRecordingEvent {
                                    pane_id: pane_history.clone(),
                                    action: PaneRecordingAction::OpenRecordings,
                                });
                            });
                        }),
                )
                .item(
                    PopupMenuItem::new(crate::locale::text(
                        "打开录制目录",
                        "Open recordings folder",
                    ))
                    .on_click(move |_, _, app| {
                        let _ = panes_dir.update(app, |_, cx| {
                            cx.emit(WorkspacePaneRecordingEvent {
                                pane_id: pane_dir.clone(),
                                action: PaneRecordingAction::OpenDirectory,
                            });
                        });
                    }),
                )
        })
}

/// 分屏页头“更多终端操作”菜单的状态快照，消除 `pane_more_actions_button` 多参抑制。
///
/// @author kongweiguang
struct PaneMoreMenuState {
    pane_count: usize,
    zoomed: bool,
    preview_locked: bool,
    reconnect_enabled: bool,
    recording_available: bool,
}

/// 分屏页头右侧唯一 22×22 `···` 渐进展开菜单，不新增工具栏行也不挤占标题空间；
/// 点击项发射固定 `PaneId` 的类型化动作事件，由宿主先聚焦确认再复用统一分发入口。
///
/// @author kongweiguang
fn pane_more_actions_button(
    pane_id: PaneId,
    state: PaneMoreMenuState,
    theme: ThemeTokens,
    cx: &mut Context<WorkspacePanes>,
) -> impl IntoElement {
    let label = crate::locale::text("更多终端操作", "More terminal actions");
    let panes_weak = cx.weak_entity();
    let groups = pane_more_menu_groups(
        state.pane_count,
        state.zoomed,
        state.preview_locked,
        state.reconnect_enabled,
        state.recording_available,
    );
    let menu_pane_id = pane_id.clone();
    let trigger = Button::new(format!("pane-more-actions-{}", pane_id.as_str()))
        .compact()
        .ghost()
        .icon(IconName::Ellipsis)
        .w(px(22.))
        .h(px(22.))
        .flex_none()
        .accessibility_label(label.clone())
        .tooltip(label)
        .tab_stop(true)
        .dropdown_menu_with_anchor(Anchor::TopRight, move |menu, _, _| {
            let mut menu = crate::ui_popup::dropdown_menu(menu, theme)
                .min_w(px(204.))
                .max_h(px(420.));
            for (group_index, group) in groups.iter().enumerate() {
                if group_index > 0 {
                    menu = menu.separator();
                }
                for entry in group {
                    let panes_weak = panes_weak.clone();
                    let pane_id = menu_pane_id.clone();
                    let action = entry.action;
                    let enabled = entry.enabled;
                    let mut item =
                        PopupMenuItem::new(crate::locale::text(entry.zh_label, entry.en_label))
                            .disabled(!enabled);
                    if enabled {
                        item = item.on_click(move |_, _, app| {
                            let _ = panes_weak.update(app, |_, cx| {
                                cx.emit(WorkspacePaneTerminalActionEvent {
                                    pane_id: pane_id.clone(),
                                    action,
                                });
                            });
                        });
                    }
                    menu = menu.item(item);
                }
            }
            menu
        })
        .auto_flip();

    // 阻止点击冒泡到外层 pane 卡片，避免展开菜单时误触普通卡片 Activate。
    div()
        .id(format!("pane-more-actions-slot-{}", pane_id.as_str()))
        .flex_none()
        .on_click(|_, _, cx| cx.stop_propagation())
        .child(trigger)
}

/// 勾选和重新打开共用 22px 命中区；回调只提交意图，阻止冒泡以保留“当前目标”的原焦点语义。
///
/// @author kongweiguang
fn pane_broadcast_control(
    pane_id: PaneId,
    projection: PaneBroadcastProjection,
    cx: &mut Context<WorkspacePanes>,
) -> AnyElement {
    if projection.visible {
        Checkbox::new(format!("pane-broadcast-target-{}", pane_id.as_str()))
            .w(px(22.))
            .h(px(22.))
            .flex_none()
            .flex()
            .items_center()
            .justify_center()
            .checked(projection.selected)
            .disabled(!projection.enabled)
            .accessibility_label(crate::locale::text(
                "选择群发目标",
                "Select broadcast target",
            ))
            .tooltip(crate::locale::text(
                "选择群发目标",
                "Select broadcast target",
            ))
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_change(cx.listener(move |_, _, _, cx| {
                cx.stop_propagation();
                cx.emit(WorkspacePaneEvent::ToggleBroadcastTarget {
                    pane_id: pane_id.clone(),
                });
            }))
            .into_any_element()
    } else {
        Button::new(format!("pane-show-broadcast-{}", pane_id.as_str()))
            .compact()
            .ghost()
            .icon(IconName::Send)
            .w(px(22.))
            .h(px(22.))
            .flex_none()
            .accessibility_label(crate::locale::text("显示群发栏", "Show broadcast bar"))
            .tooltip(crate::locale::text("显示群发栏", "Show broadcast bar"))
            .on_click(cx.listener(move |_, _, _, cx| {
                cx.stop_propagation();
                cx.emit(WorkspacePaneEvent::ShowBroadcast {
                    pane_id: pane_id.clone(),
                });
            }))
            .into_any_element()
    }
}

impl Render for WorkspacePanes {
    /// 无效恢复布局展示可见错误；候选期不再覆盖整块透明盾，配色与工作台共享 main 投影。
    ///
    /// @author kongweiguang
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = ThemeTokens::current(window, cx).for_workbench();
        if self.layout.validate().is_err() {
            return div()
                .id("workspace-invalid-layout")
                .w_full()
                .h_full()
                .flex()
                .items_center()
                .justify_center()
                .bg(theme.materials.workspace)
                .text_color(theme.error)
                .child(crate::locale::text(
                    "终端分屏布局无效，请从工作区恢复会话",
                    "The terminal pane layout is invalid. Restore the session from the workspace.",
                ))
                .into_any_element();
        }
        let pane_count = self.layout.pane_ids().len();
        // 候选测量期的输入隔离由分隔线与 pane 交互的按元素禁用来完成；覆盖整块工作区的盾会连
        // 取消分屏和标题栏关闭一起吞掉，正是卡住后无法收尾的原因，因此不再使用。
        if let Some(pane_id) = self.zoomed_pane.clone() {
            return self
                .render_pane(&pane_id, pane_count, theme, None, window, cx)
                .into_any_element();
        }
        self.render_node(&self.layout.clone(), pane_count, theme, None, window, cx)
            .into_any_element()
    }
}

/// 关闭放大 pane、退化为单 pane 或进入候选测量时解除放大；焦点导航跟随真实目标。
///
/// @author kongweiguang
fn zoom_for_projection(
    zoomed: Option<&PaneId>,
    layout: &TerminalLayoutNode,
    focused: &PaneId,
    preview_active: bool,
) -> Option<PaneId> {
    let zoomed = zoomed?;
    if preview_active || layout.pane_ids().len() <= 1 || !layout.contains_pane(zoomed) {
        return None;
    }
    layout.contains_pane(focused).then(|| focused.clone())
}

#[cfg(test)]
#[path = "../../tests/unit/workspace_pane_zoom_wp3b.rs"]
mod zoom_tests;

/// 以相邻 child 的稳定 ID 归一化 UI 实际尺寸，忽略 0、无穷与尚未布局完成的快照。
pub fn normalize_child_sizes(child_ids: &[String], pixels: &[Pixels]) -> Option<SplitLayoutSizes> {
    if child_ids.len() < 2 || child_ids.len() != pixels.len() {
        return None;
    }
    let unique_ids = child_ids.iter().collect::<BTreeSet<_>>();
    if unique_ids.len() != child_ids.len() || child_ids.iter().any(|id| id.is_empty()) {
        return None;
    }
    let raw_sizes = pixels.iter().map(|size| size.to_f64()).collect::<Vec<_>>();
    if raw_sizes
        .iter()
        .any(|size| !size.is_finite() || *size <= 0.0)
    {
        return None;
    }
    let total = raw_sizes.iter().sum::<f64>();
    if !total.is_finite() || total <= 0.0 {
        return None;
    }
    Some(
        child_ids
            .iter()
            .cloned()
            .zip(raw_sizes.into_iter().map(|size| size / total))
            .collect(),
    )
}

/// 从已校验的权重映射建立稳定初始比例，错误或缺失权重回退为均分显示。
fn normalized_initial_sizes(child_ids: &[String], stored: Option<&SplitLayoutSizes>) -> Vec<f64> {
    let values = child_ids
        .iter()
        .map(|id| {
            stored
                .and_then(|sizes| sizes.get(id))
                .copied()
                .unwrap_or(1.0)
        })
        .collect::<Vec<_>>();
    let total = values.iter().sum::<f64>();
    if !total.is_finite()
        || total <= 0.0
        || values
            .iter()
            .any(|value| !value.is_finite() || *value <= 0.0)
    {
        let equal = 1.0 / child_ids.len().max(1) as f64;
        return vec![equal; child_ids.len()];
    }
    values.into_iter().map(|value| value / total).collect()
}

/// 使用既有 workspace v3 键规则关联比例和布局 child，不依赖绘制顺序生成身份。
fn layout_child_id(node: &TerminalLayoutNode) -> String {
    match node {
        TerminalLayoutNode::Pane { pane_id } => pane_id.as_str().to_owned(),
        TerminalLayoutNode::Split { id, .. } => id.clone(),
    }
}

/// 找到包含 candidate pane 的直系 child，保持 Resizable slot 顺序与递归探针路径一致。
///
/// @author kongweiguang
fn candidate_path_child_index(
    children: &[TerminalLayoutNode],
    candidate_pane_id: &PaneId,
) -> Option<usize> {
    children
        .iter()
        .position(|child| child.contains_pane(candidate_pane_id))
}

/// 比较 split 拓扑但忽略 resize 比例，只有 pane/tree 结构变化才重建控件库的缓存状态。
fn same_layout_structure(first: &TerminalLayoutNode, second: &TerminalLayoutNode) -> bool {
    match (first, second) {
        (
            TerminalLayoutNode::Pane { pane_id: first_id },
            TerminalLayoutNode::Pane { pane_id: second_id },
        ) => first_id == second_id,
        (
            TerminalLayoutNode::Split {
                id: first_id,
                direction: first_direction,
                children: first_children,
                ..
            },
            TerminalLayoutNode::Split {
                id: second_id,
                direction: second_direction,
                children: second_children,
                ..
            },
        ) => {
            first_id == second_id
                && first_direction == second_direction
                && first_children.len() == second_children.len()
                && first_children
                    .iter()
                    .zip(second_children)
                    .all(|(first, second)| same_layout_structure(first, second))
        }
        _ => false,
    }
}

/// 找到直接将候选新 pane 与其来源分开的最深 resizable 节点，避免在祖先组上误测。
///
/// @author kongweiguang
fn find_candidate_split_id(
    layout: &TerminalLayoutNode,
    source_pane_id: &PaneId,
    candidate_pane_id: &PaneId,
) -> Option<String> {
    let TerminalLayoutNode::Split { id, children, .. } = layout else {
        return None;
    };
    for child in children {
        if let Some(found) = find_candidate_split_id(child, source_pane_id, candidate_pane_id) {
            return Some(found);
        }
    }
    let source_child = children
        .iter()
        .position(|child| child.contains_pane(source_pane_id));
    let candidate_child = children
        .iter()
        .position(|child| child.contains_pane(candidate_pane_id));
    (source_child.is_some() && candidate_child.is_some() && source_child != candidate_child)
        .then(|| id.clone())
}

/// 确认候选 split 方向，供来源 slot 的真实逻辑尺寸选择相同轴向。
///
/// @author kongweiguang
fn candidate_split_direction(
    layout: &TerminalLayoutNode,
    preview: &SplitCandidatePreview,
) -> Option<SplitDirection> {
    let TerminalLayoutNode::Split { id, direction, .. } = layout else {
        return None;
    };
    if find_candidate_split_id(layout, &preview.source_pane_id, &preview.pane_id).as_deref()
        == Some(id.as_str())
    {
        return Some(*direction);
    }
    match layout {
        TerminalLayoutNode::Split { children, .. } => children
            .iter()
            .find_map(|child| candidate_split_direction(child, preview)),
        TerminalLayoutNode::Pane { .. } => None,
    }
}

/// 将来源 pane 的同代真实逻辑 Bounds 投影到候选 split 轴，供 Kit 首帧按像素初始化。
///
/// @author kongweiguang
fn axis_extent(bounds: Bounds<Pixels>, direction: SplitDirection) -> Pixels {
    match direction {
        SplitDirection::Horizontal => bounds.size.width,
        SplitDirection::Vertical => bounds.size.height,
    }
}

/// 用真实来源 slot 和候选比例避免 Kit 的默认大面板 basis；100px 下限沿用 Kit 面板约束。
///
/// @author kongweiguang
fn initial_panel_sizes(extent: Pixels, ratios: &[f64]) -> Vec<Pixels> {
    let total = extent.to_f64();
    if !total.is_finite() || total <= 0.0 || ratios.is_empty() {
        return Vec::new();
    }
    ratios
        .iter()
        .map(|ratio| px((total * ratio).max(100.0) as f32))
        .collect()
}

/// 分屏方向只需携带领域方向和前后位置，供主按钮与右键菜单共用。
///
/// @author kongweiguang
#[derive(Clone, Copy)]
struct SplitDirectionIntent {
    direction: SplitDirection,
    before: bool,
}

/// 按钮、焦点目标与反向菜单意图应来自同一 pane 快照。
///
/// @author kongweiguang
struct SplitButtonSpec {
    id: String,
    icon: IconName,
    label: SharedString,
    tooltip: SharedString,
    pane_id: PaneId,
    enabled: bool,
    /// 禁用原因由调用方给出：目录同步和分屏准备共用同一槽位，但不能互相冒充对方的提示。
    disabled_reason: SharedString,
    primary: SplitDirectionIntent,
}

/// 两个固定按钮各自确定分屏方向；右键只锚定主机列表，并冻结原 pane 与请求代次。
/// 禁用状态同时阻止左键和弹层请求，避免外层 Popover 绕过 Button 的不可用状态。
///
/// @author kongweiguang
fn split_button(
    spec: SplitButtonSpec,
    picker: Option<HostPickerPopoverProjection>,
    cx: &mut Context<WorkspacePanes>,
) -> impl IntoElement {
    let SplitButtonSpec {
        id,
        icon,
        label,
        tooltip,
        pane_id,
        enabled,
        disabled_reason,
        primary,
    } = spec;
    let view = cx.entity();
    let picker_matches = picker.as_ref().is_some_and(|picker| {
        picker.request.pane_id == pane_id
            && picker.request.direction == primary.direction
            && picker.request.before == primary.before
    });
    let open = picker_matches && enabled;
    let request_generation = picker
        .as_ref()
        .map_or(0, |picker| picker.request.generation);
    let focus_handle = picker.as_ref().map(|picker| picker.focus_handle.clone());
    let content = picker.as_ref().map(|picker| picker.content.clone());
    let choose_pane_id = pane_id.clone();
    host_picker_popover(HostPickerPopoverConfig {
        id: id.clone().into(),
        trigger: Button::new(format!("{id}-trigger"))
            .compact()
            .ghost()
            .icon(icon)
            .w(px(22.))
            .h(px(22.))
            .accessibility_label(label.clone())
            .tooltip(if enabled { tooltip } else { disabled_reason })
            .tab_stop(true)
            .disabled(!enabled)
            .on_click(cx.listener(move |_, _: &ClickEvent, _, cx| {
                cx.stop_propagation();
                if enabled {
                    cx.emit(split_event(pane_id.clone(), primary));
                }
            })),
        mouse_button: MouseButton::Right,
        open,
        trigger_style: StyleRefinement::default().w(px(22.)).h(px(22.)).flex_none(),
        focus_handle,
        on_open_change: move |open: &bool, _: &mut Window, app: &mut gpui_kit::App| {
            let pane_id = choose_pane_id.clone();
            let generation = request_generation;
            view.update(app, |_, cx| {
                if *open && enabled {
                    cx.emit(split_target_request_event(pane_id, primary));
                } else if picker_matches {
                    cx.emit(WorkspacePaneEvent::CancelSplitTarget {
                        pane_id,
                        direction: primary.direction,
                        before: primary.before,
                        request_generation: generation,
                    });
                }
            });
        },
        content: move |_: &mut gpui_kit::component::popover::PopoverState,
                       _: &mut Window,
                       _: &mut Context<gpui_kit::component::popover::PopoverState>|
              -> AnyElement {
            content
                .clone()
                .map(|content| content.into_any_element())
                .unwrap_or_else(|| div().id("split-target-picker-pending").into_any_element())
        },
    })
}

/// 重新连接与取消重连共用固定图标槽位，避免断开状态增加整行控件。
/// 点击继续使用渲染时冻结的 binding/attempt，避免图标化改变会话身份校验；
/// 手动重连与后台自动重连均可取消，取消收尾禁用操作并说明当前状态。
/// 运行中与断开后使用同一入口；断开时按钮改用警示样式并配套标题栏标记，且仅断开或忙碌时进入 Tab 焦点环，
/// 避免健康运行的终端误触重启按钮。
///
/// @author kongweiguang
fn pane_session_action_button(
    pane_id: PaneId,
    action: Option<PaneSessionActionProjection>,
    disconnected: bool,
    cx: &mut Context<WorkspacePanes>,
) -> impl IntoElement {
    let kind = action.as_ref().map(|action| action.kind);
    let enabled = action.as_ref().is_some_and(|action| action.enabled);
    let busy = action.as_ref().is_some_and(|action| action.busy);
    let auto_reconnecting = action
        .as_ref()
        .is_some_and(|action| action.auto_reconnecting);
    let attempt = action.as_ref().map_or(0, |action| action.attempt);
    let max_attempts = action.as_ref().map_or(0, |action| action.max_attempts);
    let last_error = action
        .as_ref()
        .and_then(|action| action.last_error.as_deref())
        .filter(|reason| !reason.trim().is_empty())
        .map(str::to_owned);
    let binding = action.as_ref().map(|action| action.binding.clone());
    let attempt_id = action.as_ref().and_then(|action| action.attempt_id);
    let label: SharedString = match kind {
        Some(PaneSessionActionKind::Reconnect) if busy => {
            crate::locale::text("正在重新连接", "Reconnecting")
        }
        Some(PaneSessionActionKind::Reconnect) if disconnected => {
            if let Some(reason) = last_error.as_deref() {
                crate::locale::text(
                    format!("终端未连接（{reason}），按 Enter 或点击重新连接"),
                    format!("Terminal disconnected ({reason}); press Enter or click to reconnect"),
                )
            } else {
                crate::locale::text(
                    "终端未连接，按 Enter 或点击重新连接",
                    "Terminal is not connected; press Enter or click to reconnect",
                )
            }
        }
        Some(PaneSessionActionKind::Reconnect) => {
            crate::locale::text("重新连接当前终端", "Reconnect terminal")
        }
        Some(PaneSessionActionKind::CancelReconnect) if !enabled => {
            crate::locale::text("正在取消重新连接", "Cancelling reconnect")
        }
        Some(PaneSessionActionKind::CancelReconnect)
            if auto_reconnecting && attempt > 0 && max_attempts > 0 =>
        {
            crate::locale::text(
                format!("正在自动重连 ({attempt}/{max_attempts})，点击取消"),
                format!("Reconnecting automatically ({attempt}/{max_attempts}); click to cancel"),
            )
        }
        Some(PaneSessionActionKind::CancelReconnect) => {
            crate::locale::text("取消重新连接", "Cancel reconnect")
        }
        None if disconnected => crate::locale::text(
            "终端未连接，当前没有可执行的重连操作",
            "Terminal is not connected; no reconnect action is available yet",
        ),
        None => crate::locale::text("当前没有可执行的会话操作", "No session action available"),
    };
    // 只强调可执行的重新连接；取消重连沿用普通图标，避免把中断操作渲染成告警。
    let emphasize =
        disconnected && enabled && matches!(kind, Some(PaneSessionActionKind::Reconnect));
    let mut button = Button::new(format!("pane-session-action-{}", pane_id.as_str())).compact();
    button = if emphasize {
        button.warning()
    } else {
        button.ghost()
    };
    // 忙碌态直接挂载 Spinner 而非静态 LoaderCircle：手动与自动重连期间按钮既保持旋转动效，
    // 又不被 Button::loading 阻塞点击，从而稳定支持点击取消。
    button = if busy {
        button.icon(Spinner::new())
    } else {
        button.icon(IconName::RefreshCw)
    };
    let mut button = button
        .w(px(22.))
        .h(px(22.))
        .flex_shrink_0()
        .accessibility_label(label.clone())
        .tooltip(label)
        .tab_stop(disconnected || busy)
        .disabled(!enabled);
    if enabled && let (Some(binding), Some(kind)) = (binding, kind) {
        button = button.on_click(cx.listener(move |_, _: &ClickEvent, _, cx| {
            cx.stop_propagation();
            cx.emit(WorkspacePaneSessionActionEvent {
                pane_id: pane_id.clone(),
                binding: binding.clone(),
                kind,
                attempt_id,
            });
        }));
    }
    button
}

/// 连接状态标记固定占用标题栏同一窄槽：重连中用中性色，断开用警示色，中文同为三字不致横向跳动；
/// 详细重连进度与断线原因放在悬停提示中，不破坏标题栏布局。
///
/// @author kongweiguang
fn pane_connection_badge(
    pane_id: &PaneId,
    reconnecting: bool,
    action: Option<&PaneSessionActionProjection>,
    theme: ThemeTokens,
) -> impl IntoElement {
    let (label, background, foreground) = if reconnecting {
        (
            crate::locale::text("重连中", "Reconnecting"),
            theme.secondary,
            theme.muted,
        )
    } else {
        (
            crate::locale::text("未连接", "Not connected"),
            theme.warning.opacity(0.16),
            theme.warning,
        )
    };
    let badge_tooltip = pane_connection_badge_tooltip(reconnecting, action);
    let mut badge = div()
        .id(format!("workspace-pane-disconnected-{}", pane_id.as_str()))
        .flex_shrink_0()
        .px_1()
        .rounded(theme.radius_sm)
        .bg(background)
        .text_color(foreground)
        .text_size(px(11.))
        .child(label);
    if let Some(tooltip_text) = badge_tooltip {
        badge =
            badge.tooltip(move |window, cx| Tooltip::new(tooltip_text.clone()).build(window, cx));
    }
    badge
}

/// 为标题栏连接状态标记生成悬停说明；仅使用后端已脱敏的进度与失败文案。
///
/// @author kongweiguang
fn pane_connection_badge_tooltip(
    reconnecting: bool,
    action: Option<&PaneSessionActionProjection>,
) -> Option<SharedString> {
    let action = action?;
    let reason = action
        .last_error
        .as_deref()
        .filter(|text| !text.trim().is_empty());
    if reconnecting && action.auto_reconnecting && action.attempt > 0 && action.max_attempts > 0 {
        let progress = format!("{}/{}", action.attempt, action.max_attempts);
        return Some(match reason {
            Some(reason) => crate::locale::text(
                format!("正在自动重连 ({progress})：{reason}"),
                format!("Reconnecting automatically ({progress}): {reason}"),
            ),
            None => crate::locale::text(
                format!("正在自动重连 ({progress})"),
                format!("Reconnecting automatically ({progress})"),
            ),
        });
    }
    reason.map(|reason| {
        if reconnecting {
            crate::locale::text(
                format!("正在重新连接：{reason}"),
                format!("Reconnecting: {reason}"),
            )
        } else {
            crate::locale::text(
                format!("连接已断开：{reason}；按 Enter 或点击右侧按钮重连"),
                format!("Disconnected: {reason}; press Enter or click the button to reconnect"),
            )
        }
    })
}

/// 分屏方向映射到不会暗示抽屉开合的固定图标，避免重绘后图形视觉反转。
///
/// @author kongweiguang
fn split_button_icon(direction: SplitDirection) -> IconName {
    match direction {
        SplitDirection::Horizontal => IconName::Columns2,
        SplitDirection::Vertical => IconName::Rows2,
    }
}

/// 将主按钮或右键方向转换为相同类型化事件，始终保留菜单打开时的 PaneId。
///
/// @author kongweiguang
fn split_event(pane_id: PaneId, intent: SplitDirectionIntent) -> WorkspacePaneEvent {
    WorkspacePaneEvent::Split {
        pane_id,
        direction: intent.direction,
        before: intent.before,
    }
}

/// 显式目标选择保留触发按钮的方向与来源，不在菜单打开或选择行时激活终端 pane。
///
/// @author kongweiguang
fn split_target_request_event(pane_id: PaneId, intent: SplitDirectionIntent) -> WorkspacePaneEvent {
    WorkspacePaneEvent::ChooseSplitTarget {
        pane_id,
        direction: intent.direction,
        before: intent.before,
    }
}

/// 分屏拖动预览只展示 Pane 标识，不克隆终端 Entity 或运行态资源。
struct PaneDragPreview {
    title: SharedString,
}

impl Render for PaneDragPreview {
    /// 拖动卡片同步主窗口主题，拖拽不会闪烁到组件库默认配色。
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = ThemeTokens::current(window, cx).for_workbench();
        div()
            .px_3()
            .py_2()
            .rounded_md()
            .bg(theme.materials.panel)
            .text_color(theme.foreground)
            .child(self.title.clone())
    }
}

#[cfg(test)]
#[path = "../../tests/unit/workspace_panes_directions.rs"]
mod tests;

#[cfg(test)]
#[path = "../../tests/unit/workspace_panes_candidate_path.rs"]
mod candidate_path_tests;

#[cfg(test)]
#[path = "../../tests/unit/workspace_panes_candidate_header.rs"]
mod candidate_header_tests;

#[cfg(test)]
#[path = "../../tests/unit/workspace_panes_surface.rs"]
mod surface_tests;
