//! Newly designed page for synchronizing end-to-end encryption settings and restoring keys (Server type: WebDAV / S3 / synchronized folders).
//!
//! Follow the end-to-end visual and status end-to-end baseline: all colors, rounded corners, and
//! font sizes are taken from `ThemeTokens`. Initial zero flash screens, successful states are
//! seamlessly integrated into the overview row. Conflicts and exceptions can be seen immediately,
//! while placeholders remain unchanged in normal situations.
//!
//! @author kongweiguang

use gpui_kit::{
    ClickEvent, Context, FontWeight, Hsla, IntoElement, MouseButton, MouseDownEvent,
    MouseMoveEvent, MouseUpEvent, PathBuilder, SharedString, WeakEntity, Window,
    assets::IconName,
    canvas,
    component::{
        Disableable, Icon, Selectable as _,
        button::{Button, ButtonGroup, ButtonVariants},
        input::{InputContentType, Textarea},
        switch::Switch,
    },
    div, point,
    prelude::*,
    px, rems,
};
use kerminal_application::configuration_sync::{
    SyncBackendKind, SyncConflictItem, SyncConflictResolution, SyncEntityKind, SyncOutcome,
    SyncRunReport, SyncStatusSnapshot,
};

use crate::theme::ThemeTokens;

use super::{
    layout::{
        settings_block, settings_field, settings_field_label, settings_group,
        settings_inline_notice, settings_page_header, settings_readable_width, settings_row,
        settings_scroll_page, settings_section_heading,
    },
    panel::{PreferencesPanel, RecoveryDirectoryStatus},
    render_settings::settings_input,
};

/// Automatic synchronization check interval (in minutes).
const SYNC_INTERVAL_OPTIONS: [u32; 4] = [5, 15, 30, 60];

/// It defines a unique icon for synchronization purposes. The button group on the landing page shares this icon with the overview cards, ensuring consistency across both ends. This helps prevent any discrepancies in the appearance of these elements.
///
/// @author kongweiguang
pub(super) const fn sync_backend_icon(kind: SyncBackendKind) -> IconName {
    match kind {
        SyncBackendKind::WebDav => IconName::Globe,
        SyncBackendKind::S3 => IconName::HardDrive,
        SyncBackendKind::Folder => IconName::FolderOpen,
    }
}

impl PreferencesPanel {
    /// Render the data synchronization settings page in a clear hierarchy, according to the options: silent initial launch, boot configuration state, and enabled working state.
    ///
    /// @author kongweiguang
    pub(super) fn render_configuration_sync(
        &mut self,
        theme: ThemeTokens,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let service_missing = self.configuration_sync.is_none();
        let status = self.sync_status.clone();
        let initial_loading = status.is_none() && self.sync_loading && !service_missing;
        let configured_enabled = status.as_ref().is_some_and(|s| s.configured && s.enabled);
        let show_setup =
            !initial_loading && (!configured_enabled || self.sync_panel.editing_config);
        let legacy_git_notice = status.as_ref().is_some_and(|s| s.legacy_git_notice);
        let sync_result = self.connectivity.sync_run_result.clone();
        let readable_width = settings_readable_width(&self.content_scroll, window);
        let rem = window.rem_size().as_f32().max(12.0);
        let medium_layout = readable_width >= rem * 34.0;
        // The separate bottom feedback card is only displayed when the system is not in a quiet, successful state (or during boot-up periods). This prevents permanent display of success indicators on regular work pages.
        let standalone_result = sync_result.as_ref().filter(|report| {
            show_setup
                || !matches!(
                    report.outcome,
                    SyncOutcome::Succeeded | SyncOutcome::NoChanges
                )
        });

        settings_scroll_page("preferences-configuration-sync", &self.content_scroll, theme)
            .child(settings_block().child(settings_page_header(
                crate::locale::text("同步", "Sync"),
                Some(crate::locale::text(
                    "端到端加密配置同步，支持 WebDAV、S3 与同步文件夹，无需自建服务端。",
                    "End-to-end encrypted configuration sync via WebDAV, S3, or a Sync Folder, with no custom server required.",
                )),
                None,
                theme,
            )))
            .when(legacy_git_notice, |page| {
                page.child(
                    settings_block().child(self.render_legacy_git_migration_notice(theme, cx)),
                )
            })
            .when(initial_loading, |page| {
                page.child(settings_block().child(render_sync_initial_loading(theme)))
            })
            .when(show_setup, |page| {
                page.child(settings_block().child(self.render_sync_setup_card(
                    status.as_ref(),
                    configured_enabled,
                    service_missing,
                    medium_layout,
                    theme,
                    cx,
                )))
            })
            .when(!initial_loading && !show_setup, |page| {
                if let Some(snapshot) = status.as_ref() {
                    let has_conflicts = !snapshot.conflicts.is_empty();
                    let quiet_result = sync_result.as_ref().filter(|report| {
                        matches!(
                            report.outcome,
                            SyncOutcome::Succeeded | SyncOutcome::NoChanges
                        )
                    });
                    page.child(settings_block().child(self.render_sync_overview_card(
                        snapshot,
                        quiet_result,
                        service_missing,
                        theme,
                        cx,
                    )))
                    .when(has_conflicts, |page| {
                        page.child(
                            settings_block()
                                .child(self.render_sync_conflicts_card(snapshot, theme, cx)),
                        )
                    })
                    .child(self.render_sync_preferences_card(snapshot, theme, cx))
                    .child(settings_block().child(self.render_sync_security_card(
                        snapshot,
                        medium_layout,
                        theme,
                        cx,
                    )))
                } else {
                    page
                }
            })
            .when(!show_setup && service_missing, |page| {
                page.child(
                    settings_block().child(
                        sync_note(sync_service_unavailable_text(), theme.error, theme)
                            .id("sync-external-feedback-service-missing")
                            .debug_selector(|| "sync-external-feedback-service-missing".into()),
                    ),
                )
            })
            .when(!show_setup && self.sync_outcome_unknown, |page| {
                page.child(
                    settings_block().child(
                        sync_note(sync_outcome_unknown_text(), theme.warning, theme)
                            .id("sync-external-feedback-outcome-unknown")
                            .debug_selector(|| "sync-external-feedback-outcome-unknown".into()),
                    ),
                )
            })
            .when(!show_setup, |page| {
                page.when_some(self.sync_error.clone(), |page, error| {
                    page.child(
                        settings_block().child(
                            sync_note(error, theme.error, theme)
                                .id("sync-external-feedback-error")
                                .debug_selector(|| "sync-external-feedback-error".into()),
                        ),
                    )
                })
                .when_some(standalone_result.cloned(), |page, result| {
                    page.child(
                        settings_block().child(
                            sync_run_result(&result.summary, result.outcome, theme)
                                .id("sync-external-feedback-result")
                                .debug_selector(|| "sync-external-feedback-result".into()),
                        ),
                    )
                })
            })
            .child(settings_block().child(self.render_workspace_and_key_disclosure(
                status.as_ref(),
                theme,
                cx,
            )))
            .child(settings_block().child(self.render_save_notice(theme)))
    }

