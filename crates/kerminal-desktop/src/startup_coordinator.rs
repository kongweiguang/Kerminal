//! Native recovery window and pure path policy for the desktop single-lifecycle startup coordinator.
//!
//! The recovery view receives only sanitized DTOs; disk checks, migration, and service assembly run on the shared runtime in the desktop host.
//!
//! @author kongweiguang

use std::{cell::RefCell, path::Path, rc::Rc, sync::Arc};

#[cfg(target_os = "linux")]
use gpui::WindowDecorations;
use gpui::{WindowBackgroundAppearance, WindowBounds, WindowOptions, px, size};
use gpui_kit::{
    AnyWindowHandle, App, AppContext as _, Entity, Subscription, Window, component::TitleBar,
};
use kerminal_core::{
    AppError,
    connections::host_types::HostConfigurationCatalog,
    data_migration::{
        DataMigrationInspection, DataMigrationReport, DataMigrationService, RecoveryAction,
    },
};
use kerminal_ui::{
    StartupRecoveryBusyState, StartupRecoveryEvent, StartupRecoveryFeedback,
    StartupRecoveryPresentation, StartupRecoveryView,
};

use kerminal_storage::{bootstrap::StartupMigrationError, config_root::ConfigRoot};

pub(crate) use crate::recovery_directory::{RecoveryOpenError, open_directory_in_background};
pub(crate) use crate::recovery_support::{RecoveryContextState, presentation_for_parts_with_state};
pub(crate) use crate::recovery_text::{localized_app_error, localized_recovery_text};

// Recovery tests reuse the unified super::* entry; the formal binary introduces no test-only re-exports.
#[cfg(test)]
#[allow(unused_imports)] // Preserve the existing super::* contract for shared recovery tests.
pub(crate) use crate::recovery_support::{
    MIGRATION_DIRECTORY_NAME, PENDING_BACKUP_RECEIPT_NAME, RECOVERY_DIRECTORY_NAME,
    data_root_display, is_plain_directory, normalized_active_root,
};
#[cfg(test)]
pub(crate) use kerminal_ui::StartupRecoveryDataState;

/// Explicit lifecycle of the startup coordinator; recovery retry can return to Maintaining but never creates a second GPUI application.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum DesktopStartupPhase {
    Inspecting,
    Maintaining,
    Recovering,
    Composing,
    Running,
    Closing,
}

/// Store the current phase so the host can reject stale states in async receipts instead of inferring startup state from window count.
///
/// @author kongweiguang
#[derive(Debug)]
pub(crate) struct DesktopStartupCoordinator {
    phase: DesktopStartupPhase,
}

impl DesktopStartupCoordinator {
    /// All entries start with a read-only check; a healthy root can go directly to Composing after Maintaining.
    ///
    /// @author kongweiguang
    pub fn new() -> Self {
        Self {
            phase: DesktopStartupPhase::Inspecting,
        }
    }

    /// Return the current phase for diagnostics and tests without exposing mutable state to views.
    ///
    /// @author kongweiguang
    pub fn phase(&self) -> DesktopStartupPhase {
        self.phase
    }

    /// Transition the lifecycle; recovery actions allow the controlled loop Recovering -> Maintaining -> Composing.
    ///
    /// @author kongweiguang
    pub fn transition(&mut self, phase: DesktopStartupPhase) {
        self.phase = phase;
    }
}

impl Default for DesktopStartupCoordinator {
    /// Default and `new` keep the same initial state so tests and formal entries do not diverge in startup semantics.
    ///
    /// @author kongweiguang
    fn default() -> Self {
        Self::new()
    }
}

/// Root, migration case, and frozen host codec bound to one recovery session; on isolated root success the whole group is replaced so old root receipts cannot pollute the new root.
#[derive(Clone)]
pub(crate) struct StartupContext {
    pub root: ConfigRoot,
    pub migration: DataMigrationService,
    pub host_types: Arc<HostConfigurationCatalog>,
    pub recovery_state: RecoveryContextState,
}

impl StartupContext {
    /// Construct the bound context; the caller must ensure service and root refer to the same data directory.
    ///
    /// @author kongweiguang
    pub fn new(
        root: ConfigRoot,
        migration: DataMigrationService,
        host_types: Arc<HostConfigurationCatalog>,
    ) -> Self {
        Self {
            root,
            migration,
            host_types,
            recovery_state: RecoveryContextState::default(),
        }
    }

