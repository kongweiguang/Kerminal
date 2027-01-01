//! It combines navigation, host summary information, and details of available operations into a single graphical interface.
//!
//! @author kongweiguang

use gpui_kit::{
    AnyElement, ClickEvent, Context, Focusable, InteractiveElement as _, IntoElement, Render,
    StatefulInteractiveElement as _, Window,
    component::{
        Disableable, FocusTrapElement as _, Sizable as _,
        button::{Button, ButtonVariants},
        checkbox::Checkbox,
        input::Input,
    },
    div,
    prelude::*,
    px, rems,
};
use kerminal_application::connections::management::ManagedHost;
use kerminal_application::preferences::VersionedProfile;
use kerminal_domain::preferences::{ConfigurationMode, TerminalProfile};

use crate::theme::ThemeTokens;
use crate::ui_button::icon_button;

use super::{
    external::{render_external_password_prompt, render_external_username_prompt},
    form_render::render_editor,
    panel::ConnectionsPanel,
};

impl ConnectionsPanel {
    /// When there is no editor, the Root directly handles all confirmation layers that have been
    /// elevated to Root mode (deletion of remote/local hosts, group deletion, and external
    /// credentials). There is no need to switch the central workspace to a blank connection page.
    /// The order of layers is the same as that of the Render in the panel. The outermost layer
    /// intercepts clicks and maintains a stable focus trap.
    /// @author kongweiguang
    pub(crate) fn render_root_confirmation_overlay(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let theme = ThemeTokens::current(window, cx);
        let layers = confirmation_layers(self, theme, true, cx);
        (!layers.is_empty()).then(|| {
            div()
                .id("workbench-connections-confirmation-layer")
                .debug_selector(|| "workbench-connections-confirmation-layer".to_owned())
                .absolute()
                .inset_0()
                .occlude()
                .on_click(|_, _, cx| cx.stop_propagation())
                .children(layers)
                .into_any_element()
        })
    }
}

/// The layer types are defined in a fixed order. The “Render” panel includes all layers, while the
/// “Root prompt-only overlay” only includes those layers that can trigger the Root modal state.
/// This prevents accidentally deleting layers that are not part of the Root modal state.
///
/// @author kongweiguang
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum ConnectionsConfirmationLayer {
    HostDeletion,
    GroupDeletion,
    LocalHostDeletion,
    ExternalPassword,
    ExternalUsername,
}

/// Return to the panel of Render in a fixed order, showing all the confirmation layers that should be displayed. The conditions and rendering helpers remain from the same source.
///
/// @author kongweiguang
pub(super) fn confirmation_layer_plan(
    host_deletion: bool,
    group_deletion: bool,
    local_host_deletion: bool,
    external_password: bool,
    external_username: bool,
) -> Vec<ConnectionsConfirmationLayer> {
    let mut layers = Vec::new();
    if host_deletion {
        layers.push(ConnectionsConfirmationLayer::HostDeletion);
    }
    if group_deletion {
        layers.push(ConnectionsConfirmationLayer::GroupDeletion);
    }
    if local_host_deletion {
        layers.push(ConnectionsConfirmationLayer::LocalHostDeletion);
    }
    if external_password {
        layers.push(ConnectionsConfirmationLayer::ExternalPassword);
    }
    if external_username {
        layers.push(ConnectionsConfirmationLayer::ExternalUsername);
    }
    layers
}

/// The Root prompt-only overlay carries all confirmation layers that have been elevated to Root
/// mode: local/remote hosts, group deletion, and two types of external credentials. When switching
/// to other pages, the confirmation remains visible. The Escape function is canceled by the panel.
///
/// @author kongweiguang
pub(super) fn root_confirmation_layer_plan(
    host_deletion: bool,
    group_deletion: bool,
    local_host_deletion: bool,
    external_password: bool,
    external_username: bool,
) -> Vec<ConnectionsConfirmationLayer> {
    confirmation_layer_plan(
        host_deletion,
        group_deletion,
        local_host_deletion,
        external_password,
        external_username,
    )
}

