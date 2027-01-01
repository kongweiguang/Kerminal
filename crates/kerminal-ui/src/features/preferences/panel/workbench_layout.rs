//! Bounded last-intent queue for workbench layout; writes are still carried out by the same settings draft and CAS owner.
//!
//! @author kongweiguang

use super::{PreferencesEvent, PreferencesPanel};
use crate::features::preferences::DraftStatus;
use gpui_kit::Context;
use kerminal_application::{PublicErrorCode, preferences::WorkbenchLayoutSettings};
use kerminal_domain::preferences::ConfigurationMode;

/// A request only associates the original intent with its receipt; it does not mean saving has started or succeeded.
#[derive(Clone, Debug, PartialEq, Eq)]
struct WorkbenchLayoutIntent {
    request_id: u64,
    layout: WorkbenchLayoutSettings,
}

/// Keep at most one in-flight value and one last intent; save eligibility always reads the existing ConfigDraft state.
#[derive(Default)]
pub(super) struct WorkbenchLayoutRequests {
    next_request_id: u64,
    pending: Option<WorkbenchLayoutIntent>,
    in_flight: Option<WorkbenchLayoutIntent>,
    /// Reading back Ready is not a replay authorization; only a new explicit intent or an equal-fact verification can lift this fence.
    blocked_after_failure: bool,
}

impl WorkbenchLayoutRequests {
    /// A new explicit gesture overrides an unsent older intent, but never changes the association of the original in-flight request.
    ///
    /// @author kongweiguang
    fn request(&mut self, layout: WorkbenchLayoutSettings) -> u64 {
        self.next_request_id = self.next_request_id.wrapping_add(1).max(1);
        let request_id = self.next_request_id;
        self.pending = Some(WorkbenchLayoutIntent { request_id, layout });
        self.blocked_after_failure = false;
        request_id
    }

    /// Before taking the last intent, check both the in-flight owner and the failure fence, avoiding parallel writes or automatic retries.
    ///
    /// @author kongweiguang
    fn begin(&mut self) -> Option<WorkbenchLayoutIntent> {
        if self.in_flight.is_some() || self.blocked_after_failure {
            return None;
        }
        let intent = self.pending.take()?;
        self.in_flight = Some(intent.clone());
        Some(intent)
    }

    /// A receipt only concludes the original in-flight value; on failure, keep the newer intent and lock subsequent automatic flush.
    ///
    /// @author kongweiguang
    fn finish(&mut self, succeeded: bool) -> Option<WorkbenchLayoutIntent> {
        let intent = self.in_flight.take()?;
        if !succeeded {
            if self.pending.is_none() {
                self.pending = Some(intent.clone());
            }
            self.blocked_after_failure = true;
        }
        Some(intent)
    }

    /// Unknown or conflict outcomes of ordinary settings writes likewise protect unsent layout intents; read-back must not become an implicit commit authorization.
    ///
    /// @author kongweiguang
    fn block_on_settings_error(&mut self, code: PublicErrorCode) {
        if self.has_pending()
            && matches!(
                code,
                PublicErrorCode::Conflict | PublicErrorCode::OutcomeUnknown
            )
        {
            self.blocked_after_failure = true;
        }
    }

    /// Explicit verification only confirms the current read-back fact equals the last intent; differences neither trigger writes nor clear the failure fence.
    ///
    /// @author kongweiguang
    fn confirm_readback(
        &mut self,
        layout: &WorkbenchLayoutSettings,
    ) -> Option<WorkbenchLayoutIntent> {
        if !self.blocked_after_failure
            || self.in_flight.is_some()
            || self
                .pending
                .as_ref()
                .is_none_or(|intent| &intent.layout != layout)
        {
            return None;
        }
        self.blocked_after_failure = false;
        self.pending.take()
    }

    /// Exit and update must check actual pending work, rather than mistaking a clean draft for the layout queue already being persisted.
    ///
    /// @author kongweiguang
    fn has_pending(&self) -> bool {
        self.pending.is_some() || self.in_flight.is_some()
    }
}

/// Automatic layout commits only accept clean Ready drafts, never carrying other unsaved inputs across the settings CAS.
///
/// @author kongweiguang
fn workbench_layout_save_ready(
    status: Option<DraftStatus>,
    dirty: bool,
    loading: bool,
    read_only: bool,
    input_errors: bool,
) -> bool {
    status == Some(DraftStatus::Ready) && !dirty && !loading && !read_only && !input_errors
}

impl PreferencesPanel {
    /// Root only commits logical content sizes from explicit layout gestures; the returned sequence lets Root reject stale receipts that would roll back newer layouts.
    /// When busy/dirty, only merge the last intent without modifying or committing the user draft.
    ///
    /// @author kongweiguang
    pub fn request_workbench_layout(
        &mut self,
        layout: WorkbenchLayoutSettings,
        cx: &mut Context<Self>,
    ) -> u64 {
        let request_id = self.workbench_layout_requests.request(layout);
        self.flush_pending_workbench_layout(cx);
        cx.notify();
        request_id
    }

