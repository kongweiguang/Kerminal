//! main 右栏菜单的共享表面与交互态样式；条目内容和动作仍归各自功能模块维护。
//!
//! @author kongweiguang

use std::{cell::Cell, rc::Rc};

use gpui_kit::{
    Anchor, AnyElement, App, Bounds, Context, ElementId, Entity, FocusHandle, Hsla, IntoElement,
    KeyDownEvent, Pixels, RenderOnce, Role, StyleRefinement, Styled, Window,
    base::{DeferredPopover, GlobalState, Popup, StyledExt as _, actions::Cancel, v_flex},
    component::{
        Side, ThemeStyled as _,
        menu::PopupMenu,
        searchable_list::{SearchableListItem, SearchableVec},
        select::{Select, SelectState},
    },
    div,
    prelude::*,
    px,
};

use crate::{theme::ThemeTokens, ui_backdrop};

#[cfg(test)]
#[path = "../tests/unit/context_menu_dispatch.rs"]
mod context_menu_dispatch;

/// 为 Kerminal 浮层菜单表面统一附加测试调试选择器，避免在 vendored `gpui-component` 中硬编码业务标识。
///
/// @author kongweiguang
fn with_popup_menu_debug_selector(surface: gpui_kit::AnyElement) -> gpui_kit::AnyElement {
    div()
        .debug_selector(|| "rr-popup-menu".into())
        .child(surface)
        .into_any_element()
}

/// 下拉菜单通过勾选和选中底色表达持久选择，悬停保持中性，键盘行为仍由 Kit 管理。
///
/// @author kongweiguang
pub(crate) fn dropdown_menu(menu: PopupMenu, theme: ThemeTokens) -> PopupMenu {
    let active = active_item_style(theme);
    menu.check_side(Side::Right)
        .surface_style(surface_style(theme, theme.floating_surface))
        .items_style(items_style(theme.metrics.gap / 2.))
        .item_style(dropdown_item_style(theme))
        .item_checked_style(active.clone())
        .item_hover_style(file_hover_style(theme))
        .separator_style(separator_style(theme))
        .max_h(px(256.))
        .scrollable(true)
        .render_surface(move |surface, _, _| {
            with_popup_menu_debug_selector(ui_backdrop::floating_surface(
                surface,
                theme,
                theme.radius,
            ))
        })
}

/// Agent 选择器随文字缩放调整宽度与高度上限，在窄右栏不越界；条目左边距与触发器图标对齐。
///
/// @author kongweiguang
pub(crate) fn agent_launcher_menu(menu: PopupMenu, theme: ThemeTokens) -> PopupMenu {
    let scale = theme.text_body.as_f32() / 14.;
    dropdown_menu(menu, theme)
        .min_w(px(220. * scale))
        .max_w(px(320. * scale))
        .max_h(px(320. * scale))
        .scrollable(true)
        .items_style(agent_items_style(theme))
        .item_style(
            div()
                .refine_style(&dropdown_item_style(theme))
                .px(theme.metrics.gap)
                .style()
                .clone(),
        )
}

/// 右键命令复用共享字号、行高和中性悬停，保留调用方的对象范围与宽度约束。
///
/// @author kongweiguang
pub(crate) fn context_menu(
    menu: PopupMenu,
    theme: ThemeTokens,
    fixed_width: Option<Pixels>,
) -> PopupMenu {
    let menu = menu
        .check_side(Side::Right)
        .surface_style(surface_style(theme, theme.context_menu_surface()))
        .items_style(items_style(theme.metrics.gap / 2.))
        .item_style(context_item_style(theme))
        .item_hover_style(context_hover_style(theme))
        .separator_style(separator_style(theme))
        .render_surface(move |surface, _, _| {
            with_popup_menu_debug_selector(ui_backdrop::context_menu_surface(surface, theme))
        });
    if let Some(width) = fixed_width {
        menu.min_w(width).max_w(width)
    } else {
        menu
    }
}

