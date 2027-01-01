//! Expand the plugin list on the left side of the center: unified grouping of projections, fixed icon slots, as well as options for empty states and keyboard navigation.
//!
//! The group title and each row share the same `ListEntry` sequence and the same left-aligned ridge
//! line. The icon slots at the beginning of each row have fixed sizes, and a unified placeholder is
//! displayed before loading. This ensures that the appearance of the icons and state changes do not
//! cause any jitter in the row height or text display.
//!
//! @author kongweiguang

use super::ExtensionsPage;
use super::state::{
    Confirmation, ExtensionRow, ExtensionRowAction, ExtensionRowActionKind, ListEntry, RowGroup,
    RowTone, SelectedEntry, drop_in_state, empty_state_kind, installed_description,
    installed_row_status, is_registered_plugin, label, orphan_data_row, pending_only_row,
    progress_label, push_group, query_matches, row_entry_indices, selection,
};
use crate::plugins::tools::ToolIcon;
use crate::theme::ThemeTokens;
use gpui_kit::{
    AnyElement, App, Context, FocusHandle, FontWeight, InteractiveElement as _, IntoElement,
    KeyDownEvent, ParentElement as _, ScrollHandle, StatefulInteractiveElement as _, Styled as _,
    Window,
    assets::IconName,
    component::{
        Disableable as _,
        button::{Button, ButtonVariants as _},
        scroll::ScrollableElement as _,
    },
    div,
    prelude::FluentBuilder as _,
    px,
};
use kerminal_application::extensions::{CatalogPlugin, ExtensionsOverview, InstalledPluginView};
use kerminal_domain::plugins::{PluginId, PluginInstallStatus};
use std::collections::BTreeSet;

/// Fix the scroll bar layer at the edge of the viewport, to prevent GPUI from moving it along with
/// the content. Keep the original scroll container and handle intact, so that keyboard positioning
/// still uses the index of the direct child elements.
///
/// @author kongweiguang
pub(super) fn extension_scroll_viewport(
    content: impl IntoElement,
    scroll: &ScrollHandle,
) -> gpui_kit::Div {
    div()
        .relative()
        .flex_1()
        .min_w(px(0.))
        .min_h(px(0.))
        .overflow_hidden()
        .flex()
        .child(content)
        .vertical_scrollbar(scroll)
}

impl ExtensionsPage {
    /// The entries in the unified list are arranged as follows: The installed external records are
    /// marked as top-level items. After a restart, only those with no installed records will be
    /// listed. Following that are the items from the directory that were not installed at all.
    /// Finally, there are orphan data entries that have been completely unmounted but still contain
    /// residual data. The group titles and rows all originate from this list. The render and
    /// keyboard navigation do not require separate indexing.
    ///
    /// @author kongweiguang
    pub(super) fn list_entries(&self, plugins: &[CatalogPlugin], query: &str) -> Vec<ListEntry> {
        let overview = self.overview.as_ref();
        let mut entries = Vec::new();
        let mut installed = Vec::new();
        let mut pending = Vec::new();
        let mut market = Vec::new();
        let mut market_ids = BTreeSet::new();
        let mut orphan_data = Vec::new();
        if let Some(overview) = overview {
            for (id, record) in &overview.installed {
                if let Some(row) = self.installed_row(id, record, overview, query) {
                    installed.push(row);
                }
            }
            for id in overview.pending.keys() {
                if overview.installed.contains_key(id) || !query_matches(query, &[id.as_str()]) {
                    continue;
                }
                pending.push(pending_only_row(
                    id,
                    self.row_selected(&SelectedEntry::Plugin(id.clone())),
                ));
            }
        }
        push_group(&mut entries, RowGroup::External, installed);
        push_group(&mut entries, RowGroup::Pending, pending);
        for plugin in plugins {
            if let Some(row) = self.market_row(plugin, overview, query) {
                market_ids.insert(plugin.id.clone());
                market.push(row);
            }
        }
        push_group(&mut entries, RowGroup::Market, market);
        if let Some(overview) = overview {
            for id in &overview.orphan_data {
                if overview.installed.contains_key(id)
                    || overview.pending.contains_key(id)
                    || market_ids.contains(id)
                {
                    continue;
                }
                let catalog_plugin = plugins.iter().find(|plugin| &plugin.id == id);
                let name = catalog_plugin
                    .map(|plugin| label(&plugin.name, id.as_str()).to_owned())
                    .unwrap_or_else(|| id.as_str().to_owned());
                if !query_matches(query, &[name.as_str(), id.as_str()]) {
                    continue;
                }
                orphan_data.push(orphan_data_row(
                    id,
                    name,
                    ToolIcon::builtin(IconName::Puzzle),
                    self.busy || self.state_error.is_some(),
                    self.row_selected(&SelectedEntry::Plugin(id.clone())),
                ));
            }
        }
        push_group(&mut entries, RowGroup::OrphanData, orphan_data);
        entries
    }

