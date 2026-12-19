//! 桌面单生命周期启动协调器的原生恢复窗口与纯路径策略。
//!
//! 恢复视图只接收脱敏 DTO；磁盘检查、迁移和服务装配由桌面宿主放到共享 runtime。
//!
//! @author kongweiguang

use std::{
    cell::RefCell,
    path::{Path, PathBuf},
    rc::Rc,
    sync::Arc,
};

use gpui_kit::{
    AnyWindowHandle, App, AppContext as _, Entity, Subscription, Window, component::TitleBar,
};
#[cfg(target_os = "linux")]
use gpui_pre::WindowDecorations;
use gpui_pre::{WindowBackgroundAppearance, WindowBounds, WindowOptions, px, size};
use kerminal_application::{
    AppError,
    connections::host_types::HostConfigurationCatalog,
    data_migration::{
        DataMigrationInspection, DataMigrationReport, DataMigrationService, RecoveryAction,
        StartupRecoverySummary,
    },
};
use kerminal_ui::{
    StartupRecoveryBusyState, StartupRecoveryEvent, StartupRecoveryFeedback,
    StartupRecoveryPresentation, StartupRecoveryView,
};

use crate::{bootstrap::StartupMigrationError, config_root::ConfigRoot};

pub(crate) use crate::recovery_directory::{
    RecoveryOpenError, open_directory_in_background, workbench_directory_handler,
};
pub(crate) use crate::recovery_support::{RecoveryContextState, presentation_for_parts_with_state};
pub(crate) use crate::recovery_text::{localized_app_error, localized_recovery_text};

// 恢复测试沿用统一的 super::* 入口，正式二进制不引入仅测试使用的重导出。
#[cfg(test)]
pub(crate) use crate::recovery_directory::resolve_backup_target;
#[cfg(test)]
#[allow(unused_imports)] // 保留给共享恢复测试的既有 super::* 契约。
pub(crate) use crate::recovery_support::{
    MIGRATION_DIRECTORY_NAME, PENDING_BACKUP_RECEIPT_NAME, RECOVERY_DIRECTORY_NAME,
    data_root_display, is_plain_directory, normalized_active_root, valid_backup_directory_name,
};
#[cfg(test)]
pub(crate) use kerminal_ui::{StartupRecoveryBackupTarget, StartupRecoveryDataState};

/// 启动协调器的显式生命周期；恢复重试可以回到 Maintaining，但不会创建第二个 GPUI application。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum DesktopStartupPhase {
    Inspecting,
    Maintaining,
    Recovering,
    Composing,
    Running,
    Closing,
}

/// 保存当前阶段，方便宿主在异步回执中拒绝过期状态，而不是靠窗口数量推断启动状态。
///
/// @author kongweiguang
#[derive(Debug)]
pub(crate) struct DesktopStartupCoordinator {
    phase: DesktopStartupPhase,
}

impl DesktopStartupCoordinator {
    /// 所有入口都从只读检查开始；健康根可在 Maintaining 后直接进入 Composing。
    ///
    /// @author kongweiguang
    pub fn new() -> Self {
        Self {
            phase: DesktopStartupPhase::Inspecting,
        }
    }

    /// 返回当前阶段供诊断和测试核对，不暴露可变状态给视图。
    ///
    /// @author kongweiguang
    pub fn phase(&self) -> DesktopStartupPhase {
        self.phase
    }

    /// 切换生命周期；恢复动作允许 Recovering -> Maintaining -> Composing 的受控回环。
    ///
    /// @author kongweiguang
    pub fn transition(&mut self, phase: DesktopStartupPhase) {
        self.phase = phase;
    }
}

impl Default for DesktopStartupCoordinator {
    /// 默认与 `new` 保持同一初始状态，避免测试和正式入口出现两种启动语义。
    ///
    /// @author kongweiguang
    fn default() -> Self {
        Self::new()
    }
}

/// 一次恢复会话绑定的根、迁移用例和冻结主机 codec；隔离根成功后整组替换，避免旧根回执污染新根。
#[derive(Clone)]
pub(crate) struct StartupContext {
    pub root: ConfigRoot,
    pub migration: DataMigrationService,
    pub legacy_window_state: Option<PathBuf>,
    pub host_types: Arc<HostConfigurationCatalog>,
    pub recovery_state: RecoveryContextState,
}