/// 书签保留标题和嵌套删除动作，文字放大时宽度同步增长，但不越过当前视口。
///
/// @author kongweiguang
pub(crate) fn file_bookmark_menu(
    menu: PopupMenu,
    theme: ThemeTokens,
    viewport_width: Pixels,
) -> PopupMenu {
    let scale = theme.text_body.as_f32() / 14.;
    let width = px((viewport_width.as_f32() - 16.).clamp(0., 320. * scale));
    menu.min_w(width)
        .max_w(width)
        .surface_style(surface_style(theme, theme.floating_surface))
        .items_style(items_style(theme.metrics.gap / 2.))
        .item_hover_style(file_hover_style(theme))
        .render_surface(move |surface, _, _| {
            with_popup_menu_debug_selector(ui_backdrop::floating_surface(
                surface,
                theme,
                theme.radius,
            ))
        })
}

/// 文件视图使用普通菜单几何和右侧勾选，避免同一区域的选项突然放大字号。
///
/// @author kongweiguang
pub(crate) fn file_view_menu(menu: PopupMenu, theme: ThemeTokens) -> PopupMenu {
    let width = px(160. * theme.text_body.as_f32() / 14.);
    menu.check_side(Side::Right)
        .min_w(width)
        .max_w(width)
        .surface_style(surface_style(theme, theme.floating_surface))
        .items_style(items_style(theme.metrics.gap / 2.))
        .item_style(file_view_item_style(theme))
        .item_checked_style(file_view_selected_style(theme))
        .item_hover_style(file_hover_style(theme))
        .render_surface(move |surface, _, _| {
            with_popup_menu_debug_selector(ui_backdrop::floating_surface(
                surface,
                theme,
                theme.radius,
            ))
        })
}

/// 上传动作共享普通菜单的文字与命中区，不增加无意义的持久勾选列。
///
/// @author kongweiguang
pub(crate) fn file_upload_menu(menu: PopupMenu, theme: ThemeTokens) -> PopupMenu {
    let width = px(176. * theme.text_body.as_f32() / 14.);
    menu.min_w(width)
        .max_w(width)
        .surface_style(surface_style(theme, theme.floating_surface))
        .items_style(items_style(theme.metrics.gap / 2.))
        .item_style(context_item_style(theme))
        .item_hover_style(file_hover_style(theme))
        .render_surface(move |surface, _, _| {
            with_popup_menu_debug_selector(ui_backdrop::floating_surface(
                surface,
                theme,
                theme.radius,
            ))
        })
}

/// 菜单的玻璃背景、边界和文字层级集中在一个 refinement 中以避免覆盖焦点布局。
///
/// @author kongweiguang
fn surface_style(theme: ThemeTokens, background: Hsla) -> StyleRefinement {
    div()
        .overflow_hidden()
        .rounded(theme.radius)
        .border_1()
        .border_color(theme.border)
        .bg(background)
        .text_color(theme.foreground)
        .text_size(theme.text_body)
        .line_height(theme.text_body * 1.5)
        .shadow_lg()
        .style()
        .clone()
}

/// 统一菜单内边距和行间距，保留容器自有宽度与滚动行为。
///
/// @author kongweiguang
fn items_style(padding: Pixels) -> StyleRefinement {
    div().p(padding).gap_y(px(0.)).style().clone()
}

/// 选择和命令菜单共享密度行高，允许多行内容自然增长，不挤压右侧勾选空间。
///
/// @author kongweiguang
fn dropdown_item_style(theme: ThemeTokens) -> StyleRefinement {
    div()
        .h_auto()
        .min_h(theme.metrics.row_height)
        .px(theme.metrics.gap)
        .py(theme.metrics.gap / 2.)
        .rounded(theme.control_radius)
        .gap_x(theme.metrics.gap)
        .text_size(theme.text_body)
        .line_height(theme.text_body * 1.5)
        .style()
        .clone()
}