    /// Installed records: In cases where trusted directory metadata is available, it will be used
    /// to supplement the name and description of the plugin. Updates only occur when
    /// `update_selection` indicates that the plugin can be updated. These updates follow the same
    /// conditions as those for batch operations. Plugins that have been disabled in `state.enabled`
    /// will not trigger the drop-in observation branch.
    ///
    /// @author kongweiguang
    fn installed_row(
        &self,
        id: &PluginId,
        record: &InstalledPluginView,
        overview: &ExtensionsOverview,
        query: &str,
    ) -> Option<ExtensionRow> {
        let pending_change = overview.pending.contains_key(id);
        let registered = is_registered_plugin(Some(overview), id);
        let inspection = (!registered)
            .then(|| self.drop_ins.iter().find(|inspection| &inspection.id == id))
            .flatten();
        let catalog_plugin = self.catalog.as_ref().and_then(|snapshot| {
            snapshot
                .catalog
                .plugins
                .iter()
                .find(|plugin| &plugin.id == id)
        });
        let drop_state = if let Some(inspection) = inspection {
            Some(drop_in_state(record, Some(inspection)))
        } else if record.status != PluginInstallStatus::Ready {
            Some(drop_in_state(record, None))
        } else {
            None
        };
        let name = inspection
            .filter(|inspection| !inspection.name.is_empty())
            .map(|inspection| label(&inspection.name, id.as_str()).to_owned())
            .or_else(|| catalog_plugin.map(|plugin| label(&plugin.name, id.as_str()).to_owned()))
            .unwrap_or_else(|| id.as_str().to_owned());
        let description = installed_description(
            drop_state,
            record,
            catalog_plugin.map(|plugin| label(&plugin.description, "")),
        );
        if !query_matches(query, &[name.as_str(), id.as_str(), description.as_str()]) {
            return None;
        }
        let installing = self.active_install.as_ref() == Some(id);
        let (status, tone) = installed_row_status(drop_state, pending_change, record);
        let mut row = ExtensionRow {
            element_key: id.as_str().to_owned(),
            selection: SelectedEntry::Plugin(id.clone()),
            icon: self.entry_icon(&SelectedEntry::Plugin(id.clone())),
            name,
            description,
            progress: installing.then(|| self.row_progress(id)),
            status: Some((status, tone)),
            action: None,
            installing,
            cancel_enabled: self.cancel.is_some(),
            selected: self.row_selected(&SelectedEntry::Plugin(id.clone())),
        };
        if let Some(available) = self.update_selection(id) {
            row.action = Some(ExtensionRowAction {
                label: crate::locale::text("更新", "Update"),
                kind: ExtensionRowActionKind::Install(available),
                disabled: self.busy || self.offline || self.state_error.is_some(),
            });
        }
        Some(row)
    }

