//! The sub-segments on the right side of the center and the reusable rendering components: operate
//! the split menu, feedback bar, README, permission statement tab, and meta information attribute
//! table.
//!
//! @author kongweiguang

use super::ExtensionsPage;
use super::state::{
    ActiveWrite, Confirmation, Operation, SelectedEntry, WriteStage,
    drop_in_confirmation_operation, permission_description,
};
use crate::plugins::tools::ToolIcon;
use crate::theme::ThemeTokens;
use gpui_kit::{
    Anchor, AnyElement, Context, Div, FontWeight, Hsla, InteractiveElement as _, IntoElement,
    ParentElement as _, SharedString, Styled as _,
    assets::IconName,
    component::{
        ActiveTheme as _, Disableable as _, Icon, Sizable as _,
        button::{Button, ButtonVariants as _, DropdownButton},
        menu::{PopupMenu, PopupMenuItem},
        spinner::Spinner,
    },
    div,
    prelude::FluentBuilder as _,
    px, relative,
};
use kerminal_application::extensions::{
    CatalogPlugin, CatalogVersion, DropInInspection, ExtensionChange, InstalledPluginView,
    PendingPluginOperation,
};
use kerminal_domain::plugins::PluginId;

/// Extended split management buttons now have their element IDs and status information associated with pending tasks. This prevents duplicate protection logic from being applied to multiple parameters.
///
/// @author kongweiguang
pub(super) struct ExtensionButtonTarget {
    pub(super) id: PluginId,
    pub(super) menu_id: &'static str,
    pub(super) button_id: &'static str,
    pub(super) pending_change: bool,
    pub(super) theme: ThemeTokens,
}

impl ExtensionButtonTarget {
    /// Assemble the target components and button indicators, ensuring that the call points are simple and easy to read.
    ///
    /// @author kongweiguang
    pub(super) fn new(
        id: PluginId,
        menu_id: &'static str,
        button_id: &'static str,
        pending_change: bool,
        theme: ThemeTokens,
    ) -> Self {
        Self {
            id,
            menu_id,
            button_id,
            pending_change,
            theme,
        }
    }
}

impl ExtensionsPage {
    /// Unified construction of extended management buttons and protected data cleanup menus, eliminating duplicate disabled gate controls and dropdown components in three locations.
    ///
    /// @author kongweiguang
    fn build_manage_dropdown(
        &self,
        target: &ExtensionButtonTarget,
        primary_style: bool,
        include_uninstall: bool,
        button: Button,
        cx: &mut Context<Self>,
    ) -> DropdownButton {
        let menu_disabled = self.busy || self.state_error.is_some();
        let uninstall_disabled = self.busy || target.pending_change || self.state_error.is_some();
        let pending_remove = self.overview.as_ref().is_some_and(|overview| {
            matches!(
                overview.pending.get(&target.id),
                Some(PendingPluginOperation::Remove)
            )
        });
        let (delete_disabled, delete_reason) =
            delete_data_protection(self.busy, self.state_error.is_some(), true, pending_remove);
        let uninstall = include_uninstall.then(|| (target.id.clone(), uninstall_disabled));
        let delete_target = target.id.clone();
        let theme = target.theme;
        let page_entity = cx.entity();
        let dropdown = DropdownButton::new(target.menu_id).small();
        let dropdown = if primary_style {
            dropdown.primary()
        } else {
            dropdown.outline()
        };
        dropdown
            .disabled(menu_disabled)
            .menu_accessibility_label(crate::locale::text(
                "更多管理操作",
                "More extension actions",
            ))
            .button(button)
            .dropdown_menu_with_anchor(Anchor::TopLeft, move |menu, _, _| {
                manage_dropdown_menu(
                    menu,
                    page_entity.clone(),
                    uninstall.clone(),
                    delete_target.clone(),
                    delete_disabled,
                    delete_reason.clone(),
                    theme,
                )
            })
    }

