//! 本地终端 Profile 列表与编辑表单的原生交互。
//!
//! @author kongweiguang

use gpui_kit::{
    ClickEvent, Context, IntoElement, SharedString, StatefulInteractiveElement, Window,
    assets::IconName,
    component::{
        Disableable, Icon, Selectable,
        button::{Button, ButtonVariants},
        input::Textarea,
    },
    div,
    prelude::*,
    px, rems,
};
use kerminal_application::preferences::VersionedProfile;

use crate::theme::ThemeTokens;

use super::{
    ProfileDraft,
    layout::{
        SETTINGS_PAGE_PAD_X_REMS, SETTINGS_PAGE_PAD_Y_REMS, SETTINGS_SIDEBAR_WIDTH_REMS,
        settings_disclosure, settings_field, settings_group, settings_group_body,
        settings_inline_notice,
    },
    panel::PreferencesPanel,
    render::settings_error_banner,
    render_settings::{settings_ghost_variant, settings_input},
};

#[path = "render_profiles/review.rs"]
mod review;

/// 内层本地 Profile 列表栏宽度（随 `rem` 缩放）。
const PROFILE_LIST_WIDTH_REMS: f32 = 14.5;
/// 窄窗口下 Profile 列表与编辑区切换为上下堆叠的可用宽度阈值（随 `rem` 缩放）。
const PROFILE_STACKED_BREAKPOINT_REMS: f32 = 38.0;
/// 堆叠模式下顶部 Profile 列表最大高度（随 `rem` 缩放），避免长列表挤占下方编辑区。
const PROFILE_STACKED_LIST_MAX_HEIGHT_REMS: f32 = 13.5;
/// 基础字段（名称 + Shell）切换为两列网格的表单内部宽度阈值（随 `rem` 缩放）。
const PROFILE_TWO_COL_BREAKPOINT_REMS: f32 = 30.0;
/// Profile 详情表单最大可读宽度，避免超宽显示器将输入框拉成稀疏长条。
const PROFILE_DETAIL_MAX_WIDTH_REMS: f32 = 46.0;