    /// Root may retry after ordinary saving, loading, or explicit discarding; a Ready after failure is not a replay authorization.
    /// Never install application snapshots directly, avoiding overwriting other unsaved inputs or creating a second settings write owner.
    ///
    /// @author kongweiguang
    pub fn flush_pending_workbench_layout(&mut self, cx: &mut Context<Self>) {
        let ready = workbench_layout_save_ready(
            self.settings.as_ref().map(|draft| draft.status()),
            self.settings.as_ref().is_some_and(|draft| draft.is_dirty()),
            self.loading_settings,
            self.recovery.mode == ConfigurationMode::ReadOnlyRecovery,
            !self.settings_input_errors.is_empty(),
        );
        if !ready {
            return;
        }
        let Some(original) = self.settings.as_ref().map(|draft| draft.value().clone()) else {
            return;
        };
        let Some(intent) = self.workbench_layout_requests.begin() else {
            return;
        };
        if original.workbench_layout == intent.layout {
            self.finish_workbench_layout_saved(original.workbench_layout, cx);
            return;
        }

        let mut candidate = original.clone();
        candidate.workbench_layout = intent.layout;
        let replaced = self
            .settings
            .as_mut()
            .is_some_and(|draft| draft.replace_value(candidate).is_ok());
        if replaced && self.save_settings(cx) {
            return;
        }
        if replaced {
            if let Some(draft) = self.settings.as_mut() {
                let _ = draft.replace_value(original);
            }
            self.refresh_settings_issues();
        }
        let message = self.status.clone().unwrap_or_else(|| {
            crate::locale::text(
                "布局尚未保存，请核对设置状态后重试。",
                "The layout was not saved. Review Settings before retrying.",
            )
            .to_string()
        });
        self.fail_workbench_layout_save(PublicErrorCode::Invalid, message, cx);
    }

    /// Root must check before the final Preferences gate of ordinary exit and update installation; the queue must not be silently dropped.
    ///
    /// @author kongweiguang
    pub fn has_pending_workbench_layout(&self) -> bool {
        self.workbench_layout_requests.has_pending()
    }

    /// Exit only waits for receipts of actual layout writes; unsent dirty/failed queues must still pass the original draft gate.
    /// This only projects the unique owner's in-flight facts, never duplicating save state in Root.
    ///
    /// @author kongweiguang
    pub fn is_workbench_layout_save_in_flight(&self) -> bool {
        self.workbench_layout_requests.in_flight.is_some()
    }

    /// Only callable by actions after explicit user read-back verification; never invoked automatically by the watcher or replayed on differences.
    /// Equality only confirms the current configuration already holds the target fact, never claiming the original unknown write necessarily succeeded.
    ///
    /// @author kongweiguang
    pub fn confirm_workbench_layout_readback(&mut self, cx: &mut Context<Self>) -> bool {
        if !workbench_layout_save_ready(
            self.settings.as_ref().map(|draft| draft.status()),
            self.settings.as_ref().is_some_and(|draft| draft.is_dirty()),
            self.loading_settings,
            self.recovery.mode == ConfigurationMode::ReadOnlyRecovery,
            !self.settings_input_errors.is_empty(),
        ) {
            return false;
        }
        let Some(layout) = self
            .settings
            .as_ref()
            .map(|draft| &draft.value().workbench_layout)
        else {
            return false;
        };
        let Some(intent) = self.workbench_layout_requests.confirm_readback(layout) else {
            return false;
        };
        cx.emit(PreferencesEvent::WorkbenchLayoutPersisted {
            request_id: intent.request_id,
            layout: intent.layout,
        });
        cx.notify();
        true
    }

    /// The success path uses the application-confirmed layout value, allowing backend validation normalization; Root protects newer RAM intents by sequence itself.
    ///
    /// @author kongweiguang
    pub(super) fn finish_workbench_layout_saved(
        &mut self,
        layout: WorkbenchLayoutSettings,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(intent) = self.workbench_layout_requests.finish(true) else {
            return false;
        };
        cx.emit(PreferencesEvent::WorkbenchLayoutPersisted {
            request_id: intent.request_id,
            layout,
        });
        true
    }

    /// Failure only reports the original request and keeps the last intent; the existing draft continues to own the Failed/Conflict/Unknown gates.
    ///
    /// @author kongweiguang
    pub(super) fn fail_workbench_layout_save(
        &mut self,
        code: PublicErrorCode,
        message: String,
        cx: &mut Context<Self>,
    ) {
        self.workbench_layout_requests.block_on_settings_error(code);
        if let Some(intent) = self.workbench_layout_requests.finish(false) {
            cx.emit(PreferencesEvent::WorkbenchLayoutSaveFailed {
                request_id: intent.request_id,
                code,
                message,
            });
        }
    }
}

#[cfg(test)]
#[path = "../../../../tests/unit/preferences_workbench_layout.rs"]
mod tests;