/// Agent 菜单仅保留图标复合内容需要的空间，外围留白跟随其它菜单的密度。
///
/// @author kongweiguang
fn agent_items_style(theme: ThemeTokens) -> StyleRefinement {
    items_style(theme.metrics.gap / 2.)
}

/// 命令项采用共享密度和自适应行高，文字放大后保留完整命中区。
///
/// @author kongweiguang
fn context_item_style(theme: ThemeTokens) -> StyleRefinement {
    div()
        .h_auto()
        .min_h(theme.metrics.row_height)
        .px(theme.metrics.gap)
        .py(theme.metrics.gap / 2.)
        .rounded(theme.control_radius)
        .gap_x(theme.metrics.gap)
        .text_size(theme.text_body)
        .line_height(theme.text_body * 1.5)
        .style()
        .clone()
}

/// 文件视图项复用普通命令行几何，避免固定行高裁掉放大的文字。
///
/// @author kongweiguang
fn file_view_item_style(theme: ThemeTokens) -> StyleRefinement {
    context_item_style(theme)
}

/// 选中项复用当前主题语义，不以品牌色文字替代菜单的勾选与键盘焦点。
///
/// @author kongweiguang
fn active_item_style(theme: ThemeTokens) -> StyleRefinement {
    div()
        .bg(theme.surface_selected())
        .text_color(theme.selected_foreground)
        .style()
        .clone()
}

/// 文件菜单悬停保持 main 的中性底色，让勾选值单独表达持久选择。
///
/// @author kongweiguang
fn file_hover_style(theme: ThemeTokens) -> StyleRefinement {
    div()
        .bg(theme.surface_hover())
        .text_color(theme.foreground)
        .style()
        .clone()
}

/// 视图模式选中态沿用主题选中色和前景色，避免被鼠标 hover 状态覆盖。
///
/// @author kongweiguang
fn file_view_selected_style(theme: ThemeTokens) -> StyleRefinement {
    div()
        .bg(theme.surface_selected())
        .text_color(theme.selected_foreground)
        .style()
        .clone()
}

/// 右键操作只使用浅/深主题中性的低透明 hover，不把普通命令表现为主操作。
///
/// @author kongweiguang
fn context_hover_style(theme: ThemeTokens) -> StyleRefinement {
    div()
        .bg(theme.context_menu_hover_surface())
        .text_color(theme.foreground)
        .style()
        .clone()
}

/// 静态下拉选项达到该阈值时默认开启搜索，避免短列表多出搜索栏而长列表翻找困难。
///
/// @author kongweiguang
pub(crate) const SEARCHABLE_STATIC_SELECT_THRESHOLD: usize = 6;

/// 构造统一的可搜索下拉状态；动态数据（如主机、网卡、密钥）和长静态列表共享同一组件体验。
///
/// @author kongweiguang
pub(crate) fn select_state<T>(
    items: Vec<T>,
    searchable: bool,
    window: &mut Window,
    cx: &mut Context<SelectState<SearchableVec<T>>>,
) -> SelectState<SearchableVec<T>>
where
    T: SearchableListItem + 'static,
    T::Value: PartialEq + Clone,
{
    SelectState::new(SearchableVec::new(items), None, window, cx).searchable(searchable)
}

/// 统一渲染下拉选择器：开启搜索时自动注入本地化搜索占位符与关键字高亮，单一来源控制交互规范。
///
/// @author kongweiguang
pub(crate) fn searchable_select<T>(
    state: &Entity<SelectState<SearchableVec<T>>>,
    searchable: bool,
) -> Select<SearchableVec<T>>
where
    T: SearchableListItem + 'static,
    T::Value: PartialEq + Clone,
{
    Select::new(state).w_full().when(searchable, |select| {
        select
            .search_placeholder(crate::locale::text("搜索…", "Search…"))
            .highlight_matches(true)
    })
}