impl PreferencesPanel {
    /// 响应式主从布局：宽窗保持左右分栏，窄窗自动切换为上下堆叠并按真实视口宽度决策列数，
    /// 避免依赖过期的滚动区旧测量值或挤扁编辑表单；同时保留既有控件身份、观察选择器与读写事务门禁。
    ///
    /// @author kongweiguang
    pub(super) fn render_profiles(
        &mut self,
        theme: ThemeTokens,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let readonly =
            self.recovery.mode == kerminal_domain::preferences::ConfigurationMode::ReadOnlyRecovery;
        let draft = self
            .profile_draft
            .as_ref()
            .map(|draft| draft.value().clone());
        let saving = self
            .profile_draft
            .as_ref()
            .is_some_and(|draft| draft.status() == super::DraftStatus::Saving);
        let operation_running = self.profile_operation_running;
        let outcome_unknown = self
            .profile_draft
            .as_ref()
            .is_some_and(|draft| draft.status() == super::DraftStatus::OutcomeUnknown);
        let controls_locked = saving
            || operation_running
            || outcome_unknown
            || self.loading_profiles
            || self.profile_scan.requires_readback;
        let form_locked = readonly || controls_locked || draft.is_none();
        let selected_id = self.selected_profile_id.clone();
        let rem = window.rem_size().as_f32().max(12.0);
        let pane_width = (window.viewport_size().width.as_f32()
            - rem * SETTINGS_SIDEBAR_WIDTH_REMS)
            .max(rem * 20.0);
        let stacked = pane_width < rem * PROFILE_STACKED_BREAKPOINT_REMS;
        let detail_pane_width = if stacked {
            pane_width
        } else {
            pane_width - rem * PROFILE_LIST_WIDTH_REMS
        };
        let two_col_basic = (detail_pane_width - rem * SETTINGS_PAGE_PAD_X_REMS * 2.0)
            >= rem * PROFILE_TWO_COL_BREAKPOINT_REMS;

        let rows = self
            .profile_rows
            .iter()
            .map(|row| {
                let id = row.profile.id.clone();
                profile_list_item(
                    row,
                    selected_id.as_deref() == Some(id.as_str()),
                    controls_locked,
                    theme,
                    cx,
                )
                .on_click(cx.listener(move |panel, _: &ClickEvent, window, cx| {
                    panel.request_profile_selection(Some(id.clone()), window, cx);
                }))
            })
            .collect::<Vec<_>>();
        let draft_dirty = self
            .profile_draft
            .as_ref()
            .is_some_and(|draft| draft.is_dirty());
        let can_delete = self.selected_profile_id.is_some()
            && self
                .profile_draft
                .as_ref()
                .is_some_and(|draft| draft.revision().is_some())
            && !controls_locked
            && !draft_dirty
            && !readonly;
        let save_disabled = form_locked
            || !self.profile_input_errors.is_empty()
            || self
                .profile_draft
                .as_ref()
                .is_none_or(|draft| !draft.is_dirty());

        let header_actions = div()
            .flex_shrink_0()
            .flex()
            .flex_wrap()
            .items_center()
            .gap(theme.metrics.gap / 2.)
            .when(self.selected_profile_id.is_some(), |actions| {
                actions
                    .when(!self.selected_profile_is_default, |actions| {
                        actions.child(
                            Button::new("profile-set-default")
                                .compact()
                                .custom(settings_ghost_variant(theme, cx))
                                .label(crate::locale::text("设为默认", "Set as default"))
                                .disabled(readonly || controls_locked)
                                .on_click(cx.listener(|panel, _: &ClickEvent, _, cx| {
                                    panel.set_default_profile(cx)
                                })),
                        )
                    })
                    .child(
                        Button::new("profile-delete")
                            .compact()
                            .danger()
                            .outline()
                            .label(crate::locale::text("删除…", "Delete…"))
                            .disabled(!can_delete)
                            .when(!can_delete && draft_dirty, |button| {
                                button.tooltip(crate::locale::text(
                                    "请先保存或丢弃当前修改后再删除",
                                    "Save or discard current changes before deleting",
                                ))
                            })
                            .on_click(cx.listener(|panel, _: &ClickEvent, _, cx| {
                                panel.request_delete_profile(cx)
                            })),
                    )
            })
            .child(
                Button::new("profile-reload")
                    .compact()
                    .custom(settings_ghost_variant(theme, cx))
                    .icon(IconName::RefreshCw)
                    .loading(self.loading_profiles)
                    .tooltip(crate::locale::text("重新读取 Profile", "Reload profiles"))
                    .accessibility_label(crate::locale::text("重新读取 Profile", "Reload profiles"))
                    .disabled(saving || operation_running || self.loading_profiles)
                    .on_click(
                        cx.listener(|panel, _: &ClickEvent, _, cx| panel.reload_profiles(cx)),
                    ),
            )
            .when(draft.is_some(), |actions| {
                actions.child(
                    Button::new("profile-save")
                        .compact()
                        .primary()
                        .label(crate::locale::text("保存", "Save"))
                        .loading(saving)
                        .disabled(save_disabled)
                        .on_click(
                            cx.listener(|panel, _: &ClickEvent, _, cx| panel.save_profile(cx)),
                        ),
                )
            });

        let advanced_summary = draft.as_ref().map(profile_advanced_summary);
        let advanced_body = draft.as_ref().map(|_| {
            profile_advanced_fields(
                &self.profile_inputs.arguments,
                &self.profile_inputs.environment,
                form_locked,
                theme,
            )
            .into_any_element()
        });

        div()
            .id("preferences-profiles")
            .flex_1()
            .w_full()
            .min_w(px(0.))
            .min_h(px(0.))
            .flex()
            .when(stacked, |root| root.flex_col())
            .when(!stacked, |root| root.flex_row())
            .overflow_hidden()
            .child(
                div()
                    .when(stacked, |list| {
                        list.w_full()
                            .max_h(rems(PROFILE_STACKED_LIST_MAX_HEIGHT_REMS))
                            .border_b_1()
                    })
                    .when(!stacked, |list| {
                        list.w(rems(PROFILE_LIST_WIDTH_REMS)).h_full().border_r_1()
                    })
                    .flex_shrink_0()
                    .min_w(px(0.))
                    .min_h(px(0.))
                    .p(theme.metrics.panel_padding)
                    .flex()
                    .flex_col()
                    .gap(theme.metrics.gap)
                    .bg(theme.content_surface())
                    .border_color(theme.border)
                    .child(
                        div()
                            .w_full()
                            .min_w(px(0.))
                            .flex_shrink_0()
                            .pb(theme.metrics.gap)
                            .border_b_1()
                            .border_color(theme.border)
                            .flex()
                            .flex_wrap()
                            .items_center()
                            .justify_between()
                            .gap(theme.metrics.gap / 2.)
                            .child(
                                div()
                                    .text_size(theme.text_sm)
                                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                    .text_color(theme.foreground)
                                    .child(crate::locale::text("本地 Profile", "Local profiles")),
                            )
                            .child(
                                div()
                                    .flex()
                                    .flex_wrap()
                                    .items_center()
                                    .gap(px(2.))
                                    .child(
                                        Button::new("profile-create")
                                            .compact()
                                            .custom(settings_ghost_variant(theme, cx))
                                            .icon(IconName::Plus)
                                            .label(crate::locale::text("新建", "New"))
                                            .accessibility_label(crate::locale::text(
                                                "新建 Profile",
                                                "New profile",
                                            ))
                                            .disabled(readonly || controls_locked)
                                            .on_click(cx.listener(
                                                |panel, _: &ClickEvent, window, cx| {
                                                    panel.request_profile_selection(
                                                        None, window, cx,
                                                    );
                                                },
                                            )),
                                    )
                                    .child(
                                        Button::new("profile-rescan")
                                            .compact()
                                            .custom(settings_ghost_variant(theme, cx))
                                            .icon(IconName::Search)
                                            .label(crate::locale::text("重新扫描", "Rescan"))
                                            .tooltip(crate::locale::text(
                                                "扫描已安装的 Shell",
                                                "Scan for installed shells",
                                            ))
                                            .loading(self.rescan_profiles_running())
                                            .disabled(!self.can_rescan_profiles())
                                            .on_click(cx.listener(
                                                |panel, _: &ClickEvent, _, cx| {
                                                    panel.rescan_profiles(cx);
                                                },
                                            )),
                                    ),
                            ),
                    )
                    .child(
                        div()
                            .id("preferences-profile-list-scroll")
                            .when(!stacked, |scroll| scroll.flex_1())
                            .when(stacked, |scroll| scroll.flex_auto())
                            .w_full()
                            .min_w(px(0.))
                            .min_h(px(0.))
                            .overflow_y_scroll()
                            .flex()
                            .flex_col()
                            .gap(px(2.))
                            .children(rows)
                            .when(
                                !self.loading_profiles && self.profile_rows.is_empty(),
                                |list| {
                                    list.child(issue_hint(
                                        &crate::locale::text("暂无 Profile", "No profiles yet"),
                                        theme,
                                    ))
                                },
                            ),
                    )
                    .when(!self.profile_scan.conflicts.is_empty(), |list| {
                        let count = self.profile_scan.conflicts.len();
                        list.child(
                            Button::new("profile-scan-review")
                                .w_full()
                                .compact()
                                .outline()
                                .label(crate::locale::text(
                                    format!("核对覆盖项（{count}）…"),
                                    format!("Review updates ({count})…"),
                                ))
                                .disabled(!self.can_rescan_profiles())
                                .on_click(cx.listener(move |panel, _: &ClickEvent, window, cx| {
                                    panel.review_profile_scan(theme, window, cx);
                                })),
                        )
                    }),
            )
            .child(
                div()
                    .id("preferences-profile-form-scroll")
                    .flex_1()
                    .min_w(px(0.))
                    .min_h(px(0.))
                    .when(stacked, |detail| detail.w_full())
                    .when(!stacked, |detail| detail.h_full())
                    .overflow_y_scroll()
                    .track_scroll(&self.content_scroll)
                    .px(rems(SETTINGS_PAGE_PAD_X_REMS))
                    .py(rems(SETTINGS_PAGE_PAD_Y_REMS))
                    .child(
                        div()
                            .w_full()
                            .max_w(rems(PROFILE_DETAIL_MAX_WIDTH_REMS))
                            .min_w(px(0.))
                            .flex()
                            .flex_col()
                            .gap(theme.metrics.section_gap)
                            .child(
                                div()
                                    .w_full()
                                    .min_w(px(0.))
                                    .pb(theme.metrics.gap * 1.25)
                                    .border_b_1()
                                    .border_color(theme.border)
                                    .flex()
                                    .flex_col()
                                    .gap(theme.metrics.gap / 2.)
                                    .child(
                                        div()
                                            .w_full()
                                            .min_w(px(0.))
                                            .flex()
                                            .flex_wrap()
                                            .items_center()
                                            .justify_between()
                                            .gap(theme.metrics.gap)
                                            .child(profile_heading(
                                                draft.as_ref(),
                                                self.selected_profile_is_default,
                                                theme,
                                            ))
                                            .child(header_actions),
                                    )
                                    .when_some(self.status.as_deref(), |header, status| {
                                        header.child(
                                            div()
                                                .text_size(theme.text_xs)
                                                .text_color(theme.muted)
                                                .child(status.to_owned()),
                                        )
                                    }),
                            )
                            .when(draft.is_some(), |form| {
                                form.child(settings_group(theme).child(
                                    settings_group_body(theme).child(profile_fields(
                                        ProfileFieldSet {
                                            name: &self.profile_inputs.name,
                                            shell: &self.profile_inputs.shell,
                                            working_directory:
                                                &self.profile_inputs.working_directory,
                                            two_col_basic,
                                            disabled: form_locked,
                                            theme,
                                        },
                                    )),
                                ))
                            })
                            .when(draft.is_some(), |form| {
                                form.child(settings_disclosure(
                                    super::layout::SettingsDisclosureSpec {
                                        button_id: "profile-advanced-toggle".into(),
                                        title: crate::locale::text("高级选项", "Advanced options"),
                                        summary: advanced_summary,
                                        expanded: self.profile_advanced_open,
                                        disabled: false,
                                    },
                                    cx.listener(|panel, _: &ClickEvent, _, cx| {
                                        panel.profile_advanced_open = !panel.profile_advanced_open;
                                        cx.notify();
                                    }),
                                    advanced_body,
                                    theme,
                                    cx,
                                ))
                            })
                            .when(self.profile_unknown_readback.is_some(), |form| {
                                form.child(
                                    div()
                                        .w_full()
                                        .min_w(px(0.))
                                        .flex()
                                        .flex_wrap()
                                        .gap(theme.metrics.gap)
                                        .when(
                                            self.profile_unknown_readback
                                                .as_ref()
                                                .is_some_and(Option::is_some),
                                            |row| {
                                                row.child(
                                                    Button::new("profile-use-readback")
                                                        .compact()
                                                        .outline()
                                                        .label(crate::locale::text(
                                                            "采用当前版本",
                                                            "Use current version",
                                                        ))
                                                        .on_click(cx.listener(
                                                            |panel, _: &ClickEvent, window, cx| {
                                                                panel.use_profile_unknown_readback(
                                                                    window, cx,
                                                                )
                                                            },
                                                        )),
                                                )
                                            },
                                        )
                                        .child(
                                            Button::new("profile-keep-draft")
                                                .compact()
                                                .outline()
                                                .label(crate::locale::text(
                                                    "保留草稿并继续",
                                                    "Keep draft and continue",
                                                ))
                                                .disabled(readonly)
                                                .on_click(cx.listener(
                                                    |panel, _: &ClickEvent, _, cx| {
                                                        panel.keep_profile_unknown_draft(cx)
                                                    },
                                                )),
                                        ),
                                )
                            })
                            .children(self.profile_issues.iter().map(|issue| {
                                settings_inline_notice(
                                    IconName::TriangleAlert,
                                    issue.message.clone(),
                                    theme.error,
                                    theme,
                                )
                            }))
                            .children(self.profile_input_errors.values().map(|message| {
                                settings_inline_notice(
                                    IconName::TriangleAlert,
                                    message.clone(),
                                    theme.error,
                                    theme,
                                )
                            }))
                            .children(settings_error_banner(
                                self.profile_list_error.as_deref(),
                                theme,
                            )),
                    ),
            )
    }
}

