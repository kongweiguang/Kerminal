//! 独立 `TerminalPaneView` 实体：把单窗格快照、闪烁与响铃的重绘半径隔离在窗格内部。
//!
//! 设计约束：
//! - 持有 `Arc<RenderSnapshot>` 并经 `terminal_canvas_shared` 零克隆传入自定义 `TerminalCanvasElement`；
//! - `set_snapshot` / `set_cursor_blink_visible` / `set_visual_bell_active` 仅通知本窗格实体，
//!   绝不触发 `RootView` 或其他标签/分屏整树重绘；
//! - 持有 `WeakEntity<RootView>`，避免窗格闭包延长 `RootView` 生命周期；
//! - `impl Render` 严格遵守纯函数约束：零 `.update()`、零后台任务派发、零同步锁等待。
//!
//! @author kongweiguang

use std::ops::Range;
use std::sync::Arc;

use gpui_kit::{
    Context, ElementId, Entity, FocusHandle, IntoElement, Render, SharedString, WeakEntity, Window,
    div, prelude::*,
};
use kerminal_application::preferences::TerminalRightClickBehavior;
use kerminal_application::sessions::UiSessionBinding;
use kerminal_domain::identity::{PaneId, SessionId};
use kerminal_terminal::snapshot::{RenderSnapshot, TerminalPoint};

use super::external_files::ExternalFileDropHandler;
use super::overlay::TerminalCellOverlay;
use super::{TerminalSharedCanvasFrame, terminal_canvas_shared};
use crate::features::terminal_tools::TerminalToolsView;
use crate::root::{RootView, pane_input::PaneTerminalInputHandler};
use crate::terminal_metrics::TerminalMetrics;
use crate::theme::ThemeTokens;

/// `RootView` 在非渲染期或装配边界向 `TerminalPaneView` 同步的轻量上下文快照。
pub(crate) struct TerminalPaneContextUpdate {
    pub(crate) view_binding: Option<UiSessionBinding>,
    pub(crate) input_handler: Option<Entity<PaneTerminalInputHandler>>,
    pub(crate) tools: Entity<TerminalToolsView>,
    pub(crate) focus_handle: FocusHandle,
    pub(crate) right_click_behavior: TerminalRightClickBehavior,
    pub(crate) ime_preview: Option<(String, Range<usize>)>,
    pub(crate) mac_option_is_meta: bool,
    pub(crate) metrics: TerminalMetrics,
    pub(crate) overlays: Arc<[TerminalCellOverlay]>,
    pub(crate) quick_select_matches: Arc<[kerminal_terminal::QuickSelectMatch]>,
    pub(crate) quick_select_prefix: SharedString,
    pub(crate) copy_mode_cursor: Option<TerminalPoint>,
    pub(crate) on_external_files_dropped: Option<ExternalFileDropHandler>,
}

/// 单窗格独立渲染视图；与 `TerminalCanvasPersistentState` 的 `RowLayoutCache` 精准一对一绑定。
pub(crate) struct TerminalPaneView {
    pane_id: PaneId,
    session_id: SessionId,
    root: WeakEntity<RootView>,
    view_binding: Option<UiSessionBinding>,
    input_handler: Option<Entity<PaneTerminalInputHandler>>,
    tools: Entity<TerminalToolsView>,
    focus_handle: FocusHandle,
    right_click_behavior: TerminalRightClickBehavior,
    snapshot: Option<Arc<RenderSnapshot>>,
    ime_preview: Option<(String, Range<usize>)>,
    mac_option_is_meta: bool,
    metrics: TerminalMetrics,
    overlays: Arc<[TerminalCellOverlay]>,
    quick_select_matches: Arc<[kerminal_terminal::QuickSelectMatch]>,
    quick_select_prefix: SharedString,
    copy_mode_cursor: Option<TerminalPoint>,
    on_external_files_dropped: Option<ExternalFileDropHandler>,
    cursor_blink_phase_visible: bool,
    visual_bell_active: bool,
}