    /// After the contract 5 migration, a one-time gentle transition prompt is displayed only when the historical `.git/` directory is detected.
    ///
    /// @author kongweiguang
    fn render_legacy_git_migration_notice(
        &self,
        theme: ThemeTokens,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        sync_card(theme).child(
            div()
                .w_full()
                .flex()
                .flex_wrap()
                .items_center()
                .justify_between()
                .gap(theme.metrics.gap)
                .child(
                    div()
                        .flex_1()
                        .min_w(rems(12.))
                        .flex()
                        .flex_col()
                        .gap_1()
                        .child(
                            div()
                                .text_size(theme.text_sm)
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(theme.foreground)
                                .child(crate::locale::text(
                                    "已升级为端到端加密同步",
                                    "Upgraded to end-to-end encrypted sync",
                                )),
                        )
                        .child(
                            div()
                                .text_size(theme.text_xs)
                                .text_color(theme.muted)
                                .child(crate::locale::text(
                                    "旧版 Git 同步已移除。您原有的配置与 .git 历史均已完整保留，请在下方任选 WebDAV、S3 或同步文件夹重新启用同步。",
                                    "Legacy Git sync has been removed. Your configuration and .git history remain intact. Choose WebDAV, S3, or a Sync Folder below to enable sync.",
                                )),
                        ),
                )
                .child(
                    Button::new("sync-dismiss-legacy-git-notice")
                        .compact()
                        .outline()
                        .label(crate::locale::text("知道了", "Got it"))
                        .on_click(cx.listener(|panel, _: &ClickEvent, _, cx| {
                            panel.dismiss_legacy_git_notice(cx);
                        })),
                ),
        )
    }

    /// Normal working state main card: Provides summary information of the provider, real status, entity statistics, and supports one-click synchronization/cancelation/editing/disabled operation.
    ///
    /// @author kongweiguang
    fn render_sync_overview_card(
        &self,
        status: &SyncStatusSnapshot,
        quiet_result: Option<&SyncRunReport>,
        service_missing: bool,
        theme: ThemeTokens,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let sync_busy = self.connectivity.sync_running || self.sync_loading;
        let busy = sync_busy || self.connectivity.key_loading || self.connectivity.key_saving;
        let can_sync = !busy && !service_missing && (self.sync_outcome_unknown || status.writable);
        let (backend_icon, backend_title) = match status.backend.as_ref().map(|b| b.kind()) {
            Some(kind @ SyncBackendKind::WebDav) => (sync_backend_icon(kind), "WebDAV".to_string()),
            Some(kind @ SyncBackendKind::S3) => (sync_backend_icon(kind), "S3".to_string()),
            Some(kind @ SyncBackendKind::Folder) => (
                sync_backend_icon(kind),
                crate::locale::text("同步文件夹", "Sync Folder").to_string(),
            ),
            None => (
                IconName::CloudSync,
                crate::locale::text("数据同步", "Data sync").to_string(),
            ),
        };
        let target_label = status
            .backend
            .as_ref()
            .map(|b| b.display_target())
            .unwrap_or_default();
        let (state_text, state_color) = if sync_busy {
            (crate::locale::text("正在同步…", "Syncing…"), theme.accent)
        } else if self.sync_outcome_unknown {
            (
                crate::locale::text("需核对状态", "Verification needed"),
                theme.warning,
            )
        } else if !status.writable {
            (
                crate::locale::text("只读暂停", "Paused (read-only)"),
                theme.warning,
            )
        } else if !status.conflicts.is_empty() {
            (
                crate::locale::text("存在冲突需处理", "Conflicts need attention"),
                theme.error,
            )
        } else if let Some(last) = status.last_sync_at.as_deref() {
            (
                SharedString::from(format!(
                    "{} · {}",
                    crate::locale::text("已同步", "Synced"),
                    short_timestamp(last)
                )),
                theme.success,
            )
        } else {
            (crate::locale::text("已启用", "Enabled"), theme.muted)
        };

        let counts = &status.entity_counts;
        let rev_suffix = status
            .last_revision
            .map(|rev| format!(" · v{rev}"))
            .unwrap_or_default();
        let counts_summary = format!(
            "{} {} · {} {} · {} {} · {} {}{}",
            counts.hosts,
            crate::locale::text("主机", "hosts"),
            counts.credentials,
            crate::locale::text("凭据", "credentials"),
            counts.snippets,
            crate::locale::text("片段", "snippets"),
            counts.workflows,
            crate::locale::text("工作流", "workflows"),
            rev_suffix,
        );
        let panel_entity = cx.entity().downgrade();

        sync_card(theme).child(
            div()
                .w_full()
                .flex()
                .flex_wrap()
                .items_start()
                .justify_between()
                .gap(theme.metrics.gap)
                .child(
                    div()
                        .flex_1()
                        .min_w(rems(12.))
                        .flex()
                        .flex_col()
                        .gap_1()
                        .child(
                            div()
                                .flex()
                                .flex_wrap()
                                .items_center()
                                .gap_2()
                                .child(
                                    Icon::new(backend_icon)
                                        .size(theme.metrics.icon_size)
                                        .text_color(theme.accent)
                                        .flex_shrink_0(),
                                )
                                .child(
                                    div()
                                        .text_size(theme.text_sm)
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(theme.foreground)
                                        .child(format!("{backend_title} · {target_label}")),
                                )
                                .child(
                                    div()
                                        .px_2()
                                        .py(px(2.))
                                        .rounded_full()
                                        .border_1()
                                        .border_color(state_color.opacity(0.25))
                                        .bg(state_color.opacity(0.1))
                                        .text_size(theme.text_xs)
                                        .text_color(state_color)
                                        .child(state_text),
                                ),
                        )
                        .child(
                            div()
                                .text_size(theme.text_xs)
                                .font_family("monospace")
                                .text_color(theme.muted)
                                .child(counts_summary),
                        )
                        .when_some(quiet_result, |col, report| {
                            col.child(
                                div()
                                    .text_size(theme.text_xs)
                                    .text_color(theme.success)
                                    .child(report.summary.clone()),
                            )
                        }),
                )
                .child(
                    div()
                        .flex_shrink_0()
                        .flex()
                        .flex_wrap()
                        .items_center()
                        .gap_2()
                        .child(
                            Button::new("sync-edit-connection")
                                .compact()
                                .outline()
                                .label(crate::locale::text("连接设置…", "Connection…"))
                                .disabled(busy)
                                .on_click(cx.listener(|panel, _: &ClickEvent, _, cx| {
                                    panel.sync_panel.editing_config = true;
                                    panel.sync_panel.probe_result = None;
                                    panel.sync_panel.probe_error = None;
                                    // When entering the editing form, clear the transient summary information from the overview page that was last synchronized. This helps prevent misleading the results of the current form.
                                    panel.connectivity.sync_run_result = None;
                                    cx.notify();
                                })),
                        )
                        .child(
                            Button::new("sync-disable-button")
                                .compact()
                                .outline()
                                .label(crate::locale::text("停用…", "Disable…"))
                                .disabled(busy)
                                .on_click(cx.listener(move |panel, _: &ClickEvent, window, cx| {
                                    let request = crate::primitives::ConfirmRequest::new(
                                        crate::locale::text(
                                            "停用数据同步？",
                                            "Disable data sync?",
                                        ),
                                        crate::locale::text(
                                            "停用后将暂停本机自动同步并清除本机保存的同步口令，不会删除您的任何本地配置或远端已同步备份。",
                                            "Disabling pauses automatic sync and clears saved sync credentials on this device. Local and remote data remain intact.",
                                        ),
                                        crate::locale::text("停用同步", "Disable sync"),
                                    )
                                    .object_key("sync-disable");
                                    let weak_confirm = panel_entity.clone();
                                    let callbacks = crate::primitives::confirm_host::ConfirmCallbacks::new(
                                        panel_entity.clone(),
                                        |panel: &mut PreferencesPanel| &mut panel.confirm_host,
                                        move |_, _, cx| {
                                            let weak = weak_confirm.clone();
                                            cx.defer(move |cx| {
                                                let _ = weak.update(cx, |panel, cx| {
                                                    panel.disable_workspace_sync(true, cx);
                                                });
                                            });
                                        },
                                    );
                                    panel.confirm_host.present(request, callbacks, window, cx);
                                })),
                        )
                        .child(if self.connectivity.sync_running {
                            Button::new("workspace-sync-cancel")
                                .compact()
                                .outline()
                                .icon(Icon::new(IconName::X).size(theme.metrics.icon_size))
                                .label(crate::locale::text("取消", "Cancel"))
                                .on_click(cx.listener(|panel, _: &ClickEvent, _, cx| {
                                    panel.cancel_workspace_sync(cx);
                                }))
                        } else {
                            Button::new("workspace-sync-run")
                                .compact()
                                .primary()
                                .icon(Icon::new(IconName::RefreshCw).size(theme.metrics.icon_size))
                                .label(if self.sync_outcome_unknown {
                                    crate::locale::text("核对状态", "Verify status")
                                } else {
                                    crate::locale::text("立即同步", "Sync now")
                                })
                                .disabled(!can_sync)
                                .on_click(cx.listener(|panel, _: &ClickEvent, _, cx| {
                                    panel.run_workspace_sync(cx);
                                }))
                        }),
                ),
        )
    }

