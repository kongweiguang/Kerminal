//! SSH Config 导入向导及同一窗口内的面板导航关联。
//!
//! @author kongweiguang

use std::{
    collections::{BTreeSet, HashMap},
    path::PathBuf,
    sync::Arc,
};

use gpui_kit::{
    App, AppContext as _, Context, Entity, EventEmitter, Focusable as _, Global, PathPromptOptions,
    Subscription, WeakEntity, Window, WindowId,
    component::{
        WindowExt as _,
        input::{InputEvent, InputState},
    },
    prelude::*,
};
use kerminal_application::{
    AppError, ApplicationTaskExecutor, PublicErrorCode,
    connections::{
        SshConfigImportEntry, SshConfigImportPreview, SshConfigImportReport,
        SshConfigImportService, management::HostManagementService,
    },
};

use super::{host_navigation::HostNavigation, panel::ConnectionsPanel};
use crate::theme::ThemeTokens;

#[path = "ssh_config_import_render.rs"]
mod render;

/// 窗口身份是关联边界，弱引用不延长面板或导航生命周期。
#[derive(Default)]
struct WindowImports {
    panels: HashMap<WindowId, WeakEntity<ConnectionsPanel>>,
    navigation: HashMap<WindowId, WeakEntity<HostNavigation>>,
}
impl Global for WindowImports {}

/// 连接面板在构造时登记所属窗口，关闭窗口后弱引用自然失效。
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

/// 导入成功后只刷新同窗口的主机树，不能借用其他工作区的导航实体。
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

/// 服务未注入时不提供可执行入口；只读恢复也不能发起写入。
/// @author kongweiguang
pub(super) fn available(window: &Window, app: &App) -> bool {
    app.try_global::<WindowImports>()
        .and_then(|registry| registry.panels.get(&window.window_handle().window_id()))
        .and_then(WeakEntity::upgrade)
        .is_some_and(|panel| panel.read(app).ssh_config_import_available())
}

/// 提交完成同步刷新全部已登记存活窗口的主机树与未编辑中的连接面板，避免多窗口目录陈旧或触发 CAS 冲突。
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