    /// In the “Installed” category, there should be no duplicate entries for items that are already installed or only in the pending state. This ensures that the same identity cannot have multiple entry points.
    ///
    /// @author kongweiguang
    fn market_row(
        &self,
        plugin: &CatalogPlugin,
        overview: Option<&ExtensionsOverview>,
        query: &str,
    ) -> Option<ExtensionRow> {
        let id = &plugin.id;
        if overview.is_some_and(|overview| overview.installed.contains_key(id)) {
            return None;
        }
        if overview.is_some_and(|overview| overview.pending.contains_key(id)) {
            return None;
        }
        if !is_registered_plugin(overview, id)
            && self
                .drop_ins
                .iter()
                .any(|inspection| &inspection.id == id && !inspection.enabled)
        {
            return None;
        }
        let name = label(&plugin.name, id.as_str());
        let description = label(&plugin.description, "");
        if !query_matches(
            query,
            &[name, id.as_str(), plugin.publisher.as_str(), description],
        ) {
            return None;
        }
        if let Some(category) = &self.filter.category
            && !plugin.categories.contains(category)
        {
            return None;
        }
        let available = selection(
            plugin,
            &self.host_api,
            self.catalog.as_ref().map(|snapshot| &snapshot.identity),
        );
        let installing = self.active_install.as_ref() == Some(id);
        let mut row = ExtensionRow {
            element_key: id.as_str().to_owned(),
            selection: SelectedEntry::Plugin(id.clone()),
            icon: self.entry_icon(&SelectedEntry::Plugin(id.clone())),
            name: name.to_owned(),
            description: description.to_owned(),
            progress: installing.then(|| self.row_progress(id)),
            status: None,
            action: None,
            installing,
            cancel_enabled: self.cancel.is_some(),
            selected: self.row_selected(&SelectedEntry::Plugin(id.clone())),
        };
        if installing {
            // The progress within the row has already covered the second row; therefore, the status text will no longer be displayed.
        } else if let Some(available) = available {
            row.action = Some(ExtensionRowAction {
                label: crate::locale::text("安装", "Install"),
                kind: ExtensionRowActionKind::Install(available),
                disabled: self.busy || self.offline || self.state_error.is_some(),
            });
        } else {
            row.status = Some((
                crate::locale::text("不支持当前平台", "Not supported on this platform"),
                RowTone::Muted,
            ));
        }
        Some(row)
    }

    /// The progress information is only applicable to the current installation step. When performing multiple installations, please include the “sequence number/total number” at the beginning of each installation step. For individual installations, keep the original format unchanged.
    ///
    /// @author kongweiguang
    fn row_progress(&self, id: &PluginId) -> String {
        let label = self
            .progress
            .as_ref()
            .map(progress_label)
            .unwrap_or_else(|| crate::locale::text("准备中", "Preparing").to_string());
        match self.batch.as_ref().filter(|batch| &batch.id == id) {
            Some(batch) => format!("{}/{} · {label}", batch.index + 1, batch.total),
            None => label,
        }
    }

    /// The list and details are both scrollable; the keyboard focus remains on the list container, with a clear border around it. The rows themselves no longer compete for attention.
    ///
    /// @author kongweiguang
    pub(super) fn render_list(
        &self,
        entries: &[ListEntry],
        theme: ThemeTokens,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let focused = self.list_focus.is_focused(window);
        let mut list = div()
            .id("extensions-list")
            .flex_1()
            .min_w(px(0.))
            .min_h(px(0.))
            .overflow_y_scroll()
            .track_scroll(&self.list_scroll)
            .track_focus(&self.list_focus)
            .border_1()
            .border_color(if focused {
                theme.accent
            } else {
                theme.panel.alpha(0.)
            })
            .on_key_down(cx.listener(Self::handle_list_key))
            .p(theme.metrics.gap)
            .flex()
            .flex_col()
            .gap(theme.metrics.gap / 2.);
        let mut first_group = true;
        for entry in entries {
            match entry {
                ListEntry::Header { group, count } => {
                    list = list.child(group_header(*group, *count, first_group, theme));
                    first_group = false;
                }
                ListEntry::Row(row) => {
                    list = list.child(render_extension_row(
                        (**row).clone(),
                        &self.list_focus,
                        self.batch.is_some(),
                        theme,
                        cx,
                    ));
                }
            }
        }
        if entries.is_empty() {
            list = list.child(self.empty_state(theme, cx));
        }
        extension_scroll_viewport(list, &self.list_scroll).into_any_element()
    }