/// The confirmation layer only appears when the target to be deleted is still present in the
/// current rows/groups. The host names and deletion range are directly taken from the pending list,
/// without relying on selected_host. This prevents situations where active=true is true while the
/// confirmation layer is empty, thereby avoiding any hidden modal states.
///
/// @author kongweiguang
fn confirmation_layers(
    panel: &mut ConnectionsPanel,
    theme: ThemeTokens,
    root_only: bool,
    cx: &mut Context<ConnectionsPanel>,
) -> Vec<AnyElement> {
    let plan = if root_only {
        root_confirmation_layer_plan(
            panel.host_deletion_confirmation_visible(),
            panel.group_deletion_confirmation_visible(),
            panel.local_hosts.pending_delete.is_some(),
            panel.pending_external_password.is_some(),
            panel.pending_external_username.is_some(),
        )
    } else {
        confirmation_layer_plan(
            panel.host_deletion_confirmation_visible(),
            panel.group_deletion_confirmation_visible(),
            panel.local_hosts.pending_delete.is_some(),
            panel.pending_external_password.is_some(),
            panel.pending_external_username.is_some(),
        )
    };
    let pending_host_deletion = panel.pending_host_deletion.clone();
    let pending_local_delete = panel.local_hosts.pending_delete.clone();
    plan.into_iter()
        .filter_map(|layer| match layer {
            ConnectionsConfirmationLayer::HostDeletion => {
                let pending = pending_host_deletion.as_ref()?;
                let host = panel
                    .rows
                    .iter()
                    .find(|host| host.id == pending.host_id)
                    .cloned()?;
                Some(render_host_deletion_confirmation(panel, &host, theme, cx))
            }
            ConnectionsConfirmationLayer::GroupDeletion => {
                Some(render_group_deletion_confirmation(panel, theme, cx))
            }
            ConnectionsConfirmationLayer::LocalHostDeletion => {
                let pending = pending_local_delete.as_ref()?;
                Some(render_local_host_deletion_confirmation(
                    panel, pending, theme, cx,
                ))
            }
            ConnectionsConfirmationLayer::ExternalPassword => {
                render_external_password_prompt(panel, theme, cx).map(IntoElement::into_any_element)
            }
            ConnectionsConfirmationLayer::ExternalUsername => {
                render_external_username_prompt(panel, theme, cx).map(IntoElement::into_any_element)
            }
        })
        .collect()
}

impl Render for ConnectionsPanel {
    /// During editing, the form occupies a separate workspace. In normal mode, details of the
    /// remote host are not displayed, and the directory selection remains on the left side. When
    /// there is no editor available, prompts for writing to the unknown local host appear on the
    /// panel popover, preventing loss of the unique entry point after switching selections. Colors
    /// are taken from the Kit global theme to ensure that the editing page maintains the same light
    /// and dark color scheme as the left-side navigation. The groups within the editor are
    /// presented as small popovers at the top layer. The original form elements and drafts are
    /// continuously retained, and Tab keys do not override the current popover. Confirmations for
    /// deleting hosts and groups also appear on the top of the panel, with the popovers positioned
    /// centrally, without participating in the content flow layout.
    /// @author kongweiguang
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = ThemeTokens::current(window, cx);
        let readonly = self.recovery.mode == ConfigurationMode::ReadOnlyRecovery;
        let editing = self.editor_open();
        let editing_group = self.presentation.shows_group_editor();
        let content = if editing {
            render_editor(self, theme, window, cx).into_any_element()
        } else if editing_group {
            render_group_rename_editor(self, readonly, theme, cx).into_any_element()
        } else if let Some(profile) = self
            .local_hosts
            .selected
            .as_ref()
            .map(|row| row.profile.clone())
        {
            render_local_host_details(self, &profile, theme, cx).into_any_element()
        } else if self.local_hosts.loading && self.local_hosts.selected_id.is_some() {
            local_host_loading_state(theme).into_any_element()
        } else {
            empty_selection(theme).into_any_element()
        };
        let body = div()
            .flex_1()
            .min_h(px(0.))
            .flex()
            .overflow_hidden()
            .child(content);

        let mut panel = div()
            .id("connections-panel")
            .capture_key_down(cx.listener(|panel, event, window, cx| {
                panel.handle_confirmation_escape(event, window, cx);
                panel.handle_editor_save_key(event, window, cx);
            }))
            .size_full()
            .relative()
            .flex()
            .flex_col()
            .overflow_hidden()
            .bg(theme.background)
            .text_color(theme.foreground);
        panel = panel.child(body);
        if editing && editing_group {
            let focus_handle = self.group_name_input.read(cx).focus_handle(cx);
            panel = panel.child(
                div()
                    .id("connections-inline-group-overlay")
                    .absolute()
                    .inset_0()
                    .occlude()
                    .p_4()
                    .flex()
                    .items_center()
                    .justify_center()
                    .bg(theme.background.opacity(0.8))
                    .on_click(cx.listener(|panel, _: &ClickEvent, window, cx| {
                        panel.cancel_group_rename(window, cx)
                    }))
                    .child(
                        div()
                            .id("connections-inline-group-card")
                            .w_full()
                            .max_w(rems(32.0))
                            .h(rems(24.0))
                            .max_h_full()
                            .min_h_0()
                            .flex()
                            .flex_col()
                            .rounded_lg()
                            .border_1()
                            .border_color(theme.border)
                            .bg(theme.panel)
                            .on_click(|_, _, cx| cx.stop_propagation())
                            .child(render_group_rename_editor(self, readonly, theme, cx))
                            .focus_trap("connections-inline-group-focus-trap", &focus_handle),
                    ),
            );
        }
        if !editing
            && !editing_group
            && (self.local_hosts.save_outcome_unknown || self.local_hosts.cleanup_pending)
            && self.local_hosts.pending_delete.is_none()
        {
            panel = panel.child(render_local_host_unknown_banner(self, theme, cx));
        }
        if !editing {
            let status = if self.local_hosts.selected.is_some() {
                self.local_hosts
                    .status
                    .clone()
                    .or_else(|| self.status.clone())
            } else {
                self.status.clone()
            };
            panel = panel.child(render_status(status, theme));
        }

