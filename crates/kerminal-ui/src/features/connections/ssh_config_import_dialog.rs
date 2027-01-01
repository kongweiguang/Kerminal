//! The SSH Config import wizard is linked to the panel navigation within the same window.
//!
//! @author kongweiguang

use std::{
    collections::{BTreeSet, HashMap},
    path::PathBuf,
    sync::Arc,
};

use gpui_kit::{
    Anchor, AnyWindowHandle, App, AppContext as _, Context, Entity, EventEmitter, Focusable as _,
    FontWeight, Global, PathPromptOptions, ScrollHandle, Subscription, Task, WeakEntity, Window,
    WindowId,
    assets::IconName,
    component::{
        Disableable as _, WindowExt as _,
        button::{Button, ButtonVariants as _},
        dialog::DialogEntrance,
        input::{InputEvent, InputState},
        notification::Notification,
        select::{SelectEvent, SelectState},
    },
    div,
    prelude::*,
    rems,
};
use kerminal_core::{
    AppError, ApplicationTaskExecutor, PublicErrorCode,
    connections::{
        SshConfigImportEntry, SshConfigImportPreview, SshConfigImportReport,
        SshConfigImportService,
        management::{HostGroup, HostManagementService},
    },
};

use super::{
    form::{HostGroupOption, group_select_options},
    host_navigation::HostNavigation,
    panel::ConnectionsPanel,
};
use crate::theme::ThemeTokens;

#[path = "ssh_config_import_render.rs"]
mod render;

/// Reuse the same notification slot to avoid multiple stacked notifications due to continuous imports.
struct SshConfigImportNotification;

/// The window identity serves as a connection point between components. Weak references do not extend the lifespan of panels or navigation elements.
#[derive(Default)]
struct WindowImports {
    panels: HashMap<WindowId, WeakEntity<ConnectionsPanel>>,
    navigation: HashMap<WindowId, WeakEntity<HostNavigation>>,
}
impl Global for WindowImports {}

/// The connection panel registers the window to which it belongs during construction. Once the window is closed, the weak reference becomes invalid.
/// @author kongweiguang
pub(super) fn register_panel(window: &Window, cx: &mut Context<ConnectionsPanel>) {
    let id = window.window_handle().window_id();
    let panel = cx.weak_entity();
    if cx.try_global::<WindowImports>().is_none() {
        cx.set_global(WindowImports::default());
    }
    let registry = cx.global_mut::<WindowImports>();
    registry.panels.retain(|_, owner| owner.upgrade().is_some());
    registry.panels.insert(id, panel);
}

/// After the import is completed, only the host tree in the same window will be refreshed. Navigation entities from other workpaces cannot be borrowed.
/// @author kongweiguang
pub(super) fn register_navigation(window: &Window, cx: &mut Context<HostNavigation>) {
    let id = window.window_handle().window_id();
    let navigation = cx.weak_entity();
    if cx.try_global::<WindowImports>().is_none() {
        cx.set_global(WindowImports::default());
    }
    let registry = cx.global_mut::<WindowImports>();
    registry
        .navigation
        .retain(|_, owner| owner.upgrade().is_some());
    registry.navigation.insert(id, navigation);
}

/// When the service is not injected, no executable entry point is provided; read-only recovery also cannot be used to initiate writing operations.
/// @author kongweiguang
pub(super) fn available(window: &Window, app: &App) -> bool {
    app.try_global::<WindowImports>()
        .and_then(|registry| registry.panels.get(&window.window_handle().window_id()))
        .and_then(WeakEntity::upgrade)
        .is_some_and(|panel| panel.read(app).ssh_config_import_available())
}

/// Submission is complete. All registered host trees and connection panels that have not been edited will be refreshed to prevent outdated directory information or conflicts with other processes.
///
/// @author kongweiguang
fn refresh_navigation(_window_id: WindowId, cx: &mut App) {
    let (navigations, panels) = cx
        .try_global::<WindowImports>()
        .map(|registry| {
            let navigations: Vec<_> = registry
                .navigation
                .values()
                .filter_map(WeakEntity::upgrade)
                .collect();
            let panels: Vec<_> = registry
                .panels
                .values()
                .filter_map(WeakEntity::upgrade)
                .collect();
            (navigations, panels)
        })
        .unwrap_or_default();
    for navigation in navigations {
        navigation.update(cx, |navigation, cx| navigation.reload(cx));
    }
    for panel in panels {
        panel.update(cx, |panel, cx| panel.sync_from_peer_window(cx));
    }
}

