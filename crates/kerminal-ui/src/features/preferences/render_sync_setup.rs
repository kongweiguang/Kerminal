//! "First-time onboarding / edit connection" wizard views for end-to-end encrypted configuration sync.
//!
//! Split out of `render_sync.rs` to keep each view file single-purpose and structurally simple;
//! supports narrow single-column / wide two-column responsive grids, a choice of WebDAV / S3 (with Path-Style toggle) / sync folder,
//! connectivity and remote-space auto probing, plus high-entropy recovery-code plaintext display and one-click copy.
//!
//! @author kongweiguang

use gpui_kit::{
    ClickEvent, Context, FontWeight, IntoElement, SharedString,
    assets::IconName,
    component::{
        Disableable, Icon, Selectable as _,
        button::{Button, ButtonGroup, ButtonVariants},
        input::InputContentType,
    },
    div,
    prelude::*,
    px, rems,
};
use kerminal_application::configuration_sync::{
    SyncBackendKind, SyncOutcome, SyncProbeResult, SyncRunReport, SyncStatusSnapshot,
};

use crate::theme::ThemeTokens;

use super::{
    panel::PreferencesPanel,
    render_settings::settings_input,
    render_sync::{
        field_label, labeled_input, sync_backend_icon, sync_card, sync_note,
        sync_outcome_unknown_text, sync_run_result, sync_service_unavailable_text, toggle_row,
    },
};

/// The single resolved result of the inline feedback slot at the bottom of the onboarding/edit sync connection card (at most one entry by strict priority).
///
/// @author kongweiguang
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum SyncSetupFeedback {
    Error(SharedString),
    Warning(SharedString),
    RunResult {
        summary: String,
        outcome: SyncOutcome,
    },
    ProbeSuccess(SharedString),
}

/// Pick the single feedback most needing user attention from multiple state groups by strict priority, avoiding contradictory hints coexisting.
///
/// Priority order:
/// 1. `service_missing` (sync service not assembled)
/// 2. `sync_error` (commit-phase errors of enable/save/sync etc.)
/// 3. `probe_error` (test-connection errors)
/// 4. `sync_outcome_unknown` (last sync outcome unknown; verification required first)
/// 5. `sync_run_result` (single sync run report)
/// 6. `probe_result` (test-connection success hint)
///
/// Deliberately do not clear `probe_result` when `sync_error` occurs, preserving the `remote_initialized`
/// passphrase-hint semantics; here only the stale green probe-success bar is suppressed when higher-priority feedback exists.
/// When `sync_outcome_unknown` is true and the receipt itself is an `OutcomeUnknown` report with concrete details,
/// reuse `report.summary` in warning color, both preserving the concrete reasons "remote manifest / local application / key envelope"
/// and staying consistent with the level-4 warning semantics; without a concrete summary, present the page's truly executable action depending on whether sync is enabled.
///
/// @author kongweiguang
pub(super) fn resolve_sync_setup_feedback(
    configured_enabled: bool,
    service_missing: bool,
    sync_error: Option<&str>,
    probe_error: Option<&str>,
    sync_outcome_unknown: bool,
    sync_run_result: Option<&SyncRunReport>,
    probe_result: Option<&SyncProbeResult>,
) -> Option<SyncSetupFeedback> {
    if service_missing {
        return Some(SyncSetupFeedback::Error(sync_service_unavailable_text()));
    }
    if let Some(error) = sync_error {
        return Some(SyncSetupFeedback::Error(SharedString::from(
            error.to_owned(),
        )));
    }
    if let Some(error) = probe_error {
        return Some(SyncSetupFeedback::Error(SharedString::from(
            error.to_owned(),
        )));
    }
    if sync_outcome_unknown {
        let message = sync_run_result
            .filter(|report| {
                report.outcome == SyncOutcome::OutcomeUnknown && !report.summary.trim().is_empty()
            })
            .map(|report| SharedString::from(report.summary.clone()))
            .unwrap_or_else(|| {
                if configured_enabled {
                    sync_outcome_unknown_text()
                } else {
                    crate::locale::text(
                        "上次启用同步结果尚未确认；请先点击「测试连接」检查远端状态，再重新启用同步。",
                        "The previous setup outcome is unknown. Click Test connection to check remote state before trying again.",
                    )
                }
            });
        return Some(SyncSetupFeedback::Warning(message));
    }
    if let Some(report) = sync_run_result {
        return Some(SyncSetupFeedback::RunResult {
            summary: report.summary.clone(),
            outcome: report.outcome,
        });
    }
    probe_result
        .map(|probe| SyncSetupFeedback::ProbeSuccess(SharedString::from(probe.summary.clone())))
}

