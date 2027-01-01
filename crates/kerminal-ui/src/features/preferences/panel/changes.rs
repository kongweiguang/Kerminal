//! Configure the concurrency limit for watching events and managing preferences in a draft state.
//!
//! @author kongweiguang

use gpui_kit::Context;
use kerminal_application::configuration_changes::ConfigurationChangeMessage;
use kerminal_application::preferences::{SettingsSnapshot, VersionedProfile, VersionedSettings};
use kerminal_domain::preferences::{ConfigRevision, ConfigurationMode};

use crate::features::preferences::legacy_terminal_theme::{
    commit_legacy_terminal_theme, preview_legacy_terminal_theme,
};
use crate::features::preferences::{ConfigDraft, DraftSnapshot, DraftStatus};

use super::PreferencesPanel;

/// The narrow decision result of the snapshot; only clearly secure branches can replace the existing drafts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum SettingsRevisionAction {
    Install,
    Preserve,
    SelfWriteEcho,
    ExternalConflict,
    ReadOnlyChanged,
}

/// Only retry reading the snapshot for results that are unknown or have CAS conflicts, preventing read-back failures from leading to duplicate write authorizations.
///
/// @author kongweiguang
pub(super) fn needs_settings_recovery_readback(status: DraftStatus) -> bool {
    matches!(
        status,
        DraftStatus::OutcomeUnknown | DraftStatus::ExternalConflict
    )
}

impl PreferencesPanel {
    /// Classify snapshot of watcher as reserved, installed, or conflicting, to prevent the
    /// background from reading and replacing protected drafts. Test it against the same panel state
    /// machine to avoid repeating the implementation of revision classification conditions during
    /// regression.
    ///
    /// @author kongweiguang
    pub(super) fn settings_revision_action(
        status: Option<DraftStatus>,
        dirty: bool,
        read_only: bool,
        current_revision: Option<&ConfigRevision>,
        observed_revision: Option<&ConfigRevision>,
    ) -> SettingsRevisionAction {
        let Some(status) = status else {
            return SettingsRevisionAction::Install;
        };
        match status {
            DraftStatus::Saving | DraftStatus::OutcomeUnknown => SettingsRevisionAction::Preserve,
            DraftStatus::ExternalConflict | DraftStatus::Ready | DraftStatus::Failed => {
                if current_revision == observed_revision {
                    return if dirty {
                        SettingsRevisionAction::SelfWriteEcho
                    } else {
                        SettingsRevisionAction::Preserve
                    };
                }
                if dirty && current_revision != observed_revision {
                    SettingsRevisionAction::ExternalConflict
                } else if read_only {
                    SettingsRevisionAction::ReadOnlyChanged
                } else {
                    SettingsRevisionAction::Install
                }
            }
        }
    }

    /// Each panel has its own independent configuration subscription; clean forms are reloaded according to the typed use case, while dirty drafts are retained and locked in the CAS.
    ///
    /// @author kongweiguang
    pub(super) fn watch_configuration_changes(&mut self, cx: &mut Context<Self>) {
        let Some(service) = self.configuration_changes.clone() else {
            return;
        };
        let mut subscription = service.subscribe();
        let cancellation = self.configuration_change_cancellation.clone();
        let preferences = self.preferences.clone();
        let profiles = self.profiles.clone();
        let executor = self.executor.clone();

        cx.spawn(async move |this, cx| {
            loop {
                let (settings_generation, profiles_generation) =
                    match subscription.recv(cancellation.clone()).await {
                        ConfigurationChangeMessage::Changed(event) => {
                            let settings_changed = event.full_rescan_required
                                || paths_change_settings(&event.relative_paths);
                            let profiles_changed = event.full_rescan_required
                                || paths_change_profiles(&event.relative_paths);
                            let recovery = event.recovery_state;
                            this.update(cx, |panel, cx| {
                                panel.recovery = recovery;
                                let settings_generation =
                                    settings_changed.then(|| panel.begin_settings_revision_check());
                                let profiles_generation = profiles_changed
                                    .then(|| panel.prepare_external_profile_change())
                                    .flatten();
                                cx.notify();
                                (settings_generation, profiles_generation)
                            })
                            .unwrap_or((None, None))
                        }
                        ConfigurationChangeMessage::RescanRequired => {
                            let recovery = service.recovery_state();
                            this.update(cx, |panel, cx| {
                                panel.recovery = recovery;
                                let settings_generation =
                                    Some(panel.begin_settings_revision_check());
                                let profiles_generation = panel.prepare_external_profile_change();
                                cx.notify();
                                (settings_generation, profiles_generation)
                            })
                            .unwrap_or((None, None))
                        }
                        ConfigurationChangeMessage::Cancelled
                        | ConfigurationChangeMessage::Closed => break,
                    };

                if let Some(generation) = settings_generation {
                    let service = preferences.clone();
                    let result = executor
                        .clone()
                        .run(move |_| async move { service.load_settings().await })
                        .await;
                    let _ = this.update_in(cx, |panel, window, cx| {
                        panel.finish_settings_revision_check(result, generation, window, cx)
                    });
                }
                if let Some(generation) = profiles_generation {
                    let service = profiles.clone();
                    let result = executor
                        .clone()
                        .run(move |_| async move { service.list_profiles().await })
                        .await;
                    let _ = this.update_in(cx, |panel, window, cx| {
                        panel.finish_profile_revision_check(result, generation, window, cx)
                    });
                }
            }
        })
        .detach();
    }