    /// The installed extended unified management segmentation button: On the left side, there are options to enable/disable it. On the right side, a dropdown menu allows you to select options for unmounting and cleaning protected data.
    ///
    /// @author kongweiguang
    pub(super) fn installed_manage_button(
        &self,
        target: ExtensionButtonTarget,
        enabled: bool,
        cx: &mut Context<Self>,
    ) -> DropdownButton {
        let toggle_target = target.id.clone();
        let toggle_disabled = self.busy || target.pending_change || self.state_error.is_some();
        let toggle_label = match self.active_write.as_ref() {
            Some(active)
                if active.id == target.id
                    && matches!(active.stage, WriteStage::Enabling | WriteStage::Disabling) =>
            {
                active.stage.label()
            }
            _ if enabled => crate::locale::text("禁用", "Disable"),
            _ => crate::locale::text("启用", "Enable"),
        };
        let button = Button::new(target.button_id)
            .label(toggle_label)
            .disabled(toggle_disabled)
            .on_click(cx.listener(move |page, _, _, cx| {
                page.run_operation(
                    Operation::Change(if enabled {
                        ExtensionChange::Disable(toggle_target.clone())
                    } else {
                        ExtensionChange::Enable(toggle_target.clone())
                    }),
                    cx,
                )
            }));
        self.build_manage_dropdown(&target, false, true, button, cx)
    }

    /// The split button for drop-in mode has not been confirmed yet: The left side requires
    /// explicit confirmation and activation, while the right-side dropdown menu retains options for
    /// unmounting and cleaning protected data. The directory details are implemented similarly to
    /// the local details, to avoid any discrepancies in the operations of the gate between the two
    /// sides.
    ///
    /// @author kongweiguang
    pub(super) fn confirm_drop_in_button(
        &self,
        target: ExtensionButtonTarget,
        inspection: DropInInspection,
        cx: &mut Context<Self>,
    ) -> DropdownButton {
        let confirming = self.writing
            && self.active_write.as_ref().is_some_and(|active| {
                active.id == target.id && active.stage == WriteStage::ConfirmingDropIn
            });
        let button = Button::new(target.button_id)
            .label(if confirming {
                WriteStage::ConfirmingDropIn.label()
            } else {
                crate::locale::text("确认并启用", "Confirm and enable")
            })
            .disabled(
                self.busy
                    || target.pending_change
                    || self.state_error.is_some()
                    || drop_in_confirmation_operation(&inspection).is_none(),
            )
            .on_click(cx.listener(move |page, _, _, cx| {
                page.open_confirmation(Confirmation::DropIn(inspection.clone()), cx);
            }));
        self.build_manage_dropdown(&target, true, true, button, cx)
    }

    /// A unified management button for disks that are missing, damaged, or not supported by the extended storage: Hides invalid start/stop entries, retaining only the unmount function and protected data cleanup.
    ///
    /// @author kongweiguang
    pub(super) fn installed_unavailable_button(
        &self,
        target: ExtensionButtonTarget,
        cx: &mut Context<Self>,
    ) -> DropdownButton {
        let uninstall_target = target.id.clone();
        let uninstalling = self.writing
            && self.active_write.as_ref().is_some_and(|active| {
                active.id == target.id && active.stage == WriteStage::Uninstalling
            });
        let button = Button::new(target.button_id)
            .label(if uninstalling {
                WriteStage::Uninstalling.label()
            } else {
                crate::locale::text("卸载", "Uninstall")
            })
            .disabled(self.busy || target.pending_change || self.state_error.is_some())
            .on_click(cx.listener(move |page, _, _, cx| {
                page.run_operation(
                    Operation::Change(ExtensionChange::Uninstall(uninstall_target.clone())),
                    cx,
                )
            }));
        self.build_manage_dropdown(&target, false, false, button, cx)
    }

    /// Object-level feedback only appears when the source of the feedback is exactly consistent with the current details. States that do not have a specific attribution are displayed in the popover at the top of the page.
    ///
    /// @author kongweiguang
    pub(super) fn feedback_block(
        &self,
        entry: &SelectedEntry,
        theme: ThemeTokens,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let action_status = self
            .feedback_entry
            .as_ref()
            .filter(|feedback| *feedback == entry)
            .and_then(|_| self.status.clone())?;
        let mut block = div().w_full().flex().flex_col().gap(theme.metrics.gap);
        let tone = if self.status_is_warning {
            theme.warning
        } else {
            theme.error
        };
        block = block.child(
            div()
                .text_size(theme.text_sm)
                .text_color(tone)
                .child(action_status),
        );
        if self.state_error.is_none()
            && let Some(retry) = self.retry_operation.clone()
        {
            block = block.child(
                Button::new("extension-retry-operation")
                    .compact()
                    .ghost()
                    .label(crate::locale::text("重试操作", "Retry operation"))
                    .disabled(self.busy)
                    .on_click(cx.listener(move |page, _, _, cx| {
                        page.run_operation_with_feedback(
                            retry.operation.clone(),
                            retry.feedback.clone(),
                            cx,
                        );
                    })),
            );
        }
        Some(block.into_any_element())
    }