    /// Concurrent entity conflict grouping (rendered only when conflicts need to be resolved, otherwise it occupies no space); use flat lines to avoid overlapping cards.
    ///
    /// @author kongweiguang
    fn render_sync_conflicts_card(
        &self,
        status: &SyncStatusSnapshot,
        theme: ThemeTokens,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let busy = self.connectivity.sync_running;
        let mut card = settings_group(theme).child(
            div()
                .w_full()
                .px(theme.metrics.panel_padding)
                .py(theme.metrics.gap * 1.25)
                .flex()
                .flex_col()
                .gap_1()
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap_2()
                        .child(
                            Icon::new(IconName::CircleAlert)
                                .size(theme.metrics.icon_size)
                                .text_color(theme.error)
                                .flex_shrink_0(),
                        )
                        .child(
                            div()
                                .text_size(theme.text_sm)
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(theme.error)
                                .child(crate::locale::text(
                                    "需要处理的并发冲突",
                                    "Concurrent conflicts need your choice",
                                )),
                        ),
                )
                .child(
                    div()
                        .text_size(theme.text_xs)
                        .text_color(theme.muted)
                        .child(crate::locale::text(
                            "您的本地配置保持完整合法。请为每一项选择保留方案，处理后会自动完成同步。",
                            "Your local configuration remains valid. Choose how to resolve each item to finish syncing.",
                        )),
                ),
        );
        for item in &status.conflicts {
            card = card.child(self.render_single_conflict_row(item, busy, theme, cx));
        }
        card
    }

    /// Each concurrent conflict ruling row is represented by a 1px thick line integrated into the conflict grouping container. The three-way ruling button and stable ID are also retained.
    ///
    /// @author kongweiguang
    fn render_single_conflict_row(
        &self,
        item: &SyncConflictItem,
        busy: bool,
        theme: ThemeTokens,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let entity_id = item.entity_id.clone();
        let id_local = entity_id.clone();
        let id_remote = entity_id.clone();
        let id_both = entity_id.clone();
        let kind_label = entity_kind_label(item.kind);
        let local_desc = if item.local_deleted {
            crate::locale::text("已删除", "Deleted").to_string()
        } else {
            item.local_updated_at
                .as_deref()
                .map(short_timestamp)
                .unwrap_or_else(|| crate::locale::text("已修改", "Modified").to_string())
        };
        let remote_desc = if item.remote_deleted {
            crate::locale::text("已删除", "Deleted").to_string()
        } else {
            item.remote_updated_at
                .as_deref()
                .map(short_timestamp)
                .unwrap_or_else(|| crate::locale::text("已修改", "Modified").to_string())
        };
        let detail = format!(
            "{} · {} {} / {} {}",
            kind_label,
            crate::locale::text("本机", "Local"),
            local_desc,
            crate::locale::text("远端", "Remote"),
            remote_desc,
        );
        let supports_keep_both = !item.local_deleted && !item.remote_deleted;
        let (local_btn_label, remote_btn_label) = if item.local_deleted {
            (
                crate::locale::text("确认删除", "Confirm delete"),
                crate::locale::text("恢复远端版本", "Restore remote"),
            )
        } else if item.remote_deleted {
            (
                crate::locale::text("保留本机版本", "Keep local"),
                crate::locale::text("接受远端删除", "Accept delete"),
            )
        } else {
            (
                crate::locale::text("保留本机", "Keep local"),
                crate::locale::text("采用远端", "Use remote"),
            )
        };

        div()
            .w_full()
            .min_w(px(0.))
            .border_t_1()
            .border_color(theme.border)
            .px(theme.metrics.panel_padding)
            .py(theme.metrics.gap * 1.25)
            .flex()
            .flex_wrap()
            .items_center()
            .justify_between()
            .gap(theme.metrics.gap)
            .child(
                div()
                    .flex_1()
                    .min_w(rems(12.))
                    .flex()
                    .flex_col()
                    .gap(px(2.))
                    .child(
                        div()
                            .text_size(theme.text_sm)
                            .font_weight(theme.settings_medium_font_weight())
                            .text_color(theme.foreground)
                            .truncate()
                            .child(item.display_name.clone()),
                    )
                    .child(
                        div()
                            .text_size(theme.text_xs)
                            .text_color(theme.muted)
                            .child(detail),
                    ),
            )
            .child(
                div()
                    .flex_shrink_0()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap_2()
                    .child(
                        Button::new(format!("sync-conflict-local-{entity_id}"))
                            .compact()
                            .outline()
                            .disabled(busy)
                            .label(local_btn_label)
                            .on_click(cx.listener(move |panel, _: &ClickEvent, _, cx| {
                                panel.resolve_sync_conflict(
                                    id_local.clone(),
                                    SyncConflictResolution::KeepLocal,
                                    cx,
                                );
                            })),
                    )
                    .child(
                        Button::new(format!("sync-conflict-remote-{entity_id}"))
                            .compact()
                            .outline()
                            .disabled(busy)
                            .label(remote_btn_label)
                            .on_click(cx.listener(move |panel, _: &ClickEvent, _, cx| {
                                panel.resolve_sync_conflict(
                                    id_remote.clone(),
                                    SyncConflictResolution::UseRemote,
                                    cx,
                                );
                            })),
                    )
                    .when(supports_keep_both, |row| {
                        row.child(
                            Button::new(format!("sync-conflict-both-{entity_id}"))
                                .compact()
                                .outline()
                                .disabled(busy)
                                .label(crate::locale::text("保留副本", "Keep both"))
                                .on_click(cx.listener(move |panel, _: &ClickEvent, _, cx| {
                                    panel.resolve_sync_conflict(
                                        id_both.clone(),
                                        SyncConflictResolution::KeepBoth,
                                        cx,
                                    );
                                })),
                        )
                    }),
            )
    }

    /// Synchronization strategy groups: Automatic synchronization, synchronization interval, and cross-platform content scope. All settings are presented in a tabular format, and the changes take effect immediately. There is no option to save the current settings as a default value.
    ///
    /// @author kongweiguang
    fn render_sync_preferences_card(
        &self,
        status: &SyncStatusSnapshot,
        theme: ThemeTokens,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let prefs = status.preferences.clone();
        let busy = self.connectivity.sync_running || self.sync_panel.preferences_saving;
        let auto_sync = prefs.schedule.auto_sync;
        let interval = prefs.schedule.interval_minutes;

        let prefs_auto = prefs.clone();

        type ScopeSetter =
            fn(&mut kerminal_application::configuration_sync::SyncScopeSettings, bool);
        type ScopeToggleSpec = (&'static str, SharedString, SharedString, bool, ScopeSetter);
        let scope_toggles: [ScopeToggleSpec; 4] = [
            (
                "sync-scope-hosts",
                crate::locale::text("主机、分组与加密凭据", "Hosts, groups & credentials"),
                crate::locale::text(
                    "凭据按单条记录自动并集合并，双机新增零冲突。",
                    "Credentials merge per entry with zero conflicts across devices.",
                ),
                prefs.scope.hosts_and_credentials,
                |s, v| s.hosts_and_credentials = v,
            ),
            (
                "sync-scope-snippets",
                crate::locale::text("片段与工作流", "Snippets & workflows"),
                crate::locale::text(
                    "同步所有自定义命令片段与多步工作流。",
                    "Syncs reusable command snippets and multi-step workflows.",
                ),
                prefs.scope.snippets_and_workflows,
                |s, v| s.snippets_and_workflows = v,
            ),
            (
                "sync-scope-settings",
                crate::locale::text("外观与终端设置", "Appearance & terminal settings"),
                crate::locale::text(
                    "自动跳过窗口布局、背景图路径与本机 MCP 监听配置，跨系统不互踩。",
                    "Automatically skips local window layout, wallpaper path, and MCP bind settings.",
                ),
                prefs.scope.settings,
                |s, v| s.settings = v,
            ),
            (
                "sync-scope-local-profiles",
                crate::locale::text("本地终端模板与本地主机", "Local profiles & local hosts"),
                crate::locale::text(
                    "包含操作系统专属 Shell 路径，建议仅在同系统设备间开启。",
                    "Contains OS-specific shell paths; recommended only between same-OS devices.",
                ),
                prefs.scope.local_profiles_and_hosts,
                |s, v| s.local_profiles_and_hosts = v,
            ),
        ];

        settings_block()
            .gap(theme.metrics.gap)
            .child(settings_section_heading(
                crate::locale::text("同步策略与范围", "Sync schedule & scope"),
                None,
                theme,
            ))
            .child(
                settings_group(theme)
                    .child(settings_row(
                        None,
                        crate::locale::text("自动同步", "Automatic sync"),
                        Some(crate::locale::text(
                            "启动后自动检查更新，配置修改后防抖静默推送。",
                            "Checks on startup and pushes local changes automatically after a short debounce.",
                        )),
                        Switch::new("sync-auto-enabled")
                            .checked(auto_sync)
                            .disabled(busy)
                            .accessibility_label(crate::locale::text("自动同步", "Automatic sync"))
                            .on_click(cx.listener(move |panel, checked: &bool, _, cx| {
                                let mut next = prefs_auto.clone();
                                next.schedule.auto_sync = *checked;
                                panel.update_sync_preferences(next, cx);
                            })),
                        false,
                        theme,
                    ))
                    .when(auto_sync, |group| {
                        let mut buttons = ButtonGroup::new("sync-interval-group").compact();
                        for minutes in SYNC_INTERVAL_OPTIONS {
                            let prefs_i = prefs.clone();
                            let label = format!("{minutes} {}", crate::locale::text("分钟", "min"));
                            buttons = buttons.child(
                                Button::new(format!("sync-interval-{minutes}"))
                                    .compact()
                                    .selected(interval == minutes)
                                    .disabled(busy)
                                    .label(label)
                                    .on_click(cx.listener(move |panel, _: &ClickEvent, _, cx| {
                                        let mut next = prefs_i.clone();
                                        next.schedule.interval_minutes = minutes;
                                        panel.update_sync_preferences(next, cx);
                                    })),
                            );
                        }
                        group.child(settings_row(
                            None,
                            crate::locale::text("后台检查间隔", "Background check interval"),
                            None,
                            buttons,
                            true,
                            theme,
                        ))
                    })
                    .children(scope_toggles.into_iter().map(
                        |(id, label, description, checked, setter)| {
                            let prefs_item = prefs.clone();
                            let a11y = label.clone();
                            settings_row(
                                None,
                                label,
                                Some(description),
                                Switch::new(id)
                                    .checked(checked)
                                    .disabled(busy)
                                    .accessibility_label(a11y)
                                    .on_click(cx.listener(move |panel, checked: &bool, _, cx| {
                                        let mut next = prefs_item.clone();
                                        setter(&mut next.scope, *checked);
                                        panel.update_sync_preferences(next, cx);
                                    })),
                                true,
                                theme,
                            )
                        },
                    )),
            )
    }

    /// End-to-end encryption provides secure summaries, while atomic password changes can be performed directly within the system, with additional confirmation and recovery codes available.
    ///
    /// @author kongweiguang
    fn render_sync_security_card(
        &self,
        status: &SyncStatusSnapshot,
        medium_layout: bool,
        theme: ThemeTokens,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let changing = self.sync_panel.passphrase_changing;
        let busy = self.connectivity.sync_running || changing;
        let show_form = self.sync_panel.show_passphrase_change;
        let cols = if medium_layout { 2 } else { 1 };
        let generated_new_code = self
            .sync_panel
            .generated_new_recovery_code
            .as_ref()
            .map(|c| c.as_str().to_owned());
        let copied_new_code = self.sync_panel.copied_new_recovery_code;

        settings_group(theme)
            .child(
                div()
                    .w_full()
                    .px(theme.metrics.panel_padding)
                    .py(theme.metrics.gap * 1.25)
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .justify_between()
                    .gap(theme.metrics.gap)
                    .child(
                        div()
                            .flex_1()
                            .min_w(rems(12.))
                            .flex()
                            .items_center()
                            .gap(theme.metrics.gap)
                            .child(
                                Icon::new(IconName::ShieldCheck)
                                    .size(theme.metrics.icon_size)
                                    .text_color(theme.accent)
                                    .flex_shrink_0(),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .min_w(px(0.))
                                    .flex()
                                    .flex_col()
                                    .gap(px(2.))
                                    .child(
                                        div()
                                            .text_size(theme.text_sm)
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(theme.foreground)
                                            .child(format!(
                                                "{} · {}",
                                                status.encryption_label,
                                                crate::locale::text(
                                                    "端到端加密",
                                                    "End-to-end encrypted"
                                                )
                                            )),
                                    )
                                    .child(
                                        div()
                                            .text_size(theme.text_xs)
                                            .text_color(theme.muted)
                                            .child(crate::locale::text(
                                                "新设备只需连接同一存储并输入同步口令，即可自动同步全部凭据。",
                                                "Connect a new device to the same storage and enter your passphrase to unlock everything.",
                                            )),
                                    ),
                            ),
                    )
                    .child(
                        Button::new("sync-toggle-passphrase-change")
                            .compact()
                            .outline()
                            .disabled(busy)
                            .label(if show_form {
                                crate::locale::text("收起", "Close")
                            } else {
                                crate::locale::text("修改同步口令…", "Change passphrase…")
                            })
                            .on_click(cx.listener(|panel, _: &ClickEvent, _, cx| {
                                panel.sync_panel.show_passphrase_change =
                                    !panel.sync_panel.show_passphrase_change;
                                panel.sync_panel.passphrase_error = None;
                                panel.sync_panel.passphrase_message = None;
                                cx.notify();
                            })),
                    ),
            )
            .when(show_form, |card| {
                card.child(
                    div()
                        .w_full()
                        .border_t_1()
                        .border_color(theme.border)
                        .p(theme.metrics.panel_padding)
                        .flex()
                        .flex_col()
                        .gap(theme.metrics.gap * 1.25)
                        .child(labeled_input(
                            crate::locale::text("当前同步口令", "Current passphrase"),
                            settings_input(&self.sync_panel.current_passphrase, theme)
                                .mask_toggle()
                                .content_type(InputContentType::Password)
                                .disabled(busy)
                                .w_full(),
                            theme,
                        ))
                        .child(
                            div()
                                .w_full()
                                .grid()
                                .grid_cols(cols)
                                .gap(theme.metrics.gap * 1.25)
                                .child(div().min_w(px(0.)).child(labeled_input(
                                    crate::locale::text("新同步口令", "New passphrase"),
                                    settings_input(&self.sync_panel.new_passphrase, theme)
                                        .mask_toggle()
                                        .content_type(InputContentType::Password)
                                        .disabled(busy)
                                        .w_full(),
                                    theme,
                                )))
                                .child(div().min_w(px(0.)).child(labeled_input(
                                    crate::locale::text("确认新同步口令", "Confirm new passphrase"),
                                    settings_input(&self.sync_panel.confirm_new_passphrase, theme)
                                        .mask_toggle()
                                        .content_type(InputContentType::Password)
                                        .disabled(busy)
                                        .w_full(),
                                    theme,
                                ))),
                        )
                        .when_some(generated_new_code, |form, code| {
                            form.child(
                                div()
                                    .w_full()
                                    .px_3()
                                    .py_2()
                                    .rounded(theme.control_radius)
                                    .border_1()
                                    .border_color(theme.border)
                                    .bg(theme.code_surface())
                                    .flex()
                                    .flex_wrap()
                                    .items_center()
                                    .justify_between()
                                    .gap_2()
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w(px(0.))
                                            .text_size(theme.text_xs)
                                            .font_family("monospace")
                                            .text_color(theme.foreground)
                                            .child(code),
                                    )
                                    .child(
                                        Button::new("sync-copy-new-recovery-code")
                                            .compact()
                                            .outline()
                                            .icon(
                                                Icon::new(if copied_new_code {
                                                    IconName::Check
                                                } else {
                                                    IconName::Copy
                                                })
                                                .size(theme.metrics.icon_size),
                                            )
                                            .label(if copied_new_code {
                                                crate::locale::text("已复制", "Copied")
                                            } else {
                                                crate::locale::text("复制新恢复码", "Copy code")
                                            })
                                            .on_click(cx.listener(|panel, _: &ClickEvent, _, cx| {
                                                panel.copy_generated_new_recovery_code(cx);
                                            })),
                                    ),
                            )
                        })
                        .child(
                            div()
                                .w_full()
                                .flex()
                                .flex_wrap()
                                .items_center()
                                .justify_between()
                                .gap_2()
                                .child(
                                    Button::new("sync-generate-new-recovery-code")
                                        .compact()
                                        .custom(super::render_settings::settings_ghost_variant(
                                            theme, cx,
                                        ))
                                        .icon(Icon::new(IconName::KeyRound).size(theme.metrics.icon_size))
                                        .label(crate::locale::text("生成恢复码", "Generate code"))
                                        .disabled(busy)
                                        .on_click(cx.listener(|panel, _: &ClickEvent, _, cx| {
                                            panel.generate_new_passphrase_recovery_code(cx);
                                        })),
                                )
                                .child(
                                    Button::new("sync-submit-passphrase-change")
                                        .compact()
                                        .primary()
                                        .disabled(busy)
                                        .label(if changing {
                                            crate::locale::text("更新中…", "Updating…")
                                        } else {
                                            crate::locale::text("更新同步口令", "Update passphrase")
                                        })
                                        .on_click(cx.listener(|panel, _: &ClickEvent, _, cx| {
                                            panel.submit_passphrase_change(cx);
                                        })),
                                ),
                        ),
                )
            })
            .when_some(self.sync_panel.passphrase_error.clone(), |card, err| {
                card.child(
                    div()
                        .w_full()
                        .px(theme.metrics.panel_padding)
                        .pb(theme.metrics.panel_padding)
                        .child(sync_note(err, theme.error, theme)),
                )
            })
            .when_some(self.sync_panel.passphrase_message.clone(), |card, msg| {
                card.child(
                    div()
                        .w_full()
                        .px(theme.metrics.panel_padding)
                        .pb(theme.metrics.panel_padding)
                        .child(sync_note(msg, theme.success, theme)),
                )
            })
    }

    /// Secondary folding area: This area serves as the entry point for the configuration directory, and also houses the `vault-key.toml` emergency recovery editor. It remains folded in normal circumstances.
    ///
    /// @author kongweiguang
    fn render_workspace_and_key_disclosure(
        &self,
        status: Option<&SyncStatusSnapshot>,
        theme: ThemeTokens,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let expanded = self.sync_panel.show_key_section;
        let key_service_missing = self.vault_keys.is_none();
        let directory_pending = matches!(
            self.recovery_directory_status.as_ref(),
            Some(RecoveryDirectoryStatus::Requesting)
        );
        let directory_error = match self.recovery_directory_status.as_ref() {
            Some(RecoveryDirectoryStatus::Failed(message)) => Some(message.clone()),
            _ => None,
        };
        let loading_fallback = crate::locale::text("正在读取…", "Loading…");
        let root_path = status
            .map(|s| s.workspace_root.as_str())
            .unwrap_or(loading_fallback.as_ref());
        let key_path = status
            .map(|s| s.vault_key_path.as_str())
            .unwrap_or(loading_fallback.as_ref());
        let key_editor_disabled = key_service_missing || self.connectivity.key_loading;
        let key_editor_height = self.connectivity.key_document_height;
        let panel_entity = cx.entity().downgrade();

        let key_resize_handle = div()
            .id("workspace-sync-key-resize-handle")
            .absolute()
            .right(px(2.))
            .bottom(px(2.))
            .w(px(14.))
            .h(px(14.))
            .flex()
            .items_center()
            .justify_center()
            .when(!key_editor_disabled, |handle| {
                handle
                    .child(key_resize_input_events(panel_entity, theme.border))
                    .cursor_row_resize()
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|panel, event: &MouseDownEvent, _, cx| {
                            panel
                                .connectivity
                                .begin_key_document_resize(event.position.y.as_f32());
                            cx.notify();
                        }),
                    )
            });

        settings_group(theme)
            .child(
                div()
                    .w_full()
                    .px(theme.metrics.panel_padding)
                    .py(theme.metrics.gap * 1.15)
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .justify_between()
                    .gap(theme.metrics.gap)
                    .child(
                        div()
                            .flex_1()
                            .min_w(rems(12.))
                            .flex()
                            .items_center()
                            .gap(theme.metrics.gap)
                            .child(
                                Icon::new(IconName::FileKey)
                                    .size(theme.metrics.icon_size)
                                    .text_color(theme.muted)
                                    .flex_shrink_0(),
                            )
                            .child(
                                div()
                                    .text_size(theme.text_sm)
                                    .font_weight(theme.settings_medium_font_weight())
                                    .text_color(theme.foreground)
                                    .child(crate::locale::text(
                                        "配置目录与本机密钥管理",
                                        "Config directory & local key recovery",
                                    )),
                            ),
                    )
                    .child(
                        div()
                            .flex_shrink_0()
                            .flex()
                            .flex_wrap()
                            .items_center()
                            .gap_2()
                            .child(
                                Button::new("workspace-sync-open-directory")
                                    .compact()
                                    .outline()
                                    .icon(Icon::new(IconName::FolderOpen).size(theme.metrics.icon_size))
                                    .label(crate::locale::text(
                                        "打开配置文件夹",
                                        "Open config folder",
                                    ))
                                    .disabled(
                                        self.configuration_directory.is_none() || directory_pending,
                                    )
                                    .on_click(cx.listener(|panel, _: &ClickEvent, _, cx| {
                                        panel.open_recovery_configuration_directory(cx);
                                    })),
                            )
                            .child(
                                Button::new("sync-toggle-key-disclosure")
                                    .compact()
                                    .custom(super::render_settings::settings_ghost_variant(
                                        theme, cx,
                                    ))
                                    .icon(
                                        Icon::new(if expanded {
                                            IconName::ChevronDown
                                        } else {
                                            IconName::ChevronRight
                                        })
                                        .size(theme.metrics.icon_size),
                                    )
                                    .label(if expanded {
                                        crate::locale::text("收起", "Hide")
                                    } else {
                                        crate::locale::text("高级密钥", "Local key")
                                    })
                                    .on_click(cx.listener(|panel, _: &ClickEvent, _, cx| {
                                        panel.sync_panel.show_key_section =
                                            !panel.sync_panel.show_key_section;
                                        cx.notify();
                                    })),
                            ),
                    ),
            )
            .when_some(directory_error, |card, err| {
                card.child(
                    div()
                        .w_full()
                        .px(theme.metrics.panel_padding)
                        .pb(theme.metrics.panel_padding)
                        .child(sync_note(err, theme.error, theme)),
                )
            })
            .when(expanded, |card| {
                card.child(
                    div()
                        .w_full()
                        .border_t_1()
                        .border_color(theme.border)
                        .p(theme.metrics.panel_padding)
                        .flex()
                        .flex_col()
                        .gap(theme.metrics.gap * 1.25)
                        .child(
                            div()
                                .flex()
                                .flex_col()
                                .gap_1()
                                .child(
                                    div()
                                        .text_size(theme.text_xs)
                                        .font_family("monospace")
                                        .text_color(theme.muted)
                                        .truncate()
                                        .child(format!(
                                            "{}: {root_path}",
                                            crate::locale::text("工作区", "Workspace")
                                        )),
                                )
                                .child(
                                    div()
                                        .id("vault-key-path")
                                        .text_size(theme.text_xs)
                                        .font_family("monospace")
                                        .text_color(theme.muted)
                                        .truncate()
                                        .child(format!(
                                            "{}: {key_path}",
                                            crate::locale::text("本机密钥", "Local key")
                                        )),
                                ),
                        )
                        .child(
                            div()
                                .w_full()
                                .relative()
                                .child(
                                    Textarea::new(&self.connectivity.key_document)
                                        .bg(theme.code_surface())
                                        .border_color(theme.border)
                                        .rounded(theme.control_radius)
                                        .font_family("monospace")
                                        .text_size(theme.text_xs)
                                        .line_height(px(20.))
                                        .min_h(px(200.))
                                        .h(px(key_editor_height))
                                        .w_full()
                                        .disabled(key_editor_disabled)
                                        .aria_label(crate::locale::text(
                                            "密钥文件内容",
                                            "Key file content",
                                        )),
                                )
                                .child(key_resize_handle),
                        )
                        .child(
                            div()
                                .w_full()
                                .flex()
                                .flex_wrap()
                                .items_center()
                                .justify_between()
                                .gap(theme.metrics.gap)
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w(rems(12.))
                                        .text_size(theme.text_xs)
                                        .text_color(theme.muted)
                                        .child(crate::locale::text(
                                            "仅用于应急密钥恢复：保存前会校验 TOML 与解密一致性，失败不会覆盖原文件。",
                                            "Emergency recovery only: validates TOML and vault decryption before writing.",
                                        )),
                                )
                                .child(
                                    Button::new("workspace-sync-key-save")
                                        .compact()
                                        .outline()
                                        .icon(Icon::new(IconName::Save).size(theme.metrics.icon_size))
                                        .label(if self.connectivity.key_saving {
                                            crate::locale::text("保存中…", "Saving…")
                                        } else {
                                            crate::locale::text("保存密钥文件", "Save key file")
                                        })
                                        .disabled(
                                            key_service_missing
                                                || self.connectivity.key_loading
                                                || self.connectivity.key_saving
                                                || self.connectivity.sync_running
                                                || self.sync_loading,
                                        )
                                        .on_click(cx.listener(|panel, _: &ClickEvent, _, cx| {
                                            let workspace_sync_loading = panel.sync_loading;
                                            panel.connectivity.save_key(
                                                panel.vault_keys.clone(),
                                                workspace_sync_loading,
                                                cx,
                                            );
                                        })),
                                ),
                        )
                        .when_some(self.connectivity.key_error.clone(), |inner, err| {
                            inner.child(sync_note(err, theme.error, theme))
                        })
                        .when_some(self.connectivity.key_status.clone(), |inner, msg| {
                            inner.child(sync_note(msg, theme.success, theme))
                        }),
                )
            })
    }
}