/// 按空白分词执行不区分大小写的“全部词项命中”匹配，支持同时搜索名称、IP、分组或值字段。
///
/// @author kongweiguang
pub(crate) fn matches_multi_term_query(
    query: &str,
    primary: &str,
    secondary: Option<&str>,
) -> bool {
    let trimmed = query.trim();
    if trimmed.is_empty() {
        return true;
    }
    let primary_lower = primary.to_lowercase();
    let secondary_lower = secondary.map(str::to_lowercase);
    trimmed.split_whitespace().all(|term| {
        let term = term.to_lowercase();
        primary_lower.contains(&term)
            || secondary_lower
                .as_deref()
                .is_some_and(|extra| extra.contains(&term))
    })
}

/// 分隔线沿用 main 的细边界和 4px 上下间距。
///
/// @author kongweiguang
fn separator_style(theme: ThemeTokens) -> StyleRefinement {
    div()
        .h(px(1.))
        .mx(px(6.))
        .my(px(4.))
        .border_b(px(1.))
        .border_color(theme.border)
        .style()
        .clone()
}

type ControlledPopupDismiss = Rc<dyn Fn(&mut Window, &mut App)>;
type ControlledPopupContent =
    Box<dyn FnOnce(&Entity<ControlledPopupState>, &mut Window, &mut App) -> AnyElement>;

/// 由业务方管理展开状态与触发交互的受控弹层状态；基于原生 `gpui_base::Popup` 组合，
/// 持有 `DeferredPopover` 登记与前置焦点恢复，并在 element state 销毁时自动释放。
///
/// @author kongweiguang
pub(crate) struct ControlledPopupState {
    focus_handle: FocusHandle,
    tracked_focus_handle: Option<FocusHandle>,
    previous_focus_handle: Option<FocusHandle>,
    open: bool,
    on_dismiss: Option<ControlledPopupDismiss>,
    deferred_context: Option<DeferredPopover>,
}

impl ControlledPopupState {
    /// 初始化关闭态受控弹层，仅分配自身焦点容器而不提前登记全局 deferred context。
    ///
    /// @author kongweiguang
    fn new(cx: &mut App) -> Self {
        Self {
            focus_handle: cx.focus_handle(),
            tracked_focus_handle: None,
            previous_focus_handle: None,
            open: false,
            on_dismiss: None,
            deferred_context: None,
        }
    }

    /// 事件回调（外部点击、Escape、`PopupMenu` DismissEvent）调用此方法同步收起弹层并归还前置焦点，
    /// 保证后续 deferred 路由动作（如打开模态框）在焦点恢复之后再接管焦点。
    ///
    /// @author kongweiguang
    pub(crate) fn dismiss(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.open {
            self.transition_to(false, true, window, cx);
        }
    }

    /// 在 render 期与外部受控 `open` 同步；焦点转移延后到帧尾执行，避免与本帧无障碍树上报冲突。
    ///
    /// @author kongweiguang
    fn sync_open(&mut self, open: bool, window: &mut Window, cx: &mut Context<Self>) {
        self.transition_to(open, false, window, cx);
    }

    /// 统一处理展开/收起转换、`DeferredPopover` 生命周期及前置焦点恢复。
    ///
    /// @author kongweiguang
    fn transition_to(
        &mut self,
        opening: bool,
        announce: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.open == opening {
            return;
        }
        if opening {
            self.previous_focus_handle = window.focused(cx);
        }
        self.open = opening;
        self.deferred_context = opening.then(|| GlobalState::register_deferred_popover(cx));

        let restore = if self.open {
            None
        } else {
            let previous = self.previous_focus_handle.take();
            self.focus_handle
                .contains_focused(window, cx)
                .then_some(previous)
        };

        if announce {
            self.move_focus(self.open, restore, window, cx);
        } else {
            let state = cx.entity().downgrade();
            let opening = self.open;
            window.defer(cx, move |window, cx| {
                let _ = state.update(cx, |state, cx| {
                    state.move_focus(opening, restore, window, cx);
                });
            });
        }

        if announce
            && !opening
            && let Some(callback) = self.on_dismiss.as_ref()
        {
            callback(window, cx);
        }
        cx.notify();
    }