/// Render the single inline feedback bar directly above the bottom buttons of the onboarding/edit sync connection card; takes no space when there is no feedback.
///
/// @author kongweiguang
fn render_sync_setup_feedback(
    feedback: Option<SyncSetupFeedback>,
    theme: ThemeTokens,
) -> Option<impl IntoElement> {
    let feedback = feedback?;
    let (selector, notice) = match feedback {
        SyncSetupFeedback::Error(message) => (
            "sync-setup-feedback-error",
            sync_note(message, theme.error, theme),
        ),
        SyncSetupFeedback::Warning(message) => (
            "sync-setup-feedback-warning",
            sync_note(message, theme.warning, theme),
        ),
        SyncSetupFeedback::RunResult { summary, outcome } => (
            "sync-setup-feedback-result",
            sync_run_result(&summary, outcome, theme),
        ),
        SyncSetupFeedback::ProbeSuccess(message) => (
            "sync-setup-feedback-probe-success",
            sync_note(message, theme.success, theme),
        ),
    };
    Some(
        div()
            .id("sync-setup-feedback")
            .debug_selector(|| "sync-setup-feedback".into())
            .w_full()
            .min_w(px(0.))
            .child(notice.id(selector).debug_selector(move || selector.into())),
    )
}

impl PreferencesPanel {
    /// Onboarding configuration and edit-connection card: pick backend -> fill connection info + test connection -> passphrase/recovery code -> enable and sync.
    ///
    /// @author kongweiguang
    pub(super) fn render_sync_setup_card(
        &self,
        status: Option<&SyncStatusSnapshot>,
        configured_enabled: bool,
        service_missing: bool,
        medium_layout: bool,
        theme: ThemeTokens,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let busy =
            self.connectivity.sync_running || self.sync_loading || self.connectivity.key_saving;
        let probing = self.sync_panel.probing;
        let selected_kind = self.sync_panel.selected_kind;
        let writable = status.is_none_or(|s| s.writable);
        let remote_initialized = self
            .sync_panel
            .probe_result
            .as_ref()
            .is_some_and(|p| p.remote_initialized);
        let generated_code = self
            .sync_panel
            .generated_recovery_code
            .as_ref()
            .map(|c| c.as_str().to_owned());
        let copied_code = self.sync_panel.copied_recovery_code;
        let cols = if medium_layout { 2 } else { 1 };

        let provider_caption = match selected_kind {
            SyncBackendKind::WebDav => crate::locale::text(
                "兼容坚果云、群晖 / 飞牛 NAS、Nextcloud 等标准 WebDAV 服务。",
                "Works with Nutstore, Synology/NAS, Nextcloud, and any standard WebDAV server.",
            ),
            SyncBackendKind::S3 => crate::locale::text(
                "兼容 Cloudflare R2、AWS S3、阿里云 OSS、腾讯云 COS 与自建 MinIO。",
                "Works with Cloudflare R2, AWS S3, Aliyun OSS, Tencent COS, and self-hosted MinIO.",
            ),
            SyncBackendKind::Folder => crate::locale::text(
                "配合 iCloud Drive、OneDrive、Dropbox 或 Syncthing；仅写入加密同步包，不暴露运行态或明文密钥。",
                "Use with iCloud Drive, OneDrive, Dropbox, or Syncthing; only encrypted sync bundles are stored here.",
            ),
        };

        let mut card = sync_card(theme)
            .child(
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
                                    .text_size(theme.text_sm)
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(theme.foreground)
                                    .child(if configured_enabled {
                                        crate::locale::text("编辑同步连接", "Edit sync connection")
                                    } else {
                                        crate::locale::text("连接同步存储", "Connect sync storage")
                                    }),
                            )
                            .child(
                                div()
                                    .text_size(theme.text_xs)
                                    .text_color(theme.muted)
                                    .child(crate::locale::text(
                                        "使用您自己的存储服务端到端加密同步主机、凭据、设置、片段与工作流，数据全程不经过任何第三方服务器。",
                                        "End-to-end encrypted sync for hosts, credentials, settings, snippets, and workflows using your own storage.",
                                    )),
                            ),
                    )
                    .when(configured_enabled, |header| {
                        header.child(
                            Button::new("sync-cancel-edit-config")
                                .compact()
                                .outline()
                                .label(crate::locale::text("返回状态", "Back"))
                                .disabled(busy || probing)
                                .on_click(cx.listener(|panel, _: &ClickEvent, _, cx| {
                                    panel.sync_panel.editing_config = false;
                                    panel.sync_panel.probe_result = None;
                                    panel.sync_panel.probe_error = None;
                                    panel.sync_error = None;
                                    cx.notify();
                                })),
                        )
                    }),
            )
            // 1. Clean segmented provider selection (no verbose parentheses; a one-line clear explanation below)
            .child(
                div()
                    .w_full()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .child(field_label(
                        crate::locale::text("存储方式", "Storage provider"),
                        theme,
                    ))
                    .child(
                        ButtonGroup::new("sync-backend-kind-group")
                            .compact()
                            .child(
                                Button::new("sync-kind-webdav")
                                    .compact()
                                    .selected(selected_kind == SyncBackendKind::WebDav)
                                    .disabled(busy || probing)
                                    .icon(
                                        Icon::new(sync_backend_icon(SyncBackendKind::WebDav))
                                            .size(theme.text_sm),
                                    )
                                    .label("WebDAV")
                                    .on_click(cx.listener(|panel, _: &ClickEvent, _, cx| {
                                        panel.select_sync_backend_kind(SyncBackendKind::WebDav, cx);
                                    })),
                            )
                            .child(
                                Button::new("sync-kind-s3")
                                    .compact()
                                    .selected(selected_kind == SyncBackendKind::S3)
                                    .disabled(busy || probing)
                                    .icon(
                                        Icon::new(sync_backend_icon(SyncBackendKind::S3))
                                            .size(theme.text_sm),
                                    )
                                    .label(crate::locale::text("S3 存储", "S3 Compatible"))
                                    .on_click(cx.listener(|panel, _: &ClickEvent, _, cx| {
                                        panel.select_sync_backend_kind(SyncBackendKind::S3, cx);
                                    })),
                            )
                            .child(
                                Button::new("sync-kind-folder")
                                    .compact()
                                    .selected(selected_kind == SyncBackendKind::Folder)
                                    .disabled(busy || probing)
                                    .icon(
                                        Icon::new(sync_backend_icon(SyncBackendKind::Folder))
                                            .size(theme.text_sm),
                                    )
                                    .label(crate::locale::text("同步文件夹", "Sync Folder"))
                                    .on_click(cx.listener(|panel, _: &ClickEvent, _, cx| {
                                        panel.select_sync_backend_kind(SyncBackendKind::Folder, cx);
                                    })),
                            ),
                    )
                    .child(
                        div()
                            .text_size(theme.text_xs)
                            .text_color(theme.muted)
                            .child(provider_caption),
                    ),
            );

        // 2. Render the minimal responsive form per selected backend
        card = match selected_kind {
            SyncBackendKind::WebDav => {
                let password_label = if configured_enabled {
                    crate::locale::text(
                        "密码 / 应用专用密码（留空沿用已保存）",
                        "Password / App password (leave blank to keep saved)",
                    )
                } else {
                    crate::locale::text("密码 / 应用专用密码", "Password / App password")
                };
                card.child(
                    div()
                        .w_full()
                        .flex()
                        .flex_col()
                        .gap(theme.metrics.gap * 1.25)
                        .child(labeled_input(
                            crate::locale::text("服务器地址", "Server URL"),
                            settings_input(&self.sync_panel.webdav_url, theme)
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
                                .child(
                                    div().min_w(px(0.)).child(labeled_input(
                                        crate::locale::text("用户名", "Username"),
                                        settings_input(&self.sync_panel.webdav_username, theme)
                                            .disabled(busy)
                                            .w_full(),
                                        theme,
                                    )),
                                )
                                .child(
                                    div().min_w(px(0.)).child(labeled_input(
                                        password_label,
                                        settings_input(&self.sync_panel.webdav_password, theme)
                                            .mask_toggle()
                                            .content_type(InputContentType::Password)
                                            .disabled(busy)
                                            .w_full(),
                                        theme,
                                    )),
                                ),
                        )
                        .child(labeled_input(
                            crate::locale::text("远端目录", "Remote folder"),
                            settings_input(&self.sync_panel.webdav_path, theme)
                                .disabled(busy)
                                .w_full(),
                            theme,
                        )),
                )
            }
            SyncBackendKind::S3 => {
                let secret_label = if configured_enabled {
                    crate::locale::text(
                        "Secret Access Key（留空沿用已保存）",
                        "Secret Access Key (leave blank to keep saved)",
                    )
                } else {
                    crate::locale::text("Secret Access Key", "Secret Access Key")
                };
                card.child(
                    div()
                        .w_full()
                        .flex()
                        .flex_col()
                        .gap(theme.metrics.gap * 1.25)
                        .child(labeled_input(
                            crate::locale::text("Endpoint 地址", "Endpoint URL"),
                            settings_input(&self.sync_panel.s3_endpoint, theme)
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
                                    crate::locale::text("Bucket 名称", "Bucket"),
                                    settings_input(&self.sync_panel.s3_bucket, theme)
                                        .disabled(busy)
                                        .w_full(),
                                    theme,
                                )))
                                .child(div().min_w(px(0.)).child(labeled_input(
                                    crate::locale::text("Region", "Region"),
                                    settings_input(&self.sync_panel.s3_region, theme)
                                        .disabled(busy)
                                        .w_full(),
                                    theme,
                                ))),
                        )
                        .child(
                            div()
                                .w_full()
                                .grid()
                                .grid_cols(cols)
                                .gap(theme.metrics.gap * 1.25)
                                .child(div().min_w(px(0.)).child(labeled_input(
                                    crate::locale::text("Access Key ID", "Access Key ID"),
                                    settings_input(&self.sync_panel.s3_access_key, theme)
                                        .disabled(busy)
                                        .w_full(),
                                    theme,
                                )))
                                .child(div().min_w(px(0.)).child(labeled_input(
                                    secret_label,
                                    settings_input(&self.sync_panel.s3_secret_key, theme)
                                        .mask_toggle()
                                        .content_type(InputContentType::Password)
                                        .disabled(busy)
                                        .w_full(),
                                    theme,
                                ))),
                        )
                        .child(labeled_input(
                            crate::locale::text("路径前缀", "Key prefix"),
                            settings_input(&self.sync_panel.s3_prefix, theme)
                                .disabled(busy)
                                .w_full(),
                            theme,
                        ))
                        .child(toggle_row(
                            "sync-s3-force-path-style",
                            crate::locale::text("路径风格访问（Path-Style）", "Path-style access"),
                            crate::locale::text(
                                "MinIO / Cloudflare R2 建议开启；阿里云 OSS / AWS S3 请关闭以使用虚拟主机域名。",
                                "Enable for MinIO / Cloudflare R2; disable for Aliyun OSS / AWS S3 virtual-hosted URLs.",
                            ),
                            self.sync_panel.s3_force_path_style,
                            busy || probing,
                            theme,
                            cx.listener(|panel, checked: &bool, _, cx| {
                                panel.set_s3_force_path_style(*checked, cx);
                            }),
                        )),
                )
            }
            SyncBackendKind::Folder => card.child(
                div()
                    .w_full()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .child(field_label(
                        crate::locale::text("同步文件夹路径", "Sync folder path"),
                        theme,
                    ))
                    .child(
                        div()
                            .w_full()
                            .flex()
                            .items_center()
                            .gap_2()
                            .child(
                                div().flex_1().min_w(px(0.)).child(
                                    settings_input(&self.sync_panel.folder_path, theme)
                                        .disabled(busy)
                                        .w_full(),
                                ),
                            )
                            .child(
                                Button::new("sync-pick-folder")
                                    .compact()
                                    .outline()
                                    .icon(
                                        Icon::new(IconName::FolderOpen)
                                            .size(theme.metrics.icon_size),
                                    )
                                    .label(crate::locale::text("选择文件夹…", "Browse…"))
                                    .disabled(busy || service_missing)
                                    .on_click(cx.listener(|panel, _: &ClickEvent, _, cx| {
                                        panel.pick_sync_folder(cx);
                                    })),
                            ),
                    ),
            ),
        };

        // 3. End-to-end encryption passphrase / recovery code
        let passphrase_hint = if remote_initialized {
            crate::locale::text(
                "检测到远端已有同步数据，请输入原同步口令或恢复码以自动解锁并对齐本机凭据库。",
                "Existing encrypted data detected. Enter your sync passphrase or recovery code to unlock and merge.",
            )
        } else if configured_enabled {
            crate::locale::text(
                "仅更换连接配置或迁移至新远端时可留空，以沿用当前同步口令。",
                "Leave blank to keep your existing sync passphrase when updating connection details.",
            )
        } else {
            crate::locale::text(
                "所有主机、凭据与配置上传前均用此口令端到端加密。无中心服务器可找回，请妥善保存口令或恢复码。",
                "All data is end-to-end encrypted before upload. Keep this passphrase or recovery code safe; there is no cloud recovery.",
            )
        };

        let feedback = resolve_sync_setup_feedback(
            configured_enabled,
            service_missing,
            self.sync_error.as_deref(),
            self.sync_panel.probe_error.as_deref(),
            self.sync_outcome_unknown,
            self.connectivity.sync_run_result.as_ref(),
            self.sync_panel.probe_result.as_ref(),
        );

        card = card
            .child(
                div()
                    .w_full()
                    .pt(theme.metrics.gap * 1.25)
                    .border_t_1()
                    .border_color(theme.border)
                    .flex()
                    .flex_col()
                    .gap_2()
                    .child(
                        div()
                            .w_full()
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap_2()
                            .child(field_label(
                                crate::locale::text(
                                    "端到端加密口令 / 恢复码",
                                    "Encryption passphrase / Recovery code",
                                ),
                                theme,
                            ))
                            .when(!remote_initialized, |header| {
                                header.child(
                                    Button::new("sync-generate-recovery-code")
                                        .compact()
                                        .custom(super::render_settings::settings_ghost_variant(
                                            theme, cx,
                                        ))
                                        .icon(Icon::new(IconName::KeyRound).size(theme.metrics.icon_size))
                                        .label(crate::locale::text("生成恢复码", "Generate code"))
                                        .disabled(busy || service_missing)
                                        .on_click(cx.listener(|panel, _: &ClickEvent, _, cx| {
                                            panel.generate_sync_recovery_code(cx);
                                        })),
                                )
                            }),
                    )
                    .child(
                        settings_input(&self.sync_panel.passphrase, theme)
                            .mask_toggle()
                            .content_type(InputContentType::Password)
                            .disabled(busy)
                            .w_full(),
                    )
                    .when_some(generated_code, |section, code| {
                        section.child(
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
                                        .flex()
                                        .flex_col()
                                        .gap_0p5()
                                        .child(
                                            div()
                                                .text_size(theme.text_xs)
                                                .font_family("monospace")
                                                .text_color(theme.foreground)
                                                .child(code),
                                        )
                                        .child(
                                            div()
                                                .text_size(theme.text_xs)
                                                .text_color(theme.warning)
                                                .child(crate::locale::text(
                                                    "请立即复制保存此恢复码，启用同步后将不再明文显示。",
                                                    "Save this recovery code now; it will not be shown in plaintext after setup.",
                                                )),
                                        ),
                                )
                                .child(
                                    Button::new("sync-copy-recovery-code")
                                        .compact()
                                        .outline()
                                        .icon(
                                            Icon::new(if copied_code {
                                                IconName::Check
                                            } else {
                                                IconName::Copy
                                            })
                                            .size(theme.metrics.icon_size),
                                        )
                                        .label(if copied_code {
                                            crate::locale::text("已复制", "Copied")
                                        } else {
                                            crate::locale::text("复制恢复码", "Copy code")
                                        })
                                        .on_click(cx.listener(|panel, _: &ClickEvent, _, cx| {
                                            panel.copy_generated_recovery_code(cx);
                                        })),
                                ),
                        )
                    })
                    .child(
                        div()
                            .text_size(theme.text_xs)
                            .text_color(if remote_initialized {
                                theme.accent
                            } else {
                                theme.muted
                            })
                            .child(passphrase_hint),
                    ),
            )
            // Unified inline feedback slot (at most one entry by strict priority directly above the action row)
            .when_some(render_sync_setup_feedback(feedback, theme), |c, banner| {
                c.child(banner)
            })
            // 4. Bottom explicit action row
            .child(
                div()
                    .id("sync-setup-actions")
                    .debug_selector(|| "sync-setup-actions".into())
                    .w_full()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .pt_1()
                    .child(
                        Button::new("sync-probe-connection")
                            .compact()
                            .outline()
                            .icon(Icon::new(IconName::Activity).size(theme.metrics.icon_size))
                            .label(if probing {
                                crate::locale::text("测试中…", "Testing…")
                            } else {
                                crate::locale::text("测试连接", "Test connection")
                            })
                            .disabled(busy || probing || service_missing)
                            .on_click(cx.listener(|panel, _: &ClickEvent, _, cx| {
                                panel.probe_sync_connection(cx);
                            })),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .when(busy || probing, |row| {
                                row.child(
                                    Button::new("sync-setup-cancel-active")
                                        .debug_selector(|| "sync-setup-cancel-active".into())
                                        .compact()
                                        .outline()
                                        .label(crate::locale::text("取消", "Cancel"))
                                        .on_click(cx.listener(|panel, _: &ClickEvent, _, cx| {
                                            panel.cancel_workspace_sync(cx);
                                        })),
                                )
                            })
                            .child(
                                Button::new("sync-setup-submit")
                                    .compact()
                                    .primary()
                                    .icon(Icon::new(IconName::RefreshCw).size(theme.metrics.icon_size))
                                    .label(if busy {
                                        crate::locale::text("同步中…", "Syncing…")
                                    } else if configured_enabled {
                                        crate::locale::text("保存并同步", "Save and sync")
                                    } else {
                                        crate::locale::text("启用并同步", "Enable and sync")
                                    })
                                    .disabled(busy || probing || !writable || service_missing)
                                    .on_click(cx.listener(|panel, _: &ClickEvent, _, cx| {
                                        panel.submit_sync_setup(cx);
                                    })),
                            ),
                    ),
            );

        card
    }
}
