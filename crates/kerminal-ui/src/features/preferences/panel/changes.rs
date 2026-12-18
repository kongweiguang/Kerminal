//! 配置 watcher 与偏好草稿的并发边界。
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

/// watcher 快照的窄决策结果；只有明确安全的分支才能替换现有草稿。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum SettingsRevisionAction {
    Install,
    Preserve,
    SelfWriteEcho,
    ExternalConflict,
    ReadOnlyChanged,
}

/// 只对结果未知或 CAS 冲突重试只读快照读取，不让回读失败变成重复写入授权。
///
/// @author kongweiguang
pub(super) fn needs_settings_recovery_readback(status: DraftStatus) -> bool {
    matches!(
        status,
        DraftStatus::OutcomeUnknown | DraftStatus::ExternalConflict
    )
}

impl PreferencesPanel {
    /// 将 watcher 快照归类为保留、安装或冲突，避免后台读回替换受保护草稿。
    /// 暴露给同一面板状态机测试，避免回归重复实现 revision 分类条件。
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

    /// 每个面板建立独立配置订阅；干净表单按 typed 用例重载，dirty 草稿保留并锁住 CAS。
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

    /// watcher 使用独立代次读取 revision，但不锁住表单或提前判定外部冲突。
    ///
    /// @author kongweiguang
    pub(super) fn begin_settings_revision_check(&mut self) -> u64 {
        self.settings_load_generation = self.settings_load_generation.wrapping_add(1).max(1);
        self.settings_load_generation
    }

    /// 保存期间错过的 watcher 事件在回执后 typed 读回；冲突先合并，未知结果先核实。
    /// 最新读取单独投影忙态，较新的 watcher 仍可递增代次，不因界面防重丢掉外部变化。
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

    /// 重新打开或显式核对时重试 unknown/conflict 的只读回读；阻止重复请求，绝不重放原写入。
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

    /// 供桌面多窗口广播调用：当其它窗口提交了设置变更时刷新本窗口快照与 revision，
    /// 复用既有三方合并门禁，不覆写本窗口正在编辑的脏草稿或在途保存。
    /// 允许在已有只读回读在途时继续推进代次，避免连续提交中的较晚变更被防重吞掉。
    ///
    /// @author kongweiguang
    pub(crate) fn sync_from_peer_window(&mut self, cx: &mut Context<Self>) {
        if !self.loading_settings {
            self.spawn_settings_revision_check(cx);
        }
    }

    /// 外部快照按 baseline/local/remote 三方合并；MCP 独立提交也核对同 revision 回读，
    /// 普通设置的未知写入只在回读等于提交快照时确认，
    /// 同 revision 的成功写入回声则续存保存期间已排队的后续编辑；只有最新回执释放读回忙态。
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

