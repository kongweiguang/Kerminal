//! The popover and grouping list are used to select hosts that are shared by multiple business entries.
//!
//! @author kongweiguang

use std::{collections::BTreeSet, rc::Rc};

use gpui_kit::{
    AnyElement, App, Context, ElementId, FocusHandle, IntoElement, MouseButton, RenderOnce,
    ScrollHandle, SharedString, StyleRefinement, Window,
    assets::IconName,
    base::{Selectable, TestSupportExt},
    component::{
        Disableable as _, Sizable as _,
        button::{Button, ButtonVariants as _},
        input::{Enter, Input, InputState},
        popover::{Popover, PopoverState},
        spinner::Spinner,
    },
    div,
    prelude::*,
    px,
};

use crate::theme::ThemeTokens;
use kerminal_core::model::{
    identity::{PaneId, SessionId, TabId},
    workspace::SplitDirection,
};

/// Each row only contains the typed target provided by the caller. The general view does not read credentials or establish connections.
#[derive(Clone)]
pub(crate) struct HostPickerOption<T> {
    pub(crate) key: SharedString,
    pub(crate) target: T,
    pub(crate) title: SharedString,
    pub(crate) detail: Option<SharedString>,
    pub(crate) group_id: Option<String>,
}

/// The caller should pass the groups in the order specified by the navigation system. The lists will be arranged in the same order as they are stored in the directory structure.
#[derive(Clone)]
pub(crate) struct HostPickerGroup {
    pub(crate) id: String,
    pub(crate) title: SharedString,
}

/// The status is determined by the business owner. Retries are still handled by the respective owners.
#[derive(Clone)]
pub(crate) enum HostPickerListMessage {
    Loading(SharedString),
    Error(SharedString),
    Empty(SharedString),
}

/// The multi-choice list is presented in a row of identities assigned to the business owner. Each group is represented by a row of host keys that are currently visible within that group.
///
/// The list does not save the selected services. Clicking on a certain option will only indicate the available hosts that can apply that service. This helps prevent confusion between hosts that support SFTP or those with certain tags.
///
/// @author kongweiguang
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct HostPickerRowSelection {
    pub(crate) row_key: String,
    pub(crate) host_keys: Vec<String>,
    /// If no old anchor points can be found within the specified range, the owner should set the current row as the new anchor point.
    pub(crate) adopt_anchor: bool,
}

/// Select and include the parsed list of hosts in the callback notifications. Using type aliases helps avoid repeated writing of closure signatures in different places.
pub(crate) type HostPickerRowAction = dyn Fn(HostPickerRowSelection, &mut Window, &mut App);

/// The “Open Selected” callback does not carry any target information. The specific target will be determined by the owner later.
pub(crate) type HostPickerOpenSelectedAction = dyn Fn(&mut Window, &mut App);

/// Select the callback function for switching between slots. This function must be separated from the main actions of the row, to prevent simultaneous activation during the switching process.
pub(crate) type HostPickerToggleAction = dyn Fn(&mut Window, &mut App);

/// In the multi-selection mode, the “owner” determines which items are selected, as well as the anchor points and other actions to be taken. The list simply responsible for determining which items match the criteria and performing the necessary calculations.
///
/// @author kongweiguang
#[derive(Clone)]
pub(crate) struct HostPickerMultiSelect {
    pub(crate) selected_keys: BTreeSet<String>,
    pub(crate) anchor: Option<String>,
    pub(crate) on_toggle: Rc<HostPickerRowAction>,
    pub(crate) on_range: Rc<HostPickerRowAction>,
    pub(crate) on_open_selected: Rc<HostPickerOpenSelectedAction>,
}

/// Only the split pane requests captured by Root are projected, ensuring that adjacent direction buttons do not share the same popover state.
///
/// @author kongweiguang
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct HostPickerPopoverRequest {
    pub(crate) tab_id: TabId,
    pub(crate) pane_id: PaneId,
    pub(crate) source_session_id: SessionId,
    pub(crate) direction: SplitDirection,
    pub(crate) before: bool,
    pub(crate) generation: u64,
}

/// The selection of hosts for popovers follows the typed list of business owners, and is managed by Kit Popover, which also handles focusing and closing of popovers.
///
/// @author kongweiguang
#[derive(Clone)]
pub(crate) struct HostPickerPopoverProjection {
    pub(crate) request: HostPickerPopoverRequest,
    pub(crate) content: gpui_kit::AnyView,
    pub(crate) focus_handle: FocusHandle,
}

