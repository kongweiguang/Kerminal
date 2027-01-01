//! 统一模态焦点边界与表面外壳：接管焦点、防重入关闭、Escape 逐层退出与前置焦点归还。
//!
//! 遵循 Pure Render Law：`ModalBoundary` 本身是无副作用的 `RenderOnce` 外壳，
//! 绝不在 `render()` 内调用实体 `.update()` 或修改焦点；所有状态转换显式发生在
//! 事件回调或命令处理器中，由 `ModalBoundaryState` 持有。
//!
//! @author kongweiguang

use std::rc::Rc;

use gpui_kit::{
    AnyElement, App, FocusHandle, IntoElement, KeyDownEvent, Pixels, RenderOnce, Role,
    SharedString, Window, base::FocusTrapElement as _, div, prelude::*, px,
};

use crate::{theme::ThemeTokens, ui_backdrop};

type ModalDismissHandler = Rc<dyn Fn(&mut Window, &mut App)>;

/// 模态层的焦点与防重入生命周期状态，由打开该模态的视图实体持有。
///
/// @author kongweiguang
#[derive(Debug)]
pub(crate) struct ModalBoundaryState {
    focus_handle: FocusHandle,
    previous_focus: Option<FocusHandle>,
    open: bool,
    closing: bool,
}

impl ModalBoundaryState {
    /// 创建处于关闭态的模态边界状态并分配专属 `FocusHandle`。
    ///
    /// @author kongweiguang
    pub(crate) fn new(cx: &mut App) -> Self {
        Self {
            focus_handle: cx.focus_handle(),
            previous_focus: None,
            open: false,
            closing: false,
        }
    }

    /// 借用模态容器的焦点句柄，供 `.focus_trap` 与初始聚焦共用。
    ///
    /// @author kongweiguang
    pub(crate) fn focus_handle(&self) -> &FocusHandle {
        &self.focus_handle
    }

    /// 当前是否处于打开态。
    ///
    /// @author kongweiguang
    pub(crate) fn is_open(&self) -> bool {
        self.open
    }

    /// 防重入镜像标志：关闭流程进行中时拒绝重复触发关闭或重新抢焦点。
    ///
    /// @author kongweiguang
    pub(crate) fn is_closing(&self) -> bool {
        self.closing
    }

    /// 记录触发前焦点并打开模态；若已打开或正在关闭则忽略并返回 `false`。
    ///
    /// @author kongweiguang
    pub(crate) fn open(&mut self, window: &mut Window, cx: &mut App) -> bool {
        if self.open || self.closing {
            return false;
        }
        self.previous_focus = window.focused(cx);
        self.open = true;
        self.closing = false;
        self.focus_handle.focus(window, cx);
        true
    }

    /// 用于带脏稿确认或异步门禁的关闭第一步：锁定防重入镜像而不提前卸载界面。
    ///
    /// @author kongweiguang
    pub(crate) fn try_begin_close(&mut self) -> bool {
        if !self.open || self.closing {
            return false;
        }
        self.closing = true;
        true
    }

    /// 取消未完成的异步关闭（如用户放弃退出），允许后续继续交互或再次请求关闭。
    ///
    /// @author kongweiguang
    pub(crate) fn abort_close(&mut self) {
        self.closing = false;
    }

    /// 完成模态关闭并安全归还焦点；若原焦点已卸载则仅清空无效焦点，避免抢走外部控件。
    ///
    /// @author kongweiguang
    pub(crate) fn close(&mut self, window: &mut Window, cx: &mut App) -> bool {
        if !self.open && !self.closing {
            return false;
        }
        let had_modal_focus = self.focus_handle.contains_focused(window, cx);
        let previous = self.previous_focus.take();
        self.open = false;
        self.closing = false;

        if had_modal_focus {
            match previous {
                Some(handle) if handle.is_rendered(window) => handle.focus(window, cx),
                _ => window.blur(cx),
            }
        }
        true
    }

    /// 读取将要归还的前置焦点是否仍存在（主要用于无障碍与单元测试核验）。
    ///
    /// @author kongweiguang
    pub(crate) fn has_saved_focus(&self) -> bool {
        self.previous_focus.is_some()
    }
}

/// 统一模态遮罩、背景模糊、表面圆角、焦点陷阱与 Escape 处理的无状态外壳。
///
/// @author kongweiguang
#[derive(IntoElement)]
pub(crate) struct ModalBoundary {
    id: SharedString,
    trap_id: SharedString,
    focus_handle: FocusHandle,
    theme: ThemeTokens,
    max_width: Option<Pixels>,
    height: Option<Pixels>,
    max_height: Option<Pixels>,
    overlay_closable: bool,
    on_dismiss: Option<ModalDismissHandler>,
    child: Option<AnyElement>,
}

