//! The selection state of the expanded page, reading the README as needed, and the transition between the serial icon queue and the width-based layout focus.
//!
//! The icons and README are isolated from each other by generation and cancel tokens. They become
//! invalid immediately when the page is left, entries or directories are switched, or generations
//! are changed. Fixed-sized placeholders are used before the results arrive to avoid
//! inconsistencies in layout and list line heights due to jitter.
//!
//! @author kongweiguang

use super::ExtensionsPage;
use super::state::{
    DetailTab, IconJob, IconLoaded, MAX_CATALOG_ICON_PREFETCH, SelectedEntry, unconfirmed_drop_in,
};
use crate::plugins::tools::ToolIcon;
use gpui_kit::{Context, Window, assets::IconName};
use kerminal_application::{
    PublicErrorCode,
    extensions::{CatalogPlugin, ExtensionIcon},
};
use kerminal_domain::plugins::{PluginId, PluginVersion};
use std::collections::BTreeSet;
use tokio_util::sync::CancellationToken;

impl ExtensionsPage {
    /// Open the selection entry for details; once the details are opened, they will be actually mounted, so README can be read.
    ///
    /// @author kongweiguang
    pub(super) fn select(&mut self, entry: SelectedEntry, cx: &mut Context<Self>) {
        self.select_entry(entry, true, true, cx);
    }

    /// It’s better to separate the options between “whether to open details” and “whether to enable detailed information display”. In the narrow window mode, the direction keys will only highlight the selected item; you need to press Enter or click to access the details.
    ///
    /// If the same click/Enter operation is performed again, and the details are already visible, then the scrolling position will not be reset, and no additional requests for the README file will be made.
    ///
    /// @author kongweiguang
    pub(super) fn select_entry(
        &mut self,
        entry: SelectedEntry,
        open_detail: bool,
        detail_visible: bool,
        cx: &mut Context<Self>,
    ) {
        self.back_to_list = !open_detail;
        let same = self.selected.as_ref() == Some(&entry);
        if same && detail_visible && self.readme_attempted {
            cx.notify();
            return;
        }
        if !same {
            self.detail_scroll.set_offset(Default::default());
            self.detail_tab = DetailTab::Overview;
            if let Some(previous) = self.readme_cancel.take() {
                previous.cancel();
            }
            self.readme_generation = self.readme_generation.wrapping_add(1);
            self.readme = None;
            self.readme_plugin = None;
            self.readme_error = None;
            self.readme_attempted = false;
        }
        self.selected = Some(entry);
        if !detail_visible {
            cx.notify();
            return;
        }
        if self.selected_plugin().is_none() {
            cx.notify();
            return;
        }
        self.load_readme(cx);
    }

    /// Switch to the “Details” tab and return to the top of the page. This prevents the continuation of the scrolling offset from the previous tab.
    ///
    /// @author kongweiguang
    pub(super) fn select_detail_tab(&mut self, tab: DetailTab, cx: &mut Context<Self>) {
        if self.detail_tab == tab {
            return;
        }
        self.detail_tab = tab;
        self.detail_scroll.set_offset(Default::default());
        cx.notify();
    }

    /// Explicit retry involves rereading the README file for the current selection, replacing any duplicate entries with new ones.
    ///
    /// @author kongweiguang
    pub(super) fn retry_readme(&mut self, cx: &mut Context<Self>) {
        if self.selected_plugin().is_none() {
            return;
        }
        self.load_readme(cx);
    }

