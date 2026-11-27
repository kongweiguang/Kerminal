//! 扩展中心右侧详情面板：详情路由、目录/本地/待重启头部组装与窄窗键盘返回。
//!
//! 分体管理菜单、反馈块、README、权限表与元信息属性表放在 `detail_sections`，
//! 固定身份槽与按需加载的 README 确保异步内容到达时不引发排版跳动。
//!
//! @author kongweiguang

use super::ExtensionsPage;
use super::detail_sections::{
    delete_data_protection, detail_header, detail_info_view, detail_meta_table,
    detail_permissions_view, external_link, manage_dropdown_menu, pending_restart_text,
    render_empty_detail, state_error_note, write_status_indicator,
};
use super::list::extension_scroll_viewport;
use super::state::{
    Confirmation, DetailTab, Operation, RowTone, SelectedEntry, StoredActionsPolicy, WriteStage,
    drop_in_confirmation_operation, drop_in_state, drop_in_status_label, is_registered_plugin,
    label, progress_label, selection, stored_actions_policy,
};
use crate::plugins::tools::ToolIcon;
use crate::theme::ThemeTokens;
use gpui_kit::{
    Anchor, AnyElement, Context, Div, InteractiveElement as _, IntoElement, KeyDownEvent,
    ParentElement as _, SharedString, StatefulInteractiveElement as _, Styled as _, Window,
    assets::IconName,
    component::{
        ActiveTheme as _, Disableable as _, Sizable as _,
        button::{Button, ButtonVariants as _, DropdownButton},
        tab::{Tab, TabBar},
    },
    div,
    prelude::FluentBuilder as _,
    px, relative,
};
use kerminal_application::extensions::{
    CatalogPlugin, ExtensionChange, InstalledPluginView, PendingPluginOperation,
};
use kerminal_domain::plugins::{PluginId, PluginInstallStatus};

impl ExtensionsPage {
    /// 详情标题与主操作区固定在上方，权限、元信息与 README 在下方独立滚动。
    ///
    /// @author kongweiguang
    pub(super) fn render_detail(
        &self,
        narrow: bool,
        theme: ThemeTokens,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let mut detail = div()
            .id("extension-detail")
            .flex_1()
            .min_w(px(0.))
            .h_full()
            .flex()
            .flex_col()
            .when(!narrow, |detail| {
                detail.border_l_1().border_color(theme.border)
            })
            .track_focus(&self.detail_focus)
            .on_key_down(cx.listener(Self::handle_detail_key));
        if narrow {
            detail = detail.child(
                div()
                    .px(theme.metrics.panel_padding)
                    .py(theme.metrics.gap)
                    .border_b_1()
                    .border_color(theme.border)
                    .flex()
                    .items_center()
                    .justify_start()
                    .child(
                        div()
                            .debug_selector(|| "extension-back-to-list".into())
                            .child(
                                Button::new("extension-back-to-list")
                                    .compact()
                                    .ghost()
                                    .icon(IconName::ArrowLeft)
                                    .label(crate::locale::text("返回列表", "Back to list"))
                                    .on_click(cx.listener(|page, _, window, cx| {
                                        page.back_to_list = true;
                                        window.focus(&page.list_focus, cx);
                                        cx.notify();
                                    })),
                            ),
                    ),
            );
        }

        let fixed = div()
            .w_full()
            .flex_shrink_0()
            .px(theme.metrics.dialog_padding)
            .pt(theme.metrics.section_gap)
            .flex()
            .flex_col()
            .gap(theme.metrics.gap * 1.5);
        let scroll = div()
            .id("extension-detail-body")
            .flex_1()
            .min_h(px(0.))
            .overflow_y_scroll()
            .track_scroll(&self.detail_scroll)
            .px(theme.metrics.dialog_padding)
            .py(theme.metrics.section_gap)
            .flex()
            .flex_col()
            .gap(theme.metrics.section_gap);

        if let Some(plugin) = self.selected_plugin().cloned() {
            return self.render_catalog_detail(detail, fixed, scroll, plugin, theme, cx);
        }
        if let Some((id, installed)) = self.selected.as_ref().and_then(|entry| {
            let SelectedEntry::Plugin(id) = entry;
            self.overview
                .as_ref()?
                .installed
                .get(id)
                .map(|entry| (id.clone(), entry.clone()))
        }) {
            return self.render_local_detail(detail, fixed, scroll, id, installed, theme, cx);
        }
        if let Some(id) = self.selected.as_ref().and_then(|entry| {
            let SelectedEntry::Plugin(id) = entry;
            self.overview
                .as_ref()
                .is_some_and(|overview| {
                    !overview.installed.contains_key(id) && overview.pending.contains_key(id)
                })
                .then_some(id.clone())
        }) {
            return self.render_pending_detail(detail, fixed, scroll, id, theme, cx);
        }
        if let Some(id) = self.selected.as_ref().and_then(|entry| {
            let SelectedEntry::Plugin(id) = entry;
            self.overview
                .as_ref()
                .is_some_and(|overview| overview.orphan_data.contains(id))
                .then_some(id.clone())
        }) {
            return self.render_orphan_data_detail(detail, fixed, scroll, id, theme, cx);
        }

        render_empty_detail(detail, theme)
    }