        // The confirmation button is integrated into the popover located at the top of the panel.
        // This ensures that the confirmation card no longer participates in the content flow
        // layout, preventing the entire workspace from being displayed as a large popover when the
        // host is not in use. Remote/group/local and external credentials are all kept within the
        // panel’s Render section. The Root component only handles local deletions and subsets of
        // external credentials that trigger a Root modal dialog.
        panel = panel.children(confirmation_layers(self, theme, false, cx));

        panel
    }
}

/// The details of the local host only provide operations related to the host. The default startup
/// template is managed through the Profile settings page. Environment variables are displayed only
/// with their names to prevent token values from being exposed in the connection directory. Writing
/// data is still protected by the shared configuration gate.
///
/// @author kongweiguang
fn render_local_host_details(
    panel: &mut ConnectionsPanel,
    profile: &TerminalProfile,
    theme: ThemeTokens,
    cx: &mut Context<ConnectionsPanel>,
) -> impl IntoElement {
    let profile_id = profile.id.clone();
    let can_write = panel.recovery.mode != ConfigurationMode::ReadOnlyRecovery
        && !panel.local_hosts.loading
        && !panel.local_hosts.saving
        && !panel.local_hosts.save_outcome_unknown
        && !panel.local_hosts.cleanup_pending;
    let can_connect = !panel.local_hosts.loading && !panel.local_hosts.save_outcome_unknown;
    let mut detail = div()
        .id("connections-local-host-details")
        .size_full()
        .flex()
        .flex_col()
        .gap_4()
        .overflow_y_scroll()
        .p_6()
        .bg(theme.background)
        .child(
            div()
                .w_full()
                .flex()
                .items_start()
                .gap_3()
                .child(
                    div()
                        .flex_1()
                        .min_w(px(0.))
                        .flex()
                        .flex_col()
                        .gap_1()
                        .child(
                            div()
                                .text_size(theme.text_title)
                                .font_weight(gpui_kit::FontWeight::BOLD)
                                .child(profile.name.clone()),
                        )
                        .child(
                            div()
                                .text_size(theme.text_sm)
                                .text_color(theme.muted)
                                .child(crate::locale::text("本地主机", "Local host")),
                        ),
                )
                .child(
                    Button::new("connections-local-host-deselect")
                        .compact()
                        .ghost()
                        .label(crate::locale::text("取消选择", "Deselect"))
                        .on_click(cx.listener(|panel, _: &ClickEvent, window, cx| {
                            panel.select_local_host(None, window, cx)
                        })),
                ),
        );

    detail = detail.child(local_host_configuration_card(profile, theme));

    let connect_profile_id = profile_id.clone();
    let edit_profile_id = profile_id.clone();
    let duplicate_profile_id = profile_id.clone();
    let delete_profile_id = profile_id;
    let actions = div()
        .w_full()
        .flex()
        .flex_wrap()
        .gap_2()
        .child(
            Button::new("connections-local-host-connect")
                .compact()
                .when(true, Button::primary)
                .label(crate::locale::text("打开终端", "Open terminal"))
                .disabled(!can_connect)
                .on_click(cx.listener(move |panel, _: &ClickEvent, _, cx| {
                    panel.request_connect_local_host(connect_profile_id.clone(), cx)
                })),
        )
        .child({
            let label = crate::locale::text("编辑本地主机", "Edit local host");
            icon_button(
                "connections-local-host-edit",
                gpui_kit::assets::IconName::Pencil,
                label.clone(),
            )
            .with_size(gpui_kit::component::Size::Medium)
            .tooltip(label)
            .disabled(!can_write)
            .on_click(cx.listener(move |panel, _: &ClickEvent, window, cx| {
                panel.begin_edit_local_host(edit_profile_id.clone(), window, cx)
            }))
        });
    let actions = if can_write {
        actions
            .child(
                Button::new("connections-local-host-duplicate")
                    .compact()
                    .label(crate::locale::text("复制配置…", "Duplicate config…"))
                    .on_click(cx.listener(move |panel, _: &ClickEvent, window, cx| {
                        panel.begin_duplicate_local_host(duplicate_profile_id.clone(), window, cx)
                    })),
            )
            .child(
                Button::new("connections-local-host-delete")
                    .compact()
                    .danger()
                    .label(crate::locale::text("删除…", "Delete…"))
                    .on_click(cx.listener(move |panel, _: &ClickEvent, window, cx| {
                        panel.request_delete_local_host(delete_profile_id.clone(), window, cx)
                    })),
            )
    } else {
        actions
    };
    detail.child(actions)
}