/// When the keyboard is highlighted, press the “Option” key to save the changes. If there are any changes during the search process, the system will safely revert back to the first visible item.
///
/// @author kongweiguang
pub(crate) struct HostPickerListKeyboardState {
    active_key: Option<String>,
    scroll: ScrollHandle,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HostPickerKeyAction {
    MoveTo(usize),
    Select,
    Ignore,
}

/// Combining the state of keys, current highlights, and the IME into a list format. During input, direction keys and Enter key functions will remain available for use by the input method.
///
/// @author kongweiguang
fn host_picker_key_action(
    key: &str,
    current_index: usize,
    option_count: usize,
    is_composing: bool,
) -> HostPickerKeyAction {
    if is_composing || option_count == 0 {
        return HostPickerKeyAction::Ignore;
    }

    let current_index = current_index.min(option_count - 1);
    match key.to_ascii_lowercase().as_str() {
        "down" | "arrowdown" => {
            HostPickerKeyAction::MoveTo((current_index + 1).min(option_count - 1))
        }
        "up" | "arrowup" => HostPickerKeyAction::MoveTo(current_index.saturating_sub(1)),
        "enter" => HostPickerKeyAction::Select,
        _ => HostPickerKeyAction::Ignore,
    }
}

impl Default for HostPickerListKeyboardState {
    /// The new list never starts in a selected state, and the scroll handle only serves the visible range of the current popover.
    ///
    /// @author kongweiguang
    fn default() -> Self {
        Self {
            active_key: None,
            scroll: ScrollHandle::new(),
        }
    }
}

type HostPickerSelect<T> = Rc<dyn Fn(T, &mut Window, &mut App)>;

/// The searchable list retains the boundary between target filtering and business-related actions, allowing for unified use of both visual and keyboard interactions.
#[derive(IntoElement)]
pub(crate) struct HostPickerList<T: Clone + 'static> {
    id: SharedString,
    search_input: Option<gpui_kit::Entity<InputState>>,
    external_search_input: bool,
    keyboard_state: Option<gpui_kit::Entity<HostPickerListKeyboardState>>,
    query: String,
    groups: Vec<HostPickerGroup>,
    options: Vec<HostPickerOption<T>>,
    message: Option<HostPickerListMessage>,
    footer: Option<AnyElement>,
    theme: Option<ThemeTokens>,
    multi_select: Option<HostPickerMultiSelect>,
    on_select: HostPickerSelect<T>,
}

impl<T: Clone + 'static> HostPickerList<T> {
    /// It receives strongly typed projections provided by the calling party. The list is filtered locally, but no business operations are handled directly.
    ///
    /// @author kongweiguang
    pub(crate) fn new(
        id: impl Into<SharedString>,
        options: Vec<HostPickerOption<T>>,
        on_select: impl Fn(T, &mut Window, &mut App) + 'static,
    ) -> Self {
        Self {
            id: id.into(),
            search_input: None,
            external_search_input: false,
            keyboard_state: None,
            query: String::new(),
            groups: Vec::new(),
            options,
            message: None,
            footer: None,
            theme: None,
            multi_select: None,
            on_select: Rc::new(on_select),
        }
    }

    /// Reuse the input entities held by the “owner” to avoid the need for re-establishing the focus and input method state at each frame.
    ///
    /// @author kongweiguang
    pub(crate) fn search_input(mut self, input: gpui_kit::Entity<InputState>) -> Self {
        self.search_input = Some(input);
        self
    }

    /// The external search box and the result list share the keyboard state, but the list does not repeatedly mount the same input entity.
    ///
    /// @author kongweiguang
    pub(crate) fn external_search_input(
        mut self,
        input: gpui_kit::Entity<InputState>,
        keyboard_state: gpui_kit::Entity<HostPickerListKeyboardState>,
    ) -> Self {
        self.search_input = Some(input);
        self.external_search_input = true;
        self.keyboard_state = Some(keyboard_state);
        self
    }

    /// Within the list, all summary fields such as name, protocol, address, and group name are matched together.
    ///
    /// @author kongweiguang
    pub(crate) fn query(mut self, query: impl Into<String>) -> Self {
        self.query = query.into();
        self
    }

    /// Adheres to the grouping order used by the calling host’s directory structure.
    ///
    /// @author kongweiguang
    pub(crate) fn groups(mut self, groups: Vec<HostPickerGroup>) -> Self {
        self.groups = groups;
        self
    }

    /// It displays states such as waiting, failure, or no results. The recovery actions are still determined by the business owner.
    ///
    /// @author kongweiguang
    pub(crate) fn message(mut self, message: HostPickerListMessage) -> Self {
        self.message = Some(message);
        self
    }

    /// Click the bottom button to create a new SFTP account or attempt again. This action is controlled by the business owner.
    ///
    /// @author kongweiguang
    pub(crate) fn footer(mut self, footer: impl IntoElement) -> Self {
        self.footer = Some(footer.into_any_element());
        self
    }

    /// Using the token parsed by the owner from the Kit theme context, RenderOnce does not need to forge any window themes.
    ///
    /// @author kongweiguang
    pub(crate) fn theme(mut self, theme: ThemeTokens) -> Self {
        self.theme = Some(theme);
        self
    }

    /// Click on the “Select Multiple Items”, “Group Selection” or “Open Selected Items” options. If these options are not set, the default behavior of clicking to open each item will still apply.
    ///
    /// @author kongweiguang
    pub(crate) fn multi_select(mut self, multi_select: HostPickerMultiSelect) -> Self {
        self.multi_select = Some(multi_select);
        self
    }

    /// Keep the order of options intact, and assign the deleted group data to the ungrouped area.
    ///
    /// @author kongweiguang
    fn grouped_options(&self) -> Vec<(String, SharedString, Vec<HostPickerOption<T>>)> {
        grouped_host_picker_options(&self.options, &self.groups, &self.query)
    }
}

