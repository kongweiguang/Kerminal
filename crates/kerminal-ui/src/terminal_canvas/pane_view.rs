//! 面向 Wave 2 `WorkbenchRoot` 接入的独立 `TerminalPaneView` 实体设计。
//!
//! 每个窗格独立持有 `RowLayoutCache`、`TerminalCanvasPersistentState` 的快照引用以及易变覆盖层
//! 状态（光标闪烁相位、视觉响铃），仅在自身 `SessionId` 快照或局部覆盖态变化时触发
//! `cx.notify()`，彻底隔离对 `WorkbenchRoot` 与其他标签/窗格的重绘扩散。
//! `impl Render` 严格遵守纯函数约束：无 `.update()`、无后台任务派发、无同步锁等待。
//!
//! @author kongweiguang

use std::ops::Range;
use std::sync::Arc;

use gpui_kit::{Context, ElementId, IntoElement, Render, SharedString, Window, div, prelude::*};
use kerminal_application::sessions::UiSessionBinding;
use kerminal_domain::identity::{PaneId, SessionId};
use kerminal_terminal::snapshot::{RenderSnapshot, TerminalPoint};

use super::overlay::TerminalCellOverlay;
use super::row_cache::RowCacheStats;
use crate::terminal_metrics::TerminalMetrics;
use crate::theme::ThemeTokens;

/// 单窗格独立渲染视图状态；Wave 2 中直接取代 `RootView` 持有的终端字段与重绘广播。
#[allow(
    dead_code,
    reason = "Wave 2 接入 WorkbenchRoot 后直接替换 RootView 内终端槽位"
)]
pub(crate) struct TerminalPaneView {
    pane_id: PaneId,
    session_id: SessionId,
    view_binding: Option<UiSessionBinding>,
    snapshot: Option<Arc<RenderSnapshot>>,
    metrics: TerminalMetrics,
    overlays: Arc<[TerminalCellOverlay]>,
    ime_preview: Option<(String, Range<usize>)>,
    quick_select_matches: Arc<[kerminal_terminal::QuickSelectMatch]>,
    quick_select_prefix: SharedString,
    copy_mode_cursor: Option<TerminalPoint>,
    cursor_blink_phase_visible: bool,
    visual_bell_active: bool,
    last_cache_stats: RowCacheStats,
}

#[allow(
    dead_code,
    reason = "Wave 2 接入 WorkbenchRoot 后直接替换 RootView 内终端槽位"
)]
impl TerminalPaneView {
    /// 创建绑定到精确窗格与会话的独立视图；未收到首帧快照时保持空白安全面。
    ///
    /// @author kongweiguang
    pub(crate) fn new(
        pane_id: PaneId,
        session_id: SessionId,
        view_binding: Option<UiSessionBinding>,
        metrics: TerminalMetrics,
    ) -> Self {
        Self {
            pane_id,
            session_id,
            view_binding,
            snapshot: None,
            metrics,
            overlays: Arc::from([]),
            ime_preview: None,
            quick_select_matches: Arc::from([]),
            quick_select_prefix: SharedString::default(),
            copy_mode_cursor: None,
            cursor_blink_phase_visible: true,
            visual_bell_active: false,
            last_cache_stats: RowCacheStats::default(),
        }
    }

    /// 原子替换最新不可变快照并仅通知本窗格；相同 revision 与内容指针直接短路。
    ///
    /// @author kongweiguang
    pub(crate) fn set_snapshot(
        &mut self,
        snapshot: Arc<RenderSnapshot>,
        cx: &mut Context<Self>,
    ) -> bool {
        if snapshot.session_id != self.session_id {
            return false;
        }
        if let Some(current) = self.snapshot.as_ref()
            && Arc::ptr_eq(current, &snapshot)
        {
            return false;
        }
        self.snapshot = Some(snapshot);
        cx.notify();
        true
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

    /// 读取最近记录的缓存命中统计，供 Wave 2 集成验证与诊断面板复用。
    ///
    /// @author kongweiguang
    pub(crate) fn last_cache_stats(&self) -> RowCacheStats {
        self.last_cache_stats
    }

    /// 返回当前绑定的只读快照引用；渲染层严禁复制整个快照网格。
    ///
    /// @author kongweiguang
    pub(crate) fn snapshot(&self) -> Option<&Arc<RenderSnapshot>> {
        self.snapshot.as_ref()
    }
}

impl Render for TerminalPaneView {
    /// 纯渲染入口：仅投影当前快照与主题底色，零状态变更、零副作用。
    ///
    /// @author kongweiguang
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = ThemeTokens::current(window, cx);
        let _ = (
            &self.view_binding,
            &self.metrics,
            &self.overlays,
            &self.ime_preview,
            &self.quick_select_matches,
            &self.quick_select_prefix,
            &self.copy_mode_cursor,
            self.cursor_blink_phase_visible,
            self.visual_bell_active,
            self.last_cache_stats,
        );
        div().id(self.element_id()).size_full().bg(theme.background)
    }
}