/// For unknown profiles, the write operation must first read back the actual configuration. Independent banners do not depend on the currently selected items, and prevent duplicate reads.
/// @author kongweiguang
fn render_local_host_unknown_banner(
    panel: &mut ConnectionsPanel,
    theme: ThemeTokens,
    cx: &mut Context<ConnectionsPanel>,
) -> impl IntoElement {
    let reading = panel.local_hosts.loading || panel.local_hosts.readback_in_progress;
    let disabled = reading || panel.local_hosts.saving;
    div()
        .id("connections-local-host-unknown-reconciliation")
        .w_full()
        .px_4()
        .py_3()
        .flex()
        .items_center()
        .gap_3()
        .bg(theme.panel)
        .border_1()
        .border_color(theme.warning)
        .child(
            div()
                .flex_1()
                .min_w(px(0.))
                .text_size(theme.text_xs)
                .text_color(theme.muted)
                .child(if panel.local_hosts.cleanup_pending {
                    crate::locale::text(
                        "本地主机更改已完成；部分旧凭据尚待清理，请重试清理。",
                        "The local host change is complete; some old credentials still need cleanup. Retry cleanup.",
                    )
                } else {
                    crate::locale::text(
                        "本地主机更改结果未知；不会自动重放，请先刷新并核对实际配置。",
                        "A local host change has an unknown result. It will not be replayed; read back and review the stored configuration first.",
                    )
                }),
        )
        .child(
            Button::new("connections-review-local-host-unknown-banner")
                .compact()
                .label(if reading {
                    crate::locale::text("正在核对…", "Reviewing…")
                } else {
                    crate::locale::text("刷新并核对", "Refresh and review")
                })
                .disabled(disabled)
                .when(!disabled, Button::primary)
                .on_click(cx.listener(|panel, _: &ClickEvent, _, cx| {
                    panel.review_local_host_unknown(cx)
                })),
        )
}

/// Asynchronous reading of the selected local host preserves clear loading feedback, preventing the accidental display of temporarily empty snapshots as unselected.
///
/// @author kongweiguang
fn local_host_loading_state(theme: ThemeTokens) -> impl IntoElement {
    div()
        .id("connections-local-host-loading")
        .size_full()
        .flex()
        .items_center()
        .justify_center()
        .bg(theme.background)
        .text_size(theme.text_body)
        .text_color(theme.muted)
        .child(crate::locale::text(
            "正在读取本地主机…",
            "Loading local host…",
        ))
}

/// The details card displays the startup parameters item by item, while hiding the values of environment variables. This prevents users from misunderstanding these values as part of a secure configuration summary.
///
/// @author kongweiguang
fn local_host_configuration_card(
    profile: &TerminalProfile,
    theme: ThemeTokens,
) -> impl IntoElement {
    let mut card = div()
        .id("connections-local-host-configuration")
        .w_full()
        .p_4()
        .flex()
        .flex_col()
        .gap_3()
        .rounded_md()
        .bg(theme.panel)
        .child(
            div()
                .text_size(theme.text_body)
                .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                .child(crate::locale::text("启动设置", "Launch settings")),
        )
        .child(local_host_detail_row(
            crate::locale::text("Shell", "Shell"),
            profile.shell.clone(),
            theme,
        ));

    if !profile.args.is_empty() {
        card = card.child(
            div()
                .w_full()
                .flex()
                .gap_2()
                .child(local_host_detail_label(
                    crate::locale::text("参数", "Arguments"),
                    theme,
                ))
                .child(
                    div()
                        .flex_1()
                        .min_w(px(0.))
                        .flex()
                        .flex_col()
                        .gap_1()
                        .children(profile.args.iter().enumerate().map(|(index, argument)| {
                            div()
                                .id(format!("connections-local-host-argument-{index}"))
                                .text_size(theme.text_xs)
                                .text_color(theme.foreground)
                                .child(if argument.is_empty() {
                                    "\"\"".to_owned()
                                } else {
                                    argument.clone()
                                })
                        })),
                ),
        );
    }

    card = card.child(local_host_detail_row(
        crate::locale::text("工作目录", "Working directory"),
        profile
            .cwd
            .clone()
            .unwrap_or_else(|| crate::locale::text("由系统选择", "System default").to_string()),
        theme,
    ));

    if !profile.env.is_empty() {
        let names = profile.env.keys().cloned().collect::<Vec<_>>().join(" · ");
        card = card.child(local_host_detail_row(
            crate::locale::text("环境变量", "Environment"),
            crate::locale::text(
                format!("{names}（值已隐藏）"),
                format!("{names} (values hidden)"),
            )
            .to_string(),
            theme,
        ));
    }

    card
}

/// Use unified tags to align the details of local hosts. Long paths are displayed in a vertical scroll area at the parent level.
///
/// @author kongweiguang
fn local_host_detail_row(
    label: impl Into<gpui_kit::SharedString>,
    value: impl Into<gpui_kit::SharedString>,
    theme: ThemeTokens,
) -> impl IntoElement {
    let label: gpui_kit::SharedString = label.into();
    let value: gpui_kit::SharedString = value.into();
    div()
        .w_full()
        .flex()
        .gap_3()
        .child(local_host_detail_label(label, theme))
        .child(
            div()
                .flex_1()
                .min_w(px(0.))
                .text_size(theme.text_xs)
                .text_color(theme.foreground)
                .child(value),
        )
}