    /// 目录扩展详情：支持安装/更新、已安装启停与卸载、以及概览/权限/元信息三页签。
    ///
    /// @author kongweiguang
    fn render_catalog_detail(
        &self,
        detail: gpui_kit::Stateful<Div>,
        mut fixed: Div,
        mut scroll: gpui_kit::Stateful<Div>,
        plugin: CatalogPlugin,
        theme: ThemeTokens,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let current = self
            .overview
            .as_ref()
            .and_then(|overview| overview.installed.get(&plugin.id))
            .cloned();
        let pending_kind = self
            .overview
            .as_ref()
            .and_then(|overview| overview.pending.get(&plugin.id));
        let pending_change = pending_kind.is_some();
        let available = selection(
            &plugin,
            &self.host_api,
            self.catalog.as_ref().map(|snapshot| &snapshot.identity),
        );
        let available_version = available.as_ref().and_then(|selected| {
            plugin
                .versions
                .iter()
                .find(|version| version.version == selected.version)
        });
        let install_target = match current.as_ref() {
            Some(_) => self.update_selection(&plugin.id),
            None => available.clone(),
        };
        let installing = self.active_install.as_ref() == Some(&plugin.id);
        let display_title = label(&plugin.name, plugin.id.as_str()).to_owned();

        let mut meta_row = div()
            .flex()
            .flex_wrap()
            .items_center()
            .gap_x(theme.metrics.gap * 1.5)
            .gap_y(theme.metrics.gap / 2.);
        if !plugin.publisher.is_empty() {
            meta_row = meta_row.child(
                div()
                    .text_size(theme.text_xs)
                    .text_color(theme.muted)
                    .child(plugin.publisher.clone()),
            );
        }
        if crate::plugins::external::view::allowed_external_url(&plugin.repository).is_some() {
            meta_row = meta_row.child(
                div()
                    .debug_selector(|| "extension-repository".into())
                    .child(external_link(
                        "extension-repository",
                        crate::locale::text("仓库", "Repository"),
                        plugin.repository.clone(),
                        theme,
                        cx,
                    )),
            );
        }
        if let Some(url) = available_version.and_then(|version| version.changelog_url.clone()) {
            meta_row = meta_row.child(div().debug_selector(|| "extension-changelog".into()).child(
                external_link(
                    "extension-changelog",
                    crate::locale::text("更新日志", "Changelog"),
                    url,
                    theme,
                    cx,
                ),
            ));
        }

        let mut action_row = div()
            .debug_selector(|| "extension-detail-actions".into())
            .w_full()
            .flex()
            .flex_wrap()
            .items_center()
            .gap(theme.metrics.gap * 1.5);
        let mut update_blocked_note: Option<SharedString> = None;
        if installing {
            action_row =
                action_row
                    .child(
                        div()
                            .text_size(theme.text_xs)
                            .text_color(theme.foreground)
                            .child(self.progress.as_ref().map(progress_label).unwrap_or_else(
                                || crate::locale::text("准备中", "Preparing").to_string(),
                            )),
                    )
                    .child(
                        Button::new("extension-install-cancel")
                            .small()
                            .outline()
                            .label(if self.batch.is_some() {
                                crate::locale::text("取消批量更新", "Cancel batch update")
                            } else {
                                crate::locale::text("取消安装", "Cancel install")
                            })
                            .accessibility_label(if self.batch.is_some() {
                                crate::locale::text("取消批量更新", "Cancel batch update")
                            } else {
                                crate::locale::text("取消安装", "Cancel install")
                            })
                            .disabled(self.cancel.is_none())
                            .on_click(cx.listener(|page, _, _, cx| {
                                page.cancel();
                                cx.notify();
                            })),
                    );
        } else if pending_change {
            // 待重启状态由右侧版本状态统一表达，不再重复禁用安装按钮。
        } else if let Some(target) = install_target.clone() {
            let caption = if current.is_some() {
                crate::locale::text("更新", "Update")
            } else {
                crate::locale::text("安装", "Install")
            };
            action_row = action_row.child(
                div().debug_selector(|| "extension-install".into()).child(
                    Button::new("extension-install")
                        .primary()
                        .small()
                        .label(caption)
                        .disabled(self.busy || self.offline || self.state_error.is_some())
                        .on_click(cx.listener(move |page, _, _, cx| {
                            page.open_confirmation(Confirmation::Install(target.clone()), cx);
                        })),
                ),
            );
        } else if let Some(installed) = current.as_ref()
            && installed
                .version
                .as_ref()
                .zip(available.as_ref())
                .is_some_and(|(current_version, available)| {
                    available.version.as_semver() > current_version.as_semver()
                })
            && matches!(installed.status, PluginInstallStatus::Unsupported { .. })
        {
            update_blocked_note = Some(crate::locale::text(
                "当前版本不受支持；卸载后重新安装市场版本。",
                "The current version is unsupported; uninstall it, then install the marketplace version.",
            ));
        }
        if let Some(installed) = current.clone() {
            action_row = action_row.child(self.installed_manage_button(
                plugin.id.clone(),
                "extension-manage",
                "extension-toggle",
                installed.enabled,
                pending_change,
                theme,
                cx,
            ));
        }
        let has_orphan_data = current.is_none()
            && !pending_change
            && self
                .overview
                .as_ref()
                .is_some_and(|overview| overview.orphan_data.contains(&plugin.id));
        if has_orphan_data {
            let clean_id = plugin.id.clone();
            let deleting = self.writing
                && self.active_write.as_ref().is_some_and(|active| {
                    active.id == plugin.id && active.stage == WriteStage::DeletingData
                });
            action_row = action_row.child(
                div()
                    .debug_selector(|| "extension-clean-orphan-data".into())
                    .child(
                        Button::new("extension-clean-orphan-data")
                            .outline()
                            .small()
                            .label(if deleting {
                                WriteStage::DeletingData.label()
                            } else {
                                crate::locale::text("清理残留扩展数据…", "Clean up leftover data…")
                            })
                            .disabled(self.busy || self.state_error.is_some())
                            .on_click(cx.listener(move |page, _, _, cx| {
                                page.open_confirmation(
                                    Confirmation::DeleteData(clean_id.clone()),
                                    cx,
                                );
                            })),
                    ),
            );
        }
        if let Some(indicator) =
            write_status_indicator(self.active_write.as_ref(), &plugin.id, self.writing, theme)
        {
            action_row = action_row.child(indicator);
        }
        let version_color = if pending_change {
            theme.warning
        } else {
            theme.muted
        };
        action_row = action_row.child(
            div()
                .debug_selector(|| "extension-detail-version".into())
                .text_size(theme.text_xs)
                .text_color(version_color)
                .child(super::state::detail_version_line(
                    available.as_ref(),
                    current.as_ref(),
                    pending_kind,
                )),
        );

        fixed = fixed.pb(theme.metrics.gap * 1.5).child(detail_header(
            self.entry_icon(&SelectedEntry::Plugin(plugin.id.clone())),
            display_title,
            Some(meta_row.into_any_element()),
            Some(action_row.into_any_element()),
            theme,
        ));
        if has_orphan_data {
            fixed = fixed.child(
                div()
                    .text_size(theme.text_xs)
                    .text_color(theme.muted)
                    .child(crate::locale::text(
                        "该扩展已卸载，但本地仍保留设置、数据目录或加密凭据。",
                        "This extension is uninstalled, but settings, data directory, or encrypted credentials remain locally.",
                    )),
            );
        }
        if let Some(note) = update_blocked_note {
            fixed = fixed.child(
                div()
                    .debug_selector(|| "extension-update-blocked".into())
                    .text_size(theme.text_xs)
                    .text_color(theme.muted)
                    .child(note),
            );
        }
        if let Some(error) = &self.state_error {
            fixed = fixed.child(state_error_note(error, theme));
        }
        if self.offline && !pending_change && available.is_some() {
            fixed = fixed.child(
                div()
                    .text_size(theme.text_xs)
                    .text_color(theme.muted)
                    .child(crate::locale::text(
                        "离线时不能安装或更新；刷新目录后重试",
                        "Can’t install or update while offline; refresh the catalog and retry.",
                    )),
            );
        }
        if let Some(feedback) =
            self.feedback_block(&SelectedEntry::Plugin(plugin.id.clone()), theme, cx)
        {
            fixed = fixed.child(feedback);
        }

        let page_entity = cx.entity();
        let detail_tabs = div()
            .w_full()
            .flex_shrink_0()
            .px(theme.metrics.dialog_padding)
            .border_b_1()
            .border_color(theme.border)
            .child(
                TabBar::new("extension-detail-tabs")
                    .underline()
                    .small()
                    .selected_index(self.detail_tab.index())
                    .on_click(move |index, _, app| {
                        let tab = DetailTab::from_index(*index);
                        page_entity.update(app, |page, cx| page.select_detail_tab(tab, cx));
                    })
                    .child(
                        Tab::new()
                            .aria_label(crate::locale::text("概览", "Overview"))
                            .label(crate::locale::text("概览", "Overview")),
                    )
                    .child(
                        Tab::new()
                            .aria_label(crate::locale::text("权限", "Permissions"))
                            .label(crate::locale::text("权限", "Permissions")),
                    )
                    .child(
                        Tab::new()
                            .aria_label(crate::locale::text("其他信息", "Details"))
                            .label(crate::locale::text("其他信息", "Details")),
                    ),
            )
            .into_any_element();

        let full_access = available_version.is_some_and(|version| version.requires_full_access());
        match self.detail_tab {
            DetailTab::Overview => {
                let description = label(&plugin.description, "").trim();
                let has_description = !description.is_empty();
                if has_description {
                    scroll = scroll.child(
                        div()
                            .w_full()
                            .text_size(theme.text_sm)
                            .line_height(relative(1.65))
                            .text_color(theme.foreground)
                            .child(description.to_owned()),
                    );
                }
                if let Some(readme_block) = self.readme_section(&plugin, has_description, theme, cx)
                {
                    scroll = scroll.child(readme_block);
                }
            }
            DetailTab::Permissions => {
                scroll = scroll.child(detail_permissions_view(
                    &plugin.permissions,
                    full_access,
                    theme,
                    cx,
                ));
            }
            DetailTab::Info => {
                scroll = scroll.child(detail_info_view(
                    &plugin,
                    current.as_ref(),
                    available_version,
                    theme,
                    cx,
                ));
            }
        }

        detail
            .child(fixed)
            .child(detail_tabs)
            .child(extension_scroll_viewport(scroll, &self.detail_scroll))
            .into_any_element()
    }