/// The placeholder is used when entering the synchronization page for the first time to read `sync/config.toml` on the local machine. This prevents the already configured users from seeing a flashing screen during the boot process.
///
/// @author kongweiguang
fn render_sync_initial_loading(theme: ThemeTokens) -> impl IntoElement {
    sync_card(theme).child(
        div()
            .flex()
            .items_center()
            .gap_2()
            .text_size(theme.text_xs)
            .text_color(theme.muted)
            .child(
                Icon::new(IconName::RefreshCw)
                    .size(theme.metrics.icon_size)
                    .text_color(theme.muted),
            )
            .child(crate::locale::text(
                "正在读取同步状态…",
                "Loading sync status…",
            )),
    )
}

/// Synchronized pages are grouped together in containers. The `settings_group` semantic styling and rounded corners are reused, along with standard padding values.
///
/// @author kongweiguang
pub(super) fn sync_card(theme: ThemeTokens) -> gpui_kit::Div {
    settings_group(theme)
        .p(theme.metrics.panel_padding)
        .gap(theme.metrics.gap * 1.5)
}

/// Synchronize the label of form fields with the global `settings_field`, using a secondary font size and weight that matches those settings.
///
/// @author kongweiguang
pub(super) fn field_label(text: impl Into<SharedString>, theme: ThemeTokens) -> impl IntoElement {
    settings_field_label(text, theme)
}