/// The result list shares the same filtering and grouping mechanisms as the external search box,
/// ensuring that the results selected through the keyboard match their order in the list. Query
/// terms are processed in advance, and results are grouped and stored in buckets in a single
/// operation, which avoids the need for complex filtering algorithms in large directories. This
/// reduces the computational cost to O(N) per group, rather than the potentially expensive O(G * N)
/// scenario due to repeated scanning and memory allocation.
///
/// @author kongweiguang
pub(crate) fn grouped_host_picker_options<T: Clone>(
    all_options: &[HostPickerOption<T>],
    groups: &[HostPickerGroup],
    query: &str,
) -> Vec<(String, SharedString, Vec<HostPickerOption<T>>)> {
    let terms = query
        .split_whitespace()
        .map(str::to_lowercase)
        .collect::<Vec<_>>();
    let group_index = groups
        .iter()
        .enumerate()
        .map(|(index, group)| (group.id.as_str(), index))
        .collect::<std::collections::HashMap<_, _>>();
    let mut grouped: Vec<Vec<HostPickerOption<T>>> = vec![Vec::new(); groups.len()];
    let mut ungrouped = Vec::new();
    for option in all_options {
        if let Some(&index) = option
            .group_id
            .as_deref()
            .and_then(|group_id| group_index.get(group_id))
        {
            if option_matches_terms(option, &terms, Some(&groups[index].title)) {
                grouped[index].push(option.clone());
            }
        } else if option_matches_terms(option, &terms, None) {
            ungrouped.push(option.clone());
        }
    }
    let mut result = Vec::with_capacity(groups.len() + usize::from(!ungrouped.is_empty()));
    for (group, options) in groups.iter().zip(grouped) {
        if !options.is_empty() {
            result.push((format!("group:{}", group.id), group.title.clone(), options));
        }
    }
    if !ungrouped.is_empty() {
        result.push((
            "ungrouped".to_owned(),
            crate::locale::text("未分组", "Ungrouped"),
            ungrouped,
        ));
    }
    result
}

/// Switch a group of hosts: Cancel the selection for the entire group; otherwise, fill in the gaps. When a single key is entered in the host row, the selection will be switched accordingly.
///
/// The rules for grouping rows and host rows are the same. The selected results will always be associated with the host key. There is no need to determine whether the result refers to a directory or a host when enabling this feature.
///
/// @author kongweiguang
pub(crate) fn toggled_host_keys(
    selected: &BTreeSet<String>,
    host_keys: &[String],
) -> BTreeSet<String> {
    let mut next = selected.clone();
    let all_selected = !host_keys.is_empty() && host_keys.iter().all(|key| selected.contains(key));
    if all_selected {
        for key in host_keys {
            next.remove(key);
        }
    } else {
        for key in host_keys {
            next.insert(key.clone());
        }
    }
    next
}

/// Calculates the Shift consecutive selection based on the order of visible rows. When the anchor point is hidden, the process reverts to the current row, and the “owner” is set to use the current row as the new anchor point.
///
/// The row sequence is generated from the filtered results of rendering the same frame. Therefore, after searching for changes, invisible hosts will not be secretly added to the selection.
///
/// @author kongweiguang
pub(crate) fn host_picker_range_keys(
    rows: &[(String, Vec<String>)],
    anchor: Option<&str>,
    target_row: &str,
) -> (Vec<String>, bool) {
    let Some(target_index) = rows.iter().position(|(key, _)| key == target_row) else {
        return (Vec::new(), false);
    };
    let anchor_index = anchor.and_then(|anchor| rows.iter().position(|(key, _)| key == anchor));
    let start = anchor_index.unwrap_or(target_index);
    let (low, high) = if start <= target_index {
        (start, target_index)
    } else {
        (target_index, start)
    };
    let mut seen = BTreeSet::new();
    let mut keys = Vec::new();
    for (_, host_keys) in &rows[low..=high] {
        for key in host_keys {
            if seen.insert(key.clone()) {
                keys.push(key.clone());
            }
        }
    }
    (keys, anchor_index.is_none())
}

/// Select the slots whose states are the same as those of the main row elements. Marking a minus sign next to some items prevents accidental selection of the entire group.
///
/// The action of clicking on the slots will be triggered only when necessary. The “open” action of the rows will not be accidentally triggered when certain options are selected.
///
/// @author kongweiguang
fn host_picker_check_slot(
    id: String,
    checked: bool,
    partial: bool,
    accessible: SharedString,
    theme: ThemeTokens,
    on_toggle: Rc<HostPickerToggleAction>,
) -> AnyElement {
    let icon = if checked {
        IconName::SquareCheck
    } else if partial {
        IconName::SquareMinus
    } else {
        IconName::Square
    };
    let color = if checked || partial {
        theme.accent
    } else {
        theme.subtle
    };
    let debug_id = id.clone();
    div()
        .id(id)
        .debug_selector(move || debug_id.clone())
        .w(gpui_kit::rems(1.375))
        .h(gpui_kit::rems(1.375))
        .flex_none()
        .flex()
        .items_center()
        .justify_center()
        .rounded(theme.radius_sm)
        .text_color(color)
        .role(gpui_kit::Role::CheckBox)
        .aria_label(accessible)
        .aria_selected(checked || partial)
        .hover(move |style| style.bg(theme.surface_hover()))
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .on_click(move |_, window, cx| {
            cx.stop_propagation();
            on_toggle(window, cx);
        })
        .child(icon)
        .into_any_element()
}

/// The external input field only intercepts the list navigation buttons; the selection of results is still determined by the business owner.
pub(crate) enum HostPickerExternalKey<T> {
    Ignore,
    Handled,
    Select(T),
}

