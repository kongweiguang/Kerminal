//! 扩展页面的选择状态、README 按需读取、串行图标队列与宽窄布局焦点交接。
//!
//! 图标与 README 均按代次与取消令牌隔离，离开页面、切换条目或目录换代时立即
//! 失效迟到回执；结果到达前使用固定尺寸占位，避免排版与列表行高抖动。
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
    /// 打开详情的选择入口；详情一旦打开就实际挂载，因此 README 可以读取。
    ///
    /// @author kongweiguang
    pub(super) fn select(&mut self, entry: SelectedEntry, cx: &mut Context<Self>) {
        self.select_entry(entry, true, true, cx);
    }

    /// 选择与“是否打开详情”分开：窄窗方向键只移动高亮，Enter 或点击才进入详情。
    ///
    /// 同一项重复点击/Enter 且详情已可见时不重置滚动位置，也不重复发起 README 请求。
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

    /// 切换详情页签并回到顶部，避免沿用上一页签的滚动偏移。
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

    /// 显式重试针对当前选择重新读取 README，覆盖同项去重标记。
    ///
    /// @author kongweiguang
    pub(super) fn retry_readme(&mut self, cx: &mut Context<Self>) {
        if self.selected_plugin().is_none() {
            return;
        }
        self.load_readme(cx);
    }

    /// 发起当前选择的 README 读取；调用方负责确认详情可见且存在目录条目。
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

    /// 详情因宽窄转换或重新进入而真正可见时按需补读一次 README。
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

    /// 为已安装记录与可浏览目录条目串行补取图标；到达前统一使用固定占位防止抖动。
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

    /// 把条目身份投影成行首与详情头共用的图标，未加载或失败统一回退 Puzzle。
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

    /// 挂载面切换时把焦点交给仍可见的一侧；只在边沿执行，不按帧抢焦点。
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

    /// 目录替换后按当前目录、安装记录与孤儿数据集合核对选中项，失效则清空。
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

    /// 目录替换后收敛分类筛选并失效旧目录图标缓存。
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

    /// 列表和详情共用同一受信目录记录；未确认的手动投放优先走本地确认分支。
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

    /// 行高亮按完整选择来源比较。
    pub(super) fn row_selected(&self, entry: &SelectedEntry) -> bool {
        self.selected.as_ref() == Some(entry)
    }
}