/// The input fields for synchronized forms are labeled and arranged in a way that ensures they align precisely with other fields within the multi-column grid.
///
/// @author kongweiguang
pub(super) fn labeled_input(
    label: impl Into<SharedString>,
    input: impl IntoElement,
    theme: ThemeTokens,
) -> impl IntoElement {
    settings_field(label, input, None, theme)
}

/// Lightweight checkbox rows embedded within the form body. These rows can be reused for individual checkboxes on wizard pages with S3 Path-Style format, preventing unnecessary repetition of padding elements.
///
/// @author kongweiguang
pub(super) fn toggle_row(
    id: &'static str,
    title: impl Into<SharedString>,
    description: impl Into<SharedString>,
    checked: bool,
    disabled: bool,
    theme: ThemeTokens,
    on_click: impl Fn(&bool, &mut Window, &mut gpui_kit::App) + 'static,
) -> impl IntoElement {
    let title: SharedString = title.into();
    let accessibility_label = title.clone();
    div()
        .w_full()
        .flex()
        .items_center()
        .justify_between()
        .gap(theme.metrics.gap)
        .child(
            div()
                .flex_1()
                .min_w(px(0.))
                .flex()
                .flex_col()
                .gap(px(2.))
                .child(
                    div()
                        .text_size(theme.text_sm)
                        .font_weight(theme.settings_medium_font_weight())
                        .text_color(theme.foreground)
                        .child(title),
                )
                .child(
                    div()
                        .text_size(theme.text_xs)
                        .text_color(theme.muted)
                        .child(description.into()),
                ),
        )
        .child(
            Switch::new(id)
                .checked(checked)
                .disabled(disabled)
                .accessibility_label(accessibility_label)
                .on_click(on_click),
        )
}