    /// Initiating the reading of the currently selected README file. The caller must ensure that all details are visible and that there are valid directory entries present.
    ///
    /// @author kongweiguang
    fn load_readme(&mut self, cx: &mut Context<Self>) {
        let Some(selected) = self.selected.clone() else {
            return;
        };
        let id = selected.id().clone();
        if let Some(previous) = self.readme_cancel.take() {
            previous.cancel();
        }
        self.readme_generation = self.readme_generation.wrapping_add(1);
        let generation = self.readme_generation;
        self.readme = None;
        self.readme_plugin = Some(id.clone());
        self.readme_error = None;
        self.readme_attempted = true;
        let token = CancellationToken::new();
        self.readme_cancel = Some(token.clone());
        let service = self.service.clone();
        let executor = self.executor.clone();
        let selected_id = id.clone();
        cx.spawn(async move |this, cx| {
            let result = executor
                .run_cancellable(token, move |cancel| async move {
                    service.readme(&id, cancel).await.map(|text| (id, text))
                })
                .await;
            let _ = this.update(cx, |page, cx| {
                if page.readme_generation != generation
                    || !matches!(
                        page.selected.as_ref(),
                        Some(SelectedEntry::Plugin(selected)) if selected == &selected_id
                    )
                {
                    return;
                }
                page.readme_cancel = None;
                match result {
                    Ok((_, text)) => {
                        page.readme = text;
                        page.readme_plugin = Some(selected_id);
                        page.readme_error = None;
                    }
                    Err(error) if error.public_code() == PublicErrorCode::Cancelled => {}
                    Err(error) => {
                        page.readme = None;
                        page.readme_plugin = None;
                        page.readme_error = Some(error.public_message().to_owned());
                    }
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    /// The details of the README file will become visible once there is a transition between different widths or when re-entering the text. You can read the README file again as needed.
    ///
    /// @author kongweiguang
    pub(super) fn ensure_readme_for_visible_detail(
        &mut self,
        detail_visible: bool,
        cx: &mut Context<Self>,
    ) {
        if !detail_visible || self.readme_attempted || self.selected_plugin().is_none() {
            return;
        }
        self.load_readme(cx);
    }

    /// Serially supplement icons for the installed records and the browsable directory entries; use fixed placeholders before reaching them to prevent jitter.
    ///
    /// @author kongweiguang
    pub(super) fn ensure_icons(&mut self, cx: &mut Context<Self>) {
        if self.icon_cancel.is_some() {
            return;
        }
        let installed: Vec<(PluginId, PluginVersion)> = self
            .overview
            .as_ref()
            .map(|overview| {
                overview
                    .installed
                    .iter()
                    .filter_map(|(id, record)| {
                        record
                            .version
                            .as_ref()
                            .map(|version| (id.clone(), version.clone()))
                    })
                    .collect()
            })
            .unwrap_or_default();
        let installed_ids: BTreeSet<&PluginId> =
            installed.iter().map(|(id, _version)| id).collect();
        let catalog: Vec<(PluginId, bool)> = self
            .catalog
            .as_ref()
            .map(|snapshot| {
                snapshot
                    .catalog
                    .plugins
                    .iter()
                    .filter(|plugin| {
                        !installed_ids.contains(&plugin.id)
                            || matches!(self.installed_icons.get(&plugin.id), Some(None))
                    })
                    .map(|plugin| (plugin.id.clone(), plugin.icon_url.is_some()))
                    .collect()
            })
            .unwrap_or_default();

        let mut jobs = Vec::new();
        for (id, version) in installed {
            let current = self.installed_icon_versions.get(&id);
            if current == Some(&version) && self.installed_icons.contains_key(&id) {
                continue;
            }
            if current != Some(&version) {
                self.installed_icons.remove(&id);
                self.installed_icon_versions.insert(id.clone(), version);
            }
            jobs.push(IconJob::Installed(id));
        }
        let mut budget = MAX_CATALOG_ICON_PREFETCH;
        for (id, declares_icon) in catalog {
            if self.catalog_icons.contains_key(&id) {
                continue;
            }
            if !declares_icon {
                self.catalog_icons.insert(id, None);
                continue;
            }
            if budget == 0 {
                break;
            }
            budget -= 1;
            jobs.push(IconJob::Catalog(id));
        }
        if jobs.is_empty() {
            return;
        }

        self.icon_generation = self.icon_generation.wrapping_add(1);
        let generation = self.icon_generation;
        let token = CancellationToken::new();
        self.icon_cancel = Some(token.clone());
        let service = self.service.clone();
        let executor = self.executor.clone();
        cx.spawn(async move |this, cx| {
            for job in jobs {
                if token.is_cancelled() {
                    break;
                }
                let installed_job = matches!(job, IconJob::Installed(_));
                let (id, loaded) = match job {
                    IconJob::Installed(id) => {
                        let request = id.clone();
                        let service = service.clone();
                        let executor = executor.clone();
                        let cancel = token.clone();
                        let result = executor
                            .run_cancellable(cancel, move |cancel| async move {
                                service.installed_icon(&request, cancel).await
                            })
                            .await;
                        (id, result.map(IconLoaded::Installed))
                    }
                    IconJob::Catalog(id) => {
                        let request = id.clone();
                        let service = service.clone();
                        let executor = executor.clone();
                        let cancel = token.clone();
                        let result = executor
                            .run_cancellable(cancel, move |cancel| async move {
                                service.catalog_icon(&request, cancel).await
                            })
                            .await;
                        (id, result.map(IconLoaded::Catalog))
                    }
                };
                let keep_running = this.update(cx, |page, cx| {
                    if page.icon_generation != generation {
                        return false;
                    }
                    match loaded {
                        Ok(IconLoaded::Installed(icon)) => {
                            page.installed_icons.insert(id, icon);
                        }
                        Ok(IconLoaded::Catalog(icon)) => {
                            page.catalog_icons.insert(id, icon);
                        }
                        Err(error) if error.public_code() == PublicErrorCode::Cancelled => {
                            return false;
                        }
                        Err(_) if installed_job => {
                            page.installed_icons.insert(id, None);
                        }
                        Err(_) => {
                            page.catalog_icons.insert(id, None);
                        }
                    }
                    cx.notify();
                    true
                });
                if !keep_running.unwrap_or(false) {
                    break;
                }
            }
            let _ = this.update(cx, |page, cx| {
                if page.icon_generation == generation {
                    page.icon_cancel = None;
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// Project the entry identifier as an icon shared between the header and details section. If the item is not loaded or fails, it will be returned to the fallback state.
    ///
    /// @author kongweiguang
    pub(super) fn entry_icon(&self, selection: &SelectedEntry) -> ToolIcon {
        match selection {
            SelectedEntry::Plugin(id) => {
                match self.installed_icons.get(id).and_then(Option::as_ref) {
                    Some(ExtensionIcon::Builtin(name)) => {
                        crate::plugins::icon_names::builtin_icon_name(name)
                            .map(ToolIcon::builtin)
                            .unwrap_or_else(|| ToolIcon::builtin(IconName::Puzzle))
                    }
                    Some(ExtensionIcon::Svg(bytes)) => ToolIcon::Svg(bytes.clone()),
                    None => self
                        .catalog_icons
                        .get(id)
                        .and_then(Option::as_ref)
                        .map(|bytes| ToolIcon::Svg(bytes.clone()))
                        .unwrap_or_else(|| ToolIcon::builtin(IconName::Puzzle)),
                }
            }
        }
    }

    /// When switching the mount surface, focus is transferred to the side that is still visible. This operation is performed only at the edges, without competing for focus per frame.
    ///
    /// @author kongweiguang
    pub(super) fn hand_over_focus_on_layout_change(
        &mut self,
        list_visible: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let previous = self.last_list_visible.replace(list_visible);
        if previous == Some(list_visible) {
            return;
        }
        let focus_detail = previous == Some(true) && !list_visible;
        let focus_list = previous == Some(false) && list_visible;
        if !focus_detail && !focus_list {
            return;
        }
        let page = cx.entity().downgrade();
        window.defer(cx, move |window, cx| {
            let _ = page.update(cx, |page, cx| {
                if !page.active {
                    return;
                }
                if focus_detail
                    && page.list_focus.is_focused(window)
                    && page.is_narrow(window)
                    && page.selected.is_some()
                    && !page.back_to_list
                {
                    window.focus(&page.detail_focus, cx);
                } else if focus_list
                    && page.detail_focus.is_focused(window)
                    && page.is_narrow(window)
                    && (page.selected.is_none() || page.back_to_list)
                {
                    window.focus(&page.list_focus, cx);
                }
            });
        });
    }

    /// After the directory is replaced, please verify the selected items against the current directory, installation records, and orphan data sets. If any items are invalid, please clear them.
    ///
    /// @author kongweiguang
    pub(super) fn prune_selection(&mut self, cx: &mut Context<Self>) {
        let Some(entry) = self.selected.as_ref() else {
            return;
        };
        let id = entry.id();
        let in_catalog = self.catalog.as_ref().is_some_and(|catalog| {
            catalog
                .catalog
                .plugins
                .iter()
                .any(|plugin| &plugin.id == id)
        });
        let in_store = self.overview.as_ref().is_some_and(|overview| {
            overview.installed.contains_key(id)
                || overview.pending.contains_key(id)
                || overview.orphan_data.contains(id)
        });
        if in_catalog || in_store {
            return;
        }
        if let Some(token) = self.readme_cancel.take() {
            token.cancel();
        }
        self.selected = None;
        self.readme = None;
        self.readme_plugin = None;
        self.readme_error = None;
        self.readme_attempted = false;
        self.readme_generation = self.readme_generation.wrapping_add(1);
        cx.notify();
    }

    /// After the directory is replaced, the classification filtering mechanism becomes ineffective. Additionally, the cache related to the old directory icons is also lost.
    ///
    /// @author kongweiguang
    pub(super) fn reconcile_catalog_change(&mut self, cx: &mut Context<Self>) {
        let Some(catalog) = self.catalog.as_ref() else {
            return;
        };
        self.catalog_icons.clear();
        self.icon_generation = self.icon_generation.wrapping_add(1);
        if let Some(token) = self.icon_cancel.take() {
            token.cancel();
        }
        let category_removed = self.filter.category.as_ref().is_some_and(|category| {
            !catalog
                .catalog
                .plugins
                .iter()
                .any(|plugin| plugin.categories.contains(category))
        });
        if category_removed {
            self.filter.category = None;
            cx.notify();
        }
    }

    /// The list and detailed information use the same recipient directory record. Manual submissions that have not been confirmed will be processed first through the local confirmation mechanism.
    ///
    /// @author kongweiguang
    pub(super) fn selected_plugin(&self) -> Option<&CatalogPlugin> {
        let SelectedEntry::Plugin(id) = self.selected.as_ref()?;
        if unconfirmed_drop_in(self.overview.as_ref(), id).is_some() {
            return None;
        }
        self.catalog.as_ref().and_then(|catalog| {
            catalog
                .catalog
                .plugins
                .iter()
                .find(|plugin| &plugin.id == id)
        })
    }

    /// Click to select all sources for comparison.
    pub(super) fn row_selected(&self, entry: &SelectedEntry) -> bool {
        self.selected.as_ref() == Some(entry)
    }
}
