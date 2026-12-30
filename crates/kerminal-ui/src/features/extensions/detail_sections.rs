//! 扩展中心右侧详情的子区段与可复用渲染部件：操作分体菜单、反馈条、README、
//! 权限声明页签与元信息属性表。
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

impl ExtensionsPage {
    /// 已安装扩展的统一管理分段按钮：左侧执行启用/禁用，右侧下拉菜单收纳卸载与受保护的数据清理项。
    ///
    /// @author kongweiguang
    #[allow(clippy::too_many_arguments)]
    pub(super) fn installed_manage_button(
        &self,
        id: PluginId,
        button_id: &'static str,
        toggle_id: &'static str,
        enabled: bool,
        pending_change: bool,
        theme: ThemeTokens,
        cx: &mut Context<Self>,
    ) -> DropdownButton {
        let toggle_target = id.clone();
        let uninstall_target = id.clone();
        let delete_target = id.clone();
        let menu_disabled = self.busy || self.state_error.is_some();
        let toggle_disabled = self.busy || pending_change || self.state_error.is_some();
        let uninstall_disabled = self.busy || pending_change || self.state_error.is_some();
        let pending_remove = self.overview.as_ref().is_some_and(|overview| {
            matches!(
                overview.pending.get(&id),
                Some(PendingPluginOperation::Remove)
            )
        });
        let (delete_disabled, delete_reason) =
            delete_data_protection(self.busy, self.state_error.is_some(), true, pending_remove);
        let toggle_label = match self.active_write.as_ref() {
            Some(active)
                if active.id == id
                    && matches!(active.stage, WriteStage::Enabling | WriteStage::Disabling) =>
            {
                active.stage.label()
            }
            _ if enabled => crate::locale::text("禁用", "Disable"),
            _ => crate::locale::text("启用", "Enable"),
        };
        let page_entity = cx.entity();
        DropdownButton::new(button_id)
            .small()
            .outline()
            .disabled(menu_disabled)
            .menu_accessibility_label(crate::locale::text(
                "更多管理操作",
                "More extension actions",
            ))
            .button(
                Button::new(toggle_id)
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
                    })),
            )
            .dropdown_menu_with_anchor(Anchor::TopLeft, move |menu, _, _| {
                manage_dropdown_menu(
                    menu,
                    page_entity.clone(),
                    Some((uninstall_target.clone(), uninstall_disabled)),
                    delete_target.clone(),
                    delete_disabled,
                    delete_reason.clone(),
                    theme,
                )
            })
    }

    /// 未确认 drop-in 扩展的分体按钮：左侧执行显式确认并启用，右侧下拉菜单保留卸载与受保护数据清理。
    /// 目录详情与本地详情共用同一实现，避免两边操作门禁漂移。
    ///
    /// @author kongweiguang
    #[allow(clippy::too_many_arguments)]
    pub(super) fn confirm_drop_in_button(
        &self,
        id: PluginId,
        inspection: DropInInspection,
        menu_id: &'static str,
        button_id: &'static str,
        pending_change: bool,
        theme: ThemeTokens,
        cx: &mut Context<Self>,
    ) -> DropdownButton {
        let uninstall_id = id.clone();
        let delete_id = id.clone();
        let menu_disabled = self.busy || self.state_error.is_some();
        let uninstall_disabled = self.busy || pending_change || self.state_error.is_some();
        let pending_remove = self.overview.as_ref().is_some_and(|overview| {
            matches!(
                overview.pending.get(&id),
                Some(PendingPluginOperation::Remove)
            )
        });
        let (delete_disabled, delete_reason) =
            delete_data_protection(self.busy, self.state_error.is_some(), true, pending_remove);
        let confirming = self.writing
            && self.active_write.as_ref().is_some_and(|active| {
                active.id == id && active.stage == WriteStage::ConfirmingDropIn
            });
        let page_entity = cx.entity();
        DropdownButton::new(menu_id)
            .small()
            .primary()
            .disabled(menu_disabled)
            .menu_accessibility_label(crate::locale::text(
                "更多管理操作",
                "More extension actions",
            ))
            .button(
                Button::new(button_id)
                    .label(if confirming {
                        WriteStage::ConfirmingDropIn.label()
                    } else {
                        crate::locale::text("确认并启用", "Confirm and enable")
                    })
                    .disabled(
                        self.busy
                            || pending_change
                            || self.state_error.is_some()
                            || drop_in_confirmation_operation(&inspection).is_none(),
                    )
                    .on_click(cx.listener(move |page, _, _, cx| {
                        page.open_confirmation(Confirmation::DropIn(inspection.clone()), cx);
                    })),
            )
            .dropdown_menu_with_anchor(Anchor::TopLeft, move |menu, _, _| {
                manage_dropdown_menu(
                    menu,
                    page_entity.clone(),
                    Some((uninstall_id.clone(), uninstall_disabled)),
                    delete_id.clone(),
                    delete_disabled,
                    delete_reason.clone(),
                    theme,
                )
            })
    }

    /// 磁盘缺失、损坏或不受支持扩展的统一管理按钮：隐藏无效的启停入口，只保留卸载与受保护数据清理。
    ///
    /// @author kongweiguang
    #[allow(clippy::too_many_arguments)]
    pub(super) fn installed_unavailable_button(
        &self,
        id: PluginId,
        menu_id: &'static str,
        button_id: &'static str,
        pending_change: bool,
        theme: ThemeTokens,
        cx: &mut Context<Self>,
    ) -> DropdownButton {
        let target = id.clone();
        let delete_target = id.clone();
        let menu_disabled = self.busy || self.state_error.is_some();
        let pending_remove = self.overview.as_ref().is_some_and(|overview| {
            matches!(
                overview.pending.get(&id),
                Some(PendingPluginOperation::Remove)
            )
        });
        let (delete_disabled, delete_reason) =
            delete_data_protection(self.busy, self.state_error.is_some(), true, pending_remove);
        let uninstalling = self.writing
            && self
                .active_write
                .as_ref()
                .is_some_and(|active| active.id == id && active.stage == WriteStage::Uninstalling);
        let page_entity = cx.entity();
        DropdownButton::new(menu_id)
            .small()
            .outline()
            .disabled(menu_disabled)
            .menu_accessibility_label(crate::locale::text(
                "更多管理操作",
                "More extension actions",
            ))
            .button(
                Button::new(button_id)
                    .label(if uninstalling {
                        WriteStage::Uninstalling.label()
                    } else {
                        crate::locale::text("卸载", "Uninstall")
                    })
                    .disabled(self.busy || pending_change || self.state_error.is_some())
                    .on_click(cx.listener(move |page, _, _, cx| {
                        page.run_operation(
                            Operation::Change(ExtensionChange::Uninstall(target.clone())),
                            cx,
                        )
                    })),
            )
            .dropdown_menu_with_anchor(Anchor::TopLeft, move |menu, _, _| {
                manage_dropdown_menu(
                    menu,
                    page_entity.clone(),
                    None,
                    delete_target.clone(),
                    delete_disabled,
                    delete_reason.clone(),
                    theme,
                )
            })
    }

    /// 对象级反馈只在反馈来源与当前详情完全一致时出现；没有归属的状态由页头弹层承载。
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

    /// README 失败只影响正文并保留重试入口；加载中返回 `None`，避免插入空元素制造额外间距。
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