/// The snapshot is frozen by the caller, and the data used in the keyboard selection matches that of the current rendering.
pub(crate) struct HostPickerSearchProjection<'a, T> {
    pub(crate) options: &'a [HostPickerOption<T>],
    pub(crate) groups: &'a [HostPickerGroup],
    pub(crate) query: &'a str,
}

/// Use the same keyboard layout, filtering rules, and scrolling behavior as the list. Also, keep the combination keys used for the Chinese input method intact.
///
/// @author kongweiguang
pub(crate) fn handle_external_host_picker_key<T: Clone>(
    key: &str,
    keyboard_state: &gpui_kit::Entity<HostPickerListKeyboardState>,
    input: &gpui_kit::Entity<InputState>,
    projection: HostPickerSearchProjection<'_, T>,
    has_message: bool,
    cx: &mut App,
) -> HostPickerExternalKey<T> {
    let grouped =
        grouped_host_picker_options(projection.options, projection.groups, projection.query);
    let mut visible = Vec::new();
    let mut scroll_indices = Vec::new();
    let mut child_index = if has_message { 1 } else { 0 };
    for (_, _, options) in grouped {
        child_index += 1;
        for option in options {
            visible.push(option);
            scroll_indices.push(child_index);
            child_index += 1;
        }
    }
    if visible.is_empty() {
        return HostPickerExternalKey::Ignore;
    }
    let current = keyboard_state
        .read(cx)
        .active_key
        .as_deref()
        .and_then(|active| {
            visible
                .iter()
                .position(|option| option.key.as_ref() == active)
        })
        .unwrap_or(0);
    match host_picker_key_action(key, current, visible.len(), input.read(cx).is_composing()) {
        HostPickerKeyAction::Ignore => HostPickerExternalKey::Ignore,
        HostPickerKeyAction::Select => {
            HostPickerExternalKey::Select(visible[current].target.clone())
        }
        HostPickerKeyAction::MoveTo(next) => {
            let key = visible[next].key.to_string();
            keyboard_state.update(cx, |state, cx| {
                state.active_key = Some(key);
                state.scroll.scroll_to_item(scroll_indices[next]);
                cx.notify();
            });
            HostPickerExternalKey::Handled
        }
    }
}

/// Match names, target summaries, stable identities, and group titles based on pre-defined query terms. This prevents unnecessary processing steps during filtering, such as tokenization and lowercase conversion.
///
/// @author kongweiguang
fn option_matches_terms<T>(
    option: &HostPickerOption<T>,
    terms: &[String],
    group_title: Option<&SharedString>,
) -> bool {
    if terms.is_empty() {
        return true;
    }
    let search_text = format!(
        "{} {} {} {}",
        option.key,
        option.title,
        option.detail.as_deref().unwrap_or_default(),
        group_title.map_or("", |title| title.as_ref()),
    )
    .to_lowercase();
    terms.iter().all(|term| search_text.contains(term))
}