    /// 本地安装或手动放入（drop-in）扩展详情：保留显式确认启用、卸载与清除数据闭环。
    ///
    /// @author kongweiguang
    #[allow(clippy::too_many_arguments)]
    fn render_local_detail(
        &self,
        detail: gpui_kit::Stateful<Div>,
        mut fixed: Div,
        mut scroll: gpui_kit::Stateful<Div>,
        id: PluginId,
        installed: InstalledPluginView,
        theme: ThemeTokens,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let pending_change = self
            .overview
            .as_ref()
            .is_some_and(|overview| overview.pending.contains_key(&id));
        let pending_remove = self.overview.as_ref().is_some_and(|overview| {
            matches!(
                overview.pending.get(&id),
                Some(PendingPluginOperation::Remove)
            )
        });
        let enabled = installed.enabled;
        let registered = is_registered_plugin(self.overview.as_ref(), &id);
        let inspection = (!registered)
            .then(|| self.drop_ins.iter().find(|inspection| inspection.id == id))
            .flatten();
        let is_drop_in = !registered
            && !installed.dev_link
            && (inspection.is_some()
                || (!enabled && installed.status == PluginInstallStatus::Ready));
        let drop_state = is_drop_in.then(|| drop_in_state(&installed, inspection));
        let policy = stored_actions_policy(&installed, inspection);
        let display_name = inspection
            .filter(|inspection| !inspection.name.is_empty())
            .map_or_else(
                || id.as_str().to_owned(),
                |inspection| label(&inspection.name, id.as_str()).to_owned(),
            );
        let source_text = if installed.dev_link {
            crate::locale::text("开发链接", "Dev link")
        } else if is_drop_in {
            crate::locale::text("手动放入", "Manually added")
        } else {
            crate::locale::text("本地安装", "Local installation")
        };

        let mut action_row = div()
            .flex()
            .flex_wrap()
            .items_center()
            .gap(theme.metrics.gap * 1.5);
        if policy == StoredActionsPolicy::Manage {
            action_row = action_row.child(self.installed_manage_button(
                id.clone(),
                "extension-manage-local",
                "extension-toggle-local",
                enabled,
                pending_change,
                theme,
                cx,
            ));
        } else if policy == StoredActionsPolicy::ConfirmDropIn
            && let Some(inspection) = inspection.cloned()
        {
            let uninstall_id = id.clone();
            let delete_id = id.clone();
            let menu_disabled = self.busy || self.state_error.is_some();
            let uninstall_disabled = self.busy || pending_change || self.state_error.is_some();
            let (delete_disabled, delete_reason) =
                delete_data_protection(self.busy, self.state_error.is_some(), true, pending_remove);
            let confirming = self.writing
                && self.active_write.as_ref().is_some_and(|active| {
                    active.id == id && active.stage == WriteStage::ConfirmingDropIn
                });
            let page_entity = cx.entity();
            action_row = action_row.child(
                DropdownButton::new("extension-confirm-drop-in-menu")
                    .small()
                    .primary()
                    .disabled(menu_disabled)
                    .button(
                        Button::new("extension-confirm-drop-in")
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
                                page.open_confirmation(
                                    Confirmation::DropIn(inspection.clone()),
                                    cx,
                                );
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
                    }),
            );
        } else {
            let target = id.clone();
            let delete_target = id.clone();
            let menu_disabled = self.busy || self.state_error.is_some();
            let (delete_disabled, delete_reason) =
                delete_data_protection(self.busy, self.state_error.is_some(), true, pending_remove);
            let uninstalling = self.writing
                && self.active_write.as_ref().is_some_and(|active| {
                    active.id == id && active.stage == WriteStage::Uninstalling
                });
            let page_entity = cx.entity();
            action_row = action_row.child(
                DropdownButton::new("extension-uninstall-local-menu")
                    .small()
                    .outline()
                    .disabled(menu_disabled)
                    .button(
                        Button::new("extension-uninstall-local")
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
                    }),
            );
        }
        if let Some(indicator) =
            write_status_indicator(self.active_write.as_ref(), &id, self.writing, theme)
        {
            action_row = action_row.child(indicator);
        }
        action_row = action_row.child(
            div()
                .text_size(theme.text_xs)
                .text_color(theme.muted)
                .child(
                    installed
                        .version
                        .as_ref()
                        .map_or_else(|| "-".to_owned(), |version| format!("v{version}")),
                ),
        );

        fixed = fixed
            .pb(theme.metrics.section_gap)
            .border_b_1()
            .border_color(theme.border)
            .child(detail_header(
                self.entry_icon(&SelectedEntry::Plugin(id.clone())),
                display_name,
                Some(
                    div()
                        .text_size(theme.text_xs)
                        .text_color(theme.muted)
                        .child(format!("{source_text} · {}", id.as_str()))
                        .into_any_element(),
                ),
                Some(action_row.into_any_element()),
                theme,
            ));
        if is_drop_in && pending_change {
            fixed = fixed.child(pending_restart_text(theme));
        }
        if let Some(error) = &self.state_error {
            fixed = fixed.child(state_error_note(error, theme));
        }
        if let Some(feedback) = self.feedback_block(&SelectedEntry::Plugin(id.clone()), theme, cx) {
            fixed = fixed.child(feedback);
        }

        let mono_font = cx.theme().mono_font_family.clone();
        let mut rows = vec![
            (
                crate::locale::text("扩展 ID", "Extension ID"),
                SharedString::from(id.as_str().to_owned()),
                true,
                theme.foreground,
            ),
            (
                crate::locale::text("来源", "Source"),
                source_text,
                false,
                theme.foreground,
            ),
        ];
        if is_drop_in {
            let (status, tone) = drop_state.map_or_else(
                || {
                    (
                        crate::locale::text("正在检查磁盘状态", "Checking disk state"),
                        RowTone::Muted,
                    )
                },
                drop_in_status_label,
            );
            let fingerprint = inspection
                .and_then(|inspection| inspection.fingerprint.as_deref())
                .map_or_else(
                    || crate::locale::text("未读取", "Not read"),
                    |_| crate::locale::text("可用", "Available"),
                );
            rows.push((
                crate::locale::text("磁盘状态", "Disk state"),
                status,
                false,
                tone.color(theme),
            ));
            rows.push((
                crate::locale::text("指纹", "Fingerprint"),
                fingerprint,
                false,
                theme.foreground,
            ));
        } else {
            scroll = scroll.child(
                div()
                    .text_size(theme.text_sm)
                    .line_height(relative(1.6))
                    .text_color(theme.muted)
                    .child(crate::locale::text(
                        "本地安装或目录中不可用的扩展仍可在此管理。",
                        "Extensions installed locally or removed from the catalog remain manageable here.",
                    )),
            );
        }
        scroll = scroll.child(detail_meta_table(rows, mono_font, theme));
        if let Some(inspection) = inspection.filter(|info| !info.permissions.is_empty()) {
            let full_access = inspection
                .permissions
                .iter()
                .any(|permission| permission == "full-access");
            scroll = scroll.child(detail_permissions_view(
                &inspection.permissions,
                full_access,
                theme,
                cx,
            ));
        }
        detail
            .child(fixed)
            .child(extension_scroll_viewport(scroll, &self.detail_scroll))
            .into_any_element()
    }

    /// 首次安装待重启条目详情：说明已提交状态与重启生效规则。
    ///
    /// @author kongweiguang
    fn render_pending_detail(
        &self,
        detail: gpui_kit::Stateful<Div>,
        mut fixed: Div,
        mut scroll: gpui_kit::Stateful<Div>,
        id: PluginId,
        theme: ThemeTokens,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let status_text = crate::locale::text(
            "安装已提交 · 重启后生效",
            "Installation submitted · Restart required",
        );
        fixed = fixed
            .pb(theme.metrics.section_gap)
            .border_b_1()
            .border_color(theme.border)
            .child(detail_header(
                ToolIcon::builtin(IconName::Puzzle),
                id.as_str().to_owned(),
                Some(
                    div()
                        .text_size(theme.text_xs)
                        .text_color(theme.muted)
                        .child(crate::locale::text(
                            "待重启 · 尚无安装记录",
                            "Pending restart · no install record yet",
                        ))
                        .into_any_element(),
                ),
                Some(
                    div()
                        .text_size(theme.text_xs)
                        .text_color(theme.warning)
                        .child(status_text)
                        .into_any_element(),
                ),
                theme,
            ));
        if let Some(error) = &self.state_error {
            fixed = fixed.child(state_error_note(error, theme));
        }
        if let Some(feedback) = self.feedback_block(&SelectedEntry::Plugin(id), theme, cx) {
            fixed = fixed.child(feedback);
        }
        scroll = scroll.child(
            div()
                .text_size(theme.text_sm)
                .line_height(relative(1.6))
                .text_color(theme.muted)
                .child(crate::locale::text(
                    "重启应用后，该扩展才会出现在已安装列表。",
                    "The extension appears in the installed list after restarting.",
                )),
        );
        detail
            .child(fixed)
            .child(extension_scroll_viewport(scroll, &self.detail_scroll))
            .into_any_element()
    }

    /// 已彻底卸载生效但仍残留数据目录的条目详情：暴露显式数据清理确认入口。
    ///
    /// @author kongweiguang
    fn render_orphan_data_detail(
        &self,
        detail: gpui_kit::Stateful<Div>,
        mut fixed: Div,
        mut scroll: gpui_kit::Stateful<Div>,
        id: PluginId,
        theme: ThemeTokens,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let display_name = self
            .catalog
            .as_ref()
            .and_then(|snapshot| {
                snapshot
                    .catalog
                    .plugins
                    .iter()
                    .find(|plugin| plugin.id == id)
            })
            .map(|plugin| label(&plugin.name, id.as_str()).to_owned())
            .unwrap_or_else(|| id.as_str().to_owned());
        let deleting = self.writing
            && self
                .active_write
                .as_ref()
                .is_some_and(|active| active.id == id && active.stage == WriteStage::DeletingData);
        let clean_id = id.clone();
        let mut action_row = div()
            .flex()
            .flex_wrap()
            .items_center()
            .gap(theme.metrics.gap * 1.5)
            .child(
                div()
                    .debug_selector(|| "extension-clean-orphan-data".into())
                    .child(
                        Button::new("extension-clean-orphan-data")
                            .danger()
                            .small()
                            .label(if deleting {
                                WriteStage::DeletingData.label()
                            } else {
                                crate::locale::text("清理残留扩展数据…", "Clean up leftover data…")
                            })
                            .disabled(self.busy || self.state_error.is_some())
                            .on_click(cx.listener(move |page, _, _, cx| {
                                page.open_confirmation(
                                    Confirmation::DeleteData(clean_id.clone()),
                                    cx,
                                );
                            })),
                    ),
            );
        if let Some(indicator) =
            write_status_indicator(self.active_write.as_ref(), &id, self.writing, theme)
        {
            action_row = action_row.child(indicator);
        }

        fixed = fixed
            .pb(theme.metrics.section_gap)
            .border_b_1()
            .border_color(theme.border)
            .child(detail_header(
                ToolIcon::builtin(IconName::Puzzle),
                display_name,
                Some(
                    div()
                        .text_size(theme.text_xs)
                        .text_color(theme.muted)
                        .child(format!(
                            "{} · {}",
                            crate::locale::text("残留数据", "Leftover data"),
                            id.as_str()
                        ))
                        .into_any_element(),
                ),
                Some(action_row.into_any_element()),
                theme,
            ));
        if let Some(error) = &self.state_error {
            fixed = fixed.child(state_error_note(error, theme));
        }
        if let Some(feedback) = self.feedback_block(&SelectedEntry::Plugin(id), theme, cx) {
            fixed = fixed.child(feedback);
        }
        scroll = scroll.child(
            div()
                .text_size(theme.text_sm)
                .line_height(relative(1.6))
                .text_color(theme.muted)
                .child(crate::locale::text(
                    "该扩展已卸载生效，但本地仍保留配置、数据目录或加密密钥（Vault）数据。清理后将永久移除且不可撤销。",
                    "This extension has been uninstalled, but local settings, data directory, or encrypted Vault secrets remain. Cleaning up permanently removes them and cannot be undone.",
                )),
        );
        detail
            .child(fixed)
            .child(extension_scroll_viewport(scroll, &self.detail_scroll))
            .into_any_element()
    }

    /// 窄窗详情焦点链上的 Escape 返回列表并恢复列表焦点，避免冒泡关闭设置页。
    ///
    /// @author kongweiguang
    fn handle_detail_key(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if event.keystroke.modifiers.modified()
            || event.keystroke.key != "escape"
            || !self.is_narrow(window)
            || self.back_to_list
            || self.confirmation.is_some()
            || self.dialog_open
        {
            return;
        }
        window.prevent_default();
        cx.stop_propagation();
        self.back_to_list = true;
        window.focus(&self.list_focus, cx);
        cx.notify();
    }
}