    /// Merge changes and backup names from successful receipts into cross-retry state for reuse in later recovery window failure display.
    ///
    /// @author kongweiguang
    pub fn observe_report(&mut self, report: &DataMigrationReport) {
        self.recovery_state.observe_report(report);
    }
}

/// Cloneable handle to the native recovery window; both Entity and window handles are used only on the GPUI thread.
#[derive(Clone)]
pub(crate) struct RecoveryWindow {
    handle: AnyWindowHandle,
    view: Entity<StartupRecoveryView>,
    _subscription: Rc<Subscription>,
}

impl RecoveryWindow {
    /// Replace displayed content with the latest precheck; stale backup confirmations are invalidated inside the view.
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

    /// Read the current busy state for a host recheck so forged or reentrant events cannot bypass disabled view buttons.
    ///
    /// @author kongweiguang
    pub fn busy_state(&self, cx: &App) -> Option<StartupRecoveryBusyState> {
        Some(self.view.read(cx).busy_state())
    }

    /// Sync the real busy state of background operations; the view itself forbids reentry when not idle.
    ///
    /// @author kongweiguang
    pub fn set_busy(&self, busy: StartupRecoveryBusyState, cx: &mut App) -> bool {
        self.view.update(cx, |view, cx| view.set_busy(busy, cx));
        true
    }

    /// Show failures or directory-open results in a fixed feedback slot without inserting placeholder elements that shift the layout.
    ///
    /// @author kongweiguang
    pub fn set_feedback(&self, feedback: Option<StartupRecoveryFeedback>, cx: &mut App) -> bool {
        self.view
            .update(cx, |view, cx| view.set_inline_feedback(feedback, cx));
        true
    }

    /// Close the recovery window only after recovery succeeds and the workbench is entered; failure paths keep the original window and inline error.
    ///
    /// @author kongweiguang
    pub fn close(&self, cx: &mut App) -> bool {
        self.handle
            .update(cx, |_, window: &mut Window, _| window.remove_window())
            .is_ok()
    }
}

/// Open a compact, resizable recovery window asynchronously in the current GPUI loop and hand events to the desktop coordinator.
///
/// @author kongweiguang
pub(crate) fn open_recovery_window(
    cx: &mut App,
    presentation: StartupRecoveryPresentation,
    on_event: impl FnMut(StartupRecoveryEvent, &mut App) + 'static,
) -> gpui_kit::Task<Result<RecoveryWindow, String>> {
    let options = recovery_window_options(cx);
    let handler = Rc::new(RefCell::new(on_event));
    let open_task = gpui_kit::open_window(options, cx, move |window, cx| {
        cx.new(|cx| StartupRecoveryView::new(presentation, window, cx))
    });
    cx.spawn(async move |cx| {
        let (handle, view) = open_task.await.map_err(|error| {
            tracing::warn!(event = "RECOVERY_WINDOW_OPEN_FAILED", reason = %error);
            localized_recovery_text(
                "无法打开 Kerminal 数据恢复窗口，请重试。",
                "Could not open the Kerminal data recovery window. Please retry.",
                None,
            )
        })?;
        let subscription = cx.update(|cx| {
            cx.subscribe(&view, move |_, event, cx| {
                (handler.borrow_mut())(event.clone(), cx);
            })
        });
        Ok(RecoveryWindow {
            handle,
            view,
            _subscription: Rc::new(subscription),
        })
    })
}

/// The recovery window uses an independent physical window budget; content sizes and spacing are still all defined by kerminal-ui theme tokens.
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

/// Convert structured failures into recovery view input and write backup facts back to the retryable context.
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

/// Build display from cross-retry recovery facts so backup names and partial changes are not lost after one new error.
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

/// Unified entry to assemble recovery display; without context it still conservatively derives data state from read-only evidence only.
///
/// @author kongweiguang
#[allow(dead_code)] // Shared by desktop tests and context-free projection.
pub(crate) fn presentation_for_parts(
    root: &Path,
    inspection: Option<DataMigrationInspection>,
    error: AppError,
) -> StartupRecoveryPresentation {
    presentation_for_parts_with_state(root, inspection, error, None)
}

/// On the GPUI thread only project existing display state; do not recheck directories or the migration repository.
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

/// Map actions to view busy state; directory, copy, and quit do not occupy migration transaction state.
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