impl StartupContext {
    /// 构造绑定上下文；调用方必须保证 service 与 root 是同一份数据目录。
    ///
    /// @author kongweiguang
    pub fn new(
        root: ConfigRoot,
        migration: DataMigrationService,
        legacy_window_state: Option<PathBuf>,
        host_types: Arc<HostConfigurationCatalog>,
    ) -> Self {
        Self {
            root,
            migration,
            legacy_window_state,
            host_types,
            recovery_state: RecoveryContextState::default(),
        }
    }

    /// 将成功回执中的变更和备份名并入跨重试状态，供后续失败展示与 Workbench 摘要复用。
    ///
    /// @author kongweiguang
    pub fn observe_report(&mut self, report: &DataMigrationReport) {
        self.recovery_state.observe_report(report);
    }

    /// 成功初始化清除.pending 回执后，仍把已确认的旧根备份名补进最终 Workbench 摘要。
    ///
    /// @author kongweiguang
    pub fn preserve_report_summary(&self, report: &mut DataMigrationReport) {
        let Some(backup_directory_name) = self.recovery_state.previous_root_backup_name.clone()
        else {
            return;
        };
        let summary = report.recovery_summary.get_or_insert_with(Default::default);
        if summary.previous_root_backup_name.is_none() {
            summary.previous_root_backup_name = Some(backup_directory_name);
        }
    }
}

/// 原生恢复窗口的可克隆句柄；Entity 和窗口句柄都只在 GPUI 线程使用。
#[derive(Clone)]
pub(crate) struct RecoveryWindow {
    handle: AnyWindowHandle,
    view: Entity<StartupRecoveryView>,
    _subscription: Rc<Subscription>,
}

impl RecoveryWindow {
    /// 用最新预检替换展示内容，旧备份确认会由视图内部失效。
    ///
    /// @author kongweiguang
    pub fn update_presentation(
        &self,
        presentation: StartupRecoveryPresentation,
        cx: &mut App,
    ) -> bool {
        self.view
            .update(cx, |view, cx| view.update_presentation(presentation, cx));
        true
    }

    /// 读取当前忙态供宿主再检查一次，防止 forged 或重入事件绕过视图按钮禁用。
    ///
    /// @author kongweiguang
    pub fn busy_state(&self, cx: &App) -> Option<StartupRecoveryBusyState> {
        Some(self.view.read(cx).busy_state())
    }

    /// 同步后台操作的真实忙态，非空闲时视图自行禁止重入。
    ///
    /// @author kongweiguang
    pub fn set_busy(&self, busy: StartupRecoveryBusyState, cx: &mut App) -> bool {
        self.view.update(cx, |view, cx| view.set_busy(busy, cx));
        true
    }

    /// 在固定反馈槽展示失败或目录打开结果，不插入会挤动布局的占位元素。
    ///
    /// @author kongweiguang
    pub fn set_feedback(&self, feedback: Option<StartupRecoveryFeedback>, cx: &mut App) -> bool {
        self.view
            .update(cx, |view, cx| view.set_inline_feedback(feedback, cx));
        true
    }

    /// 恢复成功进入工作台后才关闭恢复窗口；失败路径保留原窗口和内联错误。
    ///
    /// @author kongweiguang
    pub fn close(&self, cx: &mut App) -> bool {
        self.handle
            .update(cx, |_, window: &mut Window, _| window.remove_window())
            .is_ok()
    }
}

/// 在当前 GPUI loop 中打开紧凑、可调整大小的恢复窗口，并把事件转交给桌面协调器。
///
/// @author kongweiguang
pub(crate) fn open_recovery_window(
    cx: &mut App,
    presentation: StartupRecoveryPresentation,
    on_event: impl FnMut(StartupRecoveryEvent, &mut App) + 'static,
) -> Result<RecoveryWindow, String> {
    let options = recovery_window_options(cx);
    let handler = Rc::new(RefCell::new(on_event));
    let (handle, view) = gpui_kit::open_window(options, cx, |window, cx| {
        cx.new(|cx| StartupRecoveryView::new(presentation, window, cx))
    })
    .map_err(|error| {
        tracing::warn!(event = "RECOVERY_WINDOW_OPEN_FAILED", reason = %error);
        localized_recovery_text(
            "无法打开 Kerminal 数据恢复窗口，请重试。",
            "Could not open the Kerminal data recovery window. Please retry.",
            None,
        )
    })?;
    let subscription = cx.subscribe(&view, move |_, event, cx| {
        (handler.borrow_mut())(event.clone(), cx);
    });
    Ok(RecoveryWindow {
        handle,
        view,
        _subscription: Rc::new(subscription),
    })
}

