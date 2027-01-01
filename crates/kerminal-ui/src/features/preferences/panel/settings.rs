//! Configure functions such as draft editing, validation, saving, and handling topic events.
//!
//! @author kongweiguang

use std::time::Duration;

use super::forms::set_input;
use super::{
    PreferencesEvent, PreferencesPanel, SettingsTextField, ShortcutBindingField,
    ShortcutBindingUpdate, keyboard_platform,
};
use crate::features::preferences::{
    ConfigDraft, DraftSnapshot, DraftStatus, DraftTransitionError, validate_settings, validation,
};
use gpui_kit::{Context, PathPromptOptions, Window};
use kerminal_application::{
    AppError, PublicErrorCode,
    preferences::{SettingsSnapshot, ToolRailSettings, VersionedSettings},
};
use kerminal_domain::preferences::ConfigurationMode;

impl PreferencesPanel {
    /// When the browse operation is successful, the background setting will be enabled and the path will be written. If the cancel operation is performed, the value will not be changed, and the configuration submission will still be handled by the application.
    pub(in crate::features::preferences) fn choose_background_image(
        &mut self,
        cx: &mut Context<Self>,
    ) {
        if self.settings_controls_locked() {
            return;
        }
        let selected_paths = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: Some(crate::locale::text(
                "选择背景图片",
                "Choose a background image",
            )),
        });
        cx.spawn(async move |this, cx| {
            let selection = selected_paths.await;
            let _ = this.update_in(cx, |panel, window, cx| match selection {
                Ok(Ok(Some(paths))) => {
                    let Some(path) = paths.into_iter().next() else {
                        return;
                    };
                    let Some(path) = path.to_str().map(str::to_owned) else {
                        panel.status = Some(crate::locale::text(
                            "所选路径无法保存为当前配置支持的文本路径。",
                            "The selected path cannot be represented by this configuration format.",
                        ).to_string());
                        panel.status_is_error = true;
                        cx.notify();
                        return;
                    };
                    panel.status_is_error = false;
                    set_input(
                        &panel.settings_inputs.background_path,
                        path.clone(),
                        window,
                        cx,
                    );
                    panel.edit_settings(
                        |settings| {
                            settings.background_image_path = path;
                            settings.background_enabled = true;
                        },
                        cx,
                    );
                }
                Ok(Ok(None)) => {}
                Ok(Err(_)) => {
                    panel.status = Some(crate::locale::text(
                        "系统文件选择器暂不可用，请检查桌面文件选择服务。",
                        "The system file picker is unavailable. Check the desktop file picker service.",
                    ).to_string());
                    panel.status_is_error = true;
                    cx.notify();
                }
                Err(_) => {
                    panel.status = Some(crate::locale::text(
                        "图片选择器未返回结果，请重试。",
                        "The image picker returned no result. Try again.",
                    ).to_string());
                    panel.status_is_error = true;
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// When the input is valid, a preview is performed before debouncing the save operation. Errors in intermediate states are retained separately and will not be submitted as old values.
    pub(in crate::features::preferences) fn update_settings_text(
        &mut self,
        field: SettingsTextField,
        text: String,
        cx: &mut Context<Self>,
    ) {
        if self.settings_controls_locked() {
            return;
        }
        let Some(mut value) = self.settings.as_ref().map(|draft| draft.value().clone()) else {
            return;
        };
        let (key, parse_error) = match field {
            SettingsTextField::FontFamily => {
                value.terminal.font_family = text;
                ("font_family", None)
            }
            SettingsTextField::FontFallbacks => {
                let families: Vec<String> = if text.trim().is_empty() {
                    Vec::new()
                } else {
                    text.split(',').map(|name| name.trim().to_owned()).collect()
                };
                if families.len() > 8
                    || families.iter().any(|name| {
                        name.is_empty()
                            || name.chars().count() > 128
                            || name.chars().any(char::is_control)
                    })
                {
                    (
                        "font_fallbacks",
                        Some(
                            crate::locale::text(
                                "备用字体最多 8 项，每项须为 1–128 个字符。",
                                "Use up to 8 fallback fonts, each 1–128 characters.",
                            )
                            .to_string(),
                        ),
                    )
                } else {
                    value.terminal.font_fallbacks = families;
                    ("font_fallbacks", None)
                }
            }
            SettingsTextField::MinimumContrast => match text.trim().parse::<f32>() {
                Ok(contrast) if contrast.is_finite() && (1.0..=21.0).contains(&contrast) => {
                    value.terminal.minimum_contrast = contrast;
                    ("minimum_contrast", None)
                }
                _ => (
                    "minimum_contrast",
                    Some(
                        crate::locale::text(
                            "最小对比度需要在 1.0 到 21.0 之间。",
                            "Minimum contrast must be between 1.0 and 21.0.",
                        )
                        .to_string(),
                    ),
                ),
            },
            SettingsTextField::BackgroundCommandNotifySeconds => match text.trim().parse::<u32>() {
                Ok(seconds) if seconds <= 3600 => {
                    value.terminal.background_command_notify_seconds = seconds;
                    ("background_command_notify_seconds", None)
                }
                _ => (
                    "background_command_notify_seconds",
                    Some(
                        crate::locale::text(
                            "通知阈值需要在 0 到 3600 秒之间。",
                            "Notification threshold must be between 0 and 3,600 seconds.",
                        )
                        .to_string(),
                    ),
                ),
            },
            SettingsTextField::FontSize => parse_update(&text, "font_size", |parsed| {
                value.terminal.font_size = parsed
            }),
            SettingsTextField::LineHeight => parse_update(&text, "line_height", |parsed| {
                value.terminal.line_height = parsed
            }),
            SettingsTextField::Scrollback => parse_update(&text, "scrollback", |parsed| {
                value.terminal.scrollback = parsed
            }),
            SettingsTextField::BackgroundPath => {
                value.background_image_path = text;
                ("background_path", None)
            }
            SettingsTextField::BackgroundOpacity => {
                parse_update(&text, "background_opacity", |parsed| {
                    value.background_opacity = parsed
                })
            }
            SettingsTextField::WindowOpacity => parse_update(&text, "window_opacity", |parsed| {
                value.window_opacity = parsed
            }),
            SettingsTextField::SftpGlobalTransfers => {
                parse_update(&text, "sftp_global_transfers", |parsed| {
                    value.sftp.global_transfers = parsed
                })
            }
            SettingsTextField::SftpHostTransfers => {
                parse_update(&text, "sftp_host_transfers", |parsed| {
                    value.sftp.host_transfers = parsed
                })
            }
            SettingsTextField::SftpPipelineDepth => {
                parse_update(&text, "sftp_pipeline_depth", |parsed| {
                    value.sftp.pipeline_depth = parsed
                })
            }
            SettingsTextField::SftpPacketBytes => parse_scaled_update(
                &text,
                "sftp_packet_bytes",
                1_048_576.,
                32_768,
                262_144,
                |parsed| value.sftp.packet_bytes = parsed,
            ),
            SettingsTextField::SftpIdleTimeout => {
                parse_update(&text, "sftp_idle_timeout", |parsed| {
                    value.sftp.idle_timeout_seconds = parsed
                })
            }
            SettingsTextField::NotificationMinDuration => parse_scaled_update(
                &text,
                "notification_min_duration",
                1_000.,
                1_000,
                120_000,
                |parsed| value.desktop_notifications.min_duration_ms = parsed,
            ),
            SettingsTextField::NotificationThrottle => parse_scaled_update(
                &text,
                "notification_throttle",
                1_000.,
                0,
                600_000,
                |parsed| value.desktop_notifications.throttle_ms = parsed,
            ),
        };
        if let Some(message) = parse_error {
            self.settings_input_errors.insert(key, message);
        } else {
            self.settings_input_errors.remove(key);
            if self.replace_settings_draft_value(value) {
                self.publish_settings_preview(cx);
            }
        }
        self.status = None;
        self.settings_success_status = None;
        self.refresh_settings_issues();
        cx.notify();
    }

    /// Unified modification of typed settings; during saving, the snapshot is frozen and submitted. Any conflicts or unknown results will still be rejected as a draft.
    ///
    /// @author kongweiguang
    pub(in crate::features::preferences) fn edit_settings(
        &mut self,
        edit: impl FnOnce(&mut SettingsSnapshot),
        cx: &mut Context<Self>,
    ) {
        if self.settings_controls_locked() {
            return;
        }
        let Some(mut value) = self.settings.as_ref().map(|draft| draft.value().clone()) else {
            return;
        };
        edit(&mut value);
        if self.replace_settings_draft_value(value) {
            self.status = None;
            self.settings_success_status = None;
            self.refresh_settings_issues();
            self.publish_settings_preview(cx);
            cx.notify();
        }
    }

    /// Query whether the general settings have been loaded and are allowed to be modified. This information can be reused for the “No more notifications” option, which is used to close confirmation pop-ups. This feature also utilizes the same read-only and conflicting gateways.
    ///
    /// @author kongweiguang
    pub(crate) fn can_edit_settings(&self) -> bool {
        self.settings.is_some() && !self.settings_controls_locked()
    }

    /// The "No More Prompts" option for closing the terminal confirmation dialog is updated by a
    /// single preference setter `confirm_close_tab`. It shares the same settings as the settings
    /// page, including instant preview, CAS save, and multi-window synchronization. Single discrete
    /// confirmations trigger immediate saves, preventing delays of up to 400ms due to closing
    /// secondary windows or exiting the application in a short period of time.
    ///
    /// @author kongweiguang
    pub(crate) fn set_confirm_close_tab(&mut self, enabled: bool, cx: &mut Context<Self>) -> bool {
        if self.settings_controls_locked() {
            return false;
        }
        let Some(current) = self
            .settings
            .as_ref()
            .map(|draft| draft.value().terminal.confirm_close_tab)
        else {
            return false;
        };
        if current == enabled {
            return true;
        }
        self.edit_settings(
            |settings| {
                settings.terminal.confirm_close_tab = enabled;
            },
            cx,
        );
        if self.settings_input_errors.is_empty()
            && self.settings.as_ref().is_some_and(|draft| {
                matches!(draft.status(), DraftStatus::Ready | DraftStatus::Failed)
            })
        {
            self.save_settings(cx);
        }
        true
    }

    /// Query whether the toolbar configuration is currently in locked state (read-only mode, loading process, occupied by MCP, or encountering save conflicts/unknown results).
    ///
    /// The page for dragging and setting the workbench shares the same read-only gate with the gate used for other purposes. This ensures that dragging does not occur when the gates are in read-only or conflicting states.
    ///
    /// @author kongweiguang
    pub(crate) fn toolbar_controls_locked(&self) -> bool {
        self.settings_controls_locked()
    }

    /// The icon for dragging onto the workbench shares the same entry with the "Toolbar" category on the settings page. This ensures that the preview functionality for single writers is consistent with the debounce CAS.
    ///
    /// Only when `mutate` returns `true` (indicating that there have been changes in the
    /// configuration), will the system proceed with the draft operation, send out
    /// `SettingsPreview`, and initiate automatic saving. In cases where the data is read-only, or
    /// there are conflicts or unknown writes, the request will be rejected directly.
    ///
    /// @author kongweiguang
    pub(crate) fn edit_toolbar_settings(
        &mut self,
        mutate: impl FnOnce(&mut ToolRailSettings) -> bool,
        cx: &mut Context<Self>,
    ) -> bool {
        if self.settings_controls_locked() {
            return false;
        }
        let Some(mut candidate) = self
            .settings
            .as_ref()
            .map(|draft| draft.value().tool_rail.clone())
        else {
            return false;
        };
        if !mutate(&mut candidate) {
            return false;
        }
        self.edit_settings(
            |settings| {
                settings.tool_rail = candidate;
            },
            cx,
        );
        true
    }

    /// The input can be advanced when saving, but in other states, it still follows the draft revision and read-back gate rules.
    fn replace_settings_draft_value(&mut self, value: SettingsSnapshot) -> bool {
        let Some(draft) = self.settings.as_mut() else {
            return false;
        };
        if draft.status() == DraftStatus::Saving {
            draft.replace_value_during_save(value).is_ok()
        } else {
            draft.replace_value(value).is_ok()
        }
    }

    /// The preview event first updates the global running state. Disk writing is delayed slightly, and consecutive inputs are combined into a single CAS operation.
    fn publish_settings_preview(&mut self, cx: &mut Context<Self>) {
        let Some(settings) = self.settings.as_ref().map(|draft| draft.value().clone()) else {
            return;
        };
        self.set_theme_mode(settings.theme_mode, cx);
        let generation = self.settings_autosave.edited();
        cx.emit(PreferencesEvent::SettingsPreview(settings));
        self.schedule_settings_autosave(generation, cx);
    }

    /// The old timer only waits for 400ms before performing a generation check. It does not hold any input or storage states.
    fn schedule_settings_autosave(&self, generation: u64, cx: &mut Context<Self>) {
        cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(400))
                .await;
            let _ = this.update(cx, |panel, cx| {
                if panel.settings_autosave.is_current(generation) {
                    panel.save_settings(cx);
                }
            });
        })
        .detach();
    }

    /// The process of recording and restoring defaults involves using the same candidate submission. First, compile the code for the target platform, then replace the draft version with the final version.
    ///
    /// Only Linux accepts `Inherit` as a value. Windows and macOS always require an explicit value
    /// to be provided, to avoid confusing an empty string with a value that actually indicates
    /// disallowing write operations.
    ///
    /// @author kongweiguang
    pub(in crate::features::preferences) fn commit_shortcut_binding(
        &mut self,
        action: &str,
        field: ShortcutBindingField,
        update: ShortcutBindingUpdate,
        cx: &mut Context<Self>,
    ) -> Result<(), String> {
        if self.settings_controls_locked() {
            return Err(crate::locale::text(
                "当前设置处于只读状态，暂时不能修改快捷键。",
                "Shortcuts are read-only until the settings are editable again.",
            )
            .to_string());
        }
        let Some(mut candidate) = self.settings.as_ref().map(|draft| draft.value().clone()) else {
            return Err(crate::locale::text(
                "设置尚未载入，请稍后重试。",
                "Settings are not loaded yet. Try again shortly.",
            )
            .to_string());
        };
        let Some(item) = candidate
            .keybindings
            .iter_mut()
            .find(|item| item.action == action)
        else {
            return Err(crate::locale::text(
                "快捷键动作已不存在，请重新载入设置。",
                "The shortcut action no longer exists. Reload the settings.",
            )
            .to_string());
        };
        set_shortcut_binding(item, field, update.clone());
        let effective = validation::binding_for_platform(item, field.editor_platform());
        if let Some(message) =
            shortcut_binding_error(&candidate.keybindings, action, field, &effective)
        {
            return Err(message);
        }
        self.shortcut_field_errors
            .remove(&shortcut_error_key(action, field));
        let committed = update.clone();
        self.edit_settings(
            |settings| {
                if let Some(item) = settings
                    .keybindings
                    .iter_mut()
                    .find(|item| item.action == action)
                {
                    set_shortcut_binding(item, field, update);
                }
            },
            cx,
        );
        if self.settings.as_ref().is_none_or(|draft| {
            !draft.value().keybindings.iter().any(|item| {
                item.action == action && shortcut_binding_matches(item, field, &committed)
            })
        }) {
            return Err(crate::locale::text(
                "快捷键未能写入当前草稿，请重新载入设置后重试。",
                "The shortcut could not be written to the current draft. Reload the settings and try again.",
            )
            .to_string());
        }
        Ok(())
    }

    /// Only the default values of the selected platform will be restored. In Linux, the default binding is cleared and reverted to follow Windows' fallback settings.
    ///
    /// @author kongweiguang
    pub(in crate::features::preferences) fn reset_shortcut(
        &mut self,
        action: &str,
        platform: crate::features::preferences::KeyboardPlatform,
        cx: &mut Context<Self>,
    ) {
        let Some(default) = SettingsSnapshot::default()
            .keybindings
            .into_iter()
            .find(|binding| binding.action == action)
        else {
            return;
        };
        let field = ShortcutBindingField::from_editor_platform(platform);
        let update = match field {
            ShortcutBindingField::Windows => ShortcutBindingUpdate::Set(
                validation::effective_binding(&default.windows_binding, &default.binding),
            ),
            ShortcutBindingField::Mac => ShortcutBindingUpdate::Set(validation::effective_binding(
                &default.mac_binding,
                &default.binding,
            )),
            ShortcutBindingField::Linux => default
                .linux_binding
                .map_or(ShortcutBindingUpdate::Inherit, ShortcutBindingUpdate::Set),
        };
        if let Err(message) = self.commit_shortcut_binding(action, field, update, cx) {
            self.shortcut_field_errors
                .insert(shortcut_error_key(action, field), message);
            cx.notify();
        }
    }

    /// Explicitly fills in the missing actions within the default directory. Any custom or unknown lines remain unchanged; normal reading still does not automatically generate additional lines.
    ///
    /// When writing the draft configuration to the channel, the CAS and automatic save functions
    /// are used without creating a separate configuration channel. For rows that already have empty
    /// bindings or are explicitly disabled, they are considered “existing” according to the action,
    /// and will not be overwritten with the default values.
    ///
    /// @author kongweiguang
    pub(in crate::features::preferences) fn restore_missing_shortcuts(
        &mut self,
        cx: &mut Context<Self>,
    ) {
        if self.settings_controls_locked() {
            return;
        }
        let Some(missing) = self
            .settings
            .as_ref()
            .map(|draft| validation::missing_default_keybindings(&draft.value().keybindings))
        else {
            return;
        };
        if missing.is_empty() {
            return;
        }
        self.edit_settings(|settings| settings.keybindings.extend(missing), cx);
    }

    /// The CAS and authoritative read-back that store the read-back settings are not reconfigured and written into the channel.
    ///
    /// The URL is first verified using the default snapshot. During baseline validation, only
    /// authoritative read-back is performed for the URL, and the entire setting is not overwritten
    /// due to temporary errors or dirty values in other fields. When the URL has not been persisted
    /// to disk, the draft URL is replaced, and the entire CAS process is carried out. Therefore,
    /// the validation of other fields still applies to this write operation. If the write operation
    /// does not start, the uncommitted URL field will be retracted to prevent it from being
    /// overwritten by unrelated saves later.
    ///
    /// @author kongweiguang
    pub(in crate::features::preferences) fn request_catalog_source_save(
        &mut self,
        url: String,
        cx: &mut Context<Self>,
    ) {
        if self.settings_controls_locked() {
            self.extensions.fail_catalog_source_save(
                crate::locale::text(
                    "当前设置处于只读或保存冲突状态，暂时不能修改商店来源。",
                    "The store source cannot be changed while settings are read-only or conflicted.",
                )
                .to_string(),
                cx,
            );
            return;
        }
        if self.settings.is_none() {
            self.extensions.fail_catalog_source_save(
                crate::locale::text(
                    "设置尚未载入，请稍后重试。",
                    "Settings are not loaded yet. Try again shortly.",
                )
                .to_string(),
                cx,
            );
            return;
        }
        // The default snapshot only carries the URL: Verification and standardization rules are
        // still provided by the application. There is no need to copy the URL syntax here, and
        // errors in other fields should not be considered during judgment.
        let probe = SettingsSnapshot {
            plugin_catalog_url: url,
            ..SettingsSnapshot::default()
        };
        let normalized = match probe.validated() {
            Ok(value) => value.plugin_catalog_url,
            Err(error) => {
                self.extensions
                    .fail_catalog_source_save(super::localized_error(&error), cx);
                return;
            }
        };
        // The URL has been decoupled from the source intent and other draft fields during the
        // baseline process (when it was successfully saved or loaded previously). This means that
        // irrelevant settings are not rewritten, and the actual read-back is performed directly. At
        // the same time, any unsubmitted URLs that may remain in the draft are also removed.
        let url_confirmed = self.settings.as_ref().is_some_and(|draft| {
            draft.baseline_value().plugin_catalog_url == normalized
                && matches!(
                    draft.status(),
                    DraftStatus::Ready | DraftStatus::Failed | DraftStatus::Saving
                )
        });
        if url_confirmed {
            let _ = self.withdraw_unsubmitted_catalog_source_field();
            self.extensions.begin_catalog_source_save(normalized);
            self.spawn_catalog_source_readback(cx);
            return;
        }
        let Some(mut candidate) = self.settings.as_ref().map(|draft| draft.value().clone()) else {
            self.extensions.fail_catalog_source_save(
                crate::locale::text(
                    "设置尚未载入，请稍后重试。",
                    "Settings are not loaded yet. Try again shortly.",
                )
                .to_string(),
                cx,
            );
            return;
        };
        candidate.plugin_catalog_url = normalized.clone();
        if !self.replace_settings_draft_value(candidate) {
            self.extensions.fail_catalog_source_save(
                crate::locale::text(
                    "设置草稿状态已变化，请重新读取后再保存。",
                    "The settings draft changed. Reload it before saving.",
                )
                .to_string(),
                cx,
            );
            return;
        }
        self.extensions.begin_catalog_source_save(normalized);
        self.settings_success_status = None;
        // It is necessary to advance the generation level. If this setting already exists, the
        // single-flight coordinator will only queue for “updated generations”. Reusing the old
        // generation will cause the current URL to never be saved, and it may be mistakenly judged
        // as having been overwritten by another source.
        self.settings_autosave.edited();
        if !self.save_settings(cx) {
            // The saved values only exist in the draft when not committed during startup. Retiring
            // uncommitted URL fields prevents failed addresses from being silently overwritten by
            // subsequent unrelated autosaves. If the URL has been confirmed as part of a baseline
            // or in-transit snapshot, its original intent should be preserved, and it should be
            // further confirmed through authoritative read-back or in-transit acknowledgment.
            if !self.withdraw_unsubmitted_catalog_source_field() {
                let message = self
                    .status
                    .clone()
                    .filter(|message| !message.is_empty())
                    .unwrap_or_else(|| {
                        crate::locale::text(
                            "商店来源未能启动保存。",
                            "The store source save could not be started.",
                        )
                        .to_string()
                    });
                self.extensions.fail_catalog_source_save(message, cx);
            } else if self.settings.as_ref().is_some_and(|draft| {
                matches!(draft.status(), DraftStatus::Ready | DraftStatus::Failed)
            }) {
                self.spawn_catalog_source_readback(cx);
            }
        }
    }

    /// Revoke the unsubmitted source URL field; returning true indicates that the pending URL has been confirmed by the baseline or in-transit snapshot.
    ///
    /// The object being judged is the source address that needs confirmation, not the editable
    /// copy. Any subsequent edits to other fields or URL input boxes cannot change whether the
    /// current source has been persisted to disk. During saving, the snapshot is judged based on
    /// its immutability. If the snapshot already contains the URL, it indicates that the file may
    /// have been persisted during transmission; otherwise, the editable copy is restored to the
    /// snapshot URL, while other edits and the ongoing snapshot are retained. For Ready/Failed
    /// status judgments, the baseline is used as the reference; for Conflict/OutcomeUnknown cases,
    /// no action is taken, as these cases are handled by the authoritative recovery process. This
    /// way, any failed addresses that are not yet committed will not be silently overwritten by
    /// unrelated autosaves, and it will also prevent potential damage to sources that may already
    /// have been persisted to disk.
    ///
    /// @author kongweiguang
    fn withdraw_unsubmitted_catalog_source_field(&mut self) -> bool {
        let pending_url = self.extensions.catalog_source_pending().map(str::to_owned);
        let Some(draft) = self.settings.as_mut() else {
            return false;
        };
        match draft.status() {
            DraftStatus::Saving => {
                let Some(snapshot) = draft.pending_save_value().cloned() else {
                    return false;
                };
                let confirmed = pending_url
                    .as_deref()
                    .is_some_and(|url| snapshot.plugin_catalog_url == url);
                if draft.value().plugin_catalog_url != snapshot.plugin_catalog_url {
                    let mut value = draft.value().clone();
                    value.plugin_catalog_url = snapshot.plugin_catalog_url;
                    let _ = draft.replace_value_during_save(value);
                }
                confirmed
            }
            DraftStatus::Failed | DraftStatus::Ready => {
                let baseline_url = draft.baseline_value().plugin_catalog_url.clone();
                let confirmed = pending_url
                    .as_deref()
                    .is_some_and(|url| baseline_url == url);
                if draft.value().plugin_catalog_url != baseline_url {
                    let mut value = draft.value().clone();
                    value.plugin_catalog_url = baseline_url;
                    // The migration process using `replace_value` is handled by the state machine. The status changes from “Failed” to “Ready”. No additional draft semantics are generated during this process.
                    let _ = draft.replace_value(value);
                }
                confirmed
            }
            DraftStatus::ExternalConflict | DraftStatus::OutcomeUnknown => true,
        }
    }

    /// Verify the current value and save it with a single-flight CAS. For newer edits that become invalid during the saving process, they will be queued for processing using the receipt revision.
    ///
    /// @author kongweiguang
    pub(in crate::features::preferences) fn save_settings(
        &mut self,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(settings_value) = self.settings.as_ref().map(|draft| draft.value().clone()) else {
            return false;
        };
        if self.recovery.mode == ConfigurationMode::ReadOnlyRecovery {
            self.status = Some(
                crate::locale::text(
                    "配置处于只读恢复模式，暂不能保存。",
                    "Configuration is in read-only recovery mode and cannot be saved yet.",
                )
                .to_string(),
            );
            cx.notify();
            return false;
        }
        if !self.settings_input_errors.is_empty() {
            self.status = Some(
                crate::locale::text(
                    "请先修正输入框中的格式错误。",
                    "Fix the input format errors before saving.",
                )
                .to_string(),
            );
            cx.notify();
            return false;
        }
        let platform = keyboard_platform();
        self.settings_issues = validate_settings(&settings_value, platform);
        if self.settings_issues.iter().any(|issue| issue.blocks_save()) {
            self.status = Some(
                crate::locale::text(
                    "设置校验未通过，请检查提示项。",
                    "Settings validation failed. Review the messages below.",
                )
                .to_string(),
            );
            cx.notify();
            return false;
        }

        let generation = self.settings_autosave.current_generation();
        let ticket = match self.settings_autosave.request_save(generation) {
            super::autosave::SettingsSaveRequest::Started(ticket) => ticket,
            super::autosave::SettingsSaveRequest::Queued => return true,
            super::autosave::SettingsSaveRequest::Stale => return false,
        };
        let begin_result = self
            .settings
            .as_mut()
            .map(ConfigDraft::begin_save)
            .unwrap_or(Err(DraftTransitionError::SaveNotRunning));
        if let Err(error) = begin_result {
            self.settings_autosave.cancel_save(ticket);
            if error == DraftTransitionError::NoChanges {
                return false;
            }
            self.status = Some(match error {
                DraftTransitionError::ReloadRequired => crate::locale::text(
                    "配置已发生外部变更，请先重载。", "Configuration changed externally. Reload it before saving.",
                ).to_string(),
                DraftTransitionError::ReadBackRequired => crate::locale::text(
                    "上次写入结果未知，请先重新读取并核对配置。", "The previous write result is unknown. Read the configuration back and verify it first.",
                ).to_string(),
                _ => crate::locale::text("设置正在保存，请稍候。", "Settings are being saved. Please wait.").to_string(),
            });
            cx.notify();
            return false;
        }
        self.settings_success_status = None;
        let Some((settings, revision)) = self.settings.as_ref().map(|draft| {
            (
                draft
                    .pending_save_value()
                    .cloned()
                    .unwrap_or_else(|| draft.value().clone()),
                draft.revision().clone(),
            )
        }) else {
            self.settings_autosave.cancel_save(ticket);
            return false;
        };
        let save_generation = self.settings_load_generation;
        let service = self.preferences.clone();
        let executor = self.executor.clone();
        cx.spawn(async move |this, cx| {
            let result = executor
                .run(move |_| async move { service.save_settings(settings, revision).await })
                .await;
            let _ = this.update_in(cx, |panel, window, cx| {
                panel.finish_settings_save(result, save_generation, ticket, window, cx)
            });
        })
        .detach();
        self.status = Some(crate::locale::text("正在保存设置…", "Saving settings…").to_string());
        self.status_is_error = false;
        cx.notify();
        true
    }

    /// For known failures, first retract the keyword projection and then lock the conflicting
    /// areas; for unknown results, keep submitting snapshots and wait for the read-back. Only
    /// snapshots that have been confirmed can update the baseline. The layout receipts cannot be
    /// rolled back to the newer layout of the Root.
    ///
    /// @author kongweiguang
    fn finish_settings_save(
        &mut self,
        result: Result<VersionedSettings, AppError>,
        save_generation: u64,
        ticket: super::autosave::SettingsSaveTicket,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.settings_autosave.is_active(ticket) {
            return;
        }
        let (saved_successfully, allow_follow_up) = match &result {
            Ok(_) => (true, true),
            Err(error) => (
                false,
                !matches!(
                    error.public_code(),
                    PublicErrorCode::Conflict | PublicErrorCode::OutcomeUnknown
                ),
            ),
        };
        let mut verify_after_write = false;
        let reconcile_watcher_change = match result {
            Ok(saved) => {
                if let Some(draft) = self.settings.as_mut() {
                    let snapshot = DraftSnapshot {
                        value: saved.settings.clone(),
                        revision: saved.revision,
                    };
                    let _ = draft.save_succeeded(snapshot);
                }
                self.refresh_settings_issues();
                self.settings_error = None;
                self.status = None;
                let current_settings = self.settings.as_ref().map(|draft| draft.value().clone());
                let has_follow_up_edits = self.settings.as_ref().is_some_and(ConfigDraft::is_dirty);
                self.settings_success_status =
                    (!has_follow_up_edits).then_some(super::SettingsSuccessStatus::Saved);
                if let Some(settings) = current_settings.as_ref() {
                    self.set_theme_mode(settings.theme_mode, cx);
                }
                self.finish_agent_launcher_save_succeeded(
                    saved.settings.agent_launcher.clone(),
                    cx,
                );
                self.confirm_keyword_rule_saved(&saved.settings, window, cx);
                if !self.finish_workbench_layout_saved(saved.settings.workbench_layout.clone(), cx)
                {
                    cx.emit(PreferencesEvent::SettingsSaved(saved.settings.clone()));
                }
                if has_follow_up_edits && let Some(settings) = current_settings {
                    cx.emit(PreferencesEvent::SettingsPreview(settings));
                }
                save_generation != self.settings_load_generation
            }
            Err(error) => {
                verify_after_write = matches!(
                    error.public_code(),
                    PublicErrorCode::Conflict | PublicErrorCode::OutcomeUnknown
                );
                if error.public_code() != PublicErrorCode::OutcomeUnknown {
                    self.fail_keyword_rule_save(cx);
                }
                if let Some(draft) = self.settings.as_mut() {
                    if error.public_code() == PublicErrorCode::Conflict {
                        let _ = draft.save_conflicted();
                    } else if error.public_code() == PublicErrorCode::OutcomeUnknown {
                        let _ = draft.save_outcome_unknown();
                    } else {
                        let _ = draft.save_failed();
                    }
                }
                let message = super::localized_error(&error);
                self.finish_agent_launcher_save_failed(error.public_code(), message.clone(), cx);
                self.fail_workbench_layout_save(error.public_code(), message.clone(), cx);
                self.status = Some(message.clone());
                self.settings_success_status = None;
                // When a failure is known, the source submission value has not been persisted to
                // disk. In this case, the unsubmitted URL fields are revoked to prevent subsequent
                // unauthorized silent writes from affecting the failed addresses. The URL is
                // retained based on successful acknowledgments, and its origin intent is confirmed
                // by subsequent authoritative read-back operations. Unknown/conflicting cases are
                // not handled via fallback procedures; instead, the disk status is determined
                // through existing read-back recovery processes. Even if the save operation is
                // successful but the read-back fails, it will not be recorded here.
                if error.public_code() != PublicErrorCode::Conflict
                    && error.public_code() != PublicErrorCode::OutcomeUnknown
                    && self.extensions.catalog_source_pending().is_some()
                    && !self.withdraw_unsubmitted_catalog_source_field()
                {
                    self.extensions
                        .fail_catalog_source_save(message.clone(), cx);
                }
                save_generation != self.settings_load_generation
                    && error.public_code() != PublicErrorCode::OutcomeUnknown
            }
        };
        let has_dirty_settings = self.settings.as_ref().is_some_and(ConfigDraft::is_dirty);
        let source_pending = self.extensions.catalog_source_pending().is_some();
        // When the source submission fails, automatic queuing for retry is not available. This
        // means that the data will be written again without being visible to the user, and the
        // source will be removed. This is equivalent to a blind rewrite. The reason for the failure
        // is handled by the popover, and the user can explicitly retry the process. Other dirty
        // values from the parent draft remain intact, and they will continue to be submitted during
        // subsequent edits or saves.
        let source_save_failed = source_pending && !saved_successfully;
        let queued_generation = self.settings_autosave.finish_save(
            ticket,
            allow_follow_up
                && has_dirty_settings
                && !reconcile_watcher_change
                && !source_save_failed,
        );
        if reconcile_watcher_change || verify_after_write {
            self.spawn_settings_revision_check(cx);
        }
        if saved_successfully && !reconcile_watcher_change {
            self.flush_pending_workbench_layout(cx);
        }
        let follow_up_expected = queued_generation.is_some() && has_dirty_settings;
        if follow_up_expected && !self.save_settings(cx) {
            // If the gate fails to start due to verification or draft purposes, the “Saving” status
            // should not remain indefinitely. In such cases, there is no subsequent authoritative
            // confirmation. By merging conflicts and continuing to use the same endpoint, drift in
            // judgment can be avoided.
            self.finish_unstarted_catalog_source_save(cx);
        }
        // The source must be read-back from the actual load settings before switching. The saved
        // receipt only proves the submitted values, not the contents of the disk. The intermediate
        // receipts saved during single flights are continued to be waited for by
        // follow_up_expected. Once the final receipt arrives, regardless of whether its URL matches
        // the submitted value or not, the read-back result will prevail.
        if self.extensions.catalog_source_pending().is_some() && !follow_up_expected {
            if saved_successfully && !reconcile_watcher_change {
                self.spawn_catalog_source_readback(cx);
            } else if verify_after_write && !reconcile_watcher_change {
                // Conflict/Unknown: Retain the source intent. It will be restored by an authority
                // for read-back confirmation or explicitly failed. Canceling the pending state here
                // will cancel the restoration of the generation, resulting in written data being
                // confirmed but unable to be restored from the source.
            } else if !reconcile_watcher_change && self.catalog_source_url_is_baseline_confirmed() {
                // The source URL has been successfully written to the baseline through a read-back
                // operation. This failure only affects other fields. It is still necessary to
                // confirm the data by performing a read-back operation. Do not assume that the
                // entire setting has failed due to this issue.
                self.spawn_catalog_source_readback(cx);
            } else {
                let message = if reconcile_watcher_change {
                    crate::locale::text(
                        "设置已被外部修改，来源未切换，请重试。",
                        "Settings changed externally, so the source was not switched. Try again.",
                    )
                    .to_string()
                } else {
                    self.source_save_failure_message()
                };
                self.extensions.fail_catalog_source_save(message, cx);
            }
        }
        cx.notify();
    }

    /// Save the intent of the source when not started: If not confirmed, it will be retracted and explicitly failed. If the baseline/snapshot is confirmed, then a real read-back will be performed.
    ///
    /// Conflict resolution and follow-up processing are handled using the same criteria. Only the
    /// source data is processed; other draft fields remain unchanged. Unknown/conflicting cases are
    /// handled by existing recovery processes to avoid unnecessary rework. The caller must have
    /// confirmed that saving has not been initiated (returning false from `save_settings`);
    /// otherwise, pending saves will be mistakenly treated as uninitiated.
    ///
    /// @author kongweiguang
    pub(in crate::features::preferences) fn finish_unstarted_catalog_source_save(
        &mut self,
        cx: &mut Context<Self>,
    ) {
        if self.extensions.catalog_source_pending().is_none() {
            return;
        }
        if !self.withdraw_unsubmitted_catalog_source_field() {
            let message = self.source_save_failure_message();
            self.extensions.fail_catalog_source_save(message, cx);
        } else if self
            .settings
            .as_ref()
            .is_some_and(|draft| matches!(draft.status(), DraftStatus::Ready | DraftStatus::Failed))
        {
            self.spawn_catalog_source_readback(cx);
        }
    }

    /// Determine whether the source to be confirmed has entered the draft baseline: A successful
    /// acknowledgment or confirmation only proves that the URL has been persisted to disk. When
    /// switching the running source, the actual read-back should still be used as the reference.
    ///
    /// @author kongweiguang
    fn catalog_source_url_is_baseline_confirmed(&self) -> bool {
        let Some(pending) = self.extensions.catalog_source_pending() else {
            return false;
        };
        self.settings
            .as_ref()
            .is_some_and(|draft| draft.baseline_value().plugin_catalog_url == pending)
    }

    /// After the save operation is successful, the authoritative settings will be read asynchronously. Only after verifying the source address can the operating state be switched.
    ///
    /// The read-back and saving processes use the same shared executor, without the need for a
    /// separate runtime environment. The generation and pending addresses are reviewed when the
    /// read-back is completed. Any outdated results that were submitted later will not be
    /// overwritten by the newly submitted results.
    ///
    /// @author kongweiguang
    fn spawn_catalog_source_readback(&mut self, cx: &mut Context<Self>) {
        let Some((url, generation)) = self.extensions.catalog_source_readback_token() else {
            return;
        };
        let service = self.preferences.clone();
        let executor = self.executor.clone();
        cx.spawn(async move |this, cx| {
            let result = executor
                .run(move |_| async move { service.load_settings().await })
                .await;
            let _ = this.update_in(cx, |panel, _, cx| {
                panel
                    .extensions
                    .finish_catalog_source_readback(&url, generation, result, cx);
            });
        })
        .detach();
    }

    /// If the source data saving fails, the locally stored reasons for the failure will be used as a priority. If there are no reasons available, a hint for retrying will be provided.
    ///
    /// @author kongweiguang
    fn source_save_failure_message(&self) -> String {
        self.status
            .clone()
            .filter(|message| !message.is_empty())
            .unwrap_or_else(|| {
                crate::locale::text(
                    "商店来源未能确认保存，请重试。",
                    "The store source save could not be confirmed. Try again.",
                )
                .to_string()
            })
    }
}

/// All numerical fields are processed uniformly, with any empty values or formatting errors being corrected accordingly. This prevents the retention of previously parsed old values.
fn parse_update<T: std::str::FromStr>(
    text: &str,
    key: &'static str,
    update: impl FnOnce(T),
) -> (&'static str, Option<String>) {
    match text.trim().parse::<T>() {
        Ok(value) => {
            update(value);
            (key, None)
        }
        Err(_) => (
            key,
            Some(crate::locale::text("请输入有效的数值。", "Enter a valid number.").to_string()),
        ),
    }
}

/// The platform fields must be updated in their original format. Avoid making any changes that could overwrite data from other platforms or cause explicit null values to be lost.
///
/// @author kongweiguang
fn set_shortcut_binding(
    preference: &mut kerminal_application::preferences::KeybindingPreference,
    field: ShortcutBindingField,
    update: ShortcutBindingUpdate,
) {
    match (field, update) {
        (ShortcutBindingField::Windows, ShortcutBindingUpdate::Set(binding)) => {
            preference.windows_binding = binding;
        }
        (ShortcutBindingField::Mac, ShortcutBindingUpdate::Set(binding)) => {
            preference.mac_binding = binding;
        }
        (ShortcutBindingField::Linux, update) => {
            preference.linux_binding = match update {
                ShortcutBindingUpdate::Set(binding) => Some(binding),
                ShortcutBindingUpdate::Inherit => None,
            };
        }
        // Neither Windows nor macOS has a “clearance field” where requests can be marked as invalid. Therefore, requests that are not valid will be ignored.
        (_, ShortcutBindingUpdate::Inherit) => {}
    }
}

/// The transfer process must be able to read back the writing intentions of the same platform, thereby avoiding situations where successful transfers are still displayed after attempts fail due to provisional status rejection.
///
/// @author kongweiguang
fn shortcut_binding_matches(
    preference: &kerminal_application::preferences::KeybindingPreference,
    field: ShortcutBindingField,
    update: &ShortcutBindingUpdate,
) -> bool {
    match (field, update) {
        (ShortcutBindingField::Windows, ShortcutBindingUpdate::Set(binding)) => {
            preference.windows_binding == *binding
        }
        (ShortcutBindingField::Mac, ShortcutBindingUpdate::Set(binding)) => {
            preference.mac_binding == *binding
        }
        (ShortcutBindingField::Linux, ShortcutBindingUpdate::Set(binding)) => {
            preference.linux_binding.as_deref() == Some(binding.as_str())
        }
        (ShortcutBindingField::Linux, ShortcutBindingUpdate::Inherit) => {
            preference.linux_binding.is_none()
        }
        (_, ShortcutBindingUpdate::Inherit) => false,
    }
}

/// The effective binding to the target platform must be able to be compiled without causing conflicts with other actions. Recording and restoration functions are shared with the default settings.
///
/// @author kongweiguang
fn shortcut_binding_error(
    keybindings: &[kerminal_application::preferences::KeybindingPreference],
    action: &str,
    field: ShortcutBindingField,
    effective: &str,
) -> Option<String> {
    if let Some(message) =
        super::shortcut_capture::shortcut_sequence_issue(effective, field.platform())
    {
        return Some(message);
    }
    let compiled = crate::keybindings::CompiledKeybindings::compile(keybindings, field.platform());
    compiled
        .diagnostics()
        .iter()
        .find(|diagnostic| {
            diagnostic.kind != crate::keybindings::KeybindingDiagnosticKind::UnknownAction
                && (diagnostic.action == action
                    || diagnostic.conflicts_with.as_deref() == Some(action))
        })
        .map(|diagnostic| diagnostic.message.clone())
}

/// The “action” field, along with the “platform” field, together form the error identifier. This ensures that notifications from different platforms do not overlap each other.
///
/// @author kongweiguang
fn shortcut_error_key(action: &str, field: ShortcutBindingField) -> String {
    let field = match field {
        ShortcutBindingField::Windows => "windows",
        ShortcutBindingField::Linux => "linux",
        ShortcutBindingField::Mac => "macos",
    };
    format!("{action}:{field}")
}

/// The duration or MiB values are first converted according to the indicated units, and then rounded to the nearest storage unit. This prevents any truncation of integers during inputting.
fn parse_scaled_update(
    text: &str,
    key: &'static str,
    scale: f64,
    minimum: u32,
    maximum: u32,
    update: impl FnOnce(u32),
) -> (&'static str, Option<String>) {
    match parse_scaled_u32(text, scale).and_then(|value| {
        (minimum..=maximum)
            .contains(&value)
            .then_some(value)
            .ok_or(())
    }) {
        Ok(value) => {
            update(value);
            (key, None)
        }
        Err(()) => (
            key,
            Some(crate::locale::text("请输入有效的数值。", "Enter a valid number.").to_string()),
        ),
    }
}

/// Rejects NaN values, infinite numbers, negative numbers, and conversion overflow situations. Ensures that the scaling result can be accurately stored in the configured u32 field.
fn parse_scaled_u32(text: &str, scale: f64) -> Result<u32, ()> {
    let value = text.trim().parse::<f64>().map_err(|_| ())?;
    let scaled = value * scale;
    if !value.is_finite() || value < 0.0 || !scaled.is_finite() {
        return Err(());
    }
    let rounded = scaled.round();
    if rounded > f64::from(u32::MAX) {
        return Err(());
    }
    Ok(rounded as u32)
}

#[cfg(test)]
#[path = "../../../../tests/unit/preferences_settings_inputs.rs"]
mod tests;