    /// The watcher uses a separate generation to read revisions, but does not lock the form or anticipate external conflicts in advance.
    ///
    /// @author kongweiguang
    pub(super) fn begin_settings_revision_check(&mut self) -> u64 {
        self.settings_load_generation = self.settings_load_generation.wrapping_add(1).max(1);
        self.settings_load_generation
    }

    /// Watcher events that were missed during the saving process will be read back after the
    /// receipt. Conflicts are merged first, and unknown results are verified first. The most recent
    /// readings are projected as busy states separately. More recent watchers can still increment
    /// their generation numbers, ensuring that external changes are not lost due to interface
    /// anti-duplication mechanisms.
    ///
    /// @author kongweiguang
    pub(super) fn spawn_settings_revision_check(&mut self, cx: &mut Context<Self>) {
        if self
            .settings
            .as_ref()
            .is_some_and(|draft| draft.status() == DraftStatus::Saving)
        {
            return;
        }
        let generation = self.begin_settings_revision_check();
        self.settings_readback_running = true;
        cx.notify();
        let service = self.preferences.clone();
        let executor = self.executor.clone();
        cx.spawn(async move |this, cx| {
            let result = executor
                .run(move |_| async move { service.load_settings().await })
                .await;
            let _ = this.update_in(cx, |panel, window, cx| {
                panel.finish_settings_revision_check(result, generation, window, cx)
            });
        })
        .detach();
    }

    /// Retry the read-back that is unknown/conflicting when reopening or explicitly checking it; prevent duplicate requests, and never replay the original write.
    ///
    /// @author kongweiguang
    pub(in crate::features::preferences) fn recover_pending_settings_on_open(
        &mut self,
        cx: &mut Context<Self>,
    ) {
        let needs_readback = self
            .settings
            .as_ref()
            .is_some_and(|draft| needs_settings_recovery_readback(draft.status()));
        if needs_readback && !self.settings_readback_running {
            self.spawn_settings_revision_check(cx);
        }
    }

    /// For multi-window desktop broadcasts: When other windows submit changes to the settings, this
    /// window’s snapshot and revision are refreshed. Existing third-party merge gate are reused,
    /// without overwriting the dirty drafts or pending saves that are currently being edited in
    /// this window. It is allowed to continue advancing the generation process while there are
    /// already read-back operations that are read-only, to prevent later changes from being
    /// overwritten due to duplicate submissions.
    ///
    /// @author kongweiguang
    pub(crate) fn sync_from_peer_window(&mut self, cx: &mut Context<Self>) {
        if !self.loading_settings {
            self.spawn_settings_revision_check(cx);
        }
    }

