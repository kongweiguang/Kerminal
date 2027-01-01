//! Popover high-risk confirmation: installation, local package installation, batch updates, drop-in enablement, and data deletion.
//!
//! The popover uniformly uses the GPUI Kit `Dialog`, applications `ThemeTokens`, `UiMetrics`, and
//! `ui_surface::dialog_actions`. It also ensures that unconfirmed drop-ins are explicitly
//! confirmed, and high-risk cases like `delete_data` (cleanup of configurations and Vault data)
//! require additional confirmation before proceeding.
//!
//! @author kongweiguang

use super::ExtensionsPage;
use super::state::{
    Confirmation, Operation, drop_in_confirmation_operation, label, permission_description,
};
use crate::theme::ThemeTokens;
use gpui_kit::{
    AnyElement, Context, FontWeight, InteractiveElement as _, IntoElement, ParentElement as _,
    SharedString, Styled as _, Window,
    assets::IconName,
    component::{
        Icon, WindowExt as _,
        button::{Button, ButtonVariants as _},
        scroll::ScrollableElement as _,
    },
    div,
    prelude::FluentBuilder as _,
    px, rems,
};

/// Window-level confirmation freezes the required text and permissions before opening. When Kit reconstructs the popover, it does not re-read the page state.
#[derive(Clone)]
struct ConfirmationDialogModel {
    title: SharedString,
    subtitle: SharedString,
    warning: Option<SharedString>,
    source: Option<SharedString>,
    full_access: bool,
    permissions: Vec<String>,
    items: Vec<ConfirmationItem>,
    action: Operation,
    action_label: SharedString,
    danger: bool,
}

/// For each item in the batch confirmation process, a detailed summary should be provided. It’s important to clearly indicate each individual item, so that the true scope of permissions isn’t obscured by aggregated permissions.
#[derive(Clone)]
struct ConfirmationItem {
    title: SharedString,
    subtitle: SharedString,
    full_access: bool,
}

impl ExtensionsPage {
    /// The only way to open and confirm it is as follows: First, record the intended actions to be performed, then submit them to the window-level Kit Dialog.
    ///
    /// @author kongweiguang
    pub(super) fn open_confirmation(&mut self, confirmation: Confirmation, cx: &mut Context<Self>) {
        if !self.active {
            self.close_open_confirmation(cx);
            return;
        }
        let need_close_previous = self.dialog_open;
        self.confirmation = Some(confirmation);
        self.dialog_open = true;
        self.dialog_generation = self.dialog_generation.wrapping_add(1);
        let generation = self.dialog_generation;
        let owner = cx.entity().downgrade();
        let window_handle = self.window_handle;
        cx.defer(move |app| {
            let _ = window_handle.update(app, |_, window, app| {
                if need_close_previous {
                    window.close_dialog(app);
                }
                if let Some(page) = owner.upgrade() {
                    page.update(app, |page, cx| {
                        if page.dialog_open && page.dialog_generation == generation {
                            page.present_confirmation(window, cx);
                        }
                    });
                }
            });
        });
        cx.notify();
    }

    /// Closing this option only clears the page state; further business operations will be determined by the caller. The focus is then restored by Kit Dialog.
    fn clear_confirmation(&mut self, cx: &mut Context<Self>) {
        self.confirmation = None;
        self.dialog_open = false;
        cx.notify();
    }

    /// Click the button to close the popover first, and then perform the same operation. This prevents the page state from diverging from the popover’s lifecycle.
    pub(super) fn finish_confirmation(
        &mut self,
        operation: Option<Operation>,
        cx: &mut Context<Self>,
    ) {
        self.confirmation = None;
        self.dialog_open = false;
        if let Some(operation) = operation {
            self.run_operation(operation, cx);
        } else {
            cx.notify();
        }
    }

