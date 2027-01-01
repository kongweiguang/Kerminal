//! Profile form validation, switching, saving, and transaction operations.
//!
//! @author kongweiguang

use std::collections::BTreeMap;

use super::{
    LeaveConfirmation, PendingProfileDelete, PreferencesEvent, PreferencesPanel,
    PreferencesSection, ProfileTextField, parse_environment, profile_to_draft,
};
use crate::features::preferences::{
    ConfigDraft, DraftSnapshot, DraftStatus, DraftTransitionError, validate_profile,
};
use gpui_kit::{Context, Window};
use kerminal_application::{
    AppError, PublicErrorCode,
    preferences::{ProfileDraft, ProfileRevision, VersionedProfile},
};
use kerminal_domain::preferences::ConfigurationMode;

impl PreferencesPanel {
    /// Profile inputs convert immediately into the typed draft; late control events are rejected during reloads/transactions to protect the new snapshot.
    pub(super) fn update_profile_text(
        &mut self,
        field: ProfileTextField,
        text: String,
        cx: &mut Context<Self>,
    ) {
        if self.loading_profiles
            || self.profile_operation_running
            || self.profile_draft.as_ref().is_some_and(|draft| {
                matches!(
                    draft.status(),
                    DraftStatus::Saving
                        | DraftStatus::OutcomeUnknown
                        | DraftStatus::ExternalConflict
                )
            })
        {
            return;
        }
        let Some(draft) = self.profile_draft.as_mut() else {
            return;
        };
        let mut value = draft.value().clone();
        let (key, parse_error) = match field {
            ProfileTextField::Name => {
                value.name = text;
                ("name", None)
            }
            ProfileTextField::Shell => {
                value.shell = text;
                ("shell", None)
            }
            ProfileTextField::WorkingDirectory => {
                value.cwd = (!text.trim().is_empty()).then_some(text);
                ("working_directory", None)
            }
            ProfileTextField::Arguments => {
                value.args = if text.is_empty() {
                    Vec::new()
                } else {
                    text.split('\n').map(str::to_owned).collect()
                };
                ("arguments", None)
            }
            ProfileTextField::Environment => match parse_environment(&text) {
                Ok(environment) => {
                    value.env = environment;
                    ("environment", None)
                }
                Err(message) => ("environment", Some(message)),
            },
        };
        if let Some(message) = parse_error {
            self.profile_input_errors.insert(key, message);
        } else {
            self.profile_input_errors.remove(key);
            let _ = draft.replace_value(value);
        }
        cx.notify();
    }

    /// New templates are always unrelated to host groups; groups belong only to already-saved hosts.
    /// @author kongweiguang
    pub(super) fn create_profile_in_group(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.section = PreferencesSection::Profiles;
        let next_order = self
            .profile_rows
            .iter()
            .map(|row| row.profile.sort_order)
            .max()
            .map_or(0, |sort_order| sort_order.saturating_add(1));
        self.selected_profile_id = None;
        self.reset_profile_form(
            ProfileDraft {
                id: Some(uuid::Uuid::new_v4().to_string()),
                name: String::new(),
                shell: String::new(),
                args: Vec::new(),
                cwd: None,
                env: BTreeMap::new(),
                sidebar_group_id: None,
                sort_order: next_order,
            },
            None,
            false,
            window,
            cx,
        );
        self.status = Some(
            crate::locale::text(
                "填写名称和 shell 后保存新 Profile。",
                "Enter a name and shell, then save the profile.",
            )
            .to_string(),
        );
        cx.notify();
    }

    /// Freeze the pending target before switching; the focus trap and draft confirmation open in the same generation, avoiding the keyboard landing on the covered form.
    ///
    /// @author kongweiguang
    pub(in crate::features::preferences) fn request_profile_selection(
        &mut self,
        selection: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.has_leave_confirmation() {
            return;
        }
        if self
            .profile_draft
            .as_ref()
            .is_some_and(|draft| draft.status() == DraftStatus::OutcomeUnknown)
        {
            self.status = Some(
                crate::locale::text(
                    "Profile 写入结果未知，请先重新读取列表确认。",
                    "The profile write result is unknown. Reload the list and verify it first.",
                )
                .to_string(),
            );
            cx.notify();
            return;
        }
        if self
            .profile_draft
            .as_ref()
            .is_some_and(ConfigDraft::is_dirty)
        {
            self.pending_profile_selection = Some(selection);
            self.profile_switch_confirmation = true;
            self.schedule_leave_confirmation_focus(LeaveConfirmation::ProfileSwitch, cx);
            cx.notify();
            return;
        }
        self.apply_profile_selection(selection, window, cx);
    }