    /// 仅在业务方显式绑定目标句柄时于展开后移动焦点，避免抢走 `PopupMenu` 等自聚焦内容的键盘焦点。
    ///
    /// @author kongweiguang
    fn move_focus(
        &self,
        opening: bool,
        restore: Option<Option<FocusHandle>>,
        window: &mut Window,
        cx: &mut App,
    ) {
        if self.open != opening {
            return;
        }
        if opening {
            if let Some(target) = self.tracked_focus_handle.as_ref() {
                target.focus(window, cx);
            }
            return;
        }
        match restore {
            Some(Some(previous)) if previous.is_rendered(window) => previous.focus(window, cx),
            Some(_)
                if self.focus_handle.contains_focused(window, cx)
                    || window
                        .focused(cx)
                        .is_some_and(|focused| !focused.is_rendered(window)) =>
            {
                window.blur(cx);
            }
            Some(_) | None => {}
        }
    }

    /// 内容区内按 Escape 时收起受控弹层。
    ///
    /// @author kongweiguang
    fn on_action_cancel(&mut self, _: &Cancel, window: &mut Window, cx: &mut Context<Self>) {
        self.dismiss(window, cx);
    }
}

/// 基于原生 `gpui_base::Popup` 的受控锚定弹层：不向触发器注入 `on_mouse_down` 切换，
/// 适用于输入框搜索锚点（点击输入框定位光标不关闭）与可拖拽工具栏按钮（按下拖动不误弹菜单）。
///
/// @author kongweiguang
#[derive(IntoElement)]
pub(crate) struct ControlledPopup {
    id: ElementId,
    style: StyleRefinement,
    anchor: Anchor,
    offset: Pixels,
    auto_flip: bool,
    open: bool,
    appearance: bool,
    overlay_closable: bool,
    tracked_focus_handle: Option<FocusHandle>,
    on_dismiss: Option<ControlledPopupDismiss>,
    trigger: AnyElement,
    content: Option<ControlledPopupContent>,
}

impl ControlledPopup {
    /// 以原生触发元素创建受控锚定弹层；触发器完全保留自身的鼠标按下、点击、拖拽与输入焦点交互。
    ///
    /// @author kongweiguang
    pub(crate) fn new(id: impl Into<ElementId>, trigger: impl IntoElement) -> Self {
        Self {
            id: id.into(),
            style: StyleRefinement::default(),
            anchor: Anchor::TopLeft,
            offset: px(0.),
            auto_flip: false,
            open: false,
            appearance: true,
            overlay_closable: true,
            tracked_focus_handle: None,
            on_dismiss: None,
            trigger: trigger.into_any_element(),
            content: None,
        }
    }

    /// 设置弹层锚定角，默认 `Anchor::TopLeft`（位于触发器下方并左对齐）。
    ///
    /// @author kongweiguang
    pub(crate) fn anchor(mut self, anchor: Anchor) -> Self {
        self.anchor = anchor;
        self
    }

    /// 设置弹层与触发器之间的间距（像素）。
    ///
    /// @author kongweiguang
    pub(crate) fn offset(mut self, offset: Pixels) -> Self {
        self.offset = offset;
        self
    }

    /// 空间不足时允许沿锚定边翻转到触发器相反侧。
    ///
    /// @author kongweiguang
    pub(crate) fn auto_flip(mut self) -> Self {
        self.auto_flip = true;
        self
    }

    /// 绑定外部受控展开状态。
    ///
    /// @author kongweiguang
    pub(crate) fn open(mut self, open: bool) -> Self {
        self.open = open;
        self
    }

    /// 控制是否应用 `gpui-component` 标准 popover 表面与内边距；挂载自带表面的 `PopupMenu` 时设为 `false`。
    ///
    /// @author kongweiguang
    pub(crate) fn appearance(mut self, appearance: bool) -> Self {
        self.appearance = appearance;
        self
    }