    /// Close the remaining popover when the page is re-activated or the user leaves the page.
    ///
    /// @author kongweiguang
    pub(super) fn close_open_confirmation(&mut self, cx: &mut Context<Self>) {
        let was_open = self.dialog_open;
        self.confirmation = None;
        self.dialog_open = false;
        self.dialog_generation = self.dialog_generation.wrapping_add(1);
        if was_open {
            let window_handle = self.window_handle;
            cx.defer(move |app| {
                let _ = window_handle.update(app, |_, window, cx| window.close_dialog(cx));
            });
        }
        cx.notify();
    }

    /// Confirmation is presented through a window-based dialog box: Dangerous operations cannot be executed by pressing Enter. Users must explicitly click the corresponding button to proceed.
    ///
    /// @author kongweiguang
    pub(super) fn present_confirmation(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.active {
            self.confirmation = None;
            self.dialog_open = false;
            self.dialog_generation = self.dialog_generation.wrapping_add(1);
            return;
        }
        let Some(confirmation) = self.confirmation.clone() else {
            self.dialog_open = false;
            return;
        };
        let Some(model) = self.confirmation_dialog(&confirmation) else {
            self.clear_confirmation(cx);
            return;
        };
        let owner = cx.entity().downgrade();
        let ok_owner = owner.clone();
        let cancel_owner = owner.clone();
        let dismiss_owner = owner.clone();
        let confirm_owner = owner.clone();
        let close_owner = owner.clone();
        let ok_operation = model.action.clone();
        let confirm_operation = model.action.clone();
        let danger = model.danger;
        window.open_dialog(cx, move |dialog, window, app| {
            let theme = ThemeTokens::current(window, app).for_settings();
            let rem = window.rem_size();
            let base_width = if model.items.is_empty() {
                rems(27.5)
            } else {
                rems(32.5)
            };
            let dialog_width = base_width.to_pixels(rem).min(
                (window.viewport_size().width - theme.metrics.dialog_padding * 2.)
                    .max(rems(17.5).to_pixels(rem)),
            );
            let ok_owner = ok_owner.clone();
            let cancel_owner = cancel_owner.clone();
            let dismiss_owner = dismiss_owner.clone();
            let confirm_owner = confirm_owner.clone();
            let close_owner = close_owner.clone();
            let ok_operation = ok_operation.clone();
            let confirm_operation = confirm_operation.clone();
            dialog
                .centered()
                .width(dialog_width)
                .bg(theme.panel)
                .close_button(false)
                .overlay_closable(false)
                .title(
                    div()
                        .text_size(theme.text_heading)
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(theme.foreground)
                        .child(model.title.clone()),
                )
                .child(
                    div()
                        .id("extensions-confirmation-body")
                        .max_h(window.viewport_size().height * 0.55)
                        .flex()
                        .flex_col()
                        .gap(theme.metrics.gap * 1.5)
                        .when(!model.subtitle.is_empty(), |body| {
                            body.child(
                                div()
                                    .text_size(theme.text_xs)
                                    .text_color(theme.muted)
                                    .child(model.subtitle.clone()),
                            )
                        })
                        .when_some(model.warning.clone(), |body, warning| {
                            body.child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap(theme.metrics.gap)
                                    .text_size(theme.text_sm)
                                    .text_color(if danger { theme.error } else { theme.warning })
                                    .child(
                                        Icon::new(IconName::TriangleAlert)
                                            .size(theme.metrics.icon_size)
                                            .text_color(if danger {
                                                theme.error
                                            } else {
                                                theme.warning
                                            }),
                                    )
                                    .child(warning),
                            )
                        })
                        .when_some(model.source.clone(), |body, source| {
                            body.child(
                                div()
                                    .text_size(theme.text_xs)
                                    .text_color(theme.muted)
                                    .child(crate::locale::text(
                                        format!("来源 · {source}"),
                                        format!("Source · {source}"),
                                    )),
                            )
                        })
                        .when(!model.items.is_empty(), |body| {
                            let mut list = body.child(
                                div()
                                    .text_size(theme.text_xs)
                                    .text_color(theme.muted)
                                    .child(crate::locale::text(
                                        "将更新以下扩展",
                                        "The following extensions will be updated",
                                    )),
                            );
                            for item in &model.items {
                                list = list.child(
                                    div()
                                        .flex()
                                        .flex_col()
                                        .gap(theme.metrics.gap / 2.)
                                        .py(theme.metrics.gap / 2.)
                                        .child(
                                            div()
                                                .text_size(theme.text_sm)
                                                .text_color(theme.foreground)
                                                .child(item.title.clone()),
                                        )
                                        .child(
                                            div()
                                                .text_size(theme.text_xs)
                                                .text_color(theme.muted)
                                                .child(item.subtitle.clone()),
                                        )
                                        .when(item.full_access, |item| {
                                            item.child(
                                                div()
                                                    .text_size(theme.text_xs)
                                                    .text_color(theme.warning)
                                                    .child(crate::locale::text(
                                                        "完全访问：以当前用户权限运行",
                                                        "Full access: runs with the current user's permissions",
                                                    )),
                                            )
                                        }),
                                );
                            }
                            list
                        })
                        .when(!model.danger && model.items.is_empty(), |body| {
                            body.child(permissions_block(
                                &model.permissions,
                                model.full_access,
                                theme,
                            ))
                        })
                        .overflow_y_scrollbar(),
                )
                .footer(
                    crate::ui_surface::dialog_actions(theme)
                        .child(
                            Button::new("extensions-dismiss")
                                .label(crate::locale::text("取消", "Cancel"))
                                .on_click(move |_, window, app| {
                                    window.close_dialog(app);
                                    if let Some(page) = dismiss_owner.upgrade() {
                                        page.update(app, |page, cx| page.clear_confirmation(cx));
                                    }
                                }),
                        )
                        .child(
                            Button::new("extensions-confirm")
                                .when(danger, |button| button.danger())
                                .when(!danger, |button| button.primary())
                                .label(model.action_label.clone())
                                .on_click(move |_, window, app| {
                                    window.close_dialog(app);
                                    if let Some(page) = confirm_owner.upgrade() {
                                        let operation = confirm_operation.clone();
                                        page.update(app, |page, cx| {
                                            page.finish_confirmation(Some(operation), cx)
                                        });
                                    }
                                }),
                        ),
                )
                .on_ok(move |_, _, app| {
                    if let Some(page) = ok_owner.upgrade() {
                        let operation = (!danger).then(|| ok_operation.clone());
                        page.update(app, |page, cx| page.finish_confirmation(operation, cx));
                    }
                    true
                })
                .on_cancel(move |_, _, app| {
                    if let Some(page) = cancel_owner.upgrade() {
                        page.update(app, |page, cx| page.clear_confirmation(cx));
                    }
                    true
                })
                .on_close(move |_, _, app| {
                    if let Some(page) = close_owner.upgrade() {
                        page.update(app, |page, cx| {
                            if page.dialog_open && page.confirmation.is_some() {
                                page.clear_confirmation(cx);
                            }
                        });
                    }
                })
        });
    }

    /// Confirm that the model freezes objects, versions, sources, and permissions before opening. When Kit reconstructs the popover, it does not re-question the page status.
    ///
    /// @author kongweiguang
    fn confirmation_dialog(&self, confirmation: &Confirmation) -> Option<ConfirmationDialogModel> {
        match confirmation {
            Confirmation::Install(selection) => {
                let plugin = self.catalog.as_ref().and_then(|catalog| {
                    catalog
                        .catalog
                        .plugins
                        .iter()
                        .find(|plugin| plugin.id == selection.id)
                });
                let name = plugin.map_or_else(
                    || selection.id.as_str().to_owned(),
                    |plugin| label(&plugin.name, selection.id.as_str()).to_owned(),
                );
                let current = self
                    .overview
                    .as_ref()
                    .and_then(|overview| overview.installed.get(&selection.id));
                let updating = current
                    .and_then(|installed| installed.version.as_ref())
                    .is_some_and(|version| selection.version.as_semver() > version.as_semver());
                let subtitle = current
                    .filter(|_| updating)
                    .and_then(|installed| installed.version.as_ref())
                    .map_or_else(
                        || {
                            SharedString::from(format!(
                                "{} · v{}",
                                selection.id.as_str(),
                                selection.version
                            ))
                        },
                        |version| {
                            SharedString::from(format!(
                                "{} · v{} → v{}",
                                selection.id.as_str(),
                                version,
                                selection.version
                            ))
                        },
                    );
                let full_access = plugin
                    .and_then(|plugin| {
                        plugin
                            .versions
                            .iter()
                            .find(|version| version.version == selection.version)
                    })
                    .is_some_and(|version| version.requires_full_access());
                Some(ConfirmationDialogModel {
                    title: if updating {
                        crate::locale::text(
                            format!("更新扩展「{name}」？"),
                            format!("Update “{name}”?"),
                        )
                    } else {
                        crate::locale::text(
                            format!("安装扩展「{name}」？"),
                            format!("Install “{name}”?"),
                        )
                    },
                    subtitle,
                    warning: None,
                    source: plugin.map(|plugin| SharedString::from(plugin.publisher.clone())),
                    full_access,
                    permissions: plugin.map_or_else(Vec::new, |plugin| plugin.permissions.clone()),
                    items: Vec::new(),
                    action: Operation::Install(selection.clone()),
                    action_label: if updating {
                        crate::locale::text("更新", "Update")
                    } else {
                        crate::locale::text("安装", "Install")
                    },
                    danger: false,
                })
            }
            Confirmation::File(path, inspection) => {
                let name = label(&inspection.name, inspection.id.as_str()).to_owned();
                let full_access = inspection
                    .permissions
                    .iter()
                    .any(|permission| permission == "full-access");
                Some(ConfirmationDialogModel {
                    title: crate::locale::text(
                        format!("安装本地扩展「{name}」？"),
                        format!("Install local extension “{name}”?"),
                    ),
                    subtitle: SharedString::from(format!(
                        "{} · v{}",
                        inspection.id.as_str(),
                        inspection.version
                    )),
                    warning: Some(crate::locale::text(
                        "此本地包未经市场审核。",
                        "This local package has not been reviewed by the marketplace.",
                    )),
                    source: Some(crate::locale::text("本地文件", "Local file")),
                    full_access,
                    permissions: inspection.permissions.clone(),
                    items: Vec::new(),
                    action: Operation::File(path.clone(), inspection.clone()),
                    action_label: crate::locale::text("安装", "Install"),
                    danger: false,
                })
            }
            Confirmation::BatchUpdate(plan) => {
                let count = plan.items.len();
                let items = plan
                    .items
                    .iter()
                    .map(|item| ConfirmationItem {
                        title: SharedString::from(item.name.clone()),
                        subtitle: SharedString::from(format!(
                            "{} · v{} → v{}",
                            item.id.as_str(),
                            item.from,
                            item.selection.version
                        )),
                        full_access: item.full_access,
                    })
                    .collect();
                Some(ConfirmationDialogModel {
                    title: crate::locale::text(
                        format!("更新 {count} 个扩展？"),
                        format!("Update {count} extensions?"),
                    ),
                    subtitle: crate::locale::text(
                        "将按当前市场目录逐项安装更高版本；每项完成后需重启生效。",
                        "Higher versions from the current marketplace catalog will be installed one by one; restart is required afterwards.",
                    ),
                    warning: Some(crate::locale::text(
                        "扩展以当前用户权限运行，清单中的权限声明不是沙箱。仅更新已安装且目录中版本更高的扩展。",
                        "Extensions run with the current user's permissions; manifest permissions are not a sandbox. Only installed extensions with a higher catalog version are updated.",
                    )),
                    source: Some(crate::locale::text(
                        "当前市场目录",
                        "Current marketplace catalog",
                    )),
                    full_access: false,
                    permissions: Vec::new(),
                    items,
                    action: Operation::BatchUpdate(plan.clone()),
                    action_label: crate::locale::text("更新全部", "Update all"),
                    danger: false,
                })
            }
            Confirmation::DeleteData(id) => Some(ConfirmationDialogModel {
                title: crate::locale::text(
                    format!("删除扩展数据「{}」？", id.as_str()),
                    format!("Delete extension data for “{}”?", id.as_str()),
                ),
                subtitle: crate::locale::text(
                    "将清除该扩展保存的配置与加密密钥（Vault）数据。",
                    "This will remove saved settings and encrypted Vault secret data for this extension.",
                ),
                warning: Some(crate::locale::text(
                    "此操作不可撤销。",
                    "This cannot be undone.",
                )),
                source: None,
                full_access: false,
                permissions: Vec::new(),
                items: Vec::new(),
                action: Operation::Delete(id.clone()),
                action_label: crate::locale::text("删除数据", "Delete data"),
                danger: true,
            }),
            Confirmation::DropIn(inspection) => {
                let action = drop_in_confirmation_operation(inspection)?;
                let name = label(&inspection.name, inspection.id.as_str()).to_owned();
                Some(ConfirmationDialogModel {
                    title: crate::locale::text(
                        format!("启用手动放入的扩展「{name}」？"),
                        format!("Enable manually added extension “{name}”?"),
                    ),
                    subtitle: SharedString::from(format!(
                        "{} · v{}",
                        inspection.id.as_str(),
                        inspection.version
                    )),
                    warning: Some(crate::locale::text(
                        "此扩展由用户手动放入，未经市场审核。",
                        "This extension was added manually and has not been reviewed by the marketplace.",
                    )),
                    source: Some(crate::locale::text("手动放入", "Added manually")),
                    full_access: inspection
                        .permissions
                        .iter()
                        .any(|permission| permission == "full-access"),
                    permissions: inspection.permissions.clone(),
                    items: Vec::new(),
                    action,
                    action_label: crate::locale::text("确认并启用", "Confirm and enable"),
                    danger: false,
                })
            }
        }
    }
}