    /// Reuse the already-loaded revision when switching; the new action never performs any configuration file reads or writes.
    fn apply_profile_selection(
        &mut self,
        selection: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.profile_switch_confirmation = false;
        self.pending_profile_selection = None;
        match selection {
            Some(id) => {
                if let Some(row) = self
                    .profile_rows
                    .iter()
                    .find(|row| row.profile.id == id)
                    .cloned()
                {
                    self.install_profile(row, window, cx);
                }
            }
            None => self.create_profile_in_group(window, cx),
        }
        cx.notify();
    }

    /// First verify the fixed target still exists and the draft may be abandoned, avoiding a watcher receipt discarding user input through an invalid switch.
    ///
    /// @author kongweiguang
    pub(in crate::features::preferences) fn confirm_profile_discard(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.profile_switch_confirmation {
            return;
        }
        let selection = self.pending_profile_selection.take();
        self.profile_switch_confirmation = false;
        self.restore_leave_confirmation_focus(LeaveConfirmation::ProfileSwitch, cx);
        let Some(selection) = selection else {
            self.status = Some(
                crate::locale::text(
                    "切换目标已失效，Profile 草稿已保留。",
                    "The target is no longer available. The profile draft was preserved.",
                )
                .to_string(),
            );
            cx.notify();
            return;
        };
        if selection
            .as_ref()
            .is_some_and(|id| !self.profile_rows.iter().any(|row| row.profile.id == *id))
        {
            self.status = Some(
                crate::locale::text(
                    "切换目标已不存在，Profile 草稿已保留。",
                    "The target profile no longer exists. The profile draft was preserved.",
                )
                .to_string(),
            );
            cx.notify();
            return;
        }
        if let Some(draft) = self.profile_draft.as_mut()
            && let Err(error) = draft.discard_changes()
        {
            self.status = Some(
                match error {
                    DraftTransitionError::ReadBackRequired => crate::locale::text(
                        "Profile 写入结果未知，请先重新读取并核对。",
                        "The profile write result is unknown. Read it back and verify it first.",
                    ),
                    _ => crate::locale::text(
                        "Profile 正在保存，请等待结果后再切换。",
                        "The profile is being saved. Wait for the result before switching.",
                    ),
                }
                .to_string(),
            );
            cx.notify();
            return;
        }
        self.apply_profile_selection(selection, window, cx);
    }

    /// Cancelling a switch only revokes the original pending target and returns focus, keeping the profile draft and revision.
    ///
    /// @author kongweiguang
    pub(in crate::features::preferences) fn cancel_profile_switch(
        &mut self,
        cx: &mut Context<Self>,
    ) {
        if !self.profile_switch_confirmation {
            return;
        }
        self.profile_switch_confirmation = false;
        self.pending_profile_selection = None;
        self.restore_leave_confirmation_focus(LeaveConfirmation::ProfileSwitch, cx);
        cx.notify();
    }