    /// 控制是否在内容容器上监听外部点击收起；点击落在触发器自身区域内时自动放行，不打断输入光标定位。
    ///
    /// @author kongweiguang
    pub(crate) fn overlay_closable(mut self, closable: bool) -> Self {
        self.overlay_closable = closable;
        self
    }

    /// 指定展开后应聚焦的焦点句柄（如外置搜索输入框）；未设置时由内容组件自行管理焦点。
    ///
    /// @author kongweiguang
    pub(crate) fn track_focus(mut self, handle: &FocusHandle) -> Self {
        self.tracked_focus_handle = Some(handle.clone());
        self
    }

    /// 注册外部点击或 Escape 触发收起时的业务同步回调。
    ///
    /// @author kongweiguang
    pub(crate) fn on_dismiss(mut self, callback: impl Fn(&mut Window, &mut App) + 'static) -> Self {
        self.on_dismiss = Some(Rc::new(callback));
        self
    }

    /// 提供展开时渲染的内容构建器，仅在 `open == true` 时调用。
    ///
    /// @author kongweiguang
    pub(crate) fn content<F, E>(mut self, content: F) -> Self
    where
        E: IntoElement,
        F: FnOnce(&Entity<ControlledPopupState>, &mut Window, &mut App) -> E + 'static,
    {
        self.content = Some(Box::new(move |state, window, cx| {
            content(state, window, cx).into_any_element()
        }));
        self
    }
}

impl Styled for ControlledPopup {
    fn style(&mut self) -> &mut StyleRefinement {
        &mut self.style
    }
}

impl RenderOnce for ControlledPopup {
    /// 复用原生 `gpui_base::Popup` 完成触发器测量、延迟绘制与视口边界约束，并隔离触发器内部点击。
    ///
    /// @author kongweiguang
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let state =
            window.use_keyed_state(self.id.clone(), cx, |_, cx| ControlledPopupState::new(cx));
        state.update(cx, |state, cx| {
            state.tracked_focus_handle = self.tracked_focus_handle;
            state.on_dismiss = self.on_dismiss;
            state.sync_open(self.open, window, cx);
        });

        let open = state.read(cx).open;
        let focus_handle = state.read(cx).focus_handle.clone();
        let parent_view_id = window.current_view();
        let trigger_bounds: Rc<Cell<Option<Bounds<Pixels>>>> = Rc::new(Cell::new(None));
        let observed_trigger_bounds = trigger_bounds.clone();

        let popup = Popup::new(self.id, self.trigger)
            .refine_style(&self.style)
            .anchor(self.anchor)
            .offset(self.offset)
            .when(self.auto_flip, |popup| popup.auto_flip())
            .on_position(move |_, trigger| observed_trigger_bounds.set(Some(trigger)));

        if !open {
            return popup.into_any_element();
        }

        let body = self.content.map(|build| build(&state, window, cx));
        let surface = v_flex()
            .id("content")
            .role(Role::Dialog)
            .occlude()
            .tab_group()
            .track_focus(&focus_handle)
            .key_context("PopoverContent")
            .on_key_down(|event: &KeyDownEvent, window: &mut Window, _: &mut App| {
                if event.keystroke.key == "enter" && !event.keystroke.modifiers.modified() {
                    window.prevent_default();
                }
            })
            .on_action(window.listener_for(&state, ControlledPopupState::on_action_cancel))
            .when(self.appearance, |this| this.popover_style(cx).p_3())
            .when_some(body, |this, body| this.child(body))
            .when(self.overlay_closable, |this| {
                let state = state.clone();
                this.on_mouse_down_out(move |event, window, cx| {
                    if trigger_bounds
                        .get()
                        .is_some_and(|bounds| bounds.contains(&event.position))
                    {
                        return;
                    }
                    state.update(cx, |state, cx| state.dismiss(window, cx));
                    cx.notify(parent_view_id);
                })
            });

        popup.content(surface).into_any_element()
    }
}
