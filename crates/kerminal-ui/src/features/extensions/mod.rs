//! 扩展页面主视图：持有交互状态、生命周期激活与主从分栏根布局。
//!
//! 子模块按职责拆分为：`state`（纯规则与模型）、`header`（页头/状态气泡/工具栏）、
//! `list`（左侧插件列表与键盘导航）、`detail` / `detail_sections`（右侧详情与标签页）、
//! `dialogs`（确认弹层）、`source`（商店来源配置）、`operations` / `updates`（异步操作与批量更新）、
//! `selection`（选中、README 与图标调度）以及 `markdown`（安全 Markdown 渲染）。
//!
//! @author kongweiguang

use crate::theme::ThemeTokens;
use gpui_kit::{
    AnyElement, AnyWindowHandle, AppContext as _, Context, Entity, EventEmitter, FocusHandle,
    InteractiveElement as _, IntoElement, ParentElement as _, Pixels, Render, ScrollHandle,
    Styled as _, Subscription, Window,
    component::{
        input::{InputEvent, InputState},
        resizable::{h_resizable, resizable_panel},
    },
    div, px,
};
use kerminal_application::{
    ApplicationTaskExecutor, PublicErrorCode,
    extensions::{
        CatalogSnapshot, DropInInspection, ExtensionIcon, ExtensionsOverview, ExtensionsService,
        InstallProgress,
    },
};
use kerminal_domain::plugins::{PluginId, PluginVersion};
use std::{
    cell::Cell,
    collections::{BTreeMap, BTreeSet},
    rc::Rc,
    sync::Arc,
};
use tokio_util::sync::CancellationToken;

mod detail;
mod detail_sections;
mod dialogs;
mod header;
mod list;
mod markdown;
mod operations;
mod selection;
mod source;
mod state;
mod updates;

#[cfg(test)]
use kerminal_application::extensions::CatalogPlugin;
use operations::finish_initial_load;
#[cfg(feature = "right-rail-acceptance")]
use state::installed_total;
use state::{
    ActiveWrite, BatchProgress, Confirmation, DetailTab, Filter, ListEntry, RetryOperation,
    SelectedEntry,
};
#[cfg(test)]
use state::{
    DropInState, EmptyStateKind, Operation, StoredActionsPolicy, WriteStage, drop_in_confirmable,
    drop_in_confirmation_operation, drop_in_state, empty_state_kind, is_registered_plugin,
    row_entry_indices, selection, stored_actions_policy, unconfirmed_drop_in,
};
#[cfg(feature = "right-rail-acceptance")]
pub use state::{ExtensionGroupSnapshot, ExtensionsAcceptanceSnapshot};

/// 重启由 Root 按会话关闭契约处理，页面不能自行结束进程。
#[derive(Clone, Debug)]
pub enum ExtensionsEvent {
    RestartRequested,
    /// 写操作完成时通知设置面板重绘，让退出拒绝提示随写入结束立即消失。
    WriteFinished,
    /// 商店来源必须走设置面板的草稿 CAS 与权威回读；页面只发请求，不直接写配置。
    CatalogSourceSaveRequested {
        url: String,
    },
}