/// The synchronization service does not include any prompts for shared resources. The guidance page shares the same source as the working state to avoid any discrepancies in wording.
///
/// @author kongweiguang
pub(super) fn sync_service_unavailable_text() -> SharedString {
    crate::locale::text(
        "数据同步服务未由应用装配。",
        "The data sync service is unavailable.",
    )
}

/// The shared boot message from the last synchronization attempt is unclear. The boot page and the working state share the same source of information.
///
/// @author kongweiguang
pub(super) fn sync_outcome_unknown_text() -> SharedString {
    crate::locale::text(
        "上次同步结果尚未确认；请先点击「核对状态」确认远端与本地一致，再继续同步。",
        "The previous sync outcome is unknown. Click Verify status before syncing again.",
    )
}

/// The results of single synchronization operations are mapped into unified status indicators within a page.
///
/// @author kongweiguang
pub(super) fn sync_run_result(
    summary: &str,
    outcome: SyncOutcome,
    theme: ThemeTokens,
) -> gpui_kit::Div {
    let (icon, color) = match outcome {
        SyncOutcome::Succeeded | SyncOutcome::NoChanges => (IconName::Check, theme.success),
        SyncOutcome::Conflict | SyncOutcome::OutcomeUnknown => (IconName::CircleAlert, theme.error),
        SyncOutcome::Cancelled | SyncOutcome::Blocked => (IconName::TriangleAlert, theme.warning),
    };
    settings_inline_notice(icon, summary.to_owned(), color, theme)
}