    /// External snapshots are merged according to the baseline/local/remote criteria. MCP
    /// independent submissions also check read-back of the same revision. Unknown writes set in
    /// normal settings are only confirmed when the read-back matches the committed snapshot.
    /// Successful writes of the same revision are saved during the saving process, and any
    /// subsequent edits that are queued during this period will also be saved. Only the latest
    /// acknowledgment releases the read-back busy state.
    ///
    /// @author kongweiguang
    fn finish_settings_revision_check(
        &mut self,
        result: Result<
            kerminal_application::preferences::VersionedSettings,
            kerminal_application::AppError,
        >,
        generation: u64,
        window: &mut gpui_kit::Window,
        cx: &mut Context<Self>,
    ) {
        if generation != self.settings_load_generation {
            return;
        }
        self.settings_readback_running = false;
        cx.notify();

        // The source intention remains unchanged during the read-back process. Only when the
        // generation and address match can a confirmation or failure be allowed, to avoid canceling
        // user-initiated new source requests due to delayed recovery results. Only those starting
        // from conflicting/unknown states are responsible for source recovery. Regular watchers
        // cannot cancel the preservation of ongoing sources during read-back.
        let source_intent = self.extensions.catalog_source_readback_token();
        let source_recovery = self.settings.as_ref().is_some_and(|draft| {
            matches!(
                draft.status(),
                DraftStatus::ExternalConflict | DraftStatus::OutcomeUnknown
            )
        });

        if self.loading_settings && self.settings.is_some() {
            self.finish_settings_load(result, generation, window, cx);
            return;
        }

        let initial_load = self.settings.is_none();
        if initial_load && self.loading_settings {
            self.loading_settings = false;
        }

        let mut resave_settings_after_readback = false;
        match result {
            Ok(mut versioned) => {
                self.mcp_settings
                    .reconcile_readback(&versioned.settings.mcp, window, cx);
                if self
                    .settings
                    .as_ref()
                    .is_some_and(|draft| draft.status() == DraftStatus::OutcomeUnknown)
                {
                    self.finish_unknown_settings_readback(versioned, window, cx);
                    cx.notify();
                    return;
                }
                // Before the action branch may move the versioned files, it is necessary to retain an authoritative snapshot as a reference point.
                let source_readback = source_intent.as_ref().map(|_| versioned.clone());
                let current = self.settings.as_ref();
                let action = Self::settings_revision_action(
                    current.map(|draft| draft.status()),
                    current.is_some_and(|draft| draft.is_dirty()),
                    self.recovery.mode == ConfigurationMode::ReadOnlyRecovery,
                    current.and_then(|draft| draft.revision().as_ref()),
                    versioned.revision.as_ref(),
                );
                match action {
                    SettingsRevisionAction::Install => {
                        Self::resolve_legacy_terminal_theme(&mut versioned.settings, window, cx);
                        let previous_theme_mode = self.theme_mode;
                        let loaded_theme_mode = versioned.settings.theme_mode;
                        let loaded_settings = versioned.settings.clone();
                        self.install_settings(versioned, window, cx);
                        self.settings_error = None;
                        if !initial_load {
                            self.status = Some(
                                crate::locale::text(
                                    "设置已从外部更新。",
                                    "Settings updated from outside the app.",
                                )
                                .to_string(),
                            );
                        }
                        if previous_theme_mode != loaded_theme_mode {
                            self.set_theme_mode(loaded_theme_mode, cx);
                        }
                        cx.emit(super::PreferencesEvent::SettingsLoaded(loaded_settings));
                    }
                    SettingsRevisionAction::Preserve => {}
                    SettingsRevisionAction::SelfWriteEcho => {
                        if let Some(draft) = self.settings.as_mut()
                            && draft.status() == DraftStatus::ExternalConflict
                        {
                            let resolution = preview_legacy_terminal_theme(
                                &mut versioned.settings,
                                window.appearance(),
                                cx,
                            );
                            let local = draft.value().clone();
                            let snapshot = DraftSnapshot {
                                value: versioned.settings.clone(),
                                revision: versioned.revision.clone(),
                            };
                            if draft.rebase(snapshot, local).is_ok() {
                                commit_legacy_terminal_theme(resolution, cx);
                                self.settings_autosave.invalidate_pending();
                                resave_settings_after_readback = draft.is_dirty();
                            }
                        } else if self.settings.as_ref().is_some_and(|draft| {
                            should_resave_ready_self_write_echo(draft.status(), draft.is_dirty())
                        }) {
                            self.settings_autosave.invalidate_pending();
                            resave_settings_after_readback = true;
                        }
                        self.settings_error = None;
                    }
                    SettingsRevisionAction::ExternalConflict => {
                        let resolution = preview_legacy_terminal_theme(
                            &mut versioned.settings,
                            window.appearance(),
                            cx,
                        );
                        let merged = self.settings.as_ref().and_then(|draft| {
                            merge_settings_snapshot(
                                draft.baseline_value(),
                                draft.value(),
                                &versioned.settings,
                            )
                            .ok()
                        });
                        let mut confirmed_without_resave = None;
                        if let (Some(draft), Some(merged)) = (self.settings.as_mut(), merged) {
                            let snapshot = DraftSnapshot {
                                value: versioned.settings,
                                revision: versioned.revision,
                            };
                            if draft.rebase(snapshot, merged.clone()).is_ok() {
                                commit_legacy_terminal_theme(resolution, cx);
                                resave_settings_after_readback = draft.is_dirty();
                                if !resave_settings_after_readback {
                                    confirmed_without_resave = Some(merged.clone());
                                }
                                self.sync_settings_inputs_preserving_errors(&merged, window, cx);
                                self.reconcile_keyword_editor(
                                    &merged.terminal.keyword_highlights.rules,
                                    window,
                                    cx,
                                );
                                self.set_theme_mode(merged.theme_mode, cx);
                                self.settings_autosave.invalidate_pending();
                                cx.emit(super::PreferencesEvent::SettingsPreview(merged));
                            }
                            let message = crate::locale::text(
                                "设置已在外部更新，当前编辑内容已保留。",
                                "Settings were updated outside the app; your current edits were preserved.",
                            ).to_string();
                            self.settings_error = Some(message.clone());
                            self.status = Some(message);
                        } else {
                            self.settings_error = Some(crate::locale::text(
                                "设置已在外部更新，但当前草稿无法安全合并；请保留草稿并检查配置。",
                                "Settings changed outside the app, but the current draft could not be merged safely. Keep the draft and inspect the configuration.",
                            ).to_string());
                        }
                        if let Some(confirmed) = confirmed_without_resave {
                            self.confirm_keyword_rule_saved(&confirmed, window, cx);
                        }
                    }
                    SettingsRevisionAction::ReadOnlyChanged => {
                        self.settings_error = Some(crate::locale::text(
                            "配置在只读恢复模式下发生变化；当前草稿未被替换。",
                            "Configuration changed while recovery mode is read-only; the current draft was preserved.",
                        ).to_string());
                    }
                }
                // If the merge of conflicts is successful and further writing is required, the
                // original intent should be retained, and confirmation should be carried out using
                // the write-back receipt. In other cases, the original intent should be confirmed
                // through this authoritative read-back or explicitly terminated to avoid permanent
                // saving.
                if !resave_settings_after_readback && let Some(readback) = source_readback {
                    self.confirm_catalog_source_recovery(
                        source_intent,
                        readback,
                        source_recovery,
                        cx,
                    );
                }
            }
            Err(error) => {
                self.settings_error = Some(super::localized_error(&error));
                if initial_load {
                    self.status = None;
                }
                // When the read-back fails due to a conflict or unknown cause, the source cannot be
                // identified. It is necessary to explicitly terminate the intention and specify the
                // reason. Even in read-only mode, the source should not remain in the saving state
                // indefinitely. If a regular watcher fails without canceling, the ongoing read-back
                // of the source should be interrupted to avoid unnecessary interruptions during the
                // generation process.
                if source_recovery || self.recovery.mode == ConfigurationMode::ReadOnlyRecovery {
                    self.fail_catalog_source_recovery(source_intent, cx);
                }
            }
        }
        if resave_settings_after_readback && !self.save_settings(cx) {
            // Conflict resolution and continuation may be hindered due to UI validation issues
            // (e.g., conflicts with shortcuts used for external input). There will be no subsequent
            // confirmation messages. It’s essential to clarify the intentions of the source here,
            // so that the process doesn’t remain in a state of saving indefinitely.
            self.finish_unstarted_catalog_source_save(cx);
        }
        self.flush_pending_workbench_layout(cx);
        cx.notify();
    }