    /// Only commit the confirmed version chain; when the scan outcome is unknown, a new profile write must not start from the old list.
    ///
    /// @author kongweiguang
    pub(in crate::features::preferences) fn save_profile(&mut self, cx: &mut Context<Self>) {
        if self.profile_operation_running || self.profile_scan.requires_readback {
            return;
        }
        if self.recovery.mode == ConfigurationMode::ReadOnlyRecovery {
            self.status = Some(
                crate::locale::text(
                    "配置处于只读恢复模式，暂不能保存 Profile。",
                    "Configuration is in read-only recovery mode and profiles cannot be saved yet.",
                )
                .to_string(),
            );
            cx.notify();
            return;
        }
        if !self.profile_input_errors.is_empty() {
            self.status = Some(
                crate::locale::text(
                    "请先修正环境变量格式。",
                    "Fix the environment variable format first.",
                )
                .to_string(),
            );
            cx.notify();
            return;
        }
        let Some(draft) = self.profile_draft.as_mut() else {
            return;
        };
        self.profile_issues = validate_profile(draft.value());
        if !self.profile_issues.is_empty() {
            self.status = Some(
                crate::locale::text(
                    "Profile 校验未通过，请检查提示项。",
                    "Profile validation failed. Review the messages below.",
                )
                .to_string(),
            );
            cx.notify();
            return;
        }
        if let Err(error) = draft.begin_save() {
            self.status = Some(match error {
                DraftTransitionError::NoChanges => crate::locale::text(
                    "Profile 没有待保存的修改。",
                    "There are no profile changes to save.",
                )
                .to_string(),
                DraftTransitionError::ReloadRequired => crate::locale::text(
                    "Profile 已被外部修改，请先重载。",
                    "The profile changed externally. Reload it before saving.",
                )
                .to_string(),
                DraftTransitionError::ReadBackRequired => crate::locale::text(
                    "Profile 写入结果未知，请先重新读取并核对。",
                    "The profile write result is unknown. Read it back and verify it first.",
                )
                .to_string(),
                _ => crate::locale::text(
                    "Profile 正在保存，请稍候。",
                    "The profile is being saved. Please wait.",
                )
                .to_string(),
            });
            cx.notify();
            return;
        }
        let profile = draft.value().clone();
        let revision = draft.revision().clone();
        let service = self.profiles.clone();
        let executor = self.executor.clone();
        cx.spawn(async move |this, cx| {
            let result = executor
                .run(move |_| async move { service.save_profile(profile, revision).await })
                .await;
            let _ = this.update_in(cx, |panel, window, cx| {
                panel.finish_profile_save(result, window, cx)
            });
        })
        .detach();
        self.status = Some(crate::locale::text("正在保存 Profile…", "Saving profile…").to_string());
        cx.notify();
    }

    /// After the save confirmation snapshot, refresh the list revision so subsequent default switches use the complete latest CAS set.
    fn finish_profile_save(
        &mut self,
        result: Result<VersionedProfile, AppError>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match result {
            Ok(saved) => {
                cx.emit(PreferencesEvent::ProfilesChanged);
                let id = saved.profile.id.clone();
                if let Some(draft) = self.profile_draft.as_mut() {
                    let value = profile_to_draft(saved.profile.clone());
                    let _ = draft.save_succeeded(DraftSnapshot {
                        value,
                        revision: Some(saved.revision.clone()),
                    });
                }
                self.selected_profile_id = Some(id);
                self.profile_input_errors.clear();
                self.profile_issues.clear();
                self.status =
                    Some(crate::locale::text("Profile 已保存。", "Profile saved.").to_string());
                self.load_profiles_again(cx);
            }
            Err(error) => {
                if let Some(draft) = self.profile_draft.as_mut() {
                    if error.public_code() == PublicErrorCode::Conflict {
                        let _ = draft.save_conflicted();
                    } else if error.public_code() == PublicErrorCode::OutcomeUnknown {
                        let _ = draft.save_outcome_unknown();
                        self.profile_unknown_readback = None;
                    } else {
                        let _ = draft.save_failed();
                    }
                }
                self.status = Some(super::localized_error(&error));
            }
        }
        let _ = window;
        cx.notify();
    }

    /// Explicit re-read is used to verify conflicts or unknown writes; a separate confirmation focus is established when a draft exists.
    ///
    /// @author kongweiguang
    pub(in crate::features::preferences) fn reload_profiles(&mut self, cx: &mut Context<Self>) {
        if self.has_leave_confirmation()
            || self.loading_profiles
            || self.profile_operation_running
            || self
                .profile_draft
                .as_ref()
                .is_some_and(|draft| draft.status() == DraftStatus::Saving)
        {
            return;
        }
        if self
            .profile_draft
            .as_ref()
            .is_some_and(|draft| draft.status() == DraftStatus::OutcomeUnknown)
        {
            self.load_profiles_again(cx);
            return;
        }
        if self.profile_draft.as_ref().is_some_and(|draft| {
            draft.is_dirty() || draft.status() == DraftStatus::ExternalConflict
        }) {
            self.profile_reload_confirmation = true;
            self.schedule_leave_confirmation_focus(LeaveConfirmation::ProfileReload, cx);
            cx.notify();
            return;
        }
        self.load_profiles_again(cx);
    }