/// The task notification is stored in a view. Only those imports that have been confirmed to be completed will trigger the update of the directory.
#[derive(Clone, Debug)]
pub(super) enum SshConfigImportEvent {
    Finished {
        imported: Vec<kerminal_core::connections::management::ManagedHost>,
        unknown: bool,
    },
    Reconciled,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Phase {
    Idle,
    Scanning,
    Importing,
}

/// In the list box, you can switch between hosts that can be imported, as well as those that cause conflicts or can be ignored. The height of the dialog box remains fixed throughout the process.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
enum ImportViewTab {
    #[default]
    Available,
    Issues,
}

/// The scanning result is a frozen snapshot. Re-scaning the same path while retaining the user's selected preferences and scroll position will automatically make the old preview ineffective upon manual modification of the path.
pub(crate) struct SshConfigImportDialog {
    service: Arc<dyn SshConfigImportService>,
    hosts: HostManagementService,
    executor: ApplicationTaskExecutor,
    path: Entity<InputState>,
    filter: Entity<InputState>,
    group_select: Entity<SelectState<Vec<HostGroupOption>>>,
    target_group_id: Option<String>,
    list_scroll: ScrollHandle,
    _subscriptions: Vec<Subscription>,
    phase: Phase,
    picking: bool,
    suppress_path_invalidation: bool,
    generation: u64,
    scan_task: Option<Task<()>>,
    scanned_path: Option<Option<PathBuf>>,
    preview: Option<SshConfigImportPreview>,
    selected: BTreeSet<String>,
    active_tab: ImportViewTab,
    status: Option<String>,
    error: Option<String>,
    unknown: bool,
    unknown_targets: Vec<(String, kerminal_core::model::identity::HostId)>,
    unknown_unidentified: bool,
    preview_skipped: usize,
    owner: WeakEntity<ConnectionsPanel>,
    window_id: WindowId,
    window_handle: AnyWindowHandle,
}
impl EventEmitter<SshConfigImportEvent> for SshConfigImportDialog {}

impl SshConfigImportDialog {
    /// Leave the field empty to use the system’s default path. The service will automatically determine the home directory, preventing the UI from having to guess the Windows user directory.
    /// @author kongweiguang
    fn new(
        service: Arc<dyn SshConfigImportService>,
        hosts: HostManagementService,
        executor: ApplicationTaskExecutor,
        groups: &[HostGroup],
        owner: WeakEntity<ConnectionsPanel>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let path = cx.new(|cx| InputState::new(window, cx).placeholder("~/.ssh/config"));
        let filter = cx.new(|cx| {
            InputState::new(window, cx).placeholder(crate::locale::text("筛选主机…", "Filter…"))
        });
        let group_select =
            cx.new(|cx| SelectState::new(group_select_options(groups), None, window, cx));
        group_select.update(cx, |select, cx| {
            select.set_selected_value(&None, window, cx);
        });
        let path_subscription =
            cx.subscribe(&path, |dialog, _, event: &InputEvent, cx| match event {
                InputEvent::Change
                    if !dialog.suppress_path_invalidation
                        && dialog.phase != Phase::Importing
                        && !dialog.unknown =>
                {
                    dialog.invalidate_preview_for_path_edit(cx);
                }
                InputEvent::PressEnter { .. } => {
                    dialog.scan(cx);
                }
                _ => {}
            });
        let filter_subscription = cx.subscribe(&filter, |_, _, event: &InputEvent, cx| {
            if matches!(event, InputEvent::Change) {
                cx.notify();
            }
        });
        let group_subscription = cx.subscribe(
            &group_select,
            |dialog, _, event: &SelectEvent<Vec<HostGroupOption>>, cx| {
                if let SelectEvent::Confirm(Some(group_id)) = event {
                    dialog.target_group_id = group_id.clone();
                    cx.notify();
                }
            },
        );
        let window_handle = window.window_handle();
        Self {
            service,
            hosts,
            executor,
            path,
            filter,
            group_select,
            target_group_id: None,
            list_scroll: ScrollHandle::new(),
            _subscriptions: vec![path_subscription, filter_subscription, group_subscription],
            phase: Phase::Idle,
            picking: false,
            suppress_path_invalidation: false,
            generation: 0,
            scan_task: None,
            scanned_path: None,
            preview: None,
            selected: BTreeSet::new(),
            active_tab: ImportViewTab::Available,
            status: None,
            error: None,
            unknown: false,
            unknown_targets: Vec::new(),
            unknown_unidentified: false,
            preview_skipped: 0,
            owner,
            window_id: window_handle.window_id(),
            window_handle,
        }
    }