impl<T: Clone + 'static> RenderOnce for HostPickerList<T> {
    /// Render a compact list according to the active application theme; the default projection also
    /// retains the user's color palette, without re-creating the default colors from the system
    /// appearance. During the capture phase, focus is placed on handling direction keys and Enter
    /// keys to prevent the button handling of input controls from interfering with list navigation.
    /// The accessible selection state of rows shares the same style, facilitating access for
    /// accessibility technologies and rendering regression reading. When there are already
    /// candidate refreshes, the busy state is retained in the search slot, preventing changes in
    /// the keyboard scroll index and visible position due to inserted state rows.
    ///
    /// @author kongweiguang
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let theme = self
            .theme
            .unwrap_or_else(|| ThemeTokens::current(window, cx));
        let grouped = self.grouped_options();
        let visible_options = grouped
            .iter()
            .flat_map(|(_, _, options)| options.iter())
            .cloned()
            .collect::<Vec<_>>();
        let multi_select = self.multi_select.clone();
        let selected_keys = multi_select
            .as_ref()
            .map(|multi| multi.selected_keys.clone())
            .unwrap_or_default();
        let selected_count = visible_options
            .iter()
            .filter(|option| selected_keys.contains(option.key.as_ref()))
            .count();
        // Generates a visible sequence of rows at the same frame as the one drawn below. The filtered search results will not include hosts that have been hidden.
        let mut selection_rows: Vec<(String, Vec<String>)> = Vec::new();
        for (group_key, _, options) in &grouped {
            selection_rows.push((
                group_key.clone(),
                options
                    .iter()
                    .map(|option| option.key.to_string())
                    .collect(),
            ));
            for option in options {
                selection_rows.push((option.key.to_string(), vec![option.key.to_string()]));
            }
        }
        let multi_open_selected = multi_select
            .as_ref()
            .map(|multi| Rc::clone(&multi.on_open_selected));
        let multi_toggle = multi_select
            .as_ref()
            .map(|multi| Rc::clone(&multi.on_toggle));
        let multi_range = multi_select
            .as_ref()
            .map(|multi| Rc::clone(&multi.on_range));
        let multi_anchor = multi_select.as_ref().and_then(|multi| multi.anchor.clone());
        let loading = matches!(
            self.message.as_ref(),
            Some(HostPickerListMessage::Loading(_))
        );
        let inline_loading = loading
            && !self.external_search_input
            && self.search_input.is_some()
            && !visible_options.is_empty();
        let has_message = self.message.is_some() && !inline_loading;
        let keyboard_state = self.keyboard_state.clone().unwrap_or_else(|| {
            window.use_keyed_state(format!("{}-keyboard-state", self.id), cx, |_, _| {
                HostPickerListKeyboardState::default()
            })
        });
        let active_key = keyboard_state
            .read(cx)
            .active_key
            .as_deref()
            .filter(|key| {
                visible_options
                    .iter()
                    .any(|option| option.key.as_ref() == *key)
            })
            .map(ToOwned::to_owned)
            .or_else(|| visible_options.first().map(|option| option.key.to_string()));
        let key_options = visible_options.clone();
        let mut list_child_index = usize::from(has_message);
        let mut key_scroll_indices = Vec::with_capacity(visible_options.len());
        for (_, _, options) in &grouped {
            list_child_index += 1; // Each actual group title is also a direct child of the scrolling container.
            for _ in options {
                key_scroll_indices.push(list_child_index);
                list_child_index += 1;
            }
        }
        let key_active = active_key.clone();
        let key_select = self.on_select.clone();
        let key_multi_toggle = multi_toggle.clone();
        let key_state = keyboard_state.clone();
        let key_scroll = keyboard_state.read(cx).scroll.clone();
        let search_input_for_keys = self.search_input.clone();
        let confirm_options = visible_options.clone();
        let confirm_active_key = active_key.clone();
        let confirm_select = self.on_select.clone();
        let confirm_search_input = self.search_input.clone();
        let confirm_open_selected = multi_open_selected.clone();
        let confirm_selected_count = selected_count;
        let viewport = window.viewport_size();
        let max_width = px((viewport.width.as_f32() - 24.0).clamp(0.0, 480.0));
        let max_height = px((viewport.height.as_f32() - 32.0).clamp(0.0, 560.0));
        let composition_input = self.search_input.clone();
        let mut panel = div()
            .id(self.id.clone())
            .key_context(crate::features::input_composition::PICKER_INPUT_CONTEXT)
            .w(px(360.))
            .max_w(max_width)
            .max_h(max_height)
            .min_w(px(0.))
            .flex()
            .flex_col()
            .overflow_hidden()
            .text_color(theme.foreground)
            .capture_action(move |_: &gpui_kit::component::input::Escape, window, cx| {
                if let Some(input) = composition_input.as_ref() {
                    crate::features::input_composition::cancel_input_composition(input, window, cx);
                }
            })
            .capture_action(move |_: &Enter, window, cx| {
                let is_composing = confirm_search_input
                    .as_ref()
                    .is_some_and(|input| input.read(cx).is_composing());
                let selected = confirm_options
                    .iter()
                    .position(|option| {
                        confirm_active_key
                            .as_deref()
                            .is_some_and(|active| option.key.as_ref() == active)
                    })
                    .and_then(|current_index| {
                        match host_picker_key_action(
                            "enter",
                            current_index,
                            confirm_options.len(),
                            is_composing,
                        ) {
                            HostPickerKeyAction::Select => {
                                Some(confirm_options[current_index].target.clone())
                            }
                            HostPickerKeyAction::MoveTo(_) | HostPickerKeyAction::Ignore => None,
                        }
                    });

                if !is_composing {
                    window.prevent_default();
                    // When multiple targets are selected, pressing Ctrl+Enter will perform the same batch operation as the button on the right side of the search bar.
                    if window.modifiers().secondary(cx)
                        && confirm_selected_count > 0
                        && let Some(open_selected) = confirm_open_selected.as_ref()
                    {
                        open_selected(window, cx);
                        cx.stop_propagation();
                        return;
                    }
                    if let Some(target) = selected {
                        confirm_select(target, window, cx);
                    }
                }
                // Truncate the action before the Enter handler in Input, to prevent PressEnter and
                // Popover Confirm from continuing to propagate. When the IME is combined, do not
                // select the target, and keep the popover open.
                cx.stop_propagation();
            })
            .capture_key_down(move |event, window, cx| {
                let key = event.keystroke.key.to_ascii_lowercase();
                // Ctrl+Space will highlight the hosts that are entered via the keyboard. Regular spaces should still be used for searching, and they cannot be replaced by other entries in the list.
                if event.keystroke.modifiers.secondary(cx)
                    && key == "space"
                    && let Some(toggle) = key_multi_toggle.as_ref()
                    && let Some(option) = key_active.as_deref().and_then(|active| {
                        key_options
                            .iter()
                            .find(|option| option.key.as_ref() == active)
                    })
                {
                    toggle(
                        HostPickerRowSelection {
                            row_key: option.key.to_string(),
                            host_keys: vec![option.key.to_string()],
                            adopt_anchor: true,
                        },
                        window,
                        cx,
                    );
                    window.prevent_default();
                    cx.stop_propagation();
                    return;
                }
                let Some(current_index) = key_options.iter().position(|option| {
                    key_active
                        .as_deref()
                        .is_some_and(|active| option.key.as_ref() == active)
                }) else {
                    return;
                };
                let action = host_picker_key_action(
                    &key,
                    current_index,
                    key_options.len(),
                    search_input_for_keys
                        .as_ref()
                        .is_some_and(|input| input.read(cx).is_composing()),
                );
                let next_index = match action {
                    HostPickerKeyAction::MoveTo(next_index) => next_index,
                    HostPickerKeyAction::Select => {
                        key_select(key_options[current_index].target.clone(), window, cx);
                        window.prevent_default();
                        cx.stop_propagation();
                        return;
                    }
                    HostPickerKeyAction::Ignore => return,
                };
                let next_key = key_options[next_index].key.to_string();
                key_state.update(cx, |state, cx| {
                    state.active_key = Some(next_key);
                    cx.notify();
                });
                key_scroll.scroll_to_item(key_scroll_indices[next_index]);
                window.prevent_default();
                cx.stop_propagation();
            });

        if !self.external_search_input
            && let Some(search_input) = self.search_input
        {
            let reduce_motion = cx.reduce_motion();
            // The button slots remain intact throughout. Changes in the number of selected items only affect the status of the labels, with the search rows remaining stationary.
            let open_selected_button = multi_open_selected.as_ref().map(|open_selected| {
                let open_selected = Rc::clone(open_selected);
                let count = selected_count;
                let label: SharedString = if count > 0 {
                    SharedString::from(format!("{} {}", crate::locale::text("打开", "Open"), count))
                } else {
                    crate::locale::text("打开", "Open")
                };
                let tooltip = if count > 0 {
                    SharedString::from(format!(
                        "{}{}{}{}{}",
                        crate::locale::text("一起打开已勾选的 ", "Open the "),
                        count,
                        crate::locale::text(" 个分屏目标", " selected split targets"),
                        crate::locale::text("；Ctrl+Enter 亦可", "; Ctrl+Enter also works"),
                        crate::locale::text("；单击行继续勾选", "; clicking a row keeps selecting"),
                    ))
                } else {
                    crate::locale::text(
                        "先勾选要一起打开的分屏目标",
                        "Select split targets to open together",
                    )
                };
                let mut button = Button::new(format!("{}-open-selected", self.id))
                    .compact()
                    .flex_none()
                    .label(label)
                    .tab_stop(true)
                    .tooltip(tooltip)
                    .disabled(count == 0);
                button = if count > 0 {
                    button.primary()
                } else {
                    button.ghost()
                };
                button.on_click(move |_, window, cx| {
                    if count > 0 {
                        open_selected(window, cx);
                    }
                    window.prevent_default();
                })
            });
            panel = panel.child(
                div()
                    .id(format!("{}-search", self.id))
                    .w_full()
                    .h(theme.metrics.control_height)
                    .mb_2()
                    .px_2()
                    .flex()
                    .items_center()
                    .gap_2()
                    .rounded(theme.control_radius)
                    .border_1()
                    .border_color(theme.border)
                    .bg(theme.background)
                    .text_color(theme.muted)
                    .child(
                        div()
                            .size(theme.metrics.icon_size)
                            .flex_none()
                            .flex()
                            .items_center()
                            .justify_center()
                            .when(!loading, |slot| slot.child(IconName::Search))
                            .when(loading && reduce_motion, |slot| {
                                slot.child(IconName::LoaderCircle)
                            })
                            .when(loading && !reduce_motion, |slot| {
                                slot.child(Spinner::new().small().color(theme.muted))
                            }),
                    )
                    .child(
                        Input::new(&search_input)
                            .appearance(false)
                            .aria_label(if loading {
                                crate::locale::text(
                                    "搜索主机名称、协议、地址或分组；正在加载主机",
                                    "Search host names, protocols, addresses, or groups; loading hosts",
                                )
                            } else {
                                crate::locale::text(
                                    "搜索主机名称、协议、地址或分组",
                                    "Search host names, protocols, addresses, or groups",
                                )
                            })
                            .flex_1()
                            .min_w(px(0.))
                            .h((theme.metrics.control_height - window.rem_size() * 0.25).max(px(0.)))
                            .text_size(theme.text_sm),
                    )
                    .when_some(open_selected_button, |row, button| row.child(button)),
            );
        }

        let mut list = div()
            .id(format!("{}-options", self.id))
            .w_full()
            .flex_1()
            .min_h(px(0.))
            .flex()
            .flex_col()
            .overflow_y_scroll()
            .gap_1()
            .role(gpui_kit::Role::List)
            .aria_label(crate::locale::text("主机列表", "Host list"))
            .aria_keyshortcuts(if multi_select.is_some() {
                "ArrowUp ArrowDown Enter Control-Enter Control-Space"
            } else {
                "ArrowUp ArrowDown Enter"
            })
            .track_scroll(&keyboard_state.read(cx).scroll);
        if has_message && let Some(message) = self.message {
            let (icon, label, color) = match message {
                HostPickerListMessage::Loading(label) => {
                    (IconName::LoaderCircle, label, theme.muted)
                }
                HostPickerListMessage::Error(label) => (IconName::CircleAlert, label, theme.error),
                HostPickerListMessage::Empty(label) => (IconName::Search, label, theme.muted),
            };
            list = list.child(
                div()
                    .id(format!("{}-message", self.id))
                    .w_full()
                    .min_h(px(52.))
                    .px_2()
                    .flex()
                    .items_center()
                    .gap_2()
                    .text_size(theme.text_xs)
                    .text_color(color)
                    .child(icon)
                    .child(label),
            );
        }
        if grouped.is_empty() && !has_message {
            list = list.child(
                div()
                    .id(format!("{}-empty", self.id))
                    .w_full()
                    .min_h(px(52.))
                    .px_2()
                    .flex()
                    .items_center()
                    .gap_2()
                    .text_size(theme.text_xs)
                    .text_color(theme.muted)
                    .child(IconName::Search)
                    .child(crate::locale::text(
                        "没有匹配的主机。",
                        "No hosts match this search.",
                    )),
            );
        }
        for (group_key, title, options) in grouped {
            let group_host_keys = options
                .iter()
                .map(|option| option.key.to_string())
                .collect::<Vec<_>>();
            let group_all_selected = multi_select.as_ref().is_some_and(|multi| {
                !group_host_keys.is_empty()
                    && group_host_keys
                        .iter()
                        .all(|key| multi.selected_keys.contains(key))
            });
            let group_any_selected = multi_select.as_ref().is_some_and(|multi| {
                group_host_keys
                    .iter()
                    .any(|key| multi.selected_keys.contains(key))
            });
            let mut group_row = div()
                .id(format!("{}-group-{group_key}", self.id))
                .w_full()
                .px_2()
                .pt_1()
                .pb_1()
                .flex()
                .items_center()
                .gap_2()
                .rounded(theme.control_radius)
                .text_size(theme.text_xs)
                .text_color(theme.subtle)
                .child(div().flex_1().min_w(px(0.)).truncate().child(title.clone()));
            if let Some(multi) = multi_select.as_ref() {
                // Grouped rows can be selected as “Directories”. Click to select an entire group. Using Shift key while selecting allows the same rules to apply to multiple rows.
                let toggle = Rc::clone(&multi.on_toggle);
                let range = Rc::clone(&multi.on_range);
                let toggle_key = group_key.clone();
                let toggle_keys = group_host_keys.clone();
                let range_key = group_key.clone();
                let range_rows = selection_rows.clone();
                let range_anchor = multi_anchor.clone();
                group_row = group_row
                    .hover(move |style| style.bg(theme.surface_hover()))
                    .role(gpui_kit::Role::ListItem)
                    .aria_label(SharedString::from(format!(
                        "{}{}{}",
                        title,
                        crate::locale::text("，已选 ", ", selected "),
                        group_host_keys
                            .iter()
                            .filter(|key| multi.selected_keys.contains(*key))
                            .count()
                    )))
                    .on_click(move |event, window, cx| {
                        if event.modifiers().shift {
                            let (keys, adopt_anchor) = host_picker_range_keys(
                                &range_rows,
                                range_anchor.as_deref(),
                                &range_key,
                            );
                            range(
                                HostPickerRowSelection {
                                    row_key: range_key.clone(),
                                    host_keys: keys,
                                    adopt_anchor,
                                },
                                window,
                                cx,
                            );
                            return;
                        }
                        toggle(
                            HostPickerRowSelection {
                                row_key: toggle_key.clone(),
                                host_keys: toggle_keys.clone(),
                                adopt_anchor: true,
                            },
                            window,
                            cx,
                        );
                    })
                    .child(host_picker_check_slot(
                        format!("{}-group-check-{group_key}", self.id),
                        group_all_selected,
                        group_any_selected && !group_all_selected,
                        {
                            let label = format!(
                                "{}{}",
                                crate::locale::text("选择分组 ", "Select group "),
                                title
                            );
                            SharedString::from(label)
                        },
                        theme,
                        {
                            let toggle = Rc::clone(&multi.on_toggle);
                            let toggle = move |window: &mut Window, cx: &mut App| {
                                toggle(
                                    HostPickerRowSelection {
                                        row_key: group_key.clone(),
                                        host_keys: group_host_keys.clone(),
                                        adopt_anchor: true,
                                    },
                                    window,
                                    cx,
                                );
                            };
                            Rc::new(toggle)
                        },
                    ));
            }
            list = list.child(group_row);
            for option in options {
                let option_selector = format!("{}-option-{}", self.id, option.key);
                let option_debug_selector = option_selector.clone();
                let target = option.target.clone();
                let click_select = self.on_select.clone();
                let click_state = keyboard_state.clone();
                let option_selected = selected_keys.contains(option.key.as_ref());
                let any_selected = !selected_keys.is_empty();
                let click_toggle = multi_toggle.clone();
                let click_range = multi_range.clone();
                let click_range_rows = selection_rows.clone();
                let click_range_anchor = multi_anchor.clone();
                let row_key = option.key.to_string();
                let toggle_row_key = row_key.clone();
                let is_active = active_key
                    .as_deref()
                    .is_some_and(|active| option.key.as_ref() == active);
                let accessible = option.detail.as_ref().map_or_else(
                    || option.title.to_string(),
                    |detail| format!("{}, {detail}", option.title),
                );
                let mut description = div()
                    .flex_1()
                    .min_w(px(0.))
                    .flex()
                    .flex_col()
                    .gap(px(2.))
                    .child(
                        div()
                            .w_full()
                            .min_w(px(0.))
                            .truncate()
                            .text_size(theme.text_sm)
                            .text_color(theme.foreground)
                            .child(option.title.clone()),
                    );
                if let Some(detail) = option.detail.clone() {
                    description = description.child(
                        div()
                            .w_full()
                            .min_w(px(0.))
                            .truncate()
                            .text_size(theme.text_xs)
                            .text_color(theme.muted)
                            .child(detail),
                    );
                }
                let mut row = div()
                    .id(option_selector)
                    .debug_selector(move || option_debug_selector.clone())
                    .w_full()
                    .min_w(px(0.))
                    .min_h(theme.metrics.row_height + window.rem_size() * 0.875)
                    .px_2()
                    .py_1()
                    .flex()
                    .items_center()
                    .gap_2()
                    .rounded(theme.control_radius)
                    .border_1()
                    .border_color(theme.panel.alpha(0.))
                    .bg(theme.panel)
                    .hover(move |style| {
                        style.bg(if is_active || option_selected {
                            theme.surface_selected()
                        } else {
                            theme.surface_hover()
                        })
                    })
                    .role(gpui_kit::Role::ListItem)
                    .aria_label(accessible)
                    .aria_selected(is_active || option_selected)
                    .on_click(move |event, window, cx| {
                        let active = toggle_row_key.clone();
                        click_state.update(cx, |state, cx| {
                            state.active_key = Some(active);
                            cx.notify();
                        });
                        if let Some(toggle) = click_toggle.as_ref() {
                            if event.modifiers().shift {
                                let (keys, adopt_anchor) = host_picker_range_keys(
                                    &click_range_rows,
                                    click_range_anchor.as_deref(),
                                    &toggle_row_key,
                                );
                                if let Some(range) = click_range.as_ref() {
                                    range(
                                        HostPickerRowSelection {
                                            row_key: toggle_row_key.clone(),
                                            host_keys: keys,
                                            adopt_anchor,
                                        },
                                        window,
                                        cx,
                                    );
                                }
                                return;
                            }
                            // Clicking a row after it has been selected is equivalent to making the selection active. This prevents users from thinking that multiple instances are open when in fact only the current row is being displayed.
                            if event.modifiers().secondary(cx) || any_selected {
                                toggle(
                                    HostPickerRowSelection {
                                        row_key: toggle_row_key.clone(),
                                        host_keys: vec![toggle_row_key.clone()],
                                        adopt_anchor: true,
                                    },
                                    window,
                                    cx,
                                );
                                return;
                            }
                        }
                        click_select(target.clone(), window, cx);
                    })
                    .when(is_active || option_selected, |row| {
                        row.bg(theme.surface_selected())
                    })
                    .child(description);
                if let Some(multi) = multi_select.as_ref() {
                    let check_key = row_key.clone();
                    let toggle = Rc::clone(&multi.on_toggle);
                    row = row.child(host_picker_check_slot(
                        format!("{}-check-{}", self.id, option.key),
                        option_selected,
                        false,
                        SharedString::from(format!(
                            "{}{}",
                            crate::locale::text("勾选 ", "Select "),
                            option.title
                        )),
                        theme,
                        Rc::new(move |window: &mut Window, cx: &mut App| {
                            toggle(
                                HostPickerRowSelection {
                                    row_key: check_key.clone(),
                                    host_keys: vec![check_key.clone()],
                                    adopt_anchor: true,
                                },
                                window,
                                cx,
                            );
                        }),
                    ));
                } else {
                    row = row.child(
                        div()
                            .flex_shrink_0()
                            .text_color(theme.subtle)
                            .child(IconName::ArrowRight),
                    );
                }
                list = list.child(row.test_support());
            }
        }
        panel = panel.child(list);
        if let Some(footer) = self.footer {
            panel = panel.child(
                div()
                    .w_full()
                    .mt_2()
                    .pt_2()
                    .border_t_1()
                    .border_color(theme.border)
                    .child(footer),
            );
        }
        panel
    }
}