/// 列表项与左侧设置导航保持同一轻量化视觉层级，选中态使用柔和整行填充并保留焦点语义。
///
/// @author kongweiguang
fn profile_list_item(
    row: &VersionedProfile,
    selected: bool,
    disabled: bool,
    theme: ThemeTokens,
    cx: &gpui_kit::App,
) -> Button {
    let profile = &row.profile;
    let accessible = if profile.is_default {
        crate::locale::text(
            format!("{}，默认", profile.name),
            format!("{}, default", profile.name),
        )
    } else {
        profile.name.clone().into()
    };
    Button::new(format!("profile-select-{}", profile.id))
        .w_full()
        .min_h(theme.metrics.row_height)
        .h_auto()
        .compact()
        .px(theme.metrics.gap)
        .py(px(5.))
        .rounded(theme.control_radius)
        .custom(settings_ghost_variant(theme, cx))
        .selected(selected)
        .when(selected, |button| button.bg(theme.surface_selected()))
        .disabled(disabled)
        .tooltip(accessible.clone())
        .accessibility_label(accessible)
        .child(
            div()
                .flex()
                .flex_1()
                .min_w_0()
                .items_center()
                .gap(theme.metrics.gap)
                .child(
                    Icon::new(crate::features::connections::host_icons::local_host_icon_name())
                        .size(theme.metrics.icon_size)
                        .text_color(if selected { theme.accent } else { theme.muted })
                        .flex_shrink_0(),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .text_left()
                        .text_size(theme.text_sm)
                        .text_color(theme.settings_choice_foreground(selected))
                        .font_weight(if selected {
                            gpui_kit::FontWeight::SEMIBOLD
                        } else {
                            theme.settings_medium_font_weight()
                        })
                        .child(profile.name.clone()),
                )
                .when(profile.is_default, |row| {
                    row.child(profile_default_tag(theme))
                }),
        )
}