    /// After manually editing the path, the old scan snapshot will become invalid immediately. This prevents accidentally submitting the old path hosts to the new path context.
    /// @author kongweiguang
    fn invalidate_preview_for_path_edit(&mut self, cx: &mut Context<Self>) {
        self.generation = self.generation.wrapping_add(1);
        self.scan_task = None;
        self.phase = Phase::Idle;
        self.scanned_path = None;
        self.preview = None;
        self.selected.clear();
        self.active_tab = ImportViewTab::Available;
        self.error = None;
        self.status = None;
        cx.notify();
    }

    /// Map the default path to None. All other input values will remain as the user-defined original paths.
    /// @author kongweiguang
    fn selected_path(&self, cx: &App) -> Result<Option<PathBuf>, AppError> {
        let text = self.path.read(cx).value().to_string();
        resolve_import_path(&text)
    }

    /// During scanning, existing previews are retained, and users can choose to avoid full-screen flashing. Once the results are available, they are merged using the same origin path.
    /// @author kongweiguang
    fn scan(&mut self, cx: &mut Context<Self>) {
        if self.phase == Phase::Importing || self.unknown {
            return;
        }
        self.generation = self.generation.wrapping_add(1);
        let generation = self.generation;
        self.scan_task = None;
        self.error = None;
        self.status = None;
        let path = match self.selected_path(cx) {
            Ok(path) => path,
            Err(error) => {
                self.phase = Phase::Idle;
                self.error = Some(error.public_message().to_owned());
                cx.notify();
                return;
            }
        };
        self.phase = Phase::Scanning;
        let service = self.service.clone();
        let hosts = self.hosts.clone();
        let executor = self.executor.clone();
        let target_path = path.clone();
        cx.notify();
        self.scan_task = Some(cx.spawn(async move |this, cx| {
            let result = executor
                .run(move |cancel| async move {
                    if cancel.is_cancelled() {
                        return Err(AppError::cancelled("SSH 配置扫描已取消"));
                    }
                    let existing = hosts.list_hosts().await?;
                    let groups = hosts.load_groups().await.ok().map(|snapshot| snapshot.groups);
                    if cancel.is_cancelled() {
                        return Err(AppError::cancelled("SSH 配置扫描已取消"));
                    }
                    let preview = service.preview(path.as_deref(), &existing).await?;
                    Ok((preview, groups))
                })
                .await;
            let _ = this.update(cx, |dialog, cx| {
                if dialog.generation != generation || dialog.phase != Phase::Scanning {
                    return;
                }
                dialog.phase = Phase::Idle;
                dialog.scan_task = None;
                match result {
                    Ok((preview, groups)) => {
                        if let Some(groups) = groups {
                            dialog.sync_group_options(&groups, cx);
                        }
                        let mut seen = BTreeSet::new();
                        if preview
                            .candidates
                            .iter()
                            .any(|entry| !seen.insert(entry.name.clone()))
                        {
                            dialog.error = Some(
                                crate::locale::text(
                                    "扫描结果包含重复别名，无法安全选择。",
                                    "The scan contains duplicate aliases and cannot be safely selected.",
                                )
                                .to_string(),
                            );
                        } else {
                            let same_source = dialog.scanned_path.as_ref() == Some(&target_path);
                            dialog.selected = merge_selection_after_scan(
                                dialog.preview.as_ref(),
                                &dialog.selected,
                                &preview,
                                same_source,
                            );
                            dialog.scanned_path = Some(target_path);
                            dialog.preview = Some(preview);
                            if dialog.active_tab == ImportViewTab::Issues
                                && dialog.issues_count() == 0
                            {
                                dialog.active_tab = ImportViewTab::Available;
                            }
                        }
                    }
                    Err(error) => dialog.error = Some(error.public_message().to_owned()),
                }
                cx.notify();
            });
        }));
    }