    /// In the empty state, results are categorized based on search criteria and source types. Both unavailable and categorized-empty states offer explicit recovery options.
    ///
    /// @author kongweiguang
    fn empty_state(&self, theme: ThemeTokens, cx: &mut Context<Self>) -> AnyElement {
        let query = self.search.read(cx).value().trim().to_owned();
        let kind = empty_state_kind(
            &query,
            self.filter.category.as_deref(),
            self.catalog.is_some(),
            self.catalog_error.is_some(),
            self.refreshing,
            self.overview.is_some(),
            self.state_error.is_some(),
        );
        let mut empty = div()
            .w_full()
            .p(theme.metrics.dialog_padding)
            .flex()
            .flex_col()
            .items_center()
            .gap(theme.metrics.gap)
            .text_align(gpui_kit::TextAlign::Center)
            .text_size(theme.text_sm)
            .text_color(theme.muted);
        match kind {
            super::state::EmptyStateKind::SearchNoMatch => {
                empty = empty
                    .child(crate::locale::text(
                        "没有匹配的扩展。",
                        "No matching extensions.",
                    ))
                    .child(
                        Button::new("extensions-clear-search")
                            .compact()
                            .ghost()
                            .debug_selector(|| "extensions-clear-search".into())
                            .label(crate::locale::text("清除搜索", "Clear search"))
                            .on_click(cx.listener(|page, _, window, cx| {
                                page.search.update(cx, |input, cx| {
                                    input.set_value(String::new(), window, cx);
                                });
                            })),
                    );
            }
            super::state::EmptyStateKind::CatalogUnavailable => {
                let source_disabled = self.busy
                    || self.writing
                    || self.source_saving
                    || self.inspecting
                    || self.batch.is_some();
                let title = if self.catalog_error.is_some() {
                    crate::locale::text("市场目录暂不可用", "Marketplace catalog unavailable")
                } else {
                    crate::locale::text("尚未加载市场目录", "Marketplace catalog not loaded")
                };
                empty = empty
                    .child(title)
                    .when_some(self.catalog_error.as_ref(), |box_, error| {
                        box_.child(
                            div()
                                .w_full()
                                .min_w(px(0.))
                                .text_size(theme.text_xs)
                                .text_color(theme.error)
                                .debug_selector(|| "extensions-empty-catalog-error".into())
                                .child(error.clone()),
                        )
                    })
                    .child(
                        div()
                            .flex()
                            .flex_wrap()
                            .items_center()
                            .justify_center()
                            .gap(theme.metrics.gap)
                            .child(
                                Button::new("extensions-empty-refresh")
                                    .compact()
                                    .outline()
                                    .debug_selector(|| "extensions-empty-refresh".into())
                                    .label(crate::locale::text("刷新目录", "Refresh catalog"))
                                    .disabled(self.busy || self.refreshing)
                                    .on_click(cx.listener(|page, _, _, cx| page.refresh(cx))),
                            )
                            .child(
                                Button::new("extensions-empty-source")
                                    .compact()
                                    .ghost()
                                    .debug_selector(|| "extensions-empty-source".into())
                                    .label(crate::locale::text("商店来源…", "Store source…"))
                                    .disabled(source_disabled)
                                    .on_click(cx.listener(|page, _, window, cx| {
                                        page.open_source_editor(window, cx);
                                    })),
                            ),
                    );
            }
            super::state::EmptyStateKind::CatalogReading => {
                empty = empty.child(
                    div()
                        .debug_selector(|| "extensions-empty-catalog-reading".into())
                        .child(crate::locale::text(
                            "正在读取市场目录…",
                            "Reading the marketplace catalog…",
                        )),
                );
            }
            super::state::EmptyStateKind::CategoryEmpty(category) => {
                empty = empty
                    .child(crate::locale::text(
                        format!("分类「{category}」暂无扩展"),
                        format!("No extensions in “{category}”"),
                    ))
                    .child(
                        Button::new("extensions-clear-category")
                            .compact()
                            .ghost()
                            .debug_selector(|| "extensions-clear-category".into())
                            .label(crate::locale::text("清除筛选", "Clear filter"))
                            .on_click(cx.listener(|page, _, window, cx| {
                                page.filter.category = None;
                                page.search.update(cx, |input, cx| {
                                    input.set_value(String::new(), window, cx);
                                });
                                cx.notify();
                            })),
                    );
            }
            super::state::EmptyStateKind::StateUnknown => {
                empty = empty
                    .child(crate::locale::text(
                        "已安装状态未确认，暂时无法列出扩展。",
                        "The installed state is unconfirmed; extensions cannot be listed yet.",
                    ))
                    .child(
                        Button::new("extensions-state-retry")
                            .compact()
                            .ghost()
                            .label(crate::locale::text("刷新状态", "Refresh state"))
                            .disabled(self.busy)
                            .on_click(cx.listener(|page, _, _, cx| page.activate(cx))),
                    );
            }
            super::state::EmptyStateKind::StateReading => {
                empty = empty.child(crate::locale::text(
                    "正在读取已安装状态…",
                    "Reading the installed state…",
                ));
            }
            super::state::EmptyStateKind::Empty => {
                empty = empty.child(crate::locale::text(
                    "尚未安装或发现扩展。",
                    "No extensions installed or available yet.",
                ));
            }
        }
        empty.into_any_element()
    }