impl ModalBoundary {
    /// 基于调用方持有的 `FocusHandle` 与当前 `ThemeTokens` 创建模态边界外壳。
    ///
    /// @author kongweiguang
    pub(crate) fn new(
        id: impl Into<SharedString>,
        focus_handle: &FocusHandle,
        theme: ThemeTokens,
    ) -> Self {
        let id = id.into();
        let trap_id = SharedString::from(format!("{id}-focus-trap"));
        Self {
            id,
            trap_id,
            focus_handle: focus_handle.clone(),
            theme,
            max_width: None,
            height: None,
            max_height: None,
            overlay_closable: true,
            on_dismiss: None,
            child: None,
        }
    }

    /// 显式覆盖焦点陷阱元素 ID，兼容既有验收选择器。
    ///
    /// @author kongweiguang
    pub(crate) fn trap_id(mut self, id: impl Into<SharedString>) -> Self {
        self.trap_id = id.into();
        self
    }

    /// 设置模态主体最大宽度。
    ///
    /// @author kongweiguang
    pub(crate) fn max_width(mut self, width: Pixels) -> Self {
        self.max_width = Some(width);
        self
    }

    /// 设置模态主体固定高度（内容区内部自行滚动）。
    ///
    /// @author kongweiguang
    pub(crate) fn height(mut self, height: Pixels) -> Self {
        self.height = Some(height);
        self
    }

    /// 设置模态主体最大高度，配合窄/矮窗口避免越界。
    ///
    /// @author kongweiguang
    pub(crate) fn max_height(mut self, height: Pixels) -> Self {
        self.max_height = Some(height);
        self
    }

    /// 控制点击遮罩空白处是否触发关闭；涉及不可逆确认或未保存门禁时可设为 `false`。
    ///
    /// @author kongweiguang
    pub(crate) fn overlay_closable(mut self, closable: bool) -> Self {
        self.overlay_closable = closable;
        self
    }

    /// 绑定 Escape 或遮罩点击的统一关闭请求回调；回调内应继续遵守脏稿确认与防重入规则。
    ///
    /// @author kongweiguang
    pub(crate) fn on_dismiss(mut self, handler: impl Fn(&mut Window, &mut App) + 'static) -> Self {
        self.on_dismiss = Some(Rc::new(handler));
        self
    }

    /// 设置模态内容树。
    ///
    /// @author kongweiguang
    pub(crate) fn child(mut self, child: impl IntoElement) -> Self {
        self.child = Some(child.into_any_element());
        self
    }
}

impl RenderOnce for ModalBoundary {
    /// 纯声明式渲染模态遮罩、表面、焦点陷阱与 Escape 拦截，绝不在 render 期变更实体状态。
    ///
    /// @author kongweiguang
    fn render(self, _: &mut Window, _: &mut App) -> impl IntoElement {
        let theme = self.theme;
        let overlay_dismiss = if self.overlay_closable {
            self.on_dismiss.clone()
        } else {
            None
        };
        let escape_dismiss = self.on_dismiss;

        let surface_id = SharedString::from(format!("{}-surface", self.id));
        let backdrop = div()
            .id(self.id)
            .absolute()
            .inset_0()
            .size_full()
            .occlude()
            .p(theme.metrics.panel_padding)
            .flex()
            .items_center()
            .justify_center()
            .bg(theme.dialog_scrim)
            .when_some(overlay_dismiss, |this, dismiss| {
                this.on_click(move |_, window, cx| dismiss(window, cx))
            });

        let surface = div()
            .id(surface_id)
            .role(Role::Dialog)
            .w_full()
            .min_w(px(0.))
            .min_h(px(0.))
            .when_some(self.max_width, |this, width| this.max_w(width))
            .when_some(self.height, |this, height| this.h(height))
            .when_some(self.max_height, |this, height| this.max_h(height))
            .occlude()
            .flex()
            .flex_col()
            .overflow_hidden()
            .rounded(theme.radius_dialog)
            .border_1()
            .border_color(theme.border)
            .bg(theme.floating_surface)
            .key_context("ModalBoundary")
            .on_click(|_, _, cx| cx.stop_propagation())
            .when_some(escape_dismiss, |this, dismiss| {
                this.on_key_down(
                    move |event: &KeyDownEvent, window: &mut Window, cx: &mut App| {
                        if event.keystroke.key == "escape" && !event.keystroke.modifiers.modified()
                        {
                            window.prevent_default();
                            cx.stop_propagation();
                            dismiss(window, cx);
                        }
                    },
                )
            })
            .when_some(self.child, |this, child| this.child(child))
            .focus_trap(self.trap_id, &self.focus_handle);

        ui_backdrop::modal_backdrop(
            backdrop.child(ui_backdrop::floating_surface(
                surface,
                theme,
                theme.radius_dialog,
            )),
            theme,
        )
    }
}

#[cfg(test)]
#[path = "../../tests/unit/primitives_modal_boundary.rs"]
mod tests;