    /// For unknown results, the read-back must match the submitted snapshot. After confirming the baseline, the latest edits made during the cache submission and saving process can be committed.
    ///
    /// @author kongweiguang
    fn finish_unknown_settings_readback(
        &mut self,
        mut versioned: VersionedSettings,
        window: &mut gpui_kit::Window,
        cx: &mut Context<Self>,
    ) {
        // The unknown recovery also holds the original intention: after confirmation, the source
        // should be switched off. Any branches that cannot be confirmed must explicitly end their
        // intentions and retain visible errors. The source popover should not remain in the saving
        // state indefinitely.
        let source_intent = self.extensions.catalog_source_readback_token();
        let source_readback = versioned.clone();
        let submitted = self.settings.as_ref().and_then(|draft| {
            draft
                .pending_save_value()
                .filter(|_| draft.status() == DraftStatus::OutcomeUnknown)
                .cloned()
        });
        let Some(submitted) = submitted else {
            self.settings_error = Some(crate::locale::text(
                "写入结果未知，且没有可核对的提交快照；当前草稿已保留。",
                "The write result is unknown and its submitted snapshot is unavailable. The draft was preserved.",
            ).to_string());
            self.fail_catalog_source_recovery(source_intent, cx);
            return;
        };
        let resolution =
            preview_legacy_terminal_theme(&mut versioned.settings, window.appearance(), cx);
        if !unknown_settings_readback_matches(&submitted, &versioned.settings) {
            self.settings_error = Some(crate::locale::text(
                "写入结果仍未确认；回读配置与提交内容不一致，当前草稿已保留。",
                "The write result is still unconfirmed because the readback differs from the submitted settings. The draft was preserved.",
            ).to_string());
            self.status = self.settings_error.clone();
            self.fail_catalog_source_recovery(source_intent, cx);
            return;
        }

        let snapshot = DraftSnapshot {
            value: versioned.settings.clone(),
            revision: versioned.revision,
        };
        let confirmed = self
            .settings
            .as_mut()
            .is_some_and(|draft| draft.confirm_outcome_unknown(snapshot).is_ok());
        if !confirmed {
            self.settings_error = Some(crate::locale::text(
                "写入结果未知；回读内容相同，但草稿状态未能安全确认。",
                "The readback matches the submitted settings, but the draft state could not be safely confirmed.",
            ).to_string());
            self.fail_catalog_source_recovery(source_intent, cx);
            return;
        }
        commit_legacy_terminal_theme(resolution, cx);
        self.confirm_keyword_rule_saved(&versioned.settings, window, cx);

        let current = self.settings.as_ref().map(|draft| draft.value().clone());
        if let Some(settings) = current.as_ref() {
            self.sync_settings_inputs_preserving_errors(settings, window, cx);
            self.reconcile_keyword_editor(&settings.terminal.keyword_highlights.rules, window, cx);
            self.set_theme_mode(settings.theme_mode, cx);
        }
        let has_follow_up_edits = self.settings.as_ref().is_some_and(ConfigDraft::is_dirty);
        self.settings_error = None;
        self.status = None;
        self.settings_success_status =
            (!has_follow_up_edits).then_some(super::SettingsSuccessStatus::Saved);
        cx.emit(super::PreferencesEvent::SettingsSaved(versioned.settings));
        if has_follow_up_edits && let Some(settings) = current {
            cx.emit(super::PreferencesEvent::SettingsPreview(settings));
        }
        self.settings_autosave.invalidate_pending();
        if has_follow_up_edits {
            self.save_settings(cx);
        }
        // The read-back process is consistent with the snapshot submission process. The source URL
        // has been confirmed and persisted to disk. Even if the follow-up process is already in
        // progress, it is still necessary to switch the running source instead of waiting for
        // subsequent receipts that have nothing to do with the source.
        self.confirm_catalog_source_recovery(source_intent, source_readback, true, cx);
        self.flush_pending_workbench_layout(cx);
    }