impl TerminalPaneView {
    /// 创建绑定到精确窗格与会话的独立视图；未收到首帧快照时保持空白安全主题底色。
    ///
    /// @author kongweiguang
    pub(crate) fn new(
        pane_id: PaneId,
        session_id: SessionId,
        root: WeakEntity<RootView>,
        tools: Entity<TerminalToolsView>,
        focus_handle: FocusHandle,
        metrics: TerminalMetrics,
    ) -> Self {
        Self {
            pane_id,
            session_id,
            root,
            view_binding: None,
            input_handler: None,
            tools,
            focus_handle,
            right_click_behavior: TerminalRightClickBehavior::default(),
            snapshot: None,
            ime_preview: None,
            mac_option_is_meta: false,
            metrics,
            overlays: Arc::from([]),
            quick_select_matches: Arc::from([]),
            quick_select_prefix: SharedString::default(),
            copy_mode_cursor: None,
            on_external_files_dropped: None,
            cursor_blink_phase_visible: true,
            visual_bell_active: false,
        }
    }

    /// 同步窗格非快照上下文；仅在可观测渲染字段实际变化时触发本窗格重绘。
    ///
    /// @author kongweiguang
    pub(crate) fn sync_context(
        &mut self,
        update: TerminalPaneContextUpdate,
        cx: &mut Context<Self>,
    ) -> bool {
        let changed = self.apply_context_update(update);
        if changed {
            cx.notify();
        }
        changed
    }

    /// 原子更新快照与非快照上下文；两者同时变化时仅触发一次 `cx.notify()`，避免双帧重绘。
    ///
    /// 会话 ID 不匹配的快照会被忽略而不覆盖当前画面。
    ///
    /// @author kongweiguang
    pub(crate) fn set_snapshot_and_context(
        &mut self,
        snapshot: Option<Arc<RenderSnapshot>>,
        update: TerminalPaneContextUpdate,
        cx: &mut Context<Self>,
    ) -> bool {
        let snapshot_changed = match snapshot {
            Some(next) if next.session_id == self.session_id => {
                let same_ptr = self
                    .snapshot
                    .as_ref()
                    .is_some_and(|current| Arc::ptr_eq(current, &next));
                if same_ptr {
                    false
                } else {
                    self.snapshot = Some(next);
                    true
                }
            }
            Some(_) => false,
            None => self.snapshot.take().is_some(),
        };
        let context_changed = self.apply_context_update(update);
        let changed = snapshot_changed || context_changed;
        if changed {
            cx.notify();
        }
        changed
    }

    /// 原地比较并写入非快照上下文，供 `sync_context` 与 `set_snapshot_and_context` 共用。
    ///
    /// @author kongweiguang
    fn apply_context_update(&mut self, update: TerminalPaneContextUpdate) -> bool {
        let input_changed = self.input_handler.as_ref().map(Entity::entity_id)
            != update.input_handler.as_ref().map(Entity::entity_id);
        let tools_changed = self.tools.entity_id() != update.tools.entity_id();
        let metrics_changed = !metrics_visually_equal(&self.metrics, &update.metrics);
        let drop_changed = drop_handler_tag(self.on_external_files_dropped.as_ref())
            != drop_handler_tag(update.on_external_files_dropped.as_ref());
        let overlays_changed = !Arc::ptr_eq(&self.overlays, &update.overlays)
            && self.overlays.as_ref() != update.overlays.as_ref();
        let quick_select_changed =
            !Arc::ptr_eq(&self.quick_select_matches, &update.quick_select_matches)
                && self.quick_select_matches.as_ref() != update.quick_select_matches.as_ref();
        let changed = self.view_binding != update.view_binding
            || input_changed
            || tools_changed
            || self.focus_handle != update.focus_handle
            || self.right_click_behavior != update.right_click_behavior
            || self.ime_preview != update.ime_preview
            || self.mac_option_is_meta != update.mac_option_is_meta
            || metrics_changed
            || overlays_changed
            || quick_select_changed
            || self.quick_select_prefix != update.quick_select_prefix
            || self.copy_mode_cursor != update.copy_mode_cursor
            || drop_changed;

        self.view_binding = update.view_binding;
        self.input_handler = update.input_handler;
        self.tools = update.tools;
        self.focus_handle = update.focus_handle;
        self.right_click_behavior = update.right_click_behavior;
        self.ime_preview = update.ime_preview;
        self.mac_option_is_meta = update.mac_option_is_meta;
        self.metrics = update.metrics;
        self.overlays = update.overlays;
        self.quick_select_matches = update.quick_select_matches;
        self.quick_select_prefix = update.quick_select_prefix;
        self.copy_mode_cursor = update.copy_mode_cursor;
        self.on_external_files_dropped = update.on_external_files_dropped;
        changed
    }