/// 默认状态使用中性文字标记，与选中态或保存主操作区分。
///
/// @author kongweiguang
fn profile_default_tag(theme: ThemeTokens) -> impl IntoElement {
    div()
        .flex_shrink_0()
        .px(px(6.))
        .py(px(1.))
        .rounded(theme.radius_sm)
        .border_1()
        .border_color(theme.border)
        .bg(theme.muted_surface())
        .text_color(theme.muted)
        .text_size(px(11.))
        .child(crate::locale::text("默认", "Default"))
}

/// 标题区分未选择和未命名的草稿，长名称省略不挤掉右侧操作集群。
///
/// @author kongweiguang
fn profile_heading(
    draft: Option<&ProfileDraft>,
    is_default: bool,
    theme: ThemeTokens,
) -> impl IntoElement {
    let title = match draft {
        Some(profile) if !profile.name.trim().is_empty() => profile.name.clone().into(),
        Some(_) => crate::locale::text("新建 Profile", "New profile"),
        None => crate::locale::text("选择或新建 Profile", "Select or create a profile"),
    };
    div()
        .flex_1()
        .min_w(rems(10.))
        .flex()
        .items_center()
        .gap(theme.metrics.gap)
        .child(
            div()
                .min_w_0()
                .truncate()
                .text_size(theme.text_heading)
                .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                .text_color(theme.foreground)
                .child(title),
        )
        .when(is_default, |header| {
            header.child(profile_default_tag(theme))
        })
}