    /// Use read-back to confirm the source intent; switch only when the draft is confirmed and it is not a read-only recovery.
    ///
    /// The source generation and address must remain consistent with those at the start of the
    /// recovery process. Late read-back operations cannot overwrite new requests. If conflicts
    /// occur, or when the recovery is in a read-only mode, visible errors should be retained and
    /// the attempt should be terminated to avoid permanent saving. When a regular watcher
    /// reads-back data while the source is still being saved, it should be handled by the save
    /// receipt mechanism.
    ///
    /// @author kongweiguang
    fn confirm_catalog_source_recovery(
        &mut self,
        intent: Option<(String, u64)>,
        readback: VersionedSettings,
        source_recovery: bool,
        cx: &mut Context<Self>,
    ) {
        let Some((url, generation)) = intent else {
            return;
        };
        if self.extensions.catalog_source_readback_token() != Some((url.clone(), generation)) {
            return;
        }
        let read_only = self.recovery.mode == ConfigurationMode::ReadOnlyRecovery;
        let can_confirm = !read_only
            && self.settings.as_ref().is_some_and(|draft| {
                matches!(draft.status(), DraftStatus::Ready | DraftStatus::Failed)
                    || (source_recovery && draft.status() == DraftStatus::Saving)
            });
        if can_confirm {
            self.extensions
                .finish_catalog_source_readback(&url, generation, Ok(readback), cx);
        } else if read_only || source_recovery {
            self.fail_catalog_source_recovery(Some((url, generation)), cx);
        }
    }