        // 来源意图在恢复读回期间保持不变；只有代次与地址仍匹配时才允许确认或失败，
        // 避免迟到的恢复结果取消用户刚发起的新来源请求。只有从冲突/未知状态开始的
        // 核对才拥有来源恢复职责，普通 watcher 回读不能取消在途来源保存。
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
                // 在动作分支可能移动 versioned 之前保留一份权威快照，用于确认来源。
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
                // 冲突合并成功且需要续写时保留来源意图，由续写回执继续确认；
                // 其余情况用本次权威回读确认或显式结束来源意图，避免永久 saving。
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
                // 冲突/未知恢复读回失败时来源无法确认，必须显式结束意图并显示原因；
                // 只读模式下也不能让来源永久停在保存中。普通 watcher 失败不取消
                // 正在进行的来源回读，避免无关读错中断来源代次。
                if source_recovery || self.recovery.mode == ConfigurationMode::ReadOnlyRecovery {
                    self.fail_catalog_source_recovery(source_intent, cx);
                }
            }
        }
        if resave_settings_after_readback && !self.save_settings(cx) {
            // 冲突合并续写可能因 UI 校验（如外部写入的快捷键冲突）无法启动；
            // 没有后续回执，必须在这里收口来源意图，不能让它永久停在保存中。
            self.finish_unstarted_catalog_source_save(cx);
        }
        self.flush_pending_workbench_layout(cx);
        cx.notify();
    }

    /// 未知结果读回必须匹配提交快照；确认基线后才提交主题缓存和保存期间产生的较新编辑。
    ///
    /// @author kongweiguang
    fn finish_unknown_settings_readback(
        &mut self,
        mut versioned: VersionedSettings,
        window: &mut gpui_kit::Window,
        cx: &mut Context<Self>,
    ) {
        // 未知恢复同样持有来源意图：成功确认后切源，任何无法确认的分支都必须
        // 显式结束意图并保留可见错误，不能让来源弹层永久停在保存中。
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
        // 回读与提交快照一致，来源 URL 已确认落盘；即使 follow-up 已进入保存中，
        // 也应切换运行源，而不是等待与来源无关的后续回执。
        self.confirm_catalog_source_recovery(source_intent, source_readback, true, cx);
        self.flush_pending_workbench_layout(cx);
    }

    /// 用权威回读确认来源意图；仅在草稿已可确认且非只读恢复时切换。
    ///
    /// 来源代次与地址必须仍与恢复开始时一致，迟到的旧回读不能覆盖新请求；
    /// 冲突合并失败、未知未确认或只读恢复时保留可见错误并结束意图，避免永久
    /// saving。普通 watcher 回读遇到在途保存时不动来源，交给保存回执处理。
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

    /// 恢复读回无法确认来源时显式结束意图；消息优先复用已投影的恢复错误。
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

    /// 合并或未知结果回读时同步可用快照，但保留当前未解析数字字段的原始文本。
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

    /// watcher 查询不禁用表单；显式重载期间延后读取，避免旧回执取代用户的恢复动作。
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

    /// 被显式读取覆盖的监听通知在该读取结束后再次核对，不假设第一次快照已经包含后发修改。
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

    /// 回执到达时重新比较当前选中项 revision；相同版本只更新列表，避免覆盖输入或误报自身回声。
    /// 写入中与未知回执的草稿始终由原事务收尾，外部修改只对真正变化的 dirty Profile 标记冲突。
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

/// 同 revision 回读只在先前保存已成功、草稿回到 Ready 且仍有改动时自动续写。
/// Failed、ExternalConflict 和 OutcomeUnknown 继续服从各自的显式恢复门禁。
///
/// @author kongweiguang
pub(super) fn should_resave_ready_self_write_echo(status: DraftStatus, dirty: bool) -> bool {
    status == DraftStatus::Ready && dirty
}

/// 以序列化对象字段三方合并设置；serde 的结构校验失败时不推进 revision。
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

/// 未知回执只有在完整 typed 快照与提交值一致时才可确认，避免部分相等误判为成功。
fn unknown_settings_readback_matches(
    submitted: &SettingsSnapshot,
    readback: &SettingsSnapshot,
) -> bool {
    submitted == readback
}

/// 未改字段取远端、单边修改取修改方、双边对象递归合并，数组或叶子冲突保留本地值。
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

/// 合并对象键的增删与递归值，冲突时保留 local 包含的用户选择。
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

/// 对单个可选对象成员执行三方选择，删除与并发修改冲突时仍保留本地操作。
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

/// 将配置根相对路径归一化后只匹配 settings.toml，避免把扩展文件误当主设置。
fn paths_change_settings(paths: &[String]) -> bool {
    paths
        .iter()
        .any(|path| normalize_relative_path(path) == "settings.toml")
}

/// Profile watcher 覆盖受控 profile 文件及事务恢复目录，不触碰 hosts 或其它配置草稿。
fn paths_change_profiles(paths: &[String]) -> bool {
    paths.iter().any(|path| {
        let path = normalize_relative_path(path);
        path.starts_with("profiles/") || path.starts_with("profile-transactions/")
    })
}

/// 把 watcher 的平台分隔符归一化为配置契约中的斜杠路径。
fn normalize_relative_path(path: &str) -> String {
    path.trim_start_matches("./").replace('\\', "/")
}

/// 面板实体销毁时停止接收，使 watcher 不会因 detached future 延长订阅生命周期。
impl Drop for PreferencesPanel {
    fn drop(&mut self) {
        self.configuration_change_cancellation.cancel();
    }
}

#[cfg(test)]
#[path = "../../../../tests/unit/preferences_revision.rs"]
mod revision_tests;