    /// The currently visible entries are from the same source as the render. The group title and row numbers together contribute to the keyboard-based scrolling positioning.
    ///
    /// @author kongweiguang
    fn keyboard_entries(&self, cx: &App) -> Vec<ListEntry> {
        let query = self.search.read(cx).value().trim().to_lowercase();
        let plugins = self
            .catalog
            .as_ref()
            .map_or(&[][..], |snapshot| snapshot.catalog.plugins.as_slice());
        self.list_entries(plugins, &query)
    }

    /// Use the direction keys to move between visible rows. When no item is selected, you can enter the interface from the top or bottom of the list.
    ///
    /// @author kongweiguang
    pub(super) fn move_selection(
        &mut self,
        delta: isize,
        detail_visible: bool,
        cx: &mut Context<Self>,
    ) {
        let entries = self.keyboard_entries(cx);
        let rows = row_entry_indices(&entries);
        if rows.is_empty() {
            return;
        }
        let current = self.selected.as_ref().and_then(|selected| {
            rows.iter().position(|&index| {
                matches!(&entries[index], ListEntry::Row(row) if &row.selection == selected)
            })
        });
        let next = match (current, delta.is_negative()) {
            (Some(index), false) => (index + 1).min(rows.len() - 1),
            (Some(index), true) => index.saturating_sub(1),
            (None, false) => 0,
            (None, true) => rows.len() - 1,
        };
        let entry_index = rows[next];
        let ListEntry::Row(row) = &entries[entry_index] else {
            return;
        };
        let selection = row.selection.clone();
        self.select_entry(selection, detail_visible, detail_visible, cx);
        self.list_scroll.scroll_to_item(entry_index);
    }

    /// Home/End moves the cursor to the beginning or end of the currently visible list. This function works similarly to using the direction keys, and ensures that the target element is properly positioned within the viewport.
    ///
    /// @author kongweiguang
    fn select_edge(&mut self, last: bool, detail_visible: bool, cx: &mut Context<Self>) {
        let entries = self.keyboard_entries(cx);
        let rows = row_entry_indices(&entries);
        let position = if last {
            rows.len().checked_sub(1)
        } else {
            (!rows.is_empty()).then_some(0)
        };
        let Some(position) = position else {
            return;
        };
        let entry_index = rows[position];
        let ListEntry::Row(row) = &entries[entry_index] else {
            return;
        };
        let selection = row.selection.clone();
        self.select_entry(selection, detail_visible, detail_visible, cx);
        self.list_scroll.scroll_to_item(entry_index);
    }