    /// When it is impossible to determine the source of the read-back data, the operation is explicitly terminated. Messages with already projected recovery information are prioritized for reuse.
    ///
    /// @author kongweiguang
    fn fail_catalog_source_recovery(
        &mut self,
        intent: Option<(String, u64)>,
        cx: &mut Context<Self>,
    ) {
        let Some((url, generation)) = intent else {
            return;
        };
        if self.extensions.catalog_source_readback_token() != Some((url, generation)) {
            return;
        }
        let message = self
            .settings_error
            .clone()
            .filter(|message| !message.is_empty())
            .unwrap_or_else(|| {
                crate::locale::text(
                    "来源写入结果尚未确认，请重新读取设置后重试。",
                    "The source write is not confirmed yet. Reload settings and try again.",
                )
                .to_string()
            });
        self.extensions.fail_catalog_source_save(message, cx);
    }

    /// When merging or reading-back unknown results, the snapshot can be used for synchronization. However, the original text of the currently unparsed numerical fields remains intact.
    fn sync_settings_inputs_preserving_errors(
        &self,
        settings: &SettingsSnapshot,
        window: &mut gpui_kit::Window,
        cx: &mut Context<Self>,
    ) {
        let invalid_texts = self
            .settings_input_errors
            .keys()
            .filter_map(|key| {
                let input = match *key {
                    "font_size" => Some(&self.settings_inputs.font_size),
                    "line_height" => Some(&self.settings_inputs.line_height),
                    "scrollback" => Some(&self.settings_inputs.scrollback),
                    "background_opacity" => Some(&self.settings_inputs.background_opacity),
                    "window_opacity" => Some(&self.settings_inputs.window_opacity),
                    "sftp_global_transfers" => Some(&self.settings_inputs.sftp_global_transfers),
                    "sftp_host_transfers" => Some(&self.settings_inputs.sftp_host_transfers),
                    "sftp_pipeline_depth" => Some(&self.settings_inputs.sftp_pipeline_depth),
                    "sftp_packet_bytes" => Some(&self.settings_inputs.sftp_packet_bytes),
                    "sftp_idle_timeout" => Some(&self.settings_inputs.sftp_idle_timeout),
                    "notification_min_duration" => {
                        Some(&self.settings_inputs.notification_min_duration)
                    }
                    "notification_throttle" => Some(&self.settings_inputs.notification_throttle),
                    _ => None,
                }?;
                Some((input.clone(), input.read(cx).value().to_string()))
            })
            .collect::<Vec<_>>();
        self.sync_settings_inputs(settings, window, cx);
        for (input, text) in invalid_texts {
            super::forms::set_input(&input, text, window, cx);
        }
    }

    /// The watcher query does not disable the form; reads are delayed during explicit reloading, preventing old feedback messages from replacing the user’s recovery actions.
    ///
    /// @author kongweiguang
    fn prepare_external_profile_change(&mut self) -> Option<u64> {
        if self.loading_profiles {
            self.profiles_watch_pending = true;
            return None;
        }
        self.profiles_watch_generation = self.profiles_watch_generation.wrapping_add(1).max(1);
        self.profiles_watch_in_flight = true;
        Some(self.profiles_watch_generation)
    }