    /// While scanning, the latest group list will also be synchronized. If the originally selected group has been deleted, the system will revert to a state where no groups are selected.
    /// @author kongweiguang
    fn sync_group_options(&mut self, groups: &[HostGroup], cx: &mut Context<Self>) {
        if let Some(selected_id) = &self.target_group_id
            && !groups.iter().any(|group| &group.id == selected_id)
        {
            self.target_group_id = None;
        }
        let target_group = self.target_group_id.clone();
        let options = group_select_options(groups);
        let group_select = self.group_select.clone();
        let _ = self.window_handle.update(cx, |_, window, app| {
            group_select.update(app, |select, cx| {
                select.set_items(options, window, cx);
                select.set_selected_value(&target_group, window, cx);
            });
        });
    }

    /// The total number of conflicts and ignored items currently previewed, used for tab counting and switching between states.
    /// @author kongweiguang
    fn issues_count(&self) -> usize {
        self.preview
            .as_ref()
            .map_or(0, |preview| preview.conflicts.len() + preview.skipped.len())
    }

    /// Clear the search filters, and the complete list of candidates will be displayed again, without changing the selected items.
    /// @author kongweiguang
    fn clear_filter(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.filter
            .update(cx, |input, cx| input.set_value(String::new(), window, cx));
        cx.notify();
    }

    /// Switch to the selected state of a single host; modifications are prohibited during the import process or when the result is unknown.
    /// @author kongweiguang
    fn toggle_candidate(&mut self, name: &str, checked: bool, cx: &mut Context<Self>) {
        if self.phase == Phase::Importing || self.unknown {
            return;
        }
        if checked {
            self.selected.insert(name.to_owned());
        } else {
            self.selected.remove(name);
        }
        cx.notify();
    }

    /// Select all or cancel selection only affects the currently visible filtered results, to avoid accidentally modifying hosts that are already hidden from the filter.
    /// @author kongweiguang
    fn toggle_visible_selection(
        &mut self,
        visible_names: Vec<String>,
        select_all: bool,
        cx: &mut Context<Self>,
    ) {
        if self.phase == Phase::Importing || self.unknown || visible_names.is_empty() {
            return;
        }
        if select_all {
            for name in visible_names {
                self.selected.insert(name);
            }
        } else {
            for name in visible_names {
                self.selected.remove(&name);
            }
        }
        cx.notify();
    }

    /// Switch between the “Importable/Conflicting and Ignored” tabs in the list box. The switching between these tabs occurs smoothly within a fixed height range.
    /// @author kongweiguang
    fn switch_tab(&mut self, tab: ImportViewTab, cx: &mut Context<Self>) {
        if self.active_tab == tab {
            return;
        }
        self.active_tab = tab;
        cx.notify();
    }