    /// README failures only affect the main text section, with a retry mechanism still available. If `None` is returned during loading, avoid inserting empty elements to prevent creating unnecessary spacing.
    ///
    /// @author kongweiguang
    pub(super) fn readme_section(
        &self,
        plugin: &CatalogPlugin,
        preceded_by_summary: bool,
        theme: ThemeTokens,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        if let Some(error) = &self.readme_error {
            return Some(
                div()
                    .w_full()
                    .flex()
                    .flex_col()
                    .gap(theme.metrics.gap)
                    .child(
                        div()
                            .text_size(theme.text_sm)
                            .text_color(theme.error)
                            .child(crate::locale::text(
                                format!("说明加载失败：{error}"),
                                format!("Failed to load the description: {error}"),
                            )),
                    )
                    .child(
                        Button::new("extension-readme-retry")
                            .compact()
                            .ghost()
                            .label(crate::locale::text("重试", "Retry"))
                            .on_click(cx.listener(|page, _, _, cx| {
                                page.retry_readme(cx);
                            })),
                    )
                    .into_any_element(),
            );
        }
        self.readme.as_ref().map(|readme| {
            div()
                .w_full()
                .min_w(px(0.))
                .flex()
                .flex_col()
                .gap(theme.metrics.section_gap)
                .when(preceded_by_summary, |block| {
                    block.child(div().w_full().h(px(1.)).bg(theme.border))
                })
                .child(super::markdown::render_readme(
                    format!("extension-readme-{}", plugin.id.as_str()),
                    readme.clone(),
                ))
                .into_any_element()
        })
    }
}

/// Determine whether the "deleting extended data..." operation is protected by the lifecycle and the reason for its disabling. This helps prevent accidental deletion of plugins that are still enabled or have not been unmounted.
///
/// @author kongweiguang
pub(super) fn delete_data_protection(
    busy: bool,
    state_error: bool,
    installed_or_pending: bool,
    pending_remove: bool,
) -> (bool, Option<SharedString>) {
    if state_error {
        (
            true,
            Some(crate::locale::text(
                "已安装状态未确认，刷新状态后再操作",
                "Installed state unconfirmed; refresh state first",
            )),
        )
    } else if busy {
        (
            true,
            Some(crate::locale::text(
                "正在处理扩展操作",
                "Another extension operation is in progress",
            )),
        )
    } else if pending_remove {
        (
            true,
            Some(crate::locale::text(
                "重启完成卸载后可清理残留数据",
                "Restart to finish uninstall before deleting data",
            )),
        )
    } else if installed_or_pending {
        (
            true,
            Some(crate::locale::text(
                "请先卸载扩展并重启生效后再清理数据",
                "Uninstall and restart before deleting data",
            )),
        )
    } else {
        (false, None)
    }
}

/// In-transit writing operation status indicator: The progress of the installation process is described in a dedicated section. For other stages of writing, details are presented in a concise manner at the top of the page, along with relevant stage descriptions.
///
/// @author kongweiguang
pub(super) fn write_status_indicator(
    active_write: Option<&ActiveWrite>,
    target_id: &PluginId,
    writing: bool,
    theme: ThemeTokens,
) -> Option<AnyElement> {
    if !writing {
        return None;
    }
    let active = active_write?;
    let label = if &active.id == target_id {
        if matches!(
            active.stage,
            WriteStage::InstallingCatalog | WriteStage::InstallingFile | WriteStage::BatchUpdating
        ) {
            return None;
        }
        active.stage.label()
    } else {
        crate::locale::text("其他写操作进行中…", "Another write operation in progress…")
    };
    Some(
        div()
            .debug_selector(|| "extension-writing-indicator".into())
            .flex()
            .items_center()
            .gap(theme.metrics.gap / 2.)
            .text_size(theme.text_xs)
            .text_color(theme.muted)
            .child(Spinner::new().small().color(theme.muted))
            .child(label)
            .into_any_element(),
    )
}