/// 为高级选项折叠条生成紧凑摘要，未展开时也能一眼看出是否配置了参数或环境变量。
///
/// @author kongweiguang
fn profile_advanced_summary(draft: &ProfileDraft) -> SharedString {
    let args = draft.args.len();
    let env = draft.env.len();
    if args == 0 && env == 0 {
        crate::locale::text("启动参数、环境变量", "Arguments & environment")
    } else {
        crate::locale::text(
            format!("{args} 项参数 · {env} 项环境变量"),
            format!("{args} args · {env} env vars"),
        )
    }
}

/// 聚合本地 Profile 表单控件、响应列数与禁用状态，避免调用处错配字段或只读约束。
///
/// @author kongweiguang
struct ProfileFieldSet<'a> {
    name: &'a gpui_kit::Entity<gpui_kit::component::input::InputState>,
    shell: &'a gpui_kit::Entity<gpui_kit::component::input::InputState>,
    working_directory: &'a gpui_kit::Entity<gpui_kit::component::input::InputState>,
    two_col_basic: bool,
    disabled: bool,
    theme: ThemeTokens,
}

/// 本地 Profile 基础字段采用统一设置输入框与响应式两列网格；外层观察标记保留供原生验收点击填写。
///
/// @author kongweiguang
fn profile_fields(fields: ProfileFieldSet<'_>) -> impl IntoElement {
    let ProfileFieldSet {
        name,
        shell,
        working_directory,
        two_col_basic,
        disabled,
        theme,
    } = fields;
    let name_input = gpui_kit::Styled::h(settings_input(name, theme), theme.metrics.control_height)
        .disabled(disabled)
        .w_full();
    let shell_input =
        gpui_kit::Styled::h(settings_input(shell, theme), theme.metrics.control_height)
            .disabled(disabled)
            .w_full();
    let cwd_input = gpui_kit::Styled::h(
        settings_input(working_directory, theme),
        theme.metrics.control_height,
    )
    .disabled(disabled)
    .w_full();

    div()
        .w_full()
        .min_w(px(0.))
        .flex()
        .flex_col()
        .gap(theme.metrics.gap * 1.5)
        .child(
            div()
                .w_full()
                .min_w(px(0.))
                .grid()
                .grid_cols(if two_col_basic { 2 } else { 1 })
                .gap(theme.metrics.gap * 1.5)
                .child(settings_field(
                    crate::locale::text("名称", "Name"),
                    div()
                        .id("profile-name-field")
                        .debug_selector(|| "profile-name-field".into())
                        .w_full()
                        .min_w(px(0.))
                        .child(name_input),
                    None,
                    theme,
                ))
                .child(settings_field(
                    crate::locale::text("Shell", "Shell"),
                    div()
                        .id("profile-shell-field")
                        .debug_selector(|| "profile-shell-field".into())
                        .w_full()
                        .min_w(px(0.))
                        .child(shell_input),
                    None,
                    theme,
                )),
        )
        .child(settings_field(
            crate::locale::text("工作目录", "Working directory"),
            cwd_input,
            None,
            theme,
        ))
}

