//! The right rail represents the shared interface and interactive style of the main menu. The content and actions of each item are still maintained by their respective functional modules.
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

/// A test and debugging selector has been added to the Kerminal overlay menu interface, afin preventing the hardcoding of business-specific identifiers within the vendored `gpui-component` code.
///
/// @author kongweiguang
fn with_popup_menu_debug_selector(surface: gpui_kit::AnyElement) -> gpui_kit::AnyElement {
    div()
        .debug_selector(|| "rr-popup-menu".into())
        .child(surface)
        .into_any_element()
}

/// The drop-down menu allows for persistent selection by checking or selecting options. Hovering over an option keeps it in a neutral state. The keyboard interactions are still managed by the Kit.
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

/// The width and height of the Agent Selector adjust accordingly as the text scales, ensuring it does not exceed the boundaries of the narrow right rail. The left margin of each entry is aligned with the trigger icon.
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

/// Right-click to reuse shared font size, line height, and neutral hover effects. This ensures that the object’s range and width constraints remain unchanged during calls.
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

/// Bookmarks retain both the title and any nested delete actions. When the text is enlarged, the width also increases accordingly, but this increase does not exceed the boundaries of the current viewport.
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

/// The file view uses a standard menu layout, with options being displayed on the right side. This prevents the font size from suddenly becoming too large when multiple options are displayed in the same area.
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

/// The upload action shares the text from the regular menu with the hit areas. This does not result in the creation of any unnecessary persistent checkboxes.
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

/// The glass background, borders, and text levels of the menu are all grouped under one refinement to avoid overlapping with the main layout.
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

/// The margins and line spacing within the unified menu have been adjusted to ensure that the containers maintain their natural width and scrolling behavior.
///
/// @author kongweiguang
fn items_style(padding: Pixels) -> StyleRefinement {
    div().p(padding).gap_y(px(0.)).style().clone()
}

/// The selection and command menus share the same row height, allowing for natural expansion of multiple lines of content without squeezing the space allocated for checkboxes on the right side.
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

/// The Agent menu reserves only the space needed for its icon compound content; outer padding matches other menus' density.
///
/// @author kongweiguang
fn agent_items_style(theme: ThemeTokens) -> StyleRefinement {
    items_style(theme.metrics.gap / 2.)
}

/// Command items use a shared density and adaptive line height. When text is enlarged, the entire hit area remains intact.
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

/// The file view item uses the same geometry as the standard command line interface, thereby avoiding the need to reduce the size of enlarged text due to fixed line heights.
///
/// @author kongweiguang
fn file_view_item_style(theme: ThemeTokens) -> StyleRefinement {
    context_item_style(theme)
}

/// The selected items use the same semantic structure as the current theme. No brand-specific colors are used to indicate checked items or focus on certain parts of the menu.
///
/// @author kongweiguang
fn active_item_style(theme: ThemeTokens) -> StyleRefinement {
    div()
        .bg(theme.surface_selected())
        .text_color(theme.selected_foreground)
        .style()
        .clone()
}

/// When the File menu item is hovered over, it maintains its neutral background color. This allows the selected values to stand out clearly.
///
/// @author kongweiguang
fn file_hover_style(theme: ThemeTokens) -> StyleRefinement {
    div()
        .bg(theme.surface_hover())
        .text_color(theme.foreground)
        .style()
        .clone()
}

/// The view mode continues to use the same theme for selected colors and foreground color, so that it doesn’t get overwritten by the mouse hover effect.
///
/// @author kongweiguang
fn file_view_selected_style(theme: ThemeTokens) -> StyleRefinement {
    div()
        .bg(theme.surface_selected())
        .text_color(theme.selected_foreground)
        .style()
        .clone()
}

/// Right-clicking only triggers a subtle, theme-neutral hover effect; regular commands are not considered as actual actions.
///
/// @author kongweiguang
fn context_hover_style(theme: ThemeTokens) -> StyleRefinement {
    div()
        .bg(theme.context_menu_hover_surface())
        .text_color(theme.foreground)
        .style()
        .clone()
}

/// When the number of static dropdown options reaches this threshold, searching will be enabled automatically. This prevents unnecessary search bars from appearing in short lists, thereby making it easier to navigate through long lists.
///
/// @author kongweiguang
pub(crate) const SEARCHABLE_STATIC_SELECT_THRESHOLD: usize = 6;

/// A unified searchable dropdown interface is provided for easy access to various options. Dynamic data elements (such as hosts, network cards, keys) are integrated with static lists, allowing users to work with both types of information in a consistent manner.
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

/// Unified render dropdown selector: Automatically inject localized search placeholders and keyword highlights when searching, with standardized interaction controls for single-source interactions.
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

/// Perform case-insensitive “all-term-match” searches by using empty fields as keywords. It supports searching for values based on names, IP addresses, groups, or other fields simultaneously.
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