/// A read-only assembly parameter for the popover; binds the trigger geometry, focus, and content to the same popover request.
///
/// @author kongweiguang
pub(crate) struct HostPickerPopoverConfig<T, F, C> {
    pub(crate) id: ElementId,
    pub(crate) trigger: T,
    pub(crate) mouse_button: MouseButton,
    pub(crate) open: bool,
    pub(crate) trigger_style: StyleRefinement,
    pub(crate) focus_handle: Option<FocusHandle>,
    pub(crate) on_open_change: F,
    pub(crate) content: C,
}

/// By using independent triggers/content to anchor the popover, it is possible to avoid the
/// situation where context menus add child nodes to the icon buttons, thereby changing their size.
/// The caller provides a fixed trigger style, ensuring that the geometry of the anchors before and
/// after the popover switch remains consistent.
///
/// @author kongweiguang
pub(crate) fn host_picker_popover<T, F, C, E>(config: HostPickerPopoverConfig<T, F, C>) -> Popover
where
    T: Selectable + IntoElement + 'static,
    F: Fn(&bool, &mut Window, &mut App) + 'static,
    C: Fn(&mut PopoverState, &mut Window, &mut Context<PopoverState>) -> E + 'static,
    E: IntoElement,
{
    let HostPickerPopoverConfig {
        id,
        trigger,
        mouse_button,
        open,
        trigger_style,
        focus_handle,
        on_open_change,
        content,
    } = config;
    let popover = Popover::new(id)
        .trigger(trigger)
        .mouse_button(mouse_button)
        .open(open)
        .trigger_style(trigger_style)
        .overlay_closable(true)
        .on_open_change(on_open_change)
        .offset(px(6.))
        .content(content);
    if let Some(focus_handle) = focus_handle {
        popover.track_focus(&focus_handle)
    } else {
        popover
    }
}

#[cfg(test)]
#[path = "../../tests/unit/host_picker.rs"]
mod tests;