/// 任务回执由视图持有，只有已确认完成的导入才通知目录更新。
#[derive(Clone, Debug)]
pub(super) enum SshConfigImportEvent {
    Finished {
        imported: Vec<kerminal_application::connections::management::ManagedHost>,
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

/// 扫描结果是冻结快照，路径变化或重新扫描都会使旧选择失效。
pub(crate) struct SshConfigImportDialog {
    service: Arc<dyn SshConfigImportService>,
    hosts: HostManagementService,
    executor: ApplicationTaskExecutor,
    path: Entity<InputState>,
    _path_subscription: Subscription,
    phase: Phase,
    picking: bool,
    generation: u64,
    preview: Option<SshConfigImportPreview>,
    selected: BTreeSet<String>,
    details_expanded: bool,
    status: Option<String>,
    error: Option<String>,
    unknown: bool,
    unknown_targets: Vec<(String, kerminal_domain::identity::HostId)>,
    unknown_unidentified: bool,
    preview_skipped: usize,
    owner: WeakEntity<ConnectionsPanel>,
    window_id: WindowId,
}
impl EventEmitter<SshConfigImportEvent> for SshConfigImportDialog {}

impl SshConfigImportDialog {
    /// 留空代表系统默认路径，由服务解析主目录；避免 UI 猜测 Windows 用户目录。
    /// @author kongweiguang
    fn new(
        service: Arc<dyn SshConfigImportService>,
        hosts: HostManagementService,
        executor: ApplicationTaskExecutor,
        owner: WeakEntity<ConnectionsPanel>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let path = cx.new(|cx| InputState::new(window, cx).placeholder("~/.ssh/config"));
        let subscription = cx.subscribe(&path, |dialog, _, event: &InputEvent, cx| {
            if matches!(event, InputEvent::Change)
                && dialog.phase != Phase::Importing
                && !dialog.unknown
            {
                dialog.generation = dialog.generation.wrapping_add(1);
                dialog.phase = Phase::Idle;
                dialog.preview = None;
                dialog.selected.clear();
                dialog.error = None;
                dialog.status = None;
                cx.notify();
            }
        });
        Self {
            service,
            hosts,
            executor,
            path,
            _path_subscription: subscription,
            phase: Phase::Idle,
            picking: false,
            generation: 0,
            preview: None,
            selected: BTreeSet::new(),
            details_expanded: false,
            status: None,
            error: None,
            unknown: false,
            unknown_targets: Vec::new(),
            unknown_unidentified: false,
            preview_skipped: 0,
            owner,
            window_id: window.window_handle().window_id(),
        }
    }

    /// 把默认路径映射为 None，其它输入保持用户指定的原始路径。
    /// @author kongweiguang
    fn selected_path(&self, cx: &App) -> Result<Option<PathBuf>, AppError> {
        let text = self.path.read(cx).value().to_string();
        resolve_import_path(&text)
    }

    /// 每次扫描先读取当前目录，只有同一代次的结果能覆盖列表和勾选。
    /// @author kongweiguang
    fn scan(&mut self, cx: &mut Context<Self>) {
        if self.phase == Phase::Importing || self.unknown {
            return;
        }
        self.generation = self.generation.wrapping_add(1);
        let generation = self.generation;
        self.phase = Phase::Scanning;
        self.error = None;
        self.status = None;
        self.preview = None;
        self.selected.clear();
        let path = match self.selected_path(cx) {
            Ok(path) => path,
            Err(error) => {
                self.phase = Phase::Idle;
                self.error = Some(error.public_message().to_owned());
                cx.notify();
                return;
            }
        };
        let service = self.service.clone();
        let hosts = self.hosts.clone();
        let executor = self.executor.clone();
        cx.notify();
        cx.spawn(async move |this, cx| {
            let result = executor.run(move |cancel| async move {
                if cancel.is_cancelled() { return Err(AppError::cancelled("SSH 配置扫描已取消")); }
                let existing = hosts.list_hosts().await?;
                if cancel.is_cancelled() { return Err(AppError::cancelled("SSH 配置扫描已取消")); }
                service.preview(path.as_deref(), &existing).await
            }).await;
            let _ = this.update(cx, |dialog, cx| {
                if dialog.generation != generation || dialog.phase != Phase::Scanning { return; }
                dialog.phase = Phase::Idle;
                match result {
                    Ok(preview) => {
                        let mut names = BTreeSet::new();
                        if preview.candidates.iter().any(|entry| !names.insert(entry.name.clone())) {
                            dialog.error = Some(crate::locale::text("扫描结果包含重复别名，无法安全选择。", "The scan contains duplicate aliases and cannot be safely selected.").to_string());
                        } else {
                            dialog.selected = names;
                            dialog.preview = Some(preview);
                        }
                    }
                    Err(error) => dialog.error = Some(error.public_message().to_owned()),
                }
                cx.notify();
            });
        }).detach();
    }

    /// 选择器只回填本次窗口的路径，用户取消不改变现有扫描结果。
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
                                dialog.path.update(cx, |input, cx| {
                                    input.set_value(path.to_owned(), window, cx)
                                });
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

    /// 只提交已勾选的预览条目；服务负责逐项 CAS 和冲突复查，结果未知时禁止重放。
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
        self.phase = Phase::Importing;
        self.error = None;
        self.status = None;
        let service = self.service.clone();
        let hosts = self.hosts.clone();
        let executor = self.executor.clone();
        cx.notify();
        cx.spawn(async move |this, cx| {
            let result = executor
                .run(move |cancel| async move {
                    if cancel.is_cancelled() {
                        return Err(AppError::cancelled("SSH 导入已取消"));
                    }
                    service.import(entries, &hosts, None).await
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

    /// 成功、跳过和失败分开计数；未知结果保留主机 ID 并封锁再次导入。
    /// @author kongweiguang
    fn finish_report(&mut self, report: SshConfigImportReport, cx: &mut Context<Self>) {
        let unknown = report
            .failed
            .iter()
            .any(|failure| failure.error.public_code() == PublicErrorCode::OutcomeUnknown);
        let succeeded = report.imported.len();
        let skipped = report.skipped.len() + self.preview_skipped;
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
        self.selected.clear();
        cx.emit(SshConfigImportEvent::Finished {
            imported: report.imported,
            unknown,
        });
        refresh_navigation(self.window_id, cx);
    }
    /// 对未知写入按原 HostId 定向读回；只有读取成功后才解除重试门禁，不自动重放。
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

    /// 取消只结束当前对话框；未知结果保留实体和恢复材料供再次打开核对。
    /// @author kongweiguang
    fn detach_from_owner(&mut self, cx: &mut Context<Self>) {
        self.generation = self.generation.wrapping_add(1);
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

    /// 提交及未知结果读回在途时必须保留窗口，直到收到真实结果才能释放恢复材料。
    /// @author kongweiguang
    pub(super) fn close_blocked(&self) -> bool {
        self.phase == Phase::Importing || (self.unknown && self.phase == Phase::Scanning)
    }

    /// 点击关闭与 Escape 共用相同生命周期门禁，不能丢弃进行中的提交。
    /// @author kongweiguang
    fn dismiss(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.close_blocked() {
            return;
        }
        self.detach_from_owner(cx);
        window.close_dialog(cx);
    }
}

/// 默认路径交由后端解析，其它 ~/ 路径按当前平台用户主目录展开，不猜测其他用户目录。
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

/// 使用别名匹配选择集，禁止将冲突条目混入提交请求。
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
    /// 返回当前连接面板是否允许发起 SSH Config 导入；只读恢复或未注入服务时不暴露可执行入口。
    /// @author kongweiguang
    pub(crate) fn ssh_config_import_available(&self) -> bool {
        self.ssh_config_import_service.is_some()
            && self.recovery.mode
                != kerminal_domain::preferences::ConfigurationMode::ReadOnlyRecovery
    }

    /// 预检面板侧是否允许拉起导入弹框，供 Root 结合窗口级模态门禁后再收起紧凑主机抽屉。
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

    /// 弹层在系统窗口级打开，即使主机面板未显示也能接收 Escape 并由 Kit 归还焦点。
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
        if self.recovery.mode == kerminal_domain::preferences::ConfigurationMode::ReadOnlyRecovery {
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
            let dialog = cx.new(|cx| {
                SshConfigImportDialog::new(
                    service,
                    self.hosts.clone(),
                    self.executor.clone(),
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
        window.open_dialog(cx, move |surface, window, app| {
            let dialog_for_cancel = dialog_for_cancel.clone();
            let theme = ThemeTokens::current(window, app);
            surface
                .centered()
                .width(window.rem_size() * 42.)
                .close_button(false)
                .overlay_closable(false)
                .title(crate::locale::text("导入 SSH Config", "Import SSH Config"))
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