    /// The monitoring notifications that are explicitly read and overwritten will be rechecked after the reading is completed. It does not assume that the first snapshot already contains any subsequent modifications.
    ///
    /// @author kongweiguang
    pub(super) fn resume_deferred_profile_revision_check(&mut self, cx: &mut Context<Self>) {
        if !self.profiles_watch_pending || self.loading_profiles {
            return;
        }
        self.profiles_watch_pending = false;
        let Some(generation) = self.prepare_external_profile_change() else {
            return;
        };
        let profiles = self.profiles.clone();
        let executor = self.executor.clone();
        cx.spawn(async move |this, cx| {
            let result = executor
                .run(move |_| async move { profiles.list_profiles().await })
                .await;
            let _ = this.update_in(cx, |panel, window, cx| {
                panel.finish_profile_revision_check(result, generation, window, cx)
            });
        })
        .detach();
    }

    /// When the receipt arrives, compare the revision of the currently selected item again. Only
    /// update the list if the versions are the same, to avoid overwriting input data or false
    /// alarms regarding self-echo. The draft created during writing for unknown receipts is always
    /// finalized by the original transaction. External modifications only conflict with the dirty
    /// Profile that actually changes.
    ///
    /// @author kongweiguang
    fn finish_profile_revision_check(
        &mut self,
        result: Result<Vec<VersionedProfile>, kerminal_application::AppError>,
        generation: u64,
        window: &mut gpui_kit::Window,
        cx: &mut Context<Self>,
    ) {
        if generation != self.profiles_watch_generation {
            return;
        }
        self.profiles_watch_in_flight = false;
        if self.loading_profiles {
            self.profiles_watch_pending = true;
            return;
        }
        let rows = match result {
            Ok(rows) => rows,
            Err(error) => {
                if !self
                    .profile_draft
                    .as_ref()
                    .is_some_and(|draft| draft.status() == DraftStatus::OutcomeUnknown)
                {
                    self.profile_list_error = Some(super::localized_error(&error));
                }
                cx.notify();
                return;
            }
        };
        let protected = self.profile_operation_running
            || self.profile_draft.as_ref().is_some_and(|draft| {
                matches!(
                    draft.status(),
                    DraftStatus::Saving | DraftStatus::OutcomeUnknown
                )
            });
        if protected {
            self.profile_rows = rows;
            cx.notify();
            return;
        }

        let selected = self
            .selected_profile_id
            .as_deref()
            .and_then(|id| rows.iter().find(|row| row.profile.id == id).cloned());
        if let Some(draft) = self.profile_draft.as_mut() {
            if self.selected_profile_id.is_none() {
                self.profile_rows = rows;
                cx.notify();
                return;
            }
            let observed = selected.as_ref().map(|row| &row.revision);
            if draft.revision().as_ref() == observed {
                self.selected_profile_is_default =
                    selected.as_ref().is_some_and(|row| row.profile.is_default);
                self.profile_rows = rows;
                if draft.status() != DraftStatus::ExternalConflict {
                    self.profile_list_error = None;
                }
                cx.notify();
                return;
            }
            if draft.is_dirty() || draft.status() == DraftStatus::ExternalConflict {
                draft.mark_external_change();
                self.profile_rows = rows;
                self.profile_list_error = Some(crate::locale::text(
                    "Profile 文件已被外部修改；本地草稿已保留，请重新读取后再保存。",
                    "This profile changed outside the app. Your draft is preserved; reload before saving.",
                ).to_string());
                cx.notify();
                return;
            }
        }

        let selected = selected
            .or_else(|| rows.iter().find(|row| row.profile.is_default).cloned())
            .or_else(|| rows.first().cloned());
        self.profile_rows = rows;
        self.profile_list_error = None;
        if let Some(profile) = selected {
            self.install_profile(profile, window, cx);
        } else {
            self.selected_profile_id = None;
            self.selected_profile_is_default = false;
            self.profile_draft = None;
        }
        cx.notify();
    }
}

/// With read-back, it only automatically continues writing when the previous save is successful,
/// the draft returns to Ready state, and there are still changes. Failed, ExternalConflict, and
/// OutcomeUnknown cases continue to follow their respective explicit recovery gate rules.
///
/// @author kongweiguang
pub(super) fn should_resave_ready_self_write_echo(status: DraftStatus, dirty: bool) -> bool {
    status == DraftStatus::Ready && dirty
}

