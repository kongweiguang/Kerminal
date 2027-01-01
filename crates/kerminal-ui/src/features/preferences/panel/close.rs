//! Leaving the preferences page and draft-discard confirmation.
//!
//! @author kongweiguang

use super::{LeaveConfirmation, PreferencesEvent, PreferencesPanel};
use crate::features::preferences::{CloseRequest, ConfigDraft, DraftStatus};
use gpui_kit::{Context, Window};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CloseGateAction {
    Wait,
    ConfirmDiscard,
    Proceed,
}

/// Project settings/profile drafts and un-added inputs into a single close-confirmation decision.
///
/// @author kongweiguang
fn close_gate_action(
    settings: CloseRequest,
    profile: CloseRequest,
    staged_inputs: bool,
) -> CloseGateAction {
    if settings == CloseRequest::WaitForSave || profile == CloseRequest::WaitForSave {
        CloseGateAction::Wait
    } else if settings == CloseRequest::ConfirmDiscard
        || profile == CloseRequest::ConfirmDiscard
        || staged_inputs
    {
        CloseGateAction::ConfirmDiscard
    } else {
        CloseGateAction::Proceed
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum QuitDeferral {
    ProfileOperation,
    SyncOperation { cancellation_requested: bool },
    VaultOperation,
    Saving,
    OutcomeUnknown,
}

/// Before closing, only flush settings that parsed and can be submitted; format errors, already-saved, and read-back-required states keep their original values.
fn should_flush_settings_before_close(
    status: Option<DraftStatus>,
    dirty: bool,
    has_input_errors: bool,
) -> bool {
    dirty && !has_input_errors && matches!(status, Some(DraftStatus::Ready | DraftStatus::Failed))
}

/// Map transactions still having side effects and configuration write states into explicit exit-deferral reasons.
fn quit_deferral(
    profile_operation_running: bool,
    sync_busy: bool,
    sync_cancel_requested: bool,
    vault_busy: bool,
    settings_status: Option<DraftStatus>,
    profile_status: Option<DraftStatus>,
) -> Option<QuitDeferral> {
    if profile_operation_running {
        return Some(QuitDeferral::ProfileOperation);
    }
    if sync_busy {
        return Some(QuitDeferral::SyncOperation {
            cancellation_requested: sync_cancel_requested,
        });
    }
    if vault_busy {
        return Some(QuitDeferral::VaultOperation);
    }
    if [settings_status, profile_status].contains(&Some(DraftStatus::OutcomeUnknown)) {
        return Some(QuitDeferral::OutcomeUnknown);
    }
    if [settings_status, profile_status].contains(&Some(DraftStatus::Saving)) {
        return Some(QuitDeferral::Saving);
    }
    None
}

impl PreferencesPanel {
    /// When a confirmation already exists, let it complete or cancel first; ordinary closing keeps the discard gate for Profile and keyword drafts.
    ///
    /// @author kongweiguang
    pub fn request_close(&mut self, cx: &mut Context<Self>) {
        if self.has_leave_confirmation() {
            return;
        }
        use crate::plugins::external_settings::ExternalSettingsCloseState;
        let external_state = self.external_close_state(cx);
        if !matches!(
            external_state,
            ExternalSettingsCloseState::Ready | ExternalSettingsCloseState::UnsavedChanges
        ) {
            self.status = Some("插件设置正在操作或需要重新读取，暂时不能离开。".into());
            cx.notify();
            return;
        }
        self.cancel_profile_scan();
        self.cancel_shortcut_capture(cx);
        self.screen_color_sampling.cancel();
        let profile_close = self
            .profile_draft
            .as_mut()
            .map(ConfigDraft::request_close)
            .unwrap_or(CloseRequest::CloseNow);
        self.flush_settings_before_close(cx);
        match close_gate_action(
            CloseRequest::CloseNow,
            profile_close,
            self.keyword_editor.has_unsaved_drafts()
                || external_state == ExternalSettingsCloseState::UnsavedChanges,
        ) {
            CloseGateAction::Wait => {
                let outcome_unknown = self
                    .settings
                    .as_ref()
                    .is_some_and(|draft| draft.status() == DraftStatus::OutcomeUnknown)
                    || self
                        .profile_draft
                        .as_ref()
                        .is_some_and(|draft| draft.status() == DraftStatus::OutcomeUnknown);
                self.status = Some(if outcome_unknown {
                    crate::locale::text(
                        "写入结果尚未确认，请重新读取配置后再离开。",
                        "The write result is not confirmed. Read the configuration back before leaving.",
                    )
                    .to_string()
                } else {
                    crate::locale::text(
                        "保存完成后才能离开设置。",
                        "Wait for the save to finish before leaving Preferences.",
                    )
                    .to_string()
                });
            }
            CloseGateAction::ConfirmDiscard => {
                if !self.close_confirmation {
                    self.close_confirmation = true;
                    self.schedule_leave_confirmation_focus(LeaveConfirmation::Close, cx);
                }
            }
            CloseGateAction::Proceed => self.close_external_pages(false, false, cx),
        }
        cx.notify();
    }

    /// Closing is not quitting: accepted saves and unknown-outcome read-backs may continue in the panel entity owned by Root.
    fn flush_settings_before_close(&mut self, cx: &mut Context<Self>) {
        let should_flush = should_flush_settings_before_close(
            self.settings.as_ref().map(ConfigDraft::status),
            self.settings.as_ref().is_some_and(ConfigDraft::is_dirty),
            !self.settings_input_errors.is_empty(),
        );
        if should_flush {
            self.save_settings(cx);
        }
    }

    /// Release the window key interception and notify Root when leaving; already-submitted CAS is unaffected.
    ///
    /// @author kongweiguang
    pub(super) fn emit_leave_event(&mut self, cx: &mut Context<Self>) {
        // Invalidate the extensions page only after settings truly leaves; a late file preflight must not pop a confirmation in another category.
        self.extensions.deactivate(cx);
        self.theme_import_generation = self.theme_import_generation.wrapping_add(1);
        self.theme_import_loading = false;
        self.theme_import_error = None;
        self.cancel_shortcut_capture(cx);
        self.discard_pending_keyword_rule();
        cx.emit(PreferencesEvent::CloseRequested);
    }

    /// Continuing to edit only clears the close marker and restores original focus, without wiping user input.
    ///
    /// @author kongweiguang
    pub(in crate::features::preferences) fn cancel_close(&mut self, cx: &mut Context<Self>) {
        let was_open = self.close_confirmation;
        self.close_confirmation = false;
        if let Some(draft) = self.settings.as_mut()
            && draft.close_confirmation_open()
        {
            let _ = draft.cancel_close();
        }
        if let Some(draft) = self.profile_draft.as_mut()
            && draft.close_confirmation_open()
        {
            let _ = draft.cancel_close();
        }
        if was_open {
            self.restore_leave_confirmation_focus(LeaveConfirmation::Close, cx);
        }
        cx.notify();
    }

    /// Page drafts are abandoned only after user confirmation, notifying Root to rebuild the focus trap and return to the workspace.
    ///
    /// @author kongweiguang
    pub(in crate::features::preferences) fn discard_and_close(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.close_confirmation = false;
        cx.emit(PreferencesEvent::LeaveConfirmationChanged);
        if let Some(draft) = self.settings.as_mut() {
            if draft.close_confirmation_open() {
                let _ = draft.discard_and_close();
            } else {
                let _ = draft.discard_changes();
            }
        }
        if let Some(draft) = self.profile_draft.as_mut() {
            if draft.close_confirmation_open() {
                let _ = draft.discard_and_close();
            } else {
                let _ = draft.discard_changes();
            }
        }
        self.clear_keyword_preset_state();
        self.restore_form_inputs(window, cx);
        self.close_external_pages(true, false, cx);
    }

    /// Request scan cancellation and wait for the actual receipt before exiting; unknown outcomes still require verifying the directory first.
    ///
    /// @author kongweiguang
    pub fn request_quit(&mut self, cx: &mut Context<Self>) -> bool {
        // Only extension writes change the plugin directory; read-only loading may terminate with the window closing and must not block exit.
        if self.extensions_is_writing(cx) {
            let message = crate::locale::text(
                "扩展写入尚未结束，请稍后重试退出。",
                "An extension write is still running. Try quitting again when it finishes.",
            )
            .to_string();
            // The content notice already shows the same reason; the write status would be rendered as success feedback by other settings pages.
            self.set_extensions_notice(message.clone());
            cx.emit(PreferencesEvent::QuitDeferred { message });
            cx.notify();
            return false;
        }
        use crate::plugins::external_settings::ExternalSettingsCloseState;
        let external_state = self.external_close_state(cx);
        if !matches!(
            external_state,
            ExternalSettingsCloseState::Ready | ExternalSettingsCloseState::UnsavedChanges
        ) {
            let message = "插件设置正在操作或需要重新读取，暂时不能退出。".to_string();
            self.status = Some(message.clone());
            cx.emit(PreferencesEvent::QuitDeferred { message });
            cx.notify();
            return false;
        }
        self.cancel_profile_scan();
        self.cancel_shortcut_capture(cx);
        self.screen_color_sampling.cancel();
        let should_flush_settings = self.settings.as_ref().is_some_and(|draft| {
            draft.is_dirty() && matches!(draft.status(), DraftStatus::Ready | DraftStatus::Failed)
        }) && self.settings_input_errors.is_empty();
        if should_flush_settings {
            self.save_settings(cx);
        }
        let settings_status = self.settings.as_ref().map(ConfigDraft::status);
        let profile_status = if self.profile_scan.requires_readback {
            Some(DraftStatus::OutcomeUnknown)
        } else {
            self.profile_draft.as_ref().map(ConfigDraft::status)
        };
        if let Some(reason) = quit_deferral(
            self.profile_operation_running,
            self.connectivity.sync_running,
            false,
            self.vault_busy || self.connectivity.key_saving,
            settings_status,
            profile_status,
        ) {
            let message = match reason {
                QuitDeferral::ProfileOperation => crate::locale::text(
                    "Profile 操作正在写入；等待结果后再退出。",
                    "A Profile change is still being written. Wait for its result before quitting.",
                ),
                QuitDeferral::SyncOperation {
                    cancellation_requested: true,
                } => crate::locale::text(
                    "已请求取消同步，正在等待同步清理回执；完成后请再次退出。",
                    "Sync cancellation was requested. Wait for sync cleanup, then try quitting again.",
                ),
                QuitDeferral::SyncOperation {
                    cancellation_requested: false,
                } => crate::locale::text(
                    "配置同步仍在执行；等待结果后请再次退出。",
                    "Configuration sync is still running. Wait for its result, then try quitting again.",
                ),
                QuitDeferral::VaultOperation => crate::locale::text(
                    "Vault 操作正在执行且不能安全取消；等待结果后再退出。",
                    "A Vault operation is running and cannot be safely cancelled. Wait for its result before quitting.",
                ),
                QuitDeferral::Saving => crate::locale::text(
                    "配置正在保存；等待保存回执后再退出。",
                    "Configuration is being saved. Wait for the save receipt before quitting.",
                ),
                QuitDeferral::OutcomeUnknown => crate::locale::text(
                    "配置写入结果未知；必须先重新读取并核对，不能按普通忙碌状态退出。",
                    "A configuration write has an unknown result. Read it back and verify before quitting.",
                ),
            }
            .to_string();
            self.status = Some(message.clone());
            cx.emit(PreferencesEvent::QuitDeferred { message });
            cx.notify();
            return false;
        }
        let settings_close = self
            .settings
            .as_mut()
            .map(ConfigDraft::request_close)
            .unwrap_or(CloseRequest::CloseNow);
        let profile_close = self
            .profile_draft
            .as_mut()
            .map(ConfigDraft::request_close)
            .unwrap_or(CloseRequest::CloseNow);
        if settings_close == CloseRequest::WaitForSave || profile_close == CloseRequest::WaitForSave
        {
            let message = crate::locale::text(
                "保存回执或配置读回核对完成前不能退出。",
                "Wait for the save receipt or configuration readback before quitting.",
            )
            .to_string();
            self.status = Some(message.clone());
            cx.emit(PreferencesEvent::QuitDeferred { message });
            cx.notify();
            return false;
        }
        if settings_close == CloseRequest::ConfirmDiscard
            || profile_close == CloseRequest::ConfirmDiscard
            || self.has_unadded_inputs()
            || self.keyword_editor.has_unsaved_drafts()
            || external_state == ExternalSettingsCloseState::UnsavedChanges
        {
            if !self.quit_confirmation {
                self.quit_confirmation = true;
                self.schedule_leave_confirmation_focus(LeaveConfirmation::Quit, cx);
            }
            cx.emit(PreferencesEvent::QuitConfirmationRequested);
            cx.notify();
            return false;
        }
        if !self.external_plugins.pages.mounted_plugins().is_empty() {
            self.close_external_pages(false, true, cx);
            return false;
        }
        // Invalidate the extensions page before truly exiting, avoiding preflight receipts popping confirmations while the window closes.
        self.extensions.deactivate(cx);
        true
    }

    /// After discard confirmation, clear the old internal confirmation; even if the editor later cancels the exit, invalidated Profile targets must not be restored.
    ///
    /// @author kongweiguang
    pub(in crate::features::preferences) fn confirm_quit(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.quit_confirmation {
            return;
        }
        self.quit_confirmation = false;
        self.close_confirmation = false;
        self.profile_switch_confirmation = false;
        self.profile_reload_confirmation = false;
        self.profile_delete_confirmation = false;
        self.pending_profile_selection = None;
        self.pending_profile_delete = None;
        cx.emit(PreferencesEvent::LeaveConfirmationChanged);
        self.discard_settings_and_profile_drafts();
        self.restore_form_inputs(window, cx);
        self.close_external_pages(true, true, cx);
        cx.notify();
    }

    /// Cancelling exit keeps the draft and revision, restoring settings focus only when the confirmation still owns focus.
    ///
    /// @author kongweiguang
    pub(crate) fn cancel_quit(&mut self, cx: &mut Context<Self>) {
        let was_open = self.quit_confirmation;
        self.quit_confirmation = false;
        self.cancel_draft_close_markers();
        if was_open {
            self.restore_leave_confirmation_focus(LeaveConfirmation::Quit, cx);
        }
        cx.emit(PreferencesEvent::QuitCancelled);
        cx.notify();
    }

    /// Reuse the state machine to return to editing, instead of copying a settings/profile snapshot at exit confirmation time.
    fn discard_settings_and_profile_drafts(&mut self) {
        self.discard_pending_keyword_rule();
        if let Some(draft) = self.settings.as_mut() {
            if draft.close_confirmation_open() {
                let _ = draft.discard_and_close();
            } else {
                let _ = draft.discard_changes();
            }
        }
        if let Some(draft) = self.profile_draft.as_mut() {
            if draft.close_confirmation_open() {
                let _ = draft.discard_and_close();
            } else {
                let _ = draft.discard_changes();
            }
        }
    }

    /// Clear confirmation flags of both drafts at once, preserving any edits the user made.
    ///
    /// @author kongweiguang
    fn cancel_draft_close_markers(&mut self) {
        if let Some(draft) = self.settings.as_mut()
            && draft.close_confirmation_open()
        {
            let _ = draft.cancel_close();
        }
        if let Some(draft) = self.profile_draft.as_mut()
            && draft.close_confirmation_open()
        {
            let _ = draft.cancel_close();
        }
    }

    /// After discarding, sync inputs and baseline diagnostics, avoiding stale text remnants or original file problems disappearing with the close confirmation.
    fn restore_form_inputs(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(settings) = self.settings.as_ref().map(|draft| draft.value().clone()) {
            self.sync_settings_inputs(&settings, window, cx);
            self.reconcile_keyword_editor(&settings.terminal.keyword_highlights.rules, window, cx);
        }
        if let Some(profile) = self
            .profile_draft
            .as_ref()
            .map(|draft| draft.value().clone())
        {
            self.sync_profile_inputs(&profile, window, cx);
        }
        self.custom_agent_name.clear();
        self.custom_agent_command.clear();
        super::set_input(&self.agent_launcher_inputs.name, String::new(), window, cx);
        super::set_input(
            &self.agent_launcher_inputs.command,
            String::new(),
            window,
            cx,
        );
        self.settings_input_errors.clear();
        self.profile_input_errors.clear();
        self.refresh_settings_issues();
        self.profile_issues.clear();
        self.status = None;
    }

    /// Temporary Agent inputs also count as discardable drafts before creation and must not be silently lost on close.
    fn has_unadded_inputs(&self) -> bool {
        !self.custom_agent_name.trim().is_empty() || !self.custom_agent_command.trim().is_empty()
    }
}

#[cfg(test)]
#[path = "../../../../tests/unit/preferences_quit_gate.rs"]
mod tests;