/// Unify the definitions of "unmount" in the unified build management menu with "Delete Extended Data...", which is protected by the lifecycle. This eliminates duplicate menu definitions in multiple places.
///
/// @author kongweiguang
pub(super) fn manage_dropdown_menu(
    menu: PopupMenu,
    page: gpui_kit::Entity<ExtensionsPage>,
    uninstall: Option<(PluginId, bool)>,
    delete_id: PluginId,
    delete_disabled: bool,
    delete_reason: Option<SharedString>,
    theme: ThemeTokens,
) -> PopupMenu {
    let mut menu = crate::ui_popup::dropdown_menu(menu, theme);
    if let Some((uninstall_id, uninstall_disabled)) = uninstall {
        let uninstall_page = page.clone();
        menu = menu
            .item(
                PopupMenuItem::new(crate::locale::text("卸载", "Uninstall"))
                    .disabled(uninstall_disabled)
                    .on_click(move |_, _, app| {
                        let target = uninstall_id.clone();
                        uninstall_page.update(app, |page, cx| {
                            page.run_operation(
                                Operation::Change(ExtensionChange::Uninstall(target)),
                                cx,
                            )
                        });
                    }),
            )
            .item(PopupMenuItem::separator());
    }
    let mut menu = menu.item(
        PopupMenuItem::new(crate::locale::text(
            "删除扩展数据…",
            "Delete extension data…",
        ))
        .danger()
        .disabled(delete_disabled)
        .on_click(move |_, _, app| {
            let target = delete_id.clone();
            page.update(app, |page, cx| {
                page.open_confirmation(Confirmation::DeleteData(target), cx)
            });
        }),
    );
    if delete_disabled && let Some(reason) = delete_reason {
        menu = menu.item(PopupMenuItem::label(reason));
    }
    menu
}

/// In the quiet mode where expansion is not selected, the size of the icon slots follows the scaling of the current `rem`.
///
/// @author kongweiguang
pub(super) fn render_empty_detail(
    detail: gpui_kit::Stateful<Div>,
    theme: ThemeTokens,
) -> AnyElement {
    let scale = theme.text_body.as_f32() / 14.;
    detail
        .flex()
        .items_center()
        .justify_center()
        .gap(theme.metrics.gap)
        .child(
            div()
                .size(px(48. * scale))
                .rounded(theme.radius_panel)
                .bg(theme.muted_surface())
                .flex()
                .items_center()
                .justify_center()
                .child(
                    Icon::new(IconName::Puzzle)
                        .size(px(20. * scale))
                        .text_color(theme.muted),
                ),
        )
        .child(
            div()
                .text_size(theme.text_sm)
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(theme.foreground)
                .child(crate::locale::text(
                    "选择扩展查看详情",
                    "Select an extension to see its details",
                )),
        )
        .into_any_element()
}

/// Details identity header: The icon container is placed on the left in a fixed proportion. Title,
/// meta information rows, and action rows are arranged on the right side in sequence. The
/// placeholder remains unchanged until the icons are displayed; the height of the header or the
/// starting point of the text does not change.
///
/// @author kongweiguang
pub(super) fn detail_header(
    icon: ToolIcon,
    title: String,
    meta_row: Option<AnyElement>,
    action_row: Option<AnyElement>,
    theme: ThemeTokens,
) -> AnyElement {
    let scale = theme.text_body.as_f32() / 14.;
    div()
        .w_full()
        .flex()
        .items_start()
        .gap(theme.metrics.section_gap)
        .child(
            div()
                .size(px(48. * scale))
                .flex_shrink_0()
                .debug_selector(|| "extension-detail-icon".into())
                .rounded(theme.radius_panel)
                .bg(theme.muted_surface())
                .border_1()
                .border_color(theme.border)
                .flex()
                .items_center()
                .justify_center()
                .child(icon.component(theme.muted).size(px(24. * scale))),
        )
        .child(
            div()
                .flex_1()
                .min_w(px(0.))
                .flex()
                .flex_col()
                .gap(theme.metrics.gap * 0.75)
                .child(
                    div()
                        .w_full()
                        .truncate()
                        .text_size(theme.text_title)
                        .font_weight(FontWeight::BOLD)
                        .text_color(theme.foreground)
                        .child(title),
                )
                .when_some(meta_row, |column, meta| column.child(meta))
                .when_some(action_row, |column, actions| {
                    column.child(div().w_full().pt(theme.metrics.gap / 2.).child(actions))
                }),
        )
        .into_any_element()
}