/// Fixed the width of tags, ensuring that different local startup fields remain readable across various vertical levels.
///
/// @author kongweiguang
fn local_host_detail_label(
    label: impl Into<gpui_kit::SharedString>,
    theme: ThemeTokens,
) -> impl IntoElement {
    let label: gpui_kit::SharedString = label.into();
    div()
        .w(rems(7.0))
        .flex_shrink_0()
        .text_size(theme.text_xs)
        .text_color(theme.muted)
        .child(label)
}

/// The group creation can be integrated into the host editing popover; both entry points share the same input, CAS, and unknown result verification processes.
///
/// @author kongweiguang
fn render_group_rename_editor(
    panel: &mut ConnectionsPanel,
    readonly: bool,
    theme: ThemeTokens,
    cx: &mut Context<ConnectionsPanel>,
) -> impl IntoElement {
    let disabled =
        readonly || panel.configuration_mutation_busy || panel.group_save_reconciliation.is_some();
    let creating = panel.editing_group_id.is_none();
    let save_label = if panel.configuration_mutation_busy {
        crate::locale::text("正在保存…", "Saving…")
    } else if creating {
        crate::locale::text("创建分组", "Create group")
    } else {
        crate::locale::text("保存", "Save")
    };
    let reconciliation_view = panel.group_save_reconciliation.map(|state| match state {
        super::panel::GroupSaveReconciliation::NeedsReadback => div()
            .w_full()
            .flex()
            .flex_col()
            .gap_2()
            .text_size(theme.text_xs)
            .text_color(theme.warning)
            .child(crate::locale::text(
                "保存结果未知；先读取当前配置，不会重放上次请求。",
                "The save outcome is unknown. Read current configuration first; the prior request will not be replayed.",
            ))
            .child(
                Button::new("connections-verify-group-save")
                    .compact()
                    .label(if panel.loading {
                        crate::locale::text("正在核对…", "Checking…")
                    } else {
                        crate::locale::text("刷新并核对", "Refresh and review")
                    })
                    .disabled(panel.loading || panel.configuration_mutation_busy)
                    .on_click(cx.listener(|panel, _: &ClickEvent, _, cx| {
                        panel.verify_group_save_outcome(cx)
                    }))
                    .into_any_element(),
            )
            .into_any_element(),
        super::panel::GroupSaveReconciliation::AwaitingUserDecision => {
            let draft_name = panel.group_name_input.read(cx).value().to_string();
            let review_facts = super::panel::group_save_review_facts(
                &panel.groups,
                panel.editing_group_id.as_deref(),
                &draft_name,
            );
            div()
                .w_full()
                .flex()
                .flex_col()
                .gap_2()
                .text_size(theme.text_xs)
                .text_color(theme.muted)
                .child(crate::locale::text(
                    "已重新读取配置（仅为当前事实，不代表上次保存成功）：",
                    "Configuration was re-read (current facts only; this does not confirm the prior save):",
                ))
                .child(div().text_color(theme.foreground).child(review_facts))
                .child(
                    Button::new("connections-acknowledge-group-review")
                        .compact()
                        .label(crate::locale::text(
                            "我已核对，允许再次保存",
                            "Reviewed; allow a new save",
                        ))
                        .on_click(cx.listener(|panel, _: &ClickEvent, _, cx| {
                            panel.acknowledge_group_save_review(cx)
                        }))
                        .into_any_element(),
                )
                .into_any_element()
        }
    });
    div()
        .id("connections-group-rename-editor")
        .flex_1()
        .min_w(px(0.))
        .min_h(px(0.))
        .flex()
        .justify_center()
        .p_6()
        .overflow_y_scroll()
        .child(
            div()
                .w_full()
                .max_w(rems(35.0))
                .flex()
                .flex_col()
                .gap_4()
                .child(
                    div()
                        .text_size(theme.text_body)
                        .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                        .child(if creating {
                            crate::locale::text("新建分组", "New group")
                        } else {
                            crate::locale::text("重命名分组", "Rename group")
                        }),
                )
                .child(
                    div()
                        .w_full()
                        .flex()
                        .flex_col()
                        .gap_2()
                        .child(
                            div()
                                .text_size(theme.text_xs)
                                .text_color(theme.muted)
                                .child(crate::locale::text("分组名称", "Group name")),
                        )
                        .child(
                            Input::new(&panel.group_name_input)
                                .w_full()
                                .disabled(disabled),
                        ),
                )
                .children(reconciliation_view)
                .when(panel.editor_open(), |content| {
                    content.child(render_status(panel.status.clone(), theme))
                })
                .child(
                    div()
                        .w_full()
                        .flex()
                        .justify_end()
                        .gap_2()
                        .child(
                            Button::new("connections-cancel-group-rename")
                                .compact()
                                .ghost()
                                .label(crate::locale::text("取消", "Cancel"))
                                .disabled(panel.configuration_mutation_busy)
                                .on_click(cx.listener(|panel, _: &ClickEvent, window, cx| {
                                    panel.cancel_group_rename(window, cx)
                                })),
                        )
                        .child(
                            Button::new("connections-save-group-editor")
                                .compact()
                                .label(save_label)
                                .disabled(disabled)
                                .when(!disabled, Button::primary)
                                .on_click(cx.listener(|panel, _: &ClickEvent, _, cx| {
                                    panel.create_group(cx)
                                })),
                        ),
                ),
        )
}