    /// 仅更新光标闪烁相位；值未变化时不通知，值变化时仅本窗格重绘且行层命中零重塑。
    ///
    /// @author kongweiguang
    pub(crate) fn set_cursor_blink_visible(
        &mut self,
        visible: bool,
        cx: &mut Context<Self>,
    ) -> bool {
        if self.cursor_blink_phase_visible == visible {
            return false;
        }
        self.cursor_blink_phase_visible = visible;
        cx.notify();
        true
    }

    /// 仅更新视觉响铃开关；响铃只触发 1px 描边覆盖层刷新，不触碰行布局缓存。
    ///
    /// @author kongweiguang
    pub(crate) fn set_visual_bell_active(&mut self, active: bool, cx: &mut Context<Self>) -> bool {
        if self.visual_bell_active == active {
            return false;
        }
        self.visual_bell_active = active;
        cx.notify();
        true
    }

    /// 返回稳定元素 ID，确保 GPUI 将 `TerminalCanvasPersistentState` 精确绑定到本窗格。
    ///
    /// @author kongweiguang
    pub(crate) fn element_id(&self) -> ElementId {
        ElementId::Name(SharedString::from(format!(
            "terminal-pane-{}-{}",
            self.pane_id.as_str(),
            self.session_id.as_str()
        )))
    }

    /// 返回当前绑定的只读快照引用；渲染层严禁复制整个快照网格。
    ///
    /// @author kongweiguang
    pub(crate) fn snapshot(&self) -> Option<&Arc<RenderSnapshot>> {
        self.snapshot.as_ref()
    }
}

/// 比较影响终端绘制或网格测量的度量字段，避免未变设置触发多余重绘。
///
/// @author kongweiguang
pub(super) fn metrics_visually_equal(left: &TerminalMetrics, right: &TerminalMetrics) -> bool {
    left.font_family == right.font_family
        && left.font_fallbacks.as_ref().map(|fb| fb.0.as_slice())
            == right.font_fallbacks.as_ref().map(|fb| fb.0.as_slice())
        && left.font_ligatures == right.font_ligatures
        && left.minimum_contrast.to_bits() == right.minimum_contrast.to_bits()
        && left.font_size.to_bits() == right.font_size.to_bits()
        && left.line_height.to_bits() == right.line_height.to_bits()
        && left.font_weight == right.font_weight
        && left.cursor_style == right.cursor_style
        && left.cursor_blink == right.cursor_blink
        && left.inset.to_bits() == right.inset.to_bits()
}

/// 将拖放处理器类别投影为轻量可判等标记，避免每次同步都无条件失效视图。
///
/// @author kongweiguang
fn drop_handler_tag(handler: Option<&ExternalFileDropHandler>) -> u8 {
    match handler {
        None => 0,
        Some(ExternalFileDropHandler::Local(_)) => 1,
        Some(ExternalFileDropHandler::Remote(_)) => 2,
    }
}

impl Render for TerminalPaneView {
    /// 纯渲染入口：零拷贝投影 `Arc<RenderSnapshot>` 到 `terminal_canvas_shared`，零副作用。
    ///
    /// @author kongweiguang
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = ThemeTokens::current(window, cx);
        let Some(root) = self.root.upgrade() else {
            return div()
                .id(self.element_id())
                .size_full()
                .bg(theme.background)
                .into_any_element();
        };
        let canvas = terminal_canvas_shared(
            TerminalSharedCanvasFrame {
                view_binding: self.view_binding.clone(),
                snapshot: self.snapshot.clone(),
                ime_preview: self.ime_preview.clone(),
                mac_option_is_meta: self.mac_option_is_meta,
                metrics: self.metrics.clone(),
                overlays: self.overlays.clone(),
                cursor_blink_phase_visible: self.cursor_blink_phase_visible,
                visual_bell_active: self.visual_bell_active,
                quick_select_matches: self.quick_select_matches.clone(),
                quick_select_prefix: self.quick_select_prefix.clone(),
                copy_mode_cursor: self.copy_mode_cursor,
                on_external_files_dropped: self.on_external_files_dropped.as_ref().map(|handler| {
                    match handler {
                        ExternalFileDropHandler::Local(dialect) => {
                            ExternalFileDropHandler::Local(*dialect)
                        }
                        ExternalFileDropHandler::Remote(callback) => {
                            ExternalFileDropHandler::Remote(callback.clone())
                        }
                    }
                }),
                theme,
            },
            root,
            self.input_handler.clone(),
            self.tools.clone(),
            self.focus_handle.clone(),
            self.right_click_behavior,
        );
        div()
            .id(self.element_id())
            .size_full()
            .child(canvas)
            .into_any_element()
    }
}