/// Permission blocks: The subheading of each partition is accompanied by a small icon. The summary indicating full access is always located on the first line.
///
/// @author kongweiguang
fn permissions_block(permissions: &[String], full_access: bool, theme: ThemeTokens) -> AnyElement {
    let mut card = div()
        .w_full()
        .p(theme.metrics.panel_padding)
        .rounded(theme.control_radius)
        .bg(theme.muted_surface())
        .border_1()
        .border_color(theme.border)
        .flex()
        .flex_col()
        .gap(theme.metrics.gap)
        .child(
            div()
                .text_size(theme.text_sm)
                .text_color(theme.foreground)
                .child(if full_access {
                    crate::locale::text(
                        "完全访问：此扩展以当前用户权限运行",
                        "Full access: this extension runs with the current user's permissions",
                    )
                } else {
                    crate::locale::text(
                        "受限访问：通过声明的宿主权限运行",
                        "Restricted access: uses declared host permissions",
                    )
                }),
        );
    if permissions.is_empty() {
        card = card.child(
            div()
                .text_size(theme.text_xs)
                .text_color(theme.muted)
                .child(crate::locale::text(
                    "无额外权限",
                    "No additional permissions",
                )),
        );
    } else {
        for permission in permissions {
            card = card.child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(2.))
                    .child(
                        div()
                            .text_size(theme.text_xs)
                            .text_color(theme.foreground)
                            .child(permission.clone()),
                    )
                    .child(
                        div()
                            .text_size(theme.text_xs)
                            .text_color(theme.muted)
                            .child(permission_description(permission)),
                    ),
            );
        }
    }
    div()
        .w_full()
        .flex()
        .flex_col()
        .gap(theme.metrics.gap)
        .child(
            div()
                .text_size(theme.text_xs)
                .font_weight(FontWeight::MEDIUM)
                .text_color(theme.muted)
                .child(crate::locale::text("权限", "Permissions")),
        )
        .child(card)
        .into_any_element()
}