/// Delete the shared popover shell with the following settings: centered, fixed width, and visible
/// only when scrolled. Ensure that the confirmation card does not merge with the panel content
/// flow, preventing empty workpaces from becoming popovers that span the entire window. Both IDs
/// are static strings, and the drawing path no longer requires assembling the ElementId for each
/// frame. Cards can only maintain a scrollable state after being assigned a stable identity,
/// avoiding situations where non-stateful Divs cannot call the scroll API. Clicking on the mask is
/// equivalent to canceling; the card internally handles clicks to prevent accidental cancellation
/// when interacting with the main content.
///
/// @author kongweiguang
fn deletion_confirmation_overlay(
    id: &'static str,
    card_debug_id: &'static str,
    theme: ThemeTokens,
    card: AnyElement,
    dismiss: Option<impl Fn(&ClickEvent, &mut Window, &mut gpui_kit::App) + 'static>,
) -> AnyElement {
    div()
        .id(id)
        .debug_selector(move || format!("{id}-bounds"))
        .absolute()
        .inset_0()
        .occlude()
        .p(theme.metrics.panel_padding)
        .flex()
        .items_center()
        .justify_center()
        .bg(theme.dialog_scrim)
        .when_some(dismiss, |overlay, dismiss| overlay.on_click(dismiss))
        .child(
            div()
                .id(card_debug_id)
                .debug_selector(move || card_debug_id.to_owned())
                .w(rems(30.0))
                .max_w_full()
                .max_h_full()
                .overflow_y_scroll()
                .rounded(theme.radius_dialog)
                .border_1()
                .border_color(theme.border)
                .bg(theme.panel)
                .text_color(theme.foreground)
                .shadow_lg()
                .on_click(|_, _, cx| cx.stop_propagation())
                .child(card),
        )
        .into_any_element()
}

/// Delete the confirmation card's unified skeleton to avoid duplicate formatting of the same layout and title between remote hosts, groups, and local hosts.
/// @author kongweiguang
fn confirmation_card_shell(
    id: &'static str,
    title: impl Into<gpui_kit::SharedString>,
    theme: ThemeTokens,
) -> gpui_kit::Stateful<gpui_kit::Div> {
    div()
        .id(id)
        .w_full()
        .p(theme.metrics.dialog_padding)
        .flex()
        .flex_col()
        .gap_3()
        .child(
            div()
                .text_size(theme.text_heading)
                .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                .child(title.into()),
        )
}

/// When canceling group deletion, the impact range is displayed based on the total number of hosts
/// within the actual group. For non-empty groups, deletion will be performed along with all hosts.
/// Users can also explicitly uncheck the option to delete only the group, leaving the hosts
/// ungrouped. Any failure errors will be directly displayed on the confirmation page.
/// @author kongweiguang
fn render_group_deletion_confirmation(
    panel: &mut ConnectionsPanel,
    theme: ThemeTokens,
    cx: &mut Context<ConnectionsPanel>,
) -> AnyElement {
    let Some(pending) = panel.pending_group_deletion.clone() else {
        return div().into_any_element();
    };
    let group = panel
        .groups
        .iter()
        .find(|group| group.id == pending.group_id);
    let group_name = group.map_or_else(
        || crate::locale::text("此分组", "this group"),
        |group| crate::locale::text(group.name.clone(), group.name.clone()),
    );
    let affected = panel.affected_hosts_in_group(&pending.group_id);
    let consequence = if affected == 0 {
        crate::locale::text(
            "分组内没有主机，将直接删除该分组。",
            "This group has no hosts and will be removed directly.",
        )
        .to_string()
    } else if pending.delete_hosts {
        crate::locale::text(
            format!("将永久删除该分组及组内 {affected} 台主机配置，不影响已打开的终端。"),
            if affected == 1 {
                "Permanently deletes this group and its 1 host configuration without closing open terminals.".to_owned()
            } else {
                format!(
                    "Permanently deletes this group and its {affected} host configurations without closing open terminals."
                )
            },
        )
        .to_string()
    } else {
        crate::locale::text(
            format!("仅删除分组，组内 {affected} 台主机将归入未分组。"),
            if affected == 1 {
                "Only the group is deleted; 1 host in this group will become ungrouped.".to_owned()
            } else {
                format!(
                    "Only the group is deleted; {affected} hosts in this group will become ungrouped."
                )
            },
        )
        .to_string()
    };
    let confirm_label = if panel.configuration_mutation_busy {
        crate::locale::text("正在删除…", "Deleting…")
    } else if affected == 0 {
        crate::locale::text("删除", "Delete")
    } else if pending.delete_hosts {
        crate::locale::text("删除分组及主机", "Delete group & hosts")
    } else {
        crate::locale::text("仅删除分组", "Delete group only")
    };
    let mut card = confirmation_card_shell(
        "connections-delete-group-confirmation",
        crate::locale::text(
            format!("删除分组“{group_name}”？"),
            format!("Delete group “{group_name}”?"),
        ),
        theme,
    );
    if affected > 0 {
        let include_label = crate::locale::text(
            format!("同时删除组内 {affected} 台主机"),
            if affected == 1 {
                "Also delete 1 host in this group".to_owned()
            } else {
                format!("Also delete {affected} hosts in this group")
            },
        );
        card = card.child(
            div()
                .w_full()
                .px_3()
                .py_2()
                .rounded(theme.control_radius)
                .border_1()
                .border_color(theme.border)
                .bg(theme.secondary)
                .child(
                    Checkbox::new("connections-delete-group-include-hosts")
                        .w_full()
                        .label(include_label)
                        .checked(pending.delete_hosts)
                        .disabled(panel.configuration_mutation_busy)
                        .on_change(cx.listener(|panel, checked: &bool, _, cx| {
                            panel.set_group_deletion_include_hosts(*checked, cx)
                        })),
                ),
        );
    }
    card = card.child(
        div()
            .text_size(theme.text_sm)
            .text_color(theme.muted)
            .child(consequence),
    );
    if let Some(error) = pending.error {
        card = card.child(
            div()
                .text_size(theme.text_xs)
                .text_color(theme.error)
                .child(error),
        );
    }
    card =
        card.child(
            crate::ui_surface::dialog_actions(theme)
                .w_full()
                .child(
                    Button::new("connections-delete-group-cancel")
                        .compact()
                        .ghost()
                        .label(crate::locale::text("取消", "Cancel"))
                        .disabled(panel.configuration_mutation_busy)
                        .on_click(cx.listener(|panel, _: &ClickEvent, _, cx| {
                            panel.cancel_group_deletion(cx)
                        })),
                )
                .child(
                    Button::new("connections-delete-group-confirm")
                        .compact()
                        .danger()
                        .label(confirm_label)
                        .disabled(panel.configuration_mutation_busy)
                        .on_click(cx.listener(|panel, _: &ClickEvent, _, cx| {
                            panel.confirm_group_deletion(cx)
                        })),
                ),
        );
    deletion_confirmation_overlay(
        "connections-delete-group-overlay",
        "rr-connections-delete-group-card",
        theme,
        card.into_any_element(),
        Some(cx.listener(|panel, _: &ClickEvent, _, cx| {
            panel.cancel_pending_deletion_confirmation(cx)
        })),
    )
}