/// 判定“删除扩展数据…”是否受生命周期保护以及禁用原因，防止对仍启用或未卸载生效的插件误清数据。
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

/// 在途写操作忙态指示器：安装进度已有专门行内表达，其他写阶段在详情头部展示紧凑微调与阶段文案。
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

/// 统一构建管理分体菜单中的“卸载”与受生命周期保护的“删除扩展数据…”，消除多处重复菜单定义。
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

/// 未选择扩展时的安静空态，图标槽尺寸跟随当前 `rem` 缩放。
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

/// 详情身份头：固定比例图标容器在左，右侧依次排列标题、元信息行与动作行，
/// 图标未到达前占位一致，不改变头部高度或正文起点。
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

/// 权限页签正文：顶部访问级别摘要条 + 细分隔线隔开的逐项权限表。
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

/// 其他信息页签：用双列属性表呈现扩展标识、版本、发布时间、兼容 API、分类与来源。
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

/// 双列元信息表：左列按当前 `rem` 缩放固定宽度，右列自适应折行；行间用 1px 细线分隔。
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

/// 权威状态未知时所有详情共用的停写说明；恢复路径统一指向页头的刷新状态。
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

/// pending 变更统一提示重启，不把排队状态伪装成已生效。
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

/// 外部仓库与更新日志链接只接受无凭据的 HTTPS 地址；使用轻量行内样式与发布者并排。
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