/// The icon hints within the synchronization page are automatically matched based on semantic colors, ensuring they follow the same style as those set in the overall settings page.
///
/// @author kongweiguang
pub(super) fn sync_note(
    text: impl Into<SharedString>,
    color: Hsla,
    theme: ThemeTokens,
) -> gpui_kit::Div {
    let icon = if color == theme.error {
        IconName::CircleAlert
    } else if color == theme.warning {
        IconName::TriangleAlert
    } else if color == theme.success {
        IconName::Check
    } else {
        IconName::Info
    };
    settings_inline_notice(icon, text, color, theme)
}

fn entity_kind_label(kind: SyncEntityKind) -> SharedString {
    match kind {
        SyncEntityKind::Host => crate::locale::text("主机", "Host"),
        SyncEntityKind::LocalHost => crate::locale::text("本地主机", "Local host"),
        SyncEntityKind::HostGroups => crate::locale::text("主机分组", "Host groups"),
        SyncEntityKind::Credential => crate::locale::text("凭据", "Credential"),
        SyncEntityKind::Snippet => crate::locale::text("片段", "Snippet"),
        SyncEntityKind::Workflow => crate::locale::text("工作流", "Workflow"),
        SyncEntityKind::Profile => crate::locale::text("终端模板", "Profile"),
        SyncEntityKind::Settings => crate::locale::text("设置", "Settings"),
    }
}