/// Serialization settings for object fields are applied through third-party merging mechanisms. If the structure validation using serde fails, no revisions will be carried out.
fn merge_settings_snapshot(
    baseline: &SettingsSnapshot,
    local: &SettingsSnapshot,
    remote: &SettingsSnapshot,
) -> Result<SettingsSnapshot, ()> {
    let baseline = serde_json::to_value(baseline).map_err(|_| ())?;
    let local = serde_json::to_value(local).map_err(|_| ())?;
    let remote = serde_json::to_value(remote).map_err(|_| ())?;
    serde_json::from_value(merge_json_value(&baseline, &local, &remote)).map_err(|_| ())
}

/// Unknown receipts can only be confirmed when the fully typed snapshot matches the submitted value, to avoid misjudging partial matches as successful.
fn unknown_settings_readback_matches(
    submitted: &SettingsSnapshot,
    readback: &SettingsSnapshot,
) -> bool {
    submitted == readback
}

/// Fields that haven’t been changed will be taken from the remote source; fields that have been modified individually will retain the values of the modifying party; both parties involved in the modification will have their changes merged recursively. Arrays or leaf nodes with conflicts will keep their local values.
fn merge_json_value(
    baseline: &serde_json::Value,
    local: &serde_json::Value,
    remote: &serde_json::Value,
) -> serde_json::Value {
    if local == baseline {
        return remote.clone();
    }
    if remote == baseline || local == remote {
        return local.clone();
    }
    match (baseline, local, remote) {
        (
            serde_json::Value::Object(base),
            serde_json::Value::Object(local),
            serde_json::Value::Object(remote),
        ) => serde_json::Value::Object(merge_json_object(base, local, remote)),
        _ => local.clone(),
    }
}

/// When merging object keys, any additions or deletions to the keys, along with their recursive values, will be processed. In case of conflicts, the user selections specified in the `local` parameter will be retained.
fn merge_json_object(
    baseline: &serde_json::Map<String, serde_json::Value>,
    local: &serde_json::Map<String, serde_json::Value>,
    remote: &serde_json::Map<String, serde_json::Value>,
) -> serde_json::Map<String, serde_json::Value> {
    let keys = baseline
        .keys()
        .chain(local.keys())
        .chain(remote.keys())
        .cloned()
        .collect::<std::collections::BTreeSet<_>>();
    let mut merged = serde_json::Map::new();
    for key in keys {
        if let Some(value) = merge_json_entry(baseline.get(&key), local.get(&key), remote.get(&key))
        {
            merged.insert(key, value);
        }
    }
    merged
}

/// Perform third-party selection for individual optional object members. Local operations will still be retained in case of conflicts with concurrent modifications.
fn merge_json_entry(
    baseline: Option<&serde_json::Value>,
    local: Option<&serde_json::Value>,
    remote: Option<&serde_json::Value>,
) -> Option<serde_json::Value> {
    if local == baseline {
        return remote.cloned();
    }
    if remote == baseline || local == remote {
        return local.cloned();
    }
    match (baseline, local, remote) {
        (
            Some(serde_json::Value::Object(base)),
            Some(serde_json::Value::Object(local)),
            Some(serde_json::Value::Object(remote)),
        ) => Some(serde_json::Value::Object(merge_json_object(
            base, local, remote,
        ))),
        _ => local.cloned(),
    }
}

/// After normalizing the relative path of the configuration files, only the settings.toml file is matched. This prevents the extension files from being mistakenly treated as the main configuration file.
fn paths_change_settings(paths: &[String]) -> bool {
    paths
        .iter()
        .any(|path| normalize_relative_path(path) == "settings.toml")
}

/// The Profile Watcher covers the controlled profile files and transaction recovery directories, without affecting the hosts files or other configuration settings.
fn paths_change_profiles(paths: &[String]) -> bool {
    paths.iter().any(|path| {
        let path = normalize_relative_path(path);
        path.starts_with("profiles/") || path.starts_with("profile-transactions/")
    })
}

/// Normalize the separator used in the watcher platform to match the slash path specified in the contract.
fn normalize_relative_path(path: &str) -> String {
    path.trim_start_matches("./").replace('\\', "/")
}

/// The receiving of notifications will be stopped when the panel entity is destroyed. This ensures that the watcher won’t have to extend the subscription lifecycle due to the detached future events.
impl Drop for PreferencesPanel {
    fn drop(&mut self) {
        self.configuration_change_cancellation.cancel();
    }
}

#[cfg(test)]
#[path = "../../../../tests/unit/preferences_revision.rs"]
mod revision_tests;