/// 恢复窗口使用独立的物理窗口预算；内容尺寸和间距仍全部由 kerminal-ui 主题令牌决定。
///
/// @author kongweiguang
fn recovery_window_options(cx: &App) -> WindowOptions {
    const DEFAULT_WIDTH: f32 = 760.0;
    const DEFAULT_HEIGHT: f32 = 700.0;
    const MIN_WIDTH: f32 = 560.0;
    const MIN_HEIGHT: f32 = 480.0;
    WindowOptions {
        window_background: WindowBackgroundAppearance::Opaque,
        window_bounds: Some(WindowBounds::centered(
            None,
            size(px(DEFAULT_WIDTH), px(DEFAULT_HEIGHT)),
            cx,
        )),
        window_min_size: Some(size(px(MIN_WIDTH), px(MIN_HEIGHT))),
        is_resizable: true,
        titlebar: Some(crate::kerminal_title_bar_options(
            kerminal_ui::locale::text("Kerminal — 数据恢复", "Kerminal — Data Recovery"),
        )),
        #[cfg(target_os = "linux")]
        window_decorations: Some(WindowDecorations::Client),
        ..TitleBar::window_options()
    }
}

/// 把结构化失败转换为恢复视图输入，并把备份事实写回可重试的 context。
///
/// @author kongweiguang
pub(crate) fn presentation_for_failure(
    context: &mut StartupContext,
    failure: &StartupMigrationError,
) -> StartupRecoveryPresentation {
    if !context.recovery_state.read_only_failure {
        context.recovery_state.mutation_attempted = true;
    }
    context
        .recovery_state
        .observe_error(failure.inspection.as_ref(), &failure.error);
    presentation_for_context(context, failure.inspection.clone(), failure.error.clone())
}

/// 使用跨重试恢复事实构造展示，备份名和部分变更不会因一次新错误而丢失。
///
/// @author kongweiguang
pub(crate) fn presentation_for_context(
    context: &StartupContext,
    inspection: Option<DataMigrationInspection>,
    error: AppError,
) -> StartupRecoveryPresentation {
    presentation_for_parts_with_state(
        context.root.as_path(),
        inspection,
        error,
        Some(&context.recovery_state),
    )
}

/// 组装恢复展示的统一入口；无上下文时也只根据只读证据保守推导数据状态。
///
/// @author kongweiguang
#[allow(dead_code)] // 桌面测试及无上下文投影共用此入口。
pub(crate) fn presentation_for_parts(
    root: &Path,
    inspection: Option<DataMigrationInspection>,
    error: AppError,
) -> StartupRecoveryPresentation {
    presentation_for_parts_with_state(root, inspection, error, None)
}

/// 在 GPUI 线程只投影已有展示状态，不重新检查目录或迁移仓储。
///
/// @author kongweiguang
pub(crate) fn presentation_with_error(
    presentation: &StartupRecoveryPresentation,
    error: &AppError,
) -> StartupRecoveryPresentation {
    let mut projected = presentation.clone();
    projected.headline_error = Some(localized_app_error(error, projected.preferred_language));
    projected.diagnostic_json = serde_json::to_string_pretty(&serde_json::json!({
        "inspection": &projected.inspection,
        "error": {
            "code": error.public_code().as_str(),
            "message": error.public_message(),
        }
    }))
    .unwrap_or_else(|_| "{\"error\":\"diagnostic serialization unavailable\"}".to_owned());
    projected
}

/// 供调用方根据摘要选择内置插件模式；空摘要不改变正常插件启动契约。
///
/// @author kongweiguang
pub(crate) fn summary_requires_builtin_plugins(summary: Option<&StartupRecoverySummary>) -> bool {
    summary.is_some_and(StartupRecoverySummary::uses_builtin_plugins_only)
}

/// 将动作映射到视图忙态，目录、复制和退出不占用迁移事务状态。
///
/// @author kongweiguang
pub(crate) fn busy_state_for(action: RecoveryAction) -> StartupRecoveryBusyState {
    match action {
        RecoveryAction::Retry => StartupRecoveryBusyState::Retrying,
        RecoveryAction::ResumeTransaction => StartupRecoveryBusyState::Resuming,
        RecoveryAction::OpenIsolatedWorkspace => StartupRecoveryBusyState::OpeningIsolated,
        RecoveryAction::BackupAndInitialize => StartupRecoveryBusyState::BackingUpAndInitializing,
        RecoveryAction::OpenDataDirectory
        | RecoveryAction::CopyDiagnostics
        | RecoveryAction::Exit => StartupRecoveryBusyState::Idle,
    }
}

#[cfg(test)]
#[path = "../tests/support/startup_coordinator_unit.rs"]
mod tests;