    /// The selector only fills in the path of this window. If the user cancels, the existing scan results will not be changed. After filling in, a smooth transition to the new scan occurs.
    /// @author kongweiguang
    fn choose_file(&mut self, cx: &mut Context<Self>) {
        if self.phase == Phase::Importing || self.unknown || self.picking {
            return;
        }
        self.picking = true;
        let generation = self.generation;
        let paths = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: Some(crate::locale::text(
                "选择 SSH Config 文件",
                "Choose an SSH Config file",
            )),
        });
        cx.notify();
        cx.spawn(async move |this, cx| {
            let result = paths.await;
            let _ = this.update_in(cx, |dialog, window, cx| {
                dialog.picking = false;
                if dialog.generation != generation || dialog.phase == Phase::Importing {
                    cx.notify();
                    return;
                }
                match result {
                    Ok(Ok(Some(paths))) => {
                        if let Some(path) = paths.into_iter().next() {
                            if let Some(path) = path.to_str() {
                                dialog.suppress_path_invalidation = true;
                                dialog.path.update(cx, |input, cx| {
                                    input.set_value(path.to_owned(), window, cx)
                                });
                                dialog.suppress_path_invalidation = false;
                                dialog.scan(cx);
                            } else {
                                dialog.error = Some(
                                    crate::locale::text(
                                        "所选路径无法表示为文本。",
                                        "The selected path cannot be represented as text.",
                                    )
                                    .to_string(),
                                );
                            }
                        }
                    }
                    Ok(Ok(None)) => {}
                    _ => {
                        dialog.error = Some(
                            crate::locale::text(
                                "系统文件选择器不可用。",
                                "The system file picker is unavailable.",
                            )
                            .to_string(),
                        )
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Only the preview entries that are selected will be submitted, and the selected target group will be applied to them. If the results are unknown, playback will be prohibited.
    /// @author kongweiguang
    fn import_selected(&mut self, cx: &mut Context<Self>) {
        if self.phase != Phase::Idle || self.unknown || self.picking {
            return;
        }
        let entries = self
            .preview
            .as_ref()
            .map(|preview| selected_entries(preview, &self.selected))
            .unwrap_or_default();
        if entries.is_empty() {
            return;
        }
        self.preview_skipped = self.preview.as_ref().map_or(0, |preview| {
            preview.conflicts.len()
                + preview.skipped.len()
                + preview.candidates.len().saturating_sub(entries.len())
        });
        self.scan_task = None;
        self.phase = Phase::Importing;
        self.error = None;
        self.status = None;
        let service = self.service.clone();
        let hosts = self.hosts.clone();
        let executor = self.executor.clone();
        let group_id = self.target_group_id.clone();
        cx.notify();
        cx.spawn(async move |this, cx| {
            let result = executor
                .run(move |cancel| async move {
                    if cancel.is_cancelled() {
                        return Err(AppError::cancelled("SSH 导入已取消"));
                    }
                    service.import(entries, &hosts, group_id).await
                })
                .await;
            let _ = this.update(cx, |dialog, cx| {
                dialog.phase = Phase::Idle;
                match result {
                    Ok(report) => dialog.finish_report(report, cx),
                    Err(error) => {
                        dialog.unknown = error.public_code() == PublicErrorCode::OutcomeUnknown;
                        dialog.unknown_unidentified = dialog.unknown;
                        dialog.error = Some(if dialog.unknown {
                            crate::locale::text(
                                "导入结果未知且缺少主机 ID，请先核对主机目录；已暂停再次导入。",
                                "The import outcome is unknown and no host ID is available. Check the host directory; further imports are paused.",
                            ).to_string()
                        } else {
                            error.public_message().to_owned()
                        });
                        if dialog.unknown {
                            cx.emit(SshConfigImportEvent::Finished {
                                imported: Vec::new(),
                                unknown: true,
                            });
                            refresh_navigation(dialog.window_id, cx);
                        }
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// When all imports are successful, the pop-up window will automatically close and a prompt will be sent. In case of failures, skipped items, or unknown results, the pop-up window will remain open for further verification.
    /// @author kongweiguang
    fn finish_report(&mut self, report: SshConfigImportReport, cx: &mut Context<Self>) {
        let unknown = report
            .failed
            .iter()
            .any(|failure| failure.error.public_code() == PublicErrorCode::OutcomeUnknown);
        let succeeded = report.imported.len();
        let runtime_skipped = report.skipped.len();
        let skipped = runtime_skipped + self.preview_skipped;
        let failed = report.failed.len();
        let failure_details = report
            .failed
            .iter()
            .map(|failure| {
                let id = failure
                    .host_id
                    .as_ref()
                    .map(|id| format!(" · {id}"))
                    .unwrap_or_default();
                format!("{}{}：{}", failure.name, id, failure.error.public_message())
            })
            .collect::<Vec<_>>()
            .join("\n");
        self.unknown_unidentified = report.failed.iter().any(|failure| {
            failure.error.public_code() == PublicErrorCode::OutcomeUnknown
                && failure.host_id.is_none()
        });
        self.unknown_targets = report
            .failed
            .iter()
            .filter(|failure| failure.error.public_code() == PublicErrorCode::OutcomeUnknown)
            .filter_map(|failure| failure.host_id.clone().map(|id| (failure.name.clone(), id)))
            .collect();
        self.unknown = unknown;
        self.status = Some(
            crate::locale::text(
                format!("已导入 {succeeded} · 跳过 {skipped} · 失败 {failed}"),
                format!("Imported {succeeded} · Skipped {skipped} · Failed {failed}"),
            )
            .to_string(),
        );
        if unknown {
            let instruction = if self.unknown_unidentified {
                crate::locale::text(
                    "写入结果未知且缺少主机 ID，请先核对主机目录；已暂停再次导入。",
                    "The write outcome is unknown and a host ID is missing. Check the host directory; further imports are paused.",
                )
            } else {
                crate::locale::text(
                    "写入结果未知，请按主机 ID 读回核对；暂不能再次导入。",
                    "The write outcome is unknown. Read back the host ID before importing again.",
                )
            };
            self.error = Some(format!("{}\n{}", instruction, failure_details));
        } else if !failure_details.is_empty() {
            self.error = Some(failure_details);
        }
        self.preview = None;
        self.scanned_path = None;
        self.selected.clear();
        cx.emit(SshConfigImportEvent::Finished {
            imported: report.imported,
            unknown,
        });
        refresh_navigation(self.window_id, cx);

        if !unknown && failed == 0 && runtime_skipped == 0 && succeeded > 0 {
            let summary = crate::locale::text(
                format!("已导入 {succeeded} 台主机"),
                format!(
                    "Imported {succeeded} {}",
                    if succeeded == 1 { "host" } else { "hosts" }
                ),
            );
            self.detach_from_owner(cx);
            let window_handle = self.window_handle;
            cx.defer(move |app| {
                let _ = window_handle.update(app, |_, window, cx| {
                    window.close_dialog(cx);
                    window.push_notification(
                        Notification::success(summary)
                            .id::<SshConfigImportNotification>()
                            .placement(Anchor::BottomRight),
                        cx,
                    );
                });
            });
        }
    }

    /// For unknown writes, read back using the original HostId. The retry mechanism is only activated after the read operation is successful. No automatic replay is performed.
    /// @author kongweiguang
    fn readback_unknown(&mut self, cx: &mut Context<Self>) {
        if !self.unknown
            || self.unknown_unidentified
            || self.unknown_targets.is_empty()
            || self.phase != Phase::Idle
        {
            return;
        }
        self.phase = Phase::Scanning;
        let targets = self.unknown_targets.clone();
        let hosts = self.hosts.clone();
        let executor = self.executor.clone();
        cx.notify();
        cx.spawn(async move |this, cx| {
            let result = executor
                .run(move |_| async move {
                    let mut facts = Vec::new();
                    for (name, id) in targets {
                        let exists = hosts.load_host(&id).await?.is_some();
                        facts.push((name, id, exists));
                    }
                    Ok(facts)
                })
                .await;
            let _ = this.update(cx, |dialog, cx| {
                dialog.phase = Phase::Idle;
                match result {
                    Ok(facts) => {
                        dialog.unknown = false;
                        dialog.unknown_targets.clear();
                        dialog.unknown_unidentified = false;
                        dialog.error = None;
                        dialog.status = Some(
                            facts
                                .into_iter()
                                .map(|(name, id, exists)| {
                                    format!(
                                        "{} · {}：{}",
                                        name,
                                        id,
                                        if exists {
                                            crate::locale::text("已存在", "Present")
                                        } else {
                                            crate::locale::text("未找到", "Not found")
                                        }
                                    )
                                })
                                .collect::<Vec<_>>()
                                .join("\n"),
                        );
                        cx.emit(SshConfigImportEvent::Reconciled);
                        refresh_navigation(dialog.window_id, cx);
                    }
                    Err(error) => dialog.error = Some(error.public_message().to_owned()),
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Cancel will only close the current dialog box and stop the ongoing scanning process. Unknown results will retain the entities and recovered materials for further verification upon reopening.
    /// @author kongweiguang
    fn detach_from_owner(&mut self, cx: &mut Context<Self>) {
        self.generation = self.generation.wrapping_add(1);
        self.scan_task = None;
        let keep = self.unknown;
        let id = cx.entity_id();
        if let Some(owner) = self.owner.upgrade() {
            owner.update(cx, |panel, _| {
                if !keep
                    && panel
                        .ssh_config_import_dialog
                        .as_ref()
                        .is_some_and(|current| current.entity_id() == id)
                {
                    panel.ssh_config_import_dialog = None;
                    panel.ssh_config_import_subscription = None;
                }
            });
        }
    }

    /// When submitting a request, it’s necessary to keep the window open until the actual result is received. Only then can the resources be released and the process can continue.
    /// @author kongweiguang
    pub(super) fn close_blocked(&self) -> bool {
        self.phase == Phase::Importing || (self.unknown && self.phase == Phase::Scanning)
    }

    /// Click to close the gate, which shares the same lifecycle as Escape. The ongoing submissions cannot be abandoned.
    /// @author kongweiguang
    fn dismiss(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.close_blocked() {
            return;
        }
        self.detach_from_owner(cx);
        window.close_dialog(cx);
    }
}

/// Scan the same path again to retain the user's existing checked/canceled preferences. Only newly appear items will be checked by default; if switching paths, all items in the new snapshot will be selected.
/// @author kongweiguang
fn merge_selection_after_scan(
    previous_preview: Option<&SshConfigImportPreview>,
    previous_selected: &BTreeSet<String>,
    new_preview: &SshConfigImportPreview,
    same_source: bool,
) -> BTreeSet<String> {
    if !same_source {
        return new_preview
            .candidates
            .iter()
            .map(|entry| entry.name.clone())
            .collect();
    }
    let Some(previous_preview) = previous_preview else {
        return new_preview
            .candidates
            .iter()
            .map(|entry| entry.name.clone())
            .collect();
    };
    let previous_names: BTreeSet<&str> = previous_preview
        .candidates
        .iter()
        .map(|entry| entry.name.as_str())
        .collect();
    new_preview
        .candidates
        .iter()
        .filter(|entry| {
            let name = entry.name.as_str();
            if previous_names.contains(name) {
                previous_selected.contains(name)
            } else {
                true
            }
        })
        .map(|entry| entry.name.clone())
        .collect()
}

/// The default path is handled by the backend system. Other ~/ paths are resolved based on the current platform user’s home directory. No guesses are made regarding other users’ directories.
/// @author kongweiguang
fn resolve_import_path(text: &str) -> Result<Option<PathBuf>, AppError> {
    let text = text.trim();
    if text.is_empty() || matches!(text, "~/.ssh/config" | "~\\.ssh\\config") {
        return Ok(None);
    }
    if let Some(relative) = text.strip_prefix("~/").or_else(|| text.strip_prefix("~\\")) {
        let home = if cfg!(windows) {
            std::env::var_os("USERPROFILE").or_else(|| std::env::var_os("HOME"))
        } else {
            std::env::var_os("HOME")
        }
        .ok_or_else(|| AppError::invalid("无法确定用户主目录"))?;
        return Ok(Some(PathBuf::from(home).join(relative)));
    }
    if text.starts_with('~') {
        return Err(AppError::invalid("不支持其他用户的主目录路径"));
    }
    Ok(Some(PathBuf::from(text)))
}

/// Use aliases to match the selection set. It is prohibited to include conflicting entries in the submission request.
/// @author kongweiguang
fn selected_entries(
    preview: &SshConfigImportPreview,
    selected: &BTreeSet<String>,
) -> Vec<SshConfigImportEntry> {
    preview
        .candidates
        .iter()
        .filter(|entry| selected.contains(&entry.name))
        .cloned()
        .collect()
}

impl ConnectionsPanel {
    /// Returns whether the current connection panel allows SSH Config import. During read-only recovery or when the service is not injected, no executable entry will be exposed.
    /// @author kongweiguang
    pub(crate) fn ssh_config_import_available(&self) -> bool {
        self.ssh_config_import_service.is_some()
            && self.recovery.mode
                != kerminal_core::model::preferences::ConfigurationMode::ReadOnlyRecovery
    }

    /// Whether the pre-check panel allows the import dialog box to be opened, so that the Root can combine the window-level modal gate with the compact host drawer before closing it.
    ///
    /// @author kongweiguang
    pub(crate) fn can_open_ssh_config_import(&self) -> bool {
        if !self.ssh_config_import_available()
            || self.configuration_mutation_busy
            || self.has_active_or_pending_deletion()
        {
            return false;
        }
        if self.ssh_config_import_unknown {
            self.ssh_config_import_dialog.is_some()
        } else {
            self.ssh_config_import_dialog.is_none()
        }
    }

    /// The popover opens at the system window level. Even if the host panel is not displayed, it can still receive an Escape key press, and the focus will be returned to the Kit.
    /// @author kongweiguang
    pub(crate) fn open_ssh_config_import(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(service) = self.ssh_config_import_service.clone() else {
            self.status = Some(
                crate::locale::text(
                    "SSH Config 导入服务不可用。",
                    "SSH Config import is unavailable.",
                )
                .to_string(),
            );
            cx.notify();
            return;
        };
        if self.recovery.mode
            == kerminal_core::model::preferences::ConfigurationMode::ReadOnlyRecovery
        {
            self.status = Some(
                crate::locale::text(
                    "当前配置只读，暂不能导入主机。",
                    "Configuration is read-only. Hosts cannot be imported.",
                )
                .to_string(),
            );
            cx.notify();
            return;
        }
        if self.configuration_mutation_busy || self.has_active_or_pending_deletion() {
            self.status = Some(
                crate::locale::text(
                    "请先完成或取消当前配置写入或删除操作，再导入 SSH Config。",
                    "Finish or cancel the current configuration write or deletion before importing SSH Config.",
                )
                .to_string(),
            );
            cx.notify();
            return;
        }
        if window.has_active_dialog(cx) {
            return;
        }
        let dialog = if self.ssh_config_import_unknown {
            let Some(dialog) = self.ssh_config_import_dialog.clone() else {
                self.status = Some(
                    crate::locale::text(
                        "上次导入结果未知，请先核对主机目录。",
                        "The previous import is unresolved. Check the host directory first.",
                    )
                    .to_string(),
                );
                cx.notify();
                return;
            };
            dialog
        } else {
            if self.ssh_config_import_dialog.is_some() {
                return;
            }
            let owner = cx.weak_entity();
            let groups = self.groups.clone();
            let dialog = cx.new(|cx| {
                SshConfigImportDialog::new(
                    service,
                    self.hosts.clone(),
                    self.executor.clone(),
                    &groups,
                    owner,
                    window,
                    cx,
                )
            });
            let subscription = cx.subscribe(
                &dialog,
                |panel, _, event: &SshConfigImportEvent, cx| match event {
                    SshConfigImportEvent::Finished { imported, unknown } => {
                        panel.ssh_config_import_finished(imported.clone(), *unknown, cx)
                    }
                    SshConfigImportEvent::Reconciled => panel.ssh_config_import_reconciled(cx),
                },
            );
            self.ssh_config_import_dialog = Some(dialog.clone());
            self.ssh_config_import_subscription = Some(subscription);
            dialog.update(cx, |dialog, cx| dialog.scan(cx));
            dialog
        };
        let focus =
            (!dialog.read(cx).unknown).then(|| dialog.read(cx).path.read(cx).focus_handle(cx));
        let dialog_for_view = dialog.clone();
        let dialog_for_cancel = dialog.clone();
        let dialog_for_close = dialog.clone();
        window.open_dialog(cx, move |surface, window, app| {
            let dialog_for_cancel = dialog_for_cancel.clone();
            let dialog_for_close = dialog_for_close.clone();
            let theme = ThemeTokens::current(window, app);
            let rem = window.rem_size();
            let width = rems(44.).to_pixels(rem).min(
                (window.viewport_size().width - theme.metrics.dialog_padding * 2.)
                    .max(rems(22.).to_pixels(rem)),
            );
            let close_blocked = dialog_for_view.read(app).close_blocked();
            surface
                .centered()
                .entrance(DialogEntrance::Fade)
                .backdrop_blur(theme.modal_blur_radius)
                .surface_backdrop_filter(theme.floating_blur_radius, theme.floating_saturation)
                .p_0()
                .gap_0()
                .width(width)
                .rounded(theme.radius_dialog)
                .bg(theme.floating_surface)
                .close_button(false)
                .overlay_closable(false)
                .title(
                    crate::ui_surface::panel_header(theme)
                        .w_full()
                        .min_h(theme.metrics.toolbar_height)
                        .px(theme.metrics.dialog_padding)
                        .py(theme.metrics.gap)
                        .child(
                            div()
                                .min_w_0()
                                .flex_1()
                                .text_size(theme.text_heading)
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(theme.foreground)
                                .child(crate::locale::text("导入 SSH Config", "Import SSH Config")),
                        )
                        .child(
                            Button::new("ssh-config-header-close")
                                .compact()
                                .ghost()
                                .w(theme.metrics.control_height)
                                .h(theme.metrics.control_height)
                                .flex_shrink_0()
                                .icon(IconName::X)
                                .disabled(close_blocked)
                                .accessibility_label(crate::locale::text(
                                    "关闭弹窗",
                                    "Close dialog",
                                ))
                                .on_click(move |_, window, app| {
                                    dialog_for_close.update(app, |dialog, cx| {
                                        dialog.dismiss(window, cx);
                                    });
                                }),
                        ),
                )
                .child(dialog_for_view.clone())
                .footer(render::render_dialog_footer(
                    dialog_for_view.clone(),
                    theme,
                    app,
                ))
                .on_cancel(move |_, _, app| {
                    dialog_for_cancel.update(app, |dialog, cx| {
                        if dialog.close_blocked() {
                            return false;
                        }
                        dialog.detach_from_owner(cx);
                        true
                    })
                })
        });
        if let Some(focus) = focus {
            window.focus(&focus, cx);
        }
    }
}

#[cfg(test)]
#[path = "../../../tests/unit/ssh_config_import_dialog_tests.rs"]
mod tests;