/// 实例拥有搜索焦点与异步代次；服务和 executor 由组合根注入。
pub struct ExtensionsPage {
    service: Arc<ExtensionsService>,
    executor: ApplicationTaskExecutor,
    host_api: String,
    search: Entity<InputState>,
    _search_subscription: Subscription,
    /// 商店来源输入与搜索框分开：弹层关闭后保留的 URL 不能串到列表搜索。
    source_input: Entity<InputState>,
    _source_subscription: Subscription,
    source_dialog_open: bool,
    source_dialog_generation: u64,
    source_saving: bool,
    source_error: Option<String>,
    /// 后台保存失败且当时弹层未开启时置 `true`，保证重开时仍可见该未读原因；
    /// 已展示过的错误在取消、关闭或重开编辑器时立即清零，避免旧报错残留。
    source_error_unseen: bool,
    source_pending: Option<String>,
    catalog: Option<CatalogSnapshot>,
    offline: bool,
    catalog_error: Option<String>,
    state_error: Option<String>,
    overview: Option<ExtensionsOverview>,
    drop_ins: Vec<DropInInspection>,
    installed_icons: BTreeMap<PluginId, Option<ExtensionIcon>>,
    installed_icon_versions: BTreeMap<PluginId, PluginVersion>,
    catalog_icons: BTreeMap<PluginId, Option<Arc<[u8]>>>,
    icon_cancel: Option<CancellationToken>,
    icon_generation: u64,
    drop_in_generation: u64,
    drop_in_cancel: Option<CancellationToken>,
    drop_in_error: Option<String>,
    reloading_drop_ins: bool,
    filter: Filter,
    selected: Option<SelectedEntry>,
    detail_tab: DetailTab,
    readme: Option<String>,
    readme_plugin: Option<PluginId>,
    readme_error: Option<String>,
    readme_cancel: Option<CancellationToken>,
    readme_generation: u64,
    readme_attempted: bool,
    status: Option<String>,
    status_is_warning: bool,
    feedback_entry: Option<SelectedEntry>,
    busy: bool,
    refreshing: bool,
    initial_catalog_loading: bool,
    writing: bool,
    active_write: Option<ActiveWrite>,
    cancel: Option<CancellationToken>,
    generation: u64,
    catalog_generation: u64,
    catalog_cancel: Option<CancellationToken>,
    state_generation: u64,
    state_cancel: Option<CancellationToken>,
    progress: Option<InstallProgress>,
    active_install: Option<PluginId>,
    /// 任意写操作回执要求重启（例如启用/停用或确认 drop-in，即使不产生 `pending` 队列）时置 `true`，
    /// 让页头统一展示“立即重启”入口形成完整闭环。
    restart_required: bool,
    batch: Option<BatchProgress>,
    retry_batch: bool,
    inspecting: bool,
    active: bool,
    retry_operation: Option<RetryOperation>,
    confirmation: Option<Confirmation>,
    dialog_open: bool,
    dialog_generation: u64,
    window_handle: AnyWindowHandle,
    list_scroll: ScrollHandle,
    detail_scroll: ScrollHandle,
    content_width: Rc<Cell<Option<Pixels>>>,
    list_focus: FocusHandle,
    detail_focus: FocusHandle,
    back_to_list: bool,
    last_list_visible: Option<bool>,
}

impl EventEmitter<ExtensionsEvent> for ExtensionsPage {}