    /// Refresh the external version only after abandoning the local draft, releasing this confirmation's focus ownership.
    ///
    /// @author kongweiguang
    pub(in crate::features::preferences) fn confirm_profile_reload(
        &mut self,
        cx: &mut Context<Self>,
    ) {
        if !self.profile_reload_confirmation {
            return;
        }
        self.profile_reload_confirmation = false;
        self.restore_leave_confirmation_focus(LeaveConfirmation::ProfileReload, cx);
        if let Some(draft) = self.profile_draft.as_mut() {
            let _ = draft.discard_changes();
        }
        self.load_profiles_again(cx);
    }

    /// Only accept explicitly read-back versions; unknown writes are not described as successful because of it.
    ///
    /// @author kongweiguang
    pub(in crate::features::preferences) fn use_profile_unknown_readback(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(Some(current)) = self.profile_unknown_readback.take() else {
            return;
        };
        self.install_profile(current, window, cx);
        cx.emit(PreferencesEvent::ProfilesChanged);
        self.profile_list_error = None;
        self.status = Some(
            crate::locale::text("已采用当前 Profile。", "Current profile adopted.").to_string(),
        );
        cx.notify();
    }

    /// Explicitly keep the draft and re-compare against the read-back revision; when the target is missing, recreate it with the same ID without auto-committing.
    ///
    /// @author kongweiguang
    pub(in crate::features::preferences) fn keep_profile_unknown_draft(
        &mut self,
        cx: &mut Context<Self>,
    ) {
        let Some(readback) = self.profile_unknown_readback.take() else {
            return;
        };
        let Some(draft) = self.profile_draft.as_mut() else {
            return;
        };
        let value = draft.value().clone();
        let (baseline, revision, is_default) = match readback {
            Some(current) => (
                profile_to_draft(current.profile.clone()),
                Some(current.revision),
                current.profile.is_default,
            ),
            None => (
                ProfileDraft {
                    id: value.id.clone(),
                    name: String::new(),
                    shell: String::new(),
                    args: Vec::new(),
                    cwd: None,
                    env: BTreeMap::new(),
                    sidebar_group_id: value.sidebar_group_id.clone(),
                    sort_order: value.sort_order,
                },
                None,
                false,
            ),
        };
        if draft
            .reload(DraftSnapshot {
                value: baseline,
                revision,
            })
            .is_err()
            || draft.replace_value(value.clone()).is_err()
        {
            self.status = Some(
                crate::locale::text(
                    "无法恢复 Profile 草稿，请重新读取。",
                    "Could not restore the profile draft. Reload it again.",
                )
                .to_string(),
            );
            cx.notify();
            return;
        }
        self.selected_profile_id = value.id;
        self.selected_profile_is_default = is_default;
        self.profile_list_error = None;
        self.status = Some(
            crate::locale::text(
                "草稿已保留；核对后可再次保存。",
                "Draft retained. Review it before saving again.",
            )
            .to_string(),
        );
        cx.notify();
    }

    /// Cancelling a reload keeps the draft and external-conflict state, and only restores focus still owned by this confirmation.
    ///
    /// @author kongweiguang
    pub(in crate::features::preferences) fn cancel_profile_reload(
        &mut self,
        cx: &mut Context<Self>,
    ) {
        if !self.profile_reload_confirmation {
            return;
        }
        self.profile_reload_confirmation = false;
        self.restore_leave_confirmation_focus(LeaveConfirmation::ProfileReload, cx);
        cx.notify();
    }

    /// Change receipts share the full list refresh managed by the task tracker, updating the revision for subsequent operations.
    pub(super) fn load_profiles_again(&mut self, cx: &mut Context<Self>) {
        self.loading_profiles = true;
        self.profiles_load_started = true;
        self.spawn_profile_load(cx);
        cx.notify();
    }