    /// List keyboard shortcuts: The direction keys, Home key, End key, and Enter key are only processed when the list window is focused.
    ///
    /// @author kongweiguang
    pub(super) fn handle_list_key(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if event.keystroke.modifiers.modified() || !self.list_focus.is_focused(window) {
            return;
        }
        let detail_visible = !self.is_narrow(window);
        match event.keystroke.key.as_str() {
            "up" => {
                window.prevent_default();
                cx.stop_propagation();
                self.move_selection(-1, detail_visible, cx);
            }
            "down" => {
                window.prevent_default();
                cx.stop_propagation();
                self.move_selection(1, detail_visible, cx);
            }
            "home" => {
                window.prevent_default();
                cx.stop_propagation();
                self.select_edge(false, detail_visible, cx);
            }
            "end" => {
                window.prevent_default();
                cx.stop_propagation();
                self.select_edge(true, detail_visible, cx);
            }
            "enter" => {
                window.prevent_default();
                cx.stop_propagation();
                if let Some(entry) = self.selected.clone() {
                    if !self
                        .keyboard_entries(cx)
                        .iter()
                        .any(|item| matches!(item, ListEntry::Row(row) if row.selection == entry))
                    {
                        return;
                    }
                    self.select(entry, cx);
                    if self.is_narrow(window) {
                        window.focus(&self.detail_focus, cx);
                    }
                }
            }
            _ => {}
        }
    }
}

/// All group titles should be centered along the same horizontal line on the left side. Use the
/// same `theme.metrics.gap` padding as used for list items, ensuring that group titles and icons at
/// the beginning of each row are aligned from the same horizontal reference point.
///
/// @author kongweiguang
fn group_header(group: RowGroup, count: usize, first: bool, theme: ThemeTokens) -> AnyElement {
    let label = match group {
        RowGroup::Market => {
            crate::locale::text(format!("可安装 {count}"), format!("Available {count}"))
        }
        RowGroup::External => {
            crate::locale::text(format!("已安装 {count}"), format!("Installed {count}"))
        }
        RowGroup::Pending => crate::locale::text(
            format!("待重启 {count}"),
            format!("Pending restart {count}"),
        ),
        RowGroup::OrphanData => crate::locale::text(
            format!("残留数据 {count}"),
            format!("Leftover data {count}"),
        ),
    };
    let kind = group.acceptance_kind();
    let title = div()
        .min_w(px(0.))
        .truncate()
        .text_size(theme.text_xs)
        .font_weight(FontWeight::MEDIUM)
        .text_color(theme.muted)
        .debug_selector({
            let selector = format!("extensions-group-title-{kind}");
            move || selector.clone()
        })
        .child(label)
        .into_any_element();
    let top_padding = if first {
        theme.metrics.gap / 2.
    } else {
        theme.metrics.gap * 1.5
    };
    div()
        .w_full()
        .px(theme.metrics.gap)
        .pt(top_padding)
        .pb(theme.metrics.gap / 2.)
        .flex()
        .items_center()
        .child(title)
        .into_any_element()
}