impl ExtensionsPage {
    /// 创建页面时不读取磁盘，首次加载由显式 `activate` 启动。
    ///
    /// @author kongweiguang
    pub fn new(
        service: Arc<ExtensionsService>,
        executor: ApplicationTaskExecutor,
        host_api: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let search = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(crate::locale::text("搜索扩展", "Search extensions"))
        });
        let subscription = cx.subscribe(&search, |_, _, event: &InputEvent, cx| {
            if matches!(event, InputEvent::Change) {
                cx.notify();
            }
        });
        let source_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder(crate::locale::text(
                "https://…/catalog.json",
                "https://…/catalog.json",
            ))
        });
        let source_subscription = cx.subscribe(&source_input, |page, _, event: &InputEvent, cx| {
            if matches!(event, InputEvent::Change) && page.source_error.is_some() {
                page.source_error = None;
                page.source_error_unseen = false;
                cx.notify();
            }
        });
        let window_handle = window.window_handle();
        Self {
            service,
            executor,
            host_api,
            search,
            _search_subscription: subscription,
            source_input,
            _source_subscription: source_subscription,
            source_dialog_open: false,
            source_dialog_generation: 0,
            source_saving: false,
            source_error: None,
            source_error_unseen: false,
            source_pending: None,
            catalog: None,
            offline: false,
            catalog_error: None,
            state_error: None,
            overview: None,
            drop_ins: Vec::new(),
            installed_icons: BTreeMap::new(),
            installed_icon_versions: BTreeMap::new(),
            catalog_icons: BTreeMap::new(),
            icon_cancel: None,
            icon_generation: 0,
            drop_in_generation: 0,
            drop_in_cancel: None,
            drop_in_error: None,
            reloading_drop_ins: false,
            filter: Filter::default(),
            selected: None,
            detail_tab: DetailTab::Overview,
            readme: None,
            readme_plugin: None,
            readme_error: None,
            readme_cancel: None,
            readme_generation: 0,
            readme_attempted: false,
            status: None,
            status_is_warning: false,
            feedback_entry: None,
            busy: false,
            refreshing: false,
            initial_catalog_loading: false,
            writing: false,
            active_write: None,
            cancel: None,
            generation: 0,
            catalog_generation: 0,
            catalog_cancel: None,
            state_generation: 0,
            state_cancel: None,
            progress: None,
            active_install: None,
            restart_required: false,
            batch: None,
            retry_batch: false,
            inspecting: false,
            active: false,
            retry_operation: None,
            confirmation: None,
            dialog_open: false,
            dialog_generation: 0,
            window_handle,
            list_scroll: ScrollHandle::new(),
            detail_scroll: ScrollHandle::new(),
            content_width: Rc::new(Cell::new(None)),
            list_focus: cx.focus_handle().tab_stop(true),
            detail_focus: cx.focus_handle().tab_stop(false),
            back_to_list: false,
            last_list_visible: None,
        }
    }

    /// 语言切换只更新占位符，不重建搜索实体，避免用户输入与焦点被重置。
    ///
    /// @author kongweiguang
    pub(crate) fn refresh_locale(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.search.update(cx, |input, cx| {
            input.set_placeholder(
                crate::locale::text("搜索扩展", "Search extensions"),
                window,
                cx,
            )
        });
        self.source_input.update(cx, |input, cx| {
            input.set_placeholder(
                crate::locale::text("https://…/catalog.json", "https://…/catalog.json"),
                window,
                cx,
            )
        });
    }

    /// 首次进入分别读取可信缓存、权威状态与 drop-in 观察；三者各自持代次与取消令牌并行执行。
    ///
    /// @author kongweiguang
    pub fn activate(&mut self, cx: &mut Context<Self>) {
        self.active = true;
        self.close_open_confirmation(cx);
        self.close_source_dialog(cx);
        if self.busy {
            return;
        }
        if let Some(token) = self.catalog_cancel.take() {
            token.cancel();
        }
        if let Some(token) = self.state_cancel.take() {
            token.cancel();
        }
        self.supersede_drop_in_inspection();
        let drop_in_generation = self.drop_in_generation;
        let drop_in_token = CancellationToken::new();
        self.drop_in_cancel = Some(drop_in_token.clone());
        let inspect_service = self.service.clone();
        let inspect_executor = self.executor.clone();
        cx.spawn(async move |this, cx| {
            let inspections = inspect_executor
                .run_cancellable(drop_in_token, move |cancel| async move {
                    inspect_service.inspect_drop_ins(cancel).await
                })
                .await;
            let _ = this.update(cx, |page, cx| {
                if page.drop_in_generation != drop_in_generation {
                    return;
                }
                page.drop_in_cancel = None;
                match inspections {
                    Ok(items) => {
                        page.drop_ins = items;
                        page.drop_in_error = None;
                        page.prune_selection(cx);
                    }
                    Err(error) if error.public_code() == PublicErrorCode::Cancelled => {}
                    Err(error) => {
                        page.drop_in_error = Some(error.public_message().to_owned());
                    }
                }
                cx.notify();
            });
        })
        .detach();

        self.busy = true;
        self.refreshing = true;
        self.initial_catalog_loading = true;
        self.reloading_drop_ins = false;
        self.catalog_generation = self.catalog_generation.wrapping_add(1);
        self.state_generation = self.state_generation.wrapping_add(1);
        let catalog_generation = self.catalog_generation;
        let state_generation = self.state_generation;
        let catalog_token = CancellationToken::new();
        let state_token = CancellationToken::new();
        self.catalog_cancel = Some(catalog_token.clone());
        self.state_cancel = Some(state_token.clone());
        let pending = Rc::new(Cell::new(2u8));
        let state_service = self.service.clone();
        let state_executor = self.executor.clone();
        let state_pending = pending.clone();
        cx.spawn(async move |this, cx| {
            let result = state_executor
                .run_cancellable(state_token, move |token| async move {
                    let _ = token;
                    state_service.overview().await
                })
                .await;
            let _ = this.update(cx, |page, cx| {
                if page.state_generation != state_generation {
                    return;
                }
                page.state_cancel = None;
                match result {
                    Ok(overview) => {
                        page.overview = Some(overview);
                        page.state_error = None;
                        page.prune_selection(cx);
                    }
                    Err(error) if error.public_code() == PublicErrorCode::Cancelled => {}
                    Err(error) => {
                        page.state_error = Some(error.public_message().to_owned());
                    }
                }
                finish_initial_load(page, &state_pending, cx);
                cx.notify();
            });
        })
        .detach();
        let catalog_service = self.service.clone();
        let catalog_executor = self.executor.clone();
        let catalog_pending = pending.clone();
        cx.spawn(async move |this, cx| {
            let result = catalog_executor
                .run_cancellable(catalog_token, move |token| async move {
                    let _ = token;
                    catalog_service.cached_catalog().await
                })
                .await;
            let _ = this.update(cx, |page, cx| {
                if page.catalog_generation != catalog_generation {
                    return;
                }
                page.catalog_cancel = None;
                page.refreshing = false;
                page.initial_catalog_loading = false;
                match result {
                    Ok(catalog) => {
                        page.offline = catalog.as_ref().is_some_and(|snapshot| snapshot.stale);
                        page.catalog = catalog;
                        page.catalog_error = None;
                        page.reconcile_catalog_change(cx);
                        page.prune_selection(cx);
                    }
                    Err(error) if error.public_code() == PublicErrorCode::Cancelled => {}
                    Err(error) => {
                        page.catalog_error = Some(error.public_message().to_owned());
                    }
                }
                finish_initial_load(page, &catalog_pending, cx);
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    /// 离开扩展分类或关闭设置时立即失去可见性；只取消只读/预检任务，在途写入仍受 `writing` 保护。
    ///
    /// @author kongweiguang
    pub(crate) fn deactivate(&mut self, cx: &mut Context<Self>) {
        self.active = false;
        self.close_open_confirmation(cx);
        self.close_source_dialog(cx);
        self.supersede_drop_in_inspection();
        self.icon_generation = self.icon_generation.wrapping_add(1);
        if let Some(token) = self.icon_cancel.take() {
            token.cancel();
        }
        self.catalog_generation = self.catalog_generation.wrapping_add(1);
        self.state_generation = self.state_generation.wrapping_add(1);
        self.initial_catalog_loading = false;
        if let Some(token) = self.catalog_cancel.take() {
            token.cancel();
        }
        if let Some(token) = self.state_cancel.take() {
            token.cancel();
        }
        let readme_in_flight = self.readme_cancel.is_some();
        let cached_readme_matches = !readme_in_flight
            && self.readme_error.is_none()
            && self.readme_attempted
            && (self.readme_plugin.is_none()
                || self.selected.as_ref().map(SelectedEntry::id) == self.readme_plugin.as_ref());
        if let Some(token) = self.readme_cancel.take() {
            token.cancel();
        }
        if !cached_readme_matches {
            self.readme_generation = self.readme_generation.wrapping_add(1);
            self.readme_attempted = false;
            if self.readme.is_some()
                && self.selected.as_ref().map(SelectedEntry::id) != self.readme_plugin.as_ref()
            {
                self.readme = None;
                self.readme_plugin = None;
            }
        }
        self.refreshing = false;
        if !self.writing {
            self.busy = false;
            self.generation = self.generation.wrapping_add(1);
            if self.inspecting {
                self.inspecting = false;
                if let Some(token) = self.cancel.take() {
                    token.cancel();
                }
            }
        }
        if self.reloading_drop_ins && !self.writing {
            self.reloading_drop_ins = false;
            self.busy = false;
        }
    }

    /// 验收只注入系统文件选择结果，后续仍经过正式预检、确认和安装流程。
    #[cfg(feature = "right-rail-acceptance")]
    pub(crate) fn acceptance_inspect_file(
        &mut self,
        path: std::path::PathBuf,
        cx: &mut Context<Self>,
    ) -> kerminal_application::AppResult<()> {
        if self.busy {
            return Err(kerminal_application::AppError::conflict(
                "扩展页面正在处理操作",
            ));
        }
        self.inspect_file(path, cx);
        Ok(())
    }

    /// 分栏阈值按真实内容区与当前 rem 计算；列表 18rem 加详情 26rem 及间隔。
    pub(super) fn is_narrow(&self, window: &Window) -> bool {
        self.content_width
            .get()
            .is_some_and(|width| width < dual_min_width(window))
    }

    /// 只有写操作会改变插件目录和待重启集合；只读加载不应阻止退出。
    pub fn is_writing(&self) -> bool {
        self.writing
    }

    /// 用户取消安装时只取消可取消的后台任务，已提交结果仍由应用层回读与收尾。
    pub fn cancel(&mut self) {
        if let Some(token) = &self.cancel {
            token.cancel();
        }
    }

    /// 目录刷新有独立取消令牌，不能借用安装取消而让两个操作互相干扰。
    ///
    /// @author kongweiguang
    pub(crate) fn cancel_refresh(&mut self) {
        if let Some(token) = &self.catalog_cancel {
            token.cancel();
        }
    }

    /// 初始缓存读取不接受取消，只有进入网络刷新阶段才暴露取消入口。
    pub(super) fn can_cancel_catalog_refresh(&self) -> bool {
        self.refreshing && !self.initial_catalog_loading && self.catalog_cancel.is_some()
    }

    /// 验收读取真实页面和服务回执投影，不能用构造数据替代安装结果。
    ///
    /// @author kongweiguang
    #[cfg(feature = "right-rail-acceptance")]
    pub fn acceptance_snapshot(&self) -> ExtensionsAcceptanceSnapshot {
        let plugins = self
            .catalog
            .as_ref()
            .map_or(&[][..], |snapshot| snapshot.catalog.plugins.as_slice());
        let groups = self
            .list_entries(plugins, "")
            .into_iter()
            .filter_map(|entry| match entry {
                ListEntry::Header { group, count } => Some(ExtensionGroupSnapshot {
                    kind: group.acceptance_kind(),
                    count,
                    collapsed: false,
                }),
                ListEntry::Row(_) => None,
            })
            .collect();
        let batch_items = match self.confirmation.as_ref() {
            Some(Confirmation::BatchUpdate(plan)) => plan
                .items
                .iter()
                .map(|item| {
                    format!(
                        "{} {}→{}",
                        item.id.as_str(),
                        item.from,
                        item.selection.version
                    )
                })
                .collect(),
            _ => Vec::new(),
        };
        ExtensionsAcceptanceSnapshot {
            catalog_entries: self
                .catalog
                .as_ref()
                .map_or(0, |value| value.catalog.plugins.len()),
            installed: installed_total(self.overview.as_ref()),
            pending: self
                .overview
                .as_ref()
                .map_or(0, |value| value.pending.len()),
            offline: self.offline,
            busy: self.busy,
            selected: self
                .selected
                .as_ref()
                .map(|entry| entry.id().as_str().to_owned()),
            error: self
                .status
                .clone()
                .or_else(|| self.catalog_error.clone())
                .or_else(|| self.state_error.clone())
                .or_else(|| self.drop_in_error.clone())
                .or_else(|| self.readme_error.clone()),
            catalog_error: self.catalog_error.clone(),
            state_error: self.state_error.clone(),
            readme_error: self.readme_error.clone(),
            confirmation_visible: self.confirmation.is_some(),
            confirmation_kind: self
                .confirmation
                .as_ref()
                .map(|confirmation| match confirmation {
                    Confirmation::File(_, _) => "file",
                    Confirmation::Install(_) => "install",
                    Confirmation::BatchUpdate(_) => "batch_update",
                    Confirmation::DeleteData(_) => "delete_data",
                    Confirmation::DropIn(_) => "drop_in",
                }),
            confirmation_id: self.confirmation.as_ref().map(|confirmation| {
                match confirmation {
                    Confirmation::File(_, inspection) => inspection.id.as_str(),
                    Confirmation::Install(selection) => selection.id.as_str(),
                    Confirmation::BatchUpdate(plan) => {
                        plan.items.first().map_or("", |item| item.id.as_str())
                    }
                    Confirmation::DeleteData(id) => id.as_str(),
                    Confirmation::DropIn(inspection) => inspection.id.as_str(),
                }
                .to_owned()
            }),
            confirmation_permissions: self.confirmation.as_ref().map(|confirmation| {
                match confirmation {
                    Confirmation::File(_, inspection) => inspection.permissions.clone(),
                    Confirmation::Install(selection) => self
                        .catalog
                        .as_ref()
                        .and_then(|catalog| {
                            catalog
                                .catalog
                                .plugins
                                .iter()
                                .find(|plugin| plugin.id == selection.id)
                        })
                        .map_or_else(Vec::new, |plugin| plugin.permissions.clone()),
                    Confirmation::BatchUpdate(_) | Confirmation::DeleteData(_) => Vec::new(),
                    Confirmation::DropIn(inspection) => inspection.permissions.clone(),
                }
            }),
            pending_restart: self.restart_required
                || self
                    .overview
                    .as_ref()
                    .is_some_and(|overview| !overview.pending.is_empty()),
            content_width: self.content_width.get().map(|width| width.as_f32()),
            back_to_list: self.back_to_list,
            groups,
            update_candidates: self.update_candidates().len(),
            batch_items,
            batch_progress: self
                .batch
                .as_ref()
                .map(|batch| format!("{}/{} {}", batch.index + 1, batch.total, batch.id.as_str())),
            source_url: self.service.source_url(),
            source_dialog_open: self.source_dialog_open,
            source_saving: self.source_saving,
            source_error: self.source_error.clone(),
        }
    }
}

impl Render for ExtensionsPage {
    /// 页头与单张主从卡片共同承担设置页的既有留白，卡片内部各自滚动。
    ///
    /// @author kongweiguang
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.active = true;
        let theme = ThemeTokens::current(window, cx).for_settings();
        self.ensure_icons(cx);
        let query = self.search.read(cx).value().trim().to_lowercase();
        let plugins = self
            .catalog
            .as_ref()
            .map_or(&[][..], |snapshot| snapshot.catalog.plugins.as_slice());
        let mut categories = BTreeSet::new();
        for plugin in plugins {
            categories.extend(plugin.categories.iter().cloned());
        }
        let update_count = self.update_candidates().len();
        let entries = self.list_entries(plugins, &query);
        let narrow = self.is_narrow(window);
        let detail_visible = !narrow || (self.selected.is_some() && !self.back_to_list);
        let list_visible = !narrow || !detail_visible;
        self.ensure_readme_for_visible_detail(detail_visible, cx);
        self.hand_over_focus_on_layout_change(list_visible, window, cx);
        let show_activity = self.inspecting
            || (self.progress.is_some()
                && (!list_visible
                    || !entries
                        .iter()
                        .any(|entry| matches!(entry, ListEntry::Row(row) if row.installing))));
        let header = self.render_header(show_activity, theme, cx);
        let toolbar = self.render_toolbar(&categories, update_count, theme, cx);
        let list = self.render_list(&entries, theme, window, cx);
        let detail = self.render_detail(narrow, theme, cx);
        let inner: AnyElement = if narrow {
            div()
                .flex_1()
                .min_w(px(0.))
                .min_h(px(0.))
                .overflow_hidden()
                .flex()
                .child(if detail_visible { detail } else { list })
                .into_any_element()
        } else {
            let rem = window.rem_size();
            h_resizable("extensions-split")
                .child(
                    resizable_panel()
                        .fixed()
                        .size(rem * 22.0)
                        .size_range(rem * 18.0..rem * 28.0)
                        .child(list),
                )
                .child(resizable_panel().child(detail))
                .into_any_element()
        };
        let measured = self.content_width.clone();
        let entity_id = cx.entity_id();
        let body = div()
            .flex_1()
            .min_w(px(0.))
            .min_h(px(0.))
            .overflow_hidden()
            .flex()
            .child(inner)
            .on_children_prepainted(move |bounds, _, cx| {
                let Some(bounds) = bounds.first() else {
                    return;
                };
                let width = bounds.size.width;
                if measured.get() != Some(width) {
                    measured.set(Some(width));
                    cx.notify(entity_id);
                }
            });

        let card = div()
            .w_full()
            .flex_1()
            .min_h(px(0.))
            .flex()
            .flex_col()
            .bg(theme.content_surface())
            .border_1()
            .border_color(theme.border)
            .rounded(theme.radius_panel)
            .overflow_hidden()
            .child(toolbar)
            .child(body);

        div()
            .id("extensions-page")
            .size_full()
            .relative()
            .px(theme.metrics.section_gap)
            .py(theme.metrics.panel_padding)
            .flex()
            .flex_col()
            .gap(theme.metrics.gap * 1.5)
            .child(header)
            .child(card)
    }
}

/// 列表与详情并排所需的最小内容宽度；低于它时按同一规则降级为单栏。
fn dual_min_width(window: &Window) -> Pixels {
    window.rem_size() * 46.0
}

#[cfg(test)]
#[path = "../../../tests/unit/extensions_page.rs"]
mod tests;