/// In the Permissions tab, the main section displays a summary of access levels at the top, with individual permissions listed separately, separated by dividing lines.
///
/// @author kongweiguang
pub(super) fn detail_permissions_view(
    permissions: &[String],
    full_access: bool,
    theme: ThemeTokens,
    cx: &Context<ExtensionsPage>,
) -> AnyElement {
    let mono_font = cx.theme().mono_font_family.clone();
    let (badge_icon, badge_color, heading, subtitle) = if full_access {
        (
            IconName::ShieldAlert,
            theme.warning,
            crate::locale::text("完全访问", "Full access"),
            crate::locale::text(
                "此扩展以当前用户权限运行，清单权限仅为能力声明而非沙箱隔离。",
                "This extension runs with the current user's permissions; manifest permissions are declarations, not a sandbox.",
            ),
        )
    } else {
        (
            IconName::ShieldCheck,
            theme.success,
            crate::locale::text("受限访问", "Restricted access"),
            crate::locale::text(
                "此扩展仅通过声明的宿主能力接口运行。",
                "This extension runs only through the declared host capability APIs.",
            ),
        )
    };
    let summary = div()
        .w_full()
        .px(theme.metrics.panel_padding)
        .py(theme.metrics.gap * 1.5)
        .rounded(theme.control_radius)
        .bg(theme.muted_surface())
        .border_1()
        .border_color(theme.border)
        .flex()
        .items_start()
        .gap(theme.metrics.gap * 1.5)
        .child(
            div().pt(px(2.)).flex_shrink_0().child(
                Icon::new(badge_icon)
                    .size(theme.metrics.icon_size)
                    .text_color(badge_color),
            ),
        )
        .child(
            div()
                .flex_1()
                .min_w(px(0.))
                .flex()
                .flex_col()
                .gap(theme.metrics.gap / 2.)
                .child(
                    div()
                        .text_size(theme.text_sm)
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(theme.foreground)
                        .child(heading),
                )
                .child(
                    div()
                        .text_size(theme.text_xs)
                        .line_height(relative(1.5))
                        .text_color(theme.muted)
                        .child(subtitle),
                ),
        );
    let mut section = div()
        .w_full()
        .flex()
        .flex_col()
        .gap(theme.metrics.section_gap)
        .child(summary);
    if permissions.is_empty() {
        section = section.child(
            div()
                .text_size(theme.text_xs)
                .text_color(theme.muted)
                .child(crate::locale::text(
                    "无额外权限声明",
                    "No additional permissions declared",
                )),
        );
    } else {
        let mut list = div().w_full().flex().flex_col();
        let total = permissions.len();
        for (index, permission) in permissions.iter().enumerate() {
            let is_last = index + 1 == total;
            list = list.child(
                div()
                    .w_full()
                    .py(theme.metrics.gap * 1.25)
                    .when(!is_last, |row| row.border_b_1().border_color(theme.border))
                    .flex()
                    .flex_col()
                    .gap(px(2.))
                    .child(
                        div()
                            .font_family(mono_font.clone())
                            .text_size(theme.text_xs)
                            .font_weight(FontWeight::MEDIUM)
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
        section = section.child(list);
    }
    section.into_any_element()
}

/// Other Information tab: Displays additional information such as extension identifier, version, release date, compatible APIs, category, and source.
///
/// @author kongweiguang
pub(super) fn detail_info_view(
    plugin: &CatalogPlugin,
    current: Option<&InstalledPluginView>,
    available_version: Option<&CatalogVersion>,
    theme: ThemeTokens,
    cx: &Context<ExtensionsPage>,
) -> AnyElement {
    let mono_font = cx.theme().mono_font_family.clone();
    let mut rows: Vec<(SharedString, SharedString, bool, Hsla)> = Vec::new();
    rows.push((
        crate::locale::text("扩展 ID", "Extension ID"),
        SharedString::from(plugin.id.as_str().to_owned()),
        true,
        theme.foreground,
    ));
    if !plugin.publisher.is_empty() {
        rows.push((
            crate::locale::text("发布者", "Publisher"),
            SharedString::from(plugin.publisher.clone()),
            false,
            theme.foreground,
        ));
    }
    rows.push((
        crate::locale::text("已安装版本", "Installed version"),
        current
            .and_then(|installed| installed.version.as_ref())
            .map_or_else(
                || crate::locale::text("未安装", "Not installed"),
                |version| SharedString::from(format!("v{version}")),
            ),
        current.is_some_and(|installed| installed.version.is_some()),
        if current.is_some_and(|installed| installed.version.is_some()) {
            theme.foreground
        } else {
            theme.muted
        },
    ));
    if let Some(version) = available_version {
        rows.push((
            crate::locale::text("目录版本", "Catalog version"),
            SharedString::from(format!("v{}", version.version)),
            true,
            theme.foreground,
        ));
        if !version.published_at.trim().is_empty() {
            let published = chrono::DateTime::parse_from_rfc3339(version.published_at.trim())
                .map(|time| {
                    time.with_timezone(&chrono::Local)
                        .format("%Y-%m-%d %H:%M")
                        .to_string()
                })
                .unwrap_or_else(|_| version.published_at.trim().to_owned());
            rows.push((
                crate::locale::text("发布时间", "Published"),
                SharedString::from(published),
                false,
                theme.foreground,
            ));
        }
        if !version.api.trim().is_empty() {
            rows.push((
                crate::locale::text("兼容 API", "Host API"),
                SharedString::from(version.api.trim().to_owned()),
                true,
                theme.foreground,
            ));
        }
    }
    if !plugin.categories.is_empty() {
        rows.push((
            crate::locale::text("分类", "Categories"),
            SharedString::from(plugin.categories.join(" · ")),
            false,
            theme.foreground,
        ));
    }
    if let Some(installed) = current {
        let source = if installed.dev_link {
            crate::locale::text("开发链接", "Dev link")
        } else {
            crate::locale::text("本地/目录包", "Local / Catalog package")
        };
        rows.push((
            crate::locale::text("安装来源", "Source"),
            source,
            false,
            theme.foreground,
        ));
    }
    detail_meta_table(rows, mono_font, theme)
}

/// Dual-column metadata table: The left column displays values at a fixed width, adjusted according to the current `rem` value. The right column automatically wraps to the next line when necessary. Lines are separated by 1-pixel thin borders.
///
/// @author kongweiguang
pub(super) fn detail_meta_table(
    rows: Vec<(SharedString, SharedString, bool, Hsla)>,
    mono_font: SharedString,
    theme: ThemeTokens,
) -> AnyElement {
    let scale = theme.text_body.as_f32() / 14.;
    let mut table = div().w_full().flex().flex_col();
    let total = rows.len();
    for (index, (key, value, mono, value_color)) in rows.into_iter().enumerate() {
        let is_last = index + 1 == total;
        table = table.child(
            div()
                .w_full()
                .py(theme.metrics.gap * 1.25)
                .when(!is_last, |row| row.border_b_1().border_color(theme.border))
                .flex()
                .items_baseline()
                .gap(theme.metrics.section_gap)
                .child(
                    div()
                        .w(px(92. * scale))
                        .flex_shrink_0()
                        .text_size(theme.text_xs)
                        .text_color(theme.muted)
                        .child(key),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w(px(0.))
                        .text_size(theme.text_xs)
                        .text_color(value_color)
                        .when(mono, |cell| cell.font_family(mono_font.clone()))
                        .child(value),
                ),
        );
    }
    table.into_any_element()
}

/// Instructions for pausing updates when the authority status is unknown. The recovery path always points to the refresh state at the top of the page.
pub(super) fn state_error_note(error: &str, theme: ThemeTokens) -> AnyElement {
    div()
        .text_size(theme.text_xs)
        .text_color(theme.muted)
        .child(crate::locale::text(
            format!("状态未确认，写入已禁用：{error}。请刷新状态后重试。"),
            format!(
                "State is unconfirmed; writes are disabled: {error}. Refresh the state and retry."
            ),
        ))
        .into_any_element()
}

/// For all pending changes, a unified prompt for restarting will be displayed. The queuing status will not be disguised as having been successfully applied.
pub(super) fn pending_restart_text(theme: ThemeTokens) -> AnyElement {
    div()
        .text_size(theme.text_xs)
        .text_color(theme.warning)
        .child(crate::locale::text(
            "变更已提交，重启后生效。",
            "The change is committed and takes effect after restart.",
        ))
        .into_any_element()
}

/// For linking external repositories with update logs, only HTTPS addresses without credentials are accepted. The layout should be simple, with the publisher listed alongside the other items.
///
/// @author kongweiguang
pub(super) fn external_link(
    id: &'static str,
    label: SharedString,
    url: String,
    theme: ThemeTokens,
    cx: &mut Context<ExtensionsPage>,
) -> Button {
    let url = crate::plugins::external::view::allowed_external_url(&url);
    Button::new(id)
        .compact()
        .ghost()
        .xsmall()
        .text_color(theme.muted)
        .icon(Icon::new(IconName::ExternalLink).size(theme.text_xs))
        .label(label)
        .disabled(url.is_none())
        .on_click(cx.listener(move |_, _, _, cx| {
            if let Some(url) = &url {
                cx.open_url(url.as_str());
            }
        }))
}