/// The rows themselves are just ordinary containers. When a click occurs, the focus is returned to the list. At the beginning of each row, there is a fixed-size icon slot, which prevents the icons from moving around when they are displayed.
///
/// @author kongweiguang
fn render_extension_row(
    row: ExtensionRow,
    list_focus: &FocusHandle,
    batch_active: bool,
    theme: ThemeTokens,
    cx: &mut Context<ExtensionsPage>,
) -> AnyElement {
    let ExtensionRow {
        element_key,
        selection,
        icon,
        name,
        description,
        progress,
        status,
        action,
        installing,
        cancel_enabled,
        selected,
    } = row;
    let id_text = element_key;
    let select_entry = selection.clone();
    let focus = list_focus.clone();
    let action_name = name.clone();
    let action_button = if installing {
        let cancel_label = if batch_active {
            crate::locale::text("取消批量更新", "Cancel batch update")
        } else {
            crate::locale::text("取消", "Cancel")
        };
        let cancel_accessibility = if batch_active {
            crate::locale::text(
                format!("取消批量更新 {action_name}"),
                format!("Cancel batch update {action_name}"),
            )
        } else {
            crate::locale::text(
                format!("取消安装 {action_name}"),
                format!("Cancel install {action_name}"),
            )
        };
        Some(
            Button::new(format!("extension-action-{id_text}"))
                .compact()
                .outline()
                .label(cancel_label)
                .accessibility_label(cancel_accessibility)
                .disabled(!cancel_enabled)
                .on_click(cx.listener(|page, _, _, cx| {
                    cx.stop_propagation();
                    page.cancel();
                    cx.notify();
                }))
                .into_any_element(),
        )
    } else if let Some(action) = action {
        let action_label_accessibility = action.label.clone();
        let kind = action.kind;
        Some(
            Button::new(format!("extension-action-{id_text}"))
                .compact()
                .outline()
                .label(action.label)
                .accessibility_label(crate::locale::text(
                    format!("{action_label_accessibility} {action_name}"),
                    format!("{action_label_accessibility} {action_name}"),
                ))
                .disabled(action.disabled)
                .on_click(cx.listener(move |page, _, _, cx| {
                    cx.stop_propagation();
                    let confirmation = match &kind {
                        ExtensionRowActionKind::Install(selection) => {
                            Confirmation::Install(selection.clone())
                        }
                        ExtensionRowActionKind::DeleteData(id) => {
                            Confirmation::DeleteData(id.clone())
                        }
                    };
                    page.open_confirmation(confirmation, cx);
                }))
                .into_any_element(),
        )
    } else {
        status.map(|(text, tone)| {
            div()
                .id(format!("extension-action-{id_text}"))
                .flex_shrink_0()
                .text_size(theme.text_sm)
                .text_color(tone.color(theme))
                .child(text)
                .into_any_element()
        })
    };
    let second_line = progress.unwrap_or(description);

    div()
        .id(format!("extension-row-{id_text}"))
        .debug_selector({
            let selector = format!("extension-row-{id_text}");
            move || selector
        })
        .w_full()
        .min_w(px(0.))
        .overflow_hidden()
        .min_h(theme.metrics.row_height * 1.75)
        .flex_shrink_0()
        .px(theme.metrics.gap)
        .py(theme.metrics.gap)
        .rounded(theme.control_radius)
        .flex()
        .items_center()
        .gap(theme.metrics.gap * 1.5)
        .when(selected, |row| row.bg(theme.surface_selected()))
        .when(!selected, |row| {
            row.hover(|style| style.bg(theme.surface_hover()))
        })
        .on_click(cx.listener(move |page, _, window, cx| {
            page.select(select_entry.clone(), cx);
            if page.is_narrow(window) {
                window.focus(&page.detail_focus, cx);
            } else {
                window.focus(&focus, cx);
            }
        }))
        .child(
            div()
                .size(theme.metrics.control_height)
                .flex_shrink_0()
                .rounded(theme.control_radius)
                .bg(theme.muted_surface())
                .border_1()
                .border_color(theme.border)
                .flex()
                .items_center()
                .justify_center()
                .debug_selector({
                    let selector = format!("extension-row-icon-{id_text}");
                    move || selector
                })
                .child(icon.component(theme.muted).size(theme.metrics.icon_size)),
        )
        .child(
            div()
                .flex_1()
                .min_w(px(0.))
                .flex()
                .flex_col()
                .gap(px(2.))
                .child(
                    div()
                        .w_full()
                        .min_w(px(0.))
                        .flex()
                        .items_center()
                        .gap(theme.metrics.gap)
                        .child(
                            div()
                                .flex_1()
                                .min_w(px(0.))
                                .truncate()
                                .text_size(theme.text_sm)
                                .font_weight(theme.settings_medium_font_weight())
                                .text_color(theme.foreground)
                                .debug_selector({
                                    let selector = format!("extension-row-content-{id_text}");
                                    move || selector
                                })
                                .child(name),
                        )
                        .when_some(action_button, |line, action| {
                            line.child(
                                div()
                                    .flex_shrink_0()
                                    .flex()
                                    .items_center()
                                    .justify_end()
                                    .child(action),
                            )
                        }),
                )
                .child(
                    div()
                        .w_full()
                        .min_w(px(0.))
                        .truncate()
                        .text_size(theme.text_xs)
                        .text_color(theme.muted)
                        .child(second_line),
                ),
        )
        .into_any_element()
}