    /// Freeze the target and revision before deletion, preventing other profiles from being deleted by mistake when the selection changes during config watching.
    ///
    /// @author kongweiguang
    pub(in crate::features::preferences) fn request_delete_profile(
        &mut self,
        cx: &mut Context<Self>,
    ) {
        if self.has_leave_confirmation()
            || self.loading_profiles
            || self.profile_operation_running
            || self.profile_scan.requires_readback
            || self.recovery.mode == ConfigurationMode::ReadOnlyRecovery
        {
            return;
        }
        let (Some(id), Some(draft)) = (
            self.selected_profile_id.clone(),
            self.profile_draft.as_ref(),
        ) else {
            return;
        };
        let Some(revision) = draft.revision().clone() else {
            return;
        };
        if draft.is_dirty()
            || matches!(
                draft.status(),
                DraftStatus::Saving | DraftStatus::OutcomeUnknown
            )
        {
            return;
        }
        self.pending_profile_delete = Some(PendingProfileDelete {
            id,
            revision,
            name: draft.value().name.clone(),
        });
        self.profile_delete_confirmation = true;
        self.schedule_leave_confirmation_focus(LeaveConfirmation::ProfileDelete, cx);
        cx.notify();
    }

    /// Cancelling deletion keeps the original draft and only restores the original control when the current confirmation still holds focus.
    ///
    /// @author kongweiguang
    pub(in crate::features::preferences) fn cancel_delete_profile(
        &mut self,
        cx: &mut Context<Self>,
    ) {
        if !self.profile_delete_confirmation {
            return;
        }
        self.profile_delete_confirmation = false;
        self.pending_profile_delete = None;
        self.restore_leave_confirmation_focus(LeaveConfirmation::ProfileDelete, cx);
        cx.notify();
    }

    /// Delete only while the target and revision still match what the user confirmed; on change, keep the data and require re-confirmation.
    ///
    /// @author kongweiguang
    pub(in crate::features::preferences) fn confirm_delete_profile(
        &mut self,
        cx: &mut Context<Self>,
    ) {
        if !self.profile_delete_confirmation {
            return;
        }
        self.profile_delete_confirmation = false;
        let pending = self.pending_profile_delete.take();
        self.restore_leave_confirmation_focus(LeaveConfirmation::ProfileDelete, cx);
        let still_matches = pending.as_ref().is_some_and(|pending| {
            self.selected_profile_id.as_deref() == Some(pending.id.as_str())
                && self.profile_draft.as_ref().is_some_and(|draft| {
                    draft.revision().as_ref() == Some(&pending.revision) && !draft.is_dirty()
                })
        });
        if !still_matches {
            self.status = Some(
                crate::locale::text(
                    "Profile 已变化，请核对后重新删除。",
                    "The profile changed. Review it before deleting again.",
                )
                .to_string(),
            );
            cx.notify();
            return;
        }
        self.delete_profile(cx);
    }

    /// Deletion uses the original revision and waits for scan unknown-write verification before operating on the directory.
    fn delete_profile(&mut self, cx: &mut Context<Self>) {
        if self.profile_operation_running || self.profile_scan.requires_readback {
            return;
        }
        let (Some(id), Some(draft), Some(revision)) = (
            self.selected_profile_id.clone(),
            self.profile_draft.as_ref(),
            self.profile_draft
                .as_ref()
                .and_then(|draft| draft.revision().clone()),
        ) else {
            return;
        };
        if draft.is_dirty() || draft.status() == DraftStatus::Saving {
            self.status = Some(
                crate::locale::text(
                    "请先保存或放弃 Profile 修改，再删除。",
                    "Save or discard the profile changes before deleting it.",
                )
                .to_string(),
            );
            cx.notify();
            return;
        }
        if self.recovery.mode == ConfigurationMode::ReadOnlyRecovery {
            self.status = Some(crate::locale::text(
                "配置处于只读恢复模式，暂不能删除 Profile。",
                "Configuration is in read-only recovery mode and profiles cannot be deleted yet.",
            ).to_string());
            cx.notify();
            return;
        }
        let service = self.profiles.clone();
        let executor = self.executor.clone();
        self.profile_operation_running = true;
        cx.spawn(async move |this, cx| {
            let result = executor
                .run(move |_| async move { service.delete_profile(&id, revision).await })
                .await;
            let _ = this.update_in(cx, |panel, _window, cx| {
                panel.profile_operation_running = false;
                match result {
                    Ok(true) => {
                        cx.emit(PreferencesEvent::ProfilesChanged);
                        panel.selected_profile_id = None;
                        panel.profile_draft = None;
                        panel.status = Some(crate::locale::text("Profile 已删除。", "Profile deleted.").to_string());
                        panel.load_profiles_again(cx);
                    }
                    Ok(false) => {
                        panel.status = Some(crate::locale::text(
                            "Profile 已不存在，正在读取最新列表。",
                            "The profile no longer exists. Reloading the list.",
                        ).to_string());
                        panel.load_profiles_again(cx);
                    }
                    Err(error) => {
                        if error.public_code() == PublicErrorCode::OutcomeUnknown {
                            panel.profile_delete_outcome_unknown = true;
                            if let Some(draft) = panel.profile_draft.as_mut() {
                                draft.mark_outcome_unknown();
                            }
                            panel.status = Some(crate::locale::text(
                                "删除结果未知；请重新读取 Profile 列表核对后再继续。",
                                "The delete result is unknown. Reload the profile list and verify it before continuing.",
                            ).to_string());
                        } else {
                            panel.status = Some(super::localized_error(&error));
                        }
                        if error.public_code() == PublicErrorCode::Conflict {
                            panel.load_profiles_again(cx);
                        }
                    }
                }
                cx.notify();
            });
        })
        .detach();
        self.status =
            Some(crate::locale::text("正在删除 Profile…", "Deleting profile…").to_string());
        cx.notify();
    }