/// 高级启动参数仅在展开后呈现，复用原控件和同一草稿并统一输入表面与边框。
///
/// @author kongweiguang
fn profile_advanced_fields(
    arguments: &gpui_kit::Entity<gpui_kit::component::input::TextareaState>,
    environment: &gpui_kit::Entity<gpui_kit::component::input::TextareaState>,
    disabled: bool,
    theme: ThemeTokens,
) -> impl IntoElement {
    div()
        .w_full()
        .min_w(px(0.))
        .flex()
        .flex_col()
        .gap(theme.metrics.gap * 1.5)
        .child(settings_field(
            crate::locale::text("启动参数", "Arguments"),
            Textarea::new(arguments)
                .bg(theme.field_surface())
                .border_color(theme.strong_border())
                .rounded(theme.control_radius)
                .disabled(disabled)
                .w_full(),
            Some(crate::locale::text(
                "每行一个参数；空格会保留在参数内部。",
                "Enter one argument per line; spaces within an argument are preserved.",
            )),
            theme,
        ))
        .child(settings_field(
            crate::locale::text("环境变量", "Environment variables"),
            Textarea::new(environment)
                .bg(theme.field_surface())
                .border_color(theme.strong_border())
                .rounded(theme.control_radius)
                .disabled(disabled)
                .w_full(),
            Some(crate::locale::text(
                "每行一个 KEY=VALUE；值中可以包含等号。",
                "Enter one KEY=VALUE pair per line; values may contain equals signs.",
            )),
            theme,
        ))
}

/// 分组读取提示使用 muted 主题文字，不伪装成已保存状态或表单错误。
///
/// @author kongweiguang
fn issue_hint(message: &str, theme: ThemeTokens) -> impl IntoElement {
    div()
        .w_full()
        .px(theme.metrics.gap)
        .py(theme.metrics.gap / 2.)
        .text_size(theme.text_xs)
        .text_color(theme.muted)
        .child(message.to_owned())
}