/// Before deleting the host, ensure that the exact name and configuration settings have been confirmed. The reason for the deletion will be explained separately in the confirmation form. Any errors or failures during the deletion process will be displayed directly on the confirmation card.
/// @author kongweiguang
fn render_host_deletion_confirmation(
    panel: &mut ConnectionsPanel,
    host: &ManagedHost,
    theme: ThemeTokens,
    cx: &mut Context<ConnectionsPanel>,
) -> AnyElement {
    let error = panel
        .pending_host_deletion
        .as_ref()
        .and_then(|pending| pending.error.clone());
    let mut card = confirmation_card_shell(
        "connections-delete-host-confirmation",
        crate::locale::text(
            format!("删除主机“{}”？", host.name),
            format!("Delete host “{}”?", host.name),
        ),
        theme,
    )
    .child(
            div()
                .text_size(theme.text_sm)
                .text_color(theme.muted)
                .child(crate::locale::text(
                    "将永久删除该主机配置，不影响已打开的终端；仍被其他主机引用的凭据会安全保留。",
                    "Permanently deletes this host configuration without closing open terminals. Credentials still referenced elsewhere are safely retained.",
                )),
        );
    if let Some(error) = error {
        card = card.child(
            div()
                .text_size(theme.text_xs)
                .text_color(theme.error)
                .child(error),
        );
    }
    card = card.child(
        crate::ui_surface::dialog_actions(theme)
            .w_full()
            .child(
                Button::new("connections-delete-host-cancel")
                    .compact()
                    .ghost()
                    .label(crate::locale::text("取消", "Cancel"))
                    .disabled(panel.configuration_mutation_busy)
                    .on_click(
                        cx.listener(|panel, _: &ClickEvent, _, cx| panel.cancel_host_deletion(cx)),
                    ),
            )
            .child(
                Button::new("connections-delete-host-confirm")
                    .compact()
                    .danger()
                    .label(if panel.configuration_mutation_busy {
                        crate::locale::text("正在删除…", "Deleting…")
                    } else {
                        crate::locale::text("确认删除配置", "Delete configuration")
                    })
                    .disabled(panel.configuration_mutation_busy)
                    .on_click(
                        cx.listener(|panel, _: &ClickEvent, _, cx| panel.confirm_host_deletion(cx)),
                    ),
            ),
    );
    deletion_confirmation_overlay(
        "connections-delete-host-overlay",
        "rr-connections-delete-host-card",
        theme,
        card.into_any_element(),
        Some(cx.listener(|panel, _: &ClickEvent, _, cx| {
            panel.cancel_pending_deletion_confirmation(cx)
        })),
    )
}