    /// Switching the default requires the complete revision set; when the scan write outcome is unknown the directory must be verified first.
    pub(in crate::features::preferences) fn set_default_profile(&mut self, cx: &mut Context<Self>) {
        if self.profile_operation_running
            || self.profile_scan.requires_readback
            || self.profile_list_error.is_some()
            || self.loading_profiles
            || self.profile_draft.as_ref().is_some_and(|draft| {
                matches!(
                    draft.status(),
                    DraftStatus::Saving | DraftStatus::OutcomeUnknown
                )
            })
        {
            return;
        }
        let Some(id) = self.selected_profile_id.clone() else {
            return;
        };
        if self.selected_profile_is_default
            || self.recovery.mode == ConfigurationMode::ReadOnlyRecovery
        {
            return;
        }
        if self
            .profile_draft
            .as_ref()
            .is_some_and(ConfigDraft::is_dirty)
        {
            self.status = Some(
                crate::locale::text(
                    "请先保存或放弃 Profile 修改，再切换默认项。",
                    "Save or discard the profile changes before changing the default.",
                )
                .to_string(),
            );
            cx.notify();
            return;
        }
        let expected = self
            .profile_rows
            .iter()
            .map(|row| ProfileRevision {
                profile_id: row.profile.id.clone(),
                revision: row.revision.clone(),
            })
            .collect::<Vec<_>>();
        let service = self.profiles.clone();
        let executor = self.executor.clone();
        self.profile_operation_running = true;
        cx.spawn(async move |this, cx| {
            let result = executor
                .run(move |_| async move { service.set_default_profile(&id, expected).await })
                .await;
            let _ = this.update_in(cx, |panel, _window, cx| {
                panel.profile_operation_running = false;
                match result {
                    Ok(saved) => {
                        cx.emit(PreferencesEvent::ProfilesChanged);
                        panel.selected_profile_id = Some(saved.profile.id);
                        panel.status = Some(crate::locale::text("默认 Profile 已更新。", "Default profile updated.").to_string());
                        panel.load_profiles_again(cx);
                    }
                    Err(error) => {
                        if error.public_code() == PublicErrorCode::OutcomeUnknown {
                            panel.profile_default_outcome_unknown = true;
                            if let Some(draft) = panel.profile_draft.as_mut() {
                                draft.mark_outcome_unknown();
                            }
                            panel.status = Some(crate::locale::text(
                                "默认 Profile 更新结果未知；请重新读取列表核对后再继续。",
                                "The default profile update result is unknown. Reload the list and verify it before continuing.",
                            ).to_string());
                        } else {
                            panel.status = Some(super::localized_error(&error));
                        }
                        if error.public_code() == PublicErrorCode::Conflict {
                            panel.load_profiles_again(cx);
                        }
                    }
                }
                cx.notify();
            });
        })
        .detach();
        self.status = Some(
            crate::locale::text("正在更新默认 Profile…", "Updating the default profile…")
                .to_string(),
        );
        cx.notify();
    }
}