fn short_timestamp(rfc3339: &str) -> String {
    rfc3339
        .get(..19)
        .map(|s| s.replace('T', " "))
        .unwrap_or_else(|| rfc3339.to_owned())
}

/// Draw a native resize handle at the bottom right corner of the textarea, and register cross-hitbox dragging events during the painting phase.
fn key_resize_input_events(
    panel: WeakEntity<PreferencesPanel>,
    grip_color: Hsla,
) -> impl IntoElement {
    canvas(
        |_, _, _| (),
        move |bounds, _, window, _| {
            for offset in [2.0_f32, 5.0, 8.0] {
                let mut grip = PathBuilder::stroke(px(1.));
                grip.move_to(point(bounds.left() + px(offset), bounds.bottom() - px(1.)));
                grip.line_to(point(bounds.right() - px(1.), bounds.bottom() - px(offset)));
                if let Ok(path) = grip.build() {
                    window.paint_path(path, grip_color);
                }
            }

            let move_panel = panel.clone();
            window.on_mouse_event(move |event: &MouseMoveEvent, phase, _, app| {
                if !phase.bubble() {
                    return;
                }
                let _ = move_panel.update(app, |panel, cx| {
                    let changed = if event.dragging() {
                        panel
                            .connectivity
                            .resize_key_document(event.position.y.as_f32())
                    } else {
                        panel.connectivity.finish_key_document_resize()
                    };
                    if changed {
                        cx.notify();
                    }
                });
            });

            let up_panel = panel.clone();
            window.on_mouse_event(move |event: &MouseUpEvent, phase, _, app| {
                if !phase.bubble() || event.button != MouseButton::Left {
                    return;
                }
                let _ = up_panel.update(app, |panel, cx| {
                    if panel.connectivity.finish_key_document_resize() {
                        cx.notify();
                    }
                });
            });
        },
    )
    .absolute()
    .inset_0()
}

#[cfg(test)]
#[path = "../../../tests/unit/preferences_sync_ui.rs"]
mod sync_ui_tests;