/// Confirming deletion will bind the same versioned snapshot. The button's state will follow the actual write operation. Unknown acknowledgments only allow reading back the data.
/// @author kongweiguang
fn render_local_host_deletion_confirmation(
    panel: &mut ConnectionsPanel,
    pending: &VersionedProfile,
    theme: ThemeTokens,
    cx: &mut Context<ConnectionsPanel>,
) -> AnyElement {
    let profile_id = &pending.profile.id;
    let readonly = panel.recovery.mode == ConfigurationMode::ReadOnlyRecovery;
    let saving = panel.local_hosts.saving;
    let outcome_unknown = panel.local_hosts.save_outcome_unknown;
    let reading = panel.local_hosts.loading || panel.local_hosts.readback_in_progress;
    let detail = if outcome_unknown {
        crate::locale::text(
            "删除回执未知，不会自动重试。请先读回并核对当前配置。",
            "The delete receipt is unknown and will not be retried. Read back and review the stored configuration first.",
        )
    } else if saving {
        crate::locale::text(
            "正在等待删除结果；请勿重复提交。",
            "Waiting for the delete result. Do not submit it again.",
        )
    } else if readonly {
        crate::locale::text(
            "配置处于只读恢复模式，当前只能取消此操作。",
            "Configuration is read-only during recovery; this request can only be cancelled.",
        )
    } else {
        crate::locale::text(
            "只删除本地主机配置，不会关闭已经打开的终端。",
            "Only the local host configuration is deleted; already-open terminals are not closed.",
        )
    };
    let card = confirmation_card_shell(
        "connections-delete-local-host-confirmation",
        crate::locale::text(
            format!("删除本地主机“{}”？", pending.profile.name),
            format!("Delete local host “{}”?", pending.profile.name),
        ),
        theme,
    )
    .child(
        div()
            .text_size(theme.text_xs)
            .text_color(theme.muted)
            .child(crate::locale::text(
                format!("精确目标：{}", profile_id),
                format!("Exact target: {}", profile_id),
            )),
    )
    .child(
        div()
            .text_size(theme.text_sm)
            .text_color(theme.muted)
            .child(detail),
    );

    let mut actions = crate::ui_surface::dialog_actions(theme).w_full().child(
        Button::new("connections-delete-local-host-cancel")
            .compact()
            .ghost()
            .label(crate::locale::text("取消", "Cancel"))
            .disabled(saving || outcome_unknown)
            .on_click(
                cx.listener(|panel, _: &ClickEvent, _, cx| panel.cancel_delete_local_host(cx)),
            ),
    );
    if outcome_unknown {
        actions = actions.child(
            Button::new("connections-review-local-host-delete")
                .compact()
                .label(if reading {
                    crate::locale::text("正在核对…", "Reviewing…")
                } else {
                    crate::locale::text("刷新并核对", "Refresh and review")
                })
                .disabled(reading || saving)
                .when(!reading && !saving, Button::primary)
                .on_click(
                    cx.listener(|panel, _: &ClickEvent, _, cx| panel.review_local_host_unknown(cx)),
                ),
        );
    } else {
        actions = actions.child(
            Button::new("connections-delete-local-host-confirm")
                .compact()
                .danger()
                .label(if saving {
                    crate::locale::text("正在删除…", "Deleting…")
                } else {
                    crate::locale::text("确认删除配置", "Delete configuration")
                })
                .disabled(
                    readonly || panel.local_hosts.loading || panel.local_hosts.mutation_blocked(),
                )
                .on_click(
                    cx.listener(|panel, _: &ClickEvent, _, cx| panel.confirm_delete_local_host(cx)),
                ),
        );
    }

    deletion_confirmation_overlay(
        "connections-delete-local-host-overlay",
        "rr-connections-delete-local-host-card",
        theme,
        card.child(actions).into_any_element(),
        Some(cx.listener(|panel, _: &ClickEvent, _, cx| {
            panel.cancel_pending_deletion_confirmation(cx)
        })),
    )
}

/// When no host is selected, clear information should be displayed instead of hiding or showing the placeholder buttons for unconnected lines.
fn empty_selection(theme: ThemeTokens) -> impl IntoElement {
    div()
        .id("connections-empty-state")
        .size_full()
        .flex()
        .flex_col()
        .items_center()
        .justify_center()
        .gap_2()
        .bg(theme.background)
        .child(
            div()
                .text_size(theme.text_heading)
                .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                .child(crate::locale::text("选择一台主机", "Select a host")),
        )
        .child(
            div()
                .text_size(theme.text_xs)
                .text_color(theme.muted)
                .child(crate::locale::text(
                    "新建连接后可在左侧分组中查找和管理。",
                    "Create a connection, then find and manage it in the groups on the left.",
                )),
        )
}

/// Only the status or errors of the application are displayed. If there is no local status, leave the field empty to avoid overlapping with the “Ready” status indicated in the Root global status bar.
fn render_status(status: Option<String>, theme: ThemeTokens) -> impl IntoElement {
    match status {
        Some(status) => div()
            .w_full()
            .min_h(theme.metrics.row_height)
            .px_4()
            .py_1()
            .bg(theme.panel)
            .text_size(theme.text_xs)
            .text_color(theme.muted)
            .child(status),
        None => div().h(px(0.)).overflow_hidden(),
    }
}
