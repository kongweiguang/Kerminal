//! Independent `TerminalPaneView` entity: isolates the repaint radius for single-pane snapshots, flickering, and ringing within the pane.
//!
//! Design constraints:
//! - Possessing `Arc<RenderSnapshot>`, and having `terminal_canvas_shared` zero clones to transfer the custom `TerminalCanvasElement`.
//! - `set_snapshot` / `set_cursor_blink_visible` / `set_visual_bell_active` Only notify the
//!   entities in this pane; never trigger `RootView` or redraw the entire tree for other tags/split
//!   panes.
//! - Possessing `WeakEntity<RootView>`, it is possible to extend the lifespan of `RootView` by avoiding window encapsulation.
//! - `impl Render` strictly adheres to the requirements of being a pure function: zero `.update()` occurrences, no background task allocation, and no synchronization lock waits.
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

/// `RootView` is a lightweight context snapshot that is synchronized with `TerminalPaneView` during non-render period or at the assembly boundary.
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

/// Single pane independent render view; precisely one-to-one bound to `RowLayoutCache` of `TerminalCanvasPersistentState`.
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
    /// Create a separate view that is bound to the exact pane and session. Keep the background color of the blank security theme unchanged when no first-frame snapshot is received.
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

    /// The sync pane is not a snapshot context; it only triggers the repaint of this pane when the observable render fields actually change.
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

    /// Atomic updates for both snapshot and non-snapshot contexts; only one trigger occurs when both change simultaneously `cx.notify()`, avoiding double rendering of frames.
    ///
    /// Snapshots with mismatched session IDs will be ignored, and the current screen will not be overwritten.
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

    /// Compare and write data in the non-snapshot context, for sharing between `sync_context` and `set_snapshot_and_context`.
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

    /// Only the phase of the cursor's flashing is updated. No notifications are given when there are no changes in values. When values change, only this panel is redrawn, and the row level undergoes zero reshaping.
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

    /// Only the visual ring switch is updated. The ringing only triggers a 1px stroke overlay layer refresh, without affecting the row layout cache.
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

    /// Return the stable element ID, ensuring that GPUI accurately binds `TerminalCanvasPersistentState` to this panel.
    ///
    /// @author kongweiguang
    pub(crate) fn element_id(&self) -> ElementId {
        ElementId::Name(SharedString::from(format!(
            "terminal-pane-{}-{}",
            self.pane_id.as_str(),
            self.session_id.as_str()
        )))
    }

    /// Returns the currently bound read-only snapshot reference; it is strictly prohibited to copy the entire snapshot grid in the render layer.
    ///
    /// @author kongweiguang
    pub(crate) fn snapshot(&self) -> Option<&Arc<RenderSnapshot>> {
        self.snapshot.as_ref()
    }
}

/// Compare the metric fields that affect the rendering of terminals or the measurement of grids. This helps ensure that unchanged settings are not used to trigger unnecessary repaints.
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

/// The drag-and-drop processor category is marked as lightweight and manageable, preventing views from becoming invalid during synchronization processes.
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
    /// Pure render entry: Zero-copy projection from `Arc<RenderSnapshot>` to `terminal_canvas_shared`, with no side effects.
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