/// The separator line uses the same thin border as the main text, with a 4px spacing between elements.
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

/// The popover status managed by the business side and the controlled popover status that triggers
/// interactions; based on the native `gpui_base::Popup` combination, it holds `DeferredPopover`
/// registration and pre-focus restoration, and is automatically released when the element state is
/// destroyed.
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
    /// Initialize the popover in a closed state, allocating only its own focus container without registering a global deferred context in advance.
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

    /// Event callbacks (external clicks, Escape, `PopupMenu` DismissEvent) call this method to
    /// synchronize the popover's hiding and regain the previous focus. This ensures that subsequent
    /// deferred routing actions (such as opening modal windows) can take over the focus after the
    /// focus is restored.
    ///
    /// @author kongweiguang
    pub(crate) fn dismiss(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.open {
            self.transition_to(false, true, window, cx);
        }
    }

    /// Synchronized with the external controlled `open` during the rendering period. Focus transfer is delayed until the end of the frame, to avoid conflicts with data reporting in this frame.
    ///
    /// @author kongweiguang
    fn sync_open(&mut self, open: bool, window: &mut Window, cx: &mut Context<Self>) {
        self.transition_to(open, false, window, cx);
    }

    /// It handles the expansion/collapse conversion, `DeferredPopover` lifecycle, and focus restoration processes uniformly.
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

    /// The focus will be moved after expansion only when the target handle is explicitly bound by the business side, to avoid taking away the keyboard focus from self-focusing content such as `PopupMenu`.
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

    /// When the Escape key is pressed within the content area, the controlled popover will be hidden.
    ///
    /// @author kongweiguang
    fn on_action_cancel(&mut self, _: &Cancel, window: &mut Window, cx: &mut Context<Self>) {
        self.dismiss(window, cx);
    }
}

/// Based on the native `gpui_base::Popup` controlled popover: No `on_mouse_down` switching is
/// performed when triggering events. This feature is suitable for search anchors in input boxes
/// (the cursor remains positioned after clicking the input box) and draggable toolbar buttons (the
/// menu does not pop up accidentally when the button is pressed).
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
    /// Create a controlled popover using the original trigger element; the trigger retains all interactions such as mouse down, click, drag, and focus input.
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

    /// Set the popover anchor angle. The default value is `Anchor::TopLeft` (located below the trigger and aligned to the left).
    ///
    /// @author kongweiguang
    pub(crate) fn anchor(mut self, anchor: Anchor) -> Self {
        self.anchor = anchor;
        self
    }

    /// Set the spacing between the popover and the trigger (in pixels).
    ///
    /// @author kongweiguang
    pub(crate) fn offset(mut self, offset: Pixels) -> Self {
        self.offset = offset;
        self
    }

    /// When there is insufficient space, it is allowed to flip along the anchored edge to the side opposite to the trigger.
    ///
    /// @author kongweiguang
    pub(crate) fn auto_flip(mut self) -> Self {
        self.auto_flip = true;
        self
    }

    /// Bind the external controlled expansion state.
    ///
    /// @author kongweiguang
    pub(crate) fn open(mut self, open: bool) -> Self {
        self.open = open;
        self
    }

    /// Controls whether to apply the `gpui-component` standard for popover surfaces and padding; set it to `false` when using the `PopupMenu` surface.
    ///
    /// @author kongweiguang
    pub(crate) fn appearance(mut self, appearance: bool) -> Self {
        self.appearance = appearance;
        self
    }

    /// Controls whether to listen for external click events on the content container. If the click occurs within the trigger’s own area, it will be allowed to proceed without interrupting the cursor position.
    ///
    /// @author kongweiguang
    pub(crate) fn overlay_closable(mut self, closable: bool) -> Self {
        self.overlay_closable = closable;
        self
    }

    /// Specify the handle of the focus that should be set after expansion (such as an external search input box); if not specified, the content component will manage the focus itself.
    ///
    /// @author kongweiguang
    pub(crate) fn track_focus(mut self, handle: &FocusHandle) -> Self {
        self.tracked_focus_handle = Some(handle.clone());
        self
    }

    /// Register an event handler that triggers a business synchronization callback when external clicks or Escape events occur.
    ///
    /// @author kongweiguang
    pub(crate) fn on_dismiss(mut self, callback: impl Fn(&mut Window, &mut App) + 'static) -> Self {
        self.on_dismiss = Some(Rc::new(callback));
        self
    }

    /// Provides a builder for rendering content when expanded, and is called only when `open == true` is true.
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
    /// Reusing the native `gpui_base::Popup` mechanism allows for precise measurement of triggers, delayed rendering, and constraints based on viewport boundaries. This also helps to isolate any clicks that occur within the trigger itself.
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
