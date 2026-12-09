//! 主题、界面外观与工作台背景的原生控件。
//!
//! @author kongweiguang

use super::{
    BackgroundFit, InterfaceDensity, ThemeMode, WindowBackdrop,
    layout::{
        SettingsChoiceTileSpec, settings_block, settings_choice_tile, settings_field,
        settings_group, settings_group_body, settings_page_header, settings_readable_width,
        settings_row, settings_scroll_page, settings_section_heading,
    },
    panel::{PreferencesPanel, keyboard_platform},
    render_app_palette::app_color_scheme_choices,
    validate_settings,
};
use crate::theme::ThemeTokens;
use gpui_kit::{
    ClickEvent, Context, Entity, IntoElement, SharedString, Window,
    assets::IconName,
    component::{
        Disableable,
        button::{Button, ButtonCustomVariant},
        input::Input,
        select::Select,
        slider::{Slider, SliderState},
        switch::Switch,
    },
    div,
    prelude::*,
    px,
};

/// 表单字段覆盖 Kit 默认工作台表面，保留原输入实体、校验与焦点行为。
/// 使用语义字段表面可在浅深色及壁纸衬底上保持同样稳定的阅读层级。
///
/// @author kongweiguang
pub(super) fn settings_input(
    input: &Entity<gpui_kit::component::input::InputState>,
    theme: ThemeTokens,
) -> Input {
    Input::new(input)
        .bg(theme.field_surface())
        .border_color(theme.strong_border())
        .rounded(theme.control_radius)
        .font_weight(gpui_kit::FontWeight::NORMAL)
}

/// 设置页安静按钮只使用中性 hover；默认 Kit Ghost 的强调底色会把普通按钮误画成选中页。
///
/// @author kongweiguang
pub(super) fn settings_ghost_variant(
    theme: ThemeTokens,
    cx: &gpui_kit::App,
) -> ButtonCustomVariant {
    ButtonCustomVariant::new(cx)
        .foreground(theme.settings_choice_foreground(false))
        .hover(theme.surface_hover())
        .active(theme.surface_hover())
}

/// 同一组密度选项共用标签、值与稳定 ID，避免横向选择卡和保存回调各自维护不同顺序。
///
/// @author kongweiguang
#[derive(Clone, Copy)]
struct DensityChoiceSpec {
    id: &'static str,
    value: InterfaceDensity,
    label_zh: &'static str,
    label_en: &'static str,
    description_zh: &'static str,
    description_en: &'static str,
}

const DENSITY_CHOICES: [DensityChoiceSpec; 3] = [
    DensityChoiceSpec {
        id: "density-compact",
        value: InterfaceDensity::Compact,
        label_zh: "紧凑",
        label_en: "Compact",
        description_zh: "更紧凑，适合小屏。",
        description_en: "More compact for smaller screens.",
    },
    DensityChoiceSpec {
        id: "density-comfortable",
        value: InterfaceDensity::Comfortable,
        label_zh: "舒适",
        label_en: "Comfortable",
        description_zh: "默认留白。",
        description_en: "Default spacing.",
    },
    DensityChoiceSpec {
        id: "density-spacious",
        value: InterfaceDensity::Spacious,
        label_zh: "宽松",
        label_en: "Spacious",
        description_zh: "留白更多。",
        description_en: "More spacing.",
    },
];

/// 窗口背景效果选项与底层 `WindowBackdrop` 枚举一一对应，仅在窗口透明度低于 100% 时生效。
///
/// @author kongweiguang
#[derive(Clone, Copy)]
struct WindowBackdropChoiceSpec {
    id: &'static str,
    value: WindowBackdrop,
    label_zh: &'static str,
    label_en: &'static str,
    description_zh: &'static str,
    description_en: &'static str,
}

const WINDOW_BACKDROP_CHOICES: [WindowBackdropChoiceSpec; 2] = [
    WindowBackdropChoiceSpec {
        id: "backdrop-blurred",
        value: WindowBackdrop::Blurred,
        label_zh: "磨砂模糊",
        label_en: "Frosted blur",
        description_zh: "透出桌面并叠加系统模糊。",
        description_en: "Reveal the desktop with system blur.",
    },
    WindowBackdropChoiceSpec {
        id: "backdrop-transparent",
        value: WindowBackdrop::Transparent,
        label_zh: "纯透明",
        label_en: "Transparent",
        description_zh: "直接透出桌面与下层窗口。",
        description_en: "Reveal the desktop and windows behind directly.",
    },
];

/// 背景适配选项与既有标签、说明和稳定身份保持同一顺序。
///
/// @author kongweiguang
#[derive(Clone, Copy)]
struct BackgroundFitChoiceSpec {
    id: &'static str,
    value: BackgroundFit,
    label_zh: &'static str,
    label_en: &'static str,
    description_zh: &'static str,
    description_en: &'static str,
}

const BACKGROUND_FIT_CHOICES: [BackgroundFitChoiceSpec; 3] = [
    BackgroundFitChoiceSpec {
        id: "fit-cover",
        value: BackgroundFit::Cover,
        label_zh: "填充画布",
        label_en: "Fill canvas",
        description_zh: "铺满工作台。",
        description_en: "Fill the workbench.",
    },
    BackgroundFitChoiceSpec {
        id: "fit-contain",
        value: BackgroundFit::Contain,
        label_zh: "完整显示",
        label_en: "Fit image",
        description_zh: "完整显示，避免裁切。",
        description_en: "Show the whole image without cropping.",
    },
    BackgroundFitChoiceSpec {
        id: "fit-tile",
        value: BackgroundFit::Tile,
        label_zh: "平铺纹理",
        label_en: "Tile texture",
        description_zh: "重复平铺。",
        description_en: "Repeat the image as a tile.",
    },
];

impl PreferencesPanel {
    /// MCP 应用占用同一 CAS 基线时锁定其它表单；普通保存中继续保留连续输入体验。
    /// 加载、只读恢复、冲突与未知写入结果也必须阻止新提交。
    ///
    /// @author kongweiguang
    pub(super) fn settings_controls_locked(&self) -> bool {
        self.loading_settings
            || self.mcp_settings.busy
            || self.recovery.mode
                == kerminal_domain::preferences::ConfigurationMode::ReadOnlyRecovery
            || self.settings.as_ref().is_some_and(|draft| {
                matches!(
                    draft.status(),
                    super::DraftStatus::ExternalConflict | super::DraftStatus::OutcomeUnknown
                )
            })
    }

    /// 外观面板采用限宽单列分层（基础外观与配色 / 主页面背景），并保持直接子项索引
    /// 与搜索跳转 `scroll_index`（0 = 基础外观，1 = 主页面背景）严格对齐。
    ///
    /// @author kongweiguang
    pub(super) fn render_appearance(
        &mut self,
        theme: ThemeTokens,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let Some(settings) = self.settings.as_ref().map(|draft| draft.value().clone()) else {
            return self.render_settings_loading(theme);
        };
        let controls_locked = self.settings_controls_locked();
        let mode = settings.theme_mode;
        let density = settings.interface_density;
        let background_enabled = settings.background_enabled;
        let background_fit = settings.background_fit;
        let readable_width = settings_readable_width(&self.content_scroll, window);
        let rem = window.rem_size().as_f32().max(12.0);
        let multi_column = readable_width >= rem * 34.0;
        let issue_rows = self
            .settings_issues
            .iter()
            .map(|issue| settings_issue_row(issue, theme))
            .collect::<Vec<_>>();
        let input_errors = self
            .settings_input_errors
            .values()
            .map(|message| issue_row(message, theme))
            .collect::<Vec<_>>();

        let theme_choices = [
            (
                "theme-dark",
                IconName::Moon,
                ThemeMode::Dark,
                crate::locale::text("深色", "Dark"),
            ),
            (
                "theme-light",
                IconName::Sun,
                ThemeMode::Light,
                crate::locale::text("浅色", "Light"),
            ),
            (
                "theme-system",
                IconName::MonitorCog,
                ThemeMode::System,
                crate::locale::text("跟随系统", "System"),
            ),
        ]
        .into_iter()
        .map(|(id, icon, target_mode, label)| {
            settings_choice_tile(
                SettingsChoiceTileSpec {
                    id,
                    icon: Some(icon),
                    accessibility_label: crate::locale::text(
                        format!("主题：{label}"),
                        format!("Theme: {label}"),
                    ),
                    label,
                    description: None,
                    selected: mode == target_mode,
                    disabled: controls_locked,
                },
                theme,
                cx.listener(move |panel, _: &ClickEvent, _, cx| {
                    panel.edit_settings(|settings| settings.theme_mode = target_mode, cx)
                }),
                cx,
            )
            .into_any_element()
        })
        .collect::<Vec<_>>();

        let density_cards = DENSITY_CHOICES
            .into_iter()
            .map(|choice| {
                let label = crate::locale::text(choice.label_zh, choice.label_en);
                let description = crate::locale::text(choice.description_zh, choice.description_en);
                settings_choice_tile(
                    SettingsChoiceTileSpec {
                        id: choice.id,
                        icon: None,
                        accessibility_label: crate::locale::text(
                            format!("{label}：{description}"),
                            format!("{label}: {description}"),
                        ),
                        label,
                        description: Some(description),
                        selected: density == choice.value,
                        disabled: controls_locked,
                    },
                    theme,
                    cx.listener(move |panel, _: &ClickEvent, _, cx| {
                        panel
                            .edit_settings(|settings| settings.interface_density = choice.value, cx)
                    }),
                    cx,
                )
                .into_any_element()
            })
            .collect::<Vec<_>>();

        let window_backdrop = settings.window_backdrop;
        let window_opaque = settings.window_opacity >= 100;
        let window_backdrop_cards = WINDOW_BACKDROP_CHOICES
            .into_iter()
            .map(|choice| {
                let label = crate::locale::text(choice.label_zh, choice.label_en);
                let description = crate::locale::text(choice.description_zh, choice.description_en);
                settings_choice_tile(
                    SettingsChoiceTileSpec {
                        id: choice.id,
                        icon: None,
                        accessibility_label: crate::locale::text(
                            format!("{label}：{description}"),
                            format!("{label}: {description}"),
                        ),
                        label,
                        description: Some(description),
                        selected: window_backdrop == choice.value,
                        disabled: controls_locked,
                    },
                    theme,
                    cx.listener(move |panel, _: &ClickEvent, _, cx| {
                        panel.edit_settings(|settings| settings.window_backdrop = choice.value, cx)
                    }),
                    cx,
                )
                .into_any_element()
            })
            .collect::<Vec<_>>();

        let background_fit_cards = BACKGROUND_FIT_CHOICES
            .into_iter()
            .map(|choice| {
                let label = crate::locale::text(choice.label_zh, choice.label_en);
                let description = crate::locale::text(choice.description_zh, choice.description_en);
                settings_choice_tile(
                    SettingsChoiceTileSpec {
                        id: choice.id,
                        icon: None,
                        accessibility_label: crate::locale::text(
                            format!("{label}：{description}"),
                            format!("{label}: {description}"),
                        ),
                        label,
                        description: Some(description),
                        selected: background_fit == choice.value,
                        disabled: controls_locked,
                    },
                    theme,
                    cx.listener(move |panel, _: &ClickEvent, _, cx| {
                        panel.edit_settings(|settings| settings.background_fit = choice.value, cx)
                    }),
                    cx,
                )
                .into_any_element()
            })
            .collect::<Vec<_>>();

        let top_row_items = vec![
            settings_field(
                crate::locale::text("界面语言", "Interface language"),
                Select::new(&self.interface_language_select)
                    .bg(theme.field_surface())
                    .border_color(theme.strong_border())
                    .rounded(theme.control_radius)
                    .id("settings-interface-language-select")
                    .w_full()
                    .h(theme.metrics.control_height)
                    .disabled(controls_locked)
                    .accessibility_label(crate::locale::text("界面语言", "Interface language")),
                None,
                theme,
            )
            .into_any_element(),
            settings_field(
                crate::locale::text("应用外观", "App appearance"),
                settings_grid_rows(
                    theme_choices,
                    if multi_column {
                        &[1.0, 1.0, 1.0]
                    } else {
                        &[1.0]
                    },
                    SettingsGridGap::Compact,
                    false,
                ),
                None,
                theme,
            )
            .into_any_element(),
        ];

        // index 0：页头 + 基础外观与配色分组，确保首次打开或搜索外观/语言时落在顶部。
        let basic_section = settings_block()
            .gap(theme.metrics.section_gap)
            .child(settings_page_header(
                crate::locale::text("界面外观", "Appearance"),
                Some(crate::locale::text(
                    "调整语言、浅深外观、应用配色、密度与工作台背景；所有修改即时生效。",
                    "Customize language, appearance mode, app color scheme, density, and workbench background. Changes apply immediately.",
                )),
                None,
                theme,
            ))
            .child(
                div()
                    .w_full()
                    .flex()
                    .flex_col()
                    .gap(theme.metrics.gap)
                    .child(settings_section_heading(
                        crate::locale::text("基础外观", "Basic appearance"),
                        None,
                        theme,
                    ))
                    .child(
                        settings_group(theme).child(
                            settings_group_body(theme)
                                .child(settings_grid_rows(
                                    top_row_items,
                                    if multi_column { &[1.0, 1.45] } else { &[1.0] },
                                    SettingsGridGap::Standard,
                                    false,
                                ))
                                .child(settings_field(
                                    crate::locale::text("应用配色", "App color scheme"),
                                    app_color_scheme_choices(
                                        settings.app_color_scheme,
                                        mode,
                                        window.appearance(),
                                        controls_locked,
                                        readable_width < rem * 24.0,
                                        theme,
                                        cx,
                                    ),
                                    None,
                                    theme,
                                ))
                                .child(settings_field(
                                    crate::locale::text("界面密度", "Interface density"),
                                    settings_grid_rows(
                                        density_cards,
                                        if multi_column {
                                            &[1.0, 1.0, 1.0]
                                        } else {
                                            &[1.0]
                                        },
                                        SettingsGridGap::Compact,
                                        false,
                                    ),
                                    None,
                                    theme,
                                ))
                                .child(percentage_control(
                                    crate::locale::text("窗口透明度", "Window opacity"),
                                    &self.window_opacity_slider,
                                    settings.window_opacity,
                                    controls_locked,
                                    theme,
                                ))
                                .child(
                                    div()
                                        .id("window-backdrop-controls")
                                        .w_full()
                                        .when(window_opaque, |field| field.opacity(0.72))
                                        .child(settings_field(
                                            crate::locale::text(
                                                "窗口背景效果",
                                                "Window backdrop",
                                            ),
                                            settings_grid_rows(
                                                window_backdrop_cards,
                                                if multi_column {
                                                    &[1.0, 1.0]
                                                } else {
                                                    &[1.0]
                                                },
                                                SettingsGridGap::Compact,
                                                false,
                                            ),
                                            window_opaque.then(|| {
                                                crate::locale::text(
                                                    "窗口透明度低于 100% 时生效。",
                                                    "Takes effect when window opacity is below 100%.",
                                                )
                                            }),
                                            theme,
                                        )),
                                ),
                        ),
                    ),
            );

        // index 1：主页面背景分组，保持搜索命中 `settings-background-panel` 的精确滚动位置。
        let background_section = settings_block()
            .gap(theme.metrics.gap)
            .child(settings_section_heading(
                crate::locale::text("主页面背景", "Workbench background"),
                None,
                theme,
            ))
            .child(
                settings_group(theme)
                    .child(settings_row(
                        Some(IconName::Image),
                        crate::locale::text("启用主页面背景", "Enable workbench background"),
                        Some(crate::locale::text(
                            "在工作台底层显示本地图片，并自动协调内容阅读衬底。",
                            "Display a local image behind the workbench with readable content surfaces.",
                        )),
                        Switch::new("preferences-background-enabled")
                            .track_size(px(40.), px(24.))
                            .checked(background_enabled)
                            .disabled(controls_locked)
                            .accessibility_label(crate::locale::text(
                                "启用主页面背景",
                                "Enable workbench background",
                            ))
                            .on_change(cx.listener(|panel, enabled: &bool, _, cx| {
                                panel.edit_settings(
                                    |settings| settings.background_enabled = *enabled,
                                    cx,
                                )
                            })),
                        false,
                        theme,
                    ))
                    .child(
                        div()
                            .w_full()
                            .border_t_1()
                            .border_color(theme.border)
                            .when(!background_enabled, |body| body.opacity(0.72))
                            .child(
                                settings_group_body(theme)
                                    .child(
                                        div().id("background-path-control").child(settings_field(
                                            crate::locale::text(
                                                "背景图路径",
                                                "Background image path",
                                            ),
                                            div()
                                                .w_full()
                                                .min_w(px(0.))
                                                .flex()
                                                .when(multi_column, |row| {
                                                    row.flex_row().items_center()
                                                })
                                                .when(!multi_column, |column| column.flex_col())
                                                .gap(theme.metrics.gap)
                                                .child(
                                                    gpui_kit::Styled::h(
                                                        settings_input(
                                                            &self.settings_inputs.background_path,
                                                            theme,
                                                        ),
                                                        theme.metrics.control_height,
                                                    )
                                                    .disabled(controls_locked)
                                                    .w_full()
                                                    .min_w(px(0.)),
                                                )
                                                .child(
                                                    Button::new("preferences-choose-background")
                                                        .compact()
                                                        .outline()
                                                        .flex_shrink_0()
                                                        .h(theme.metrics.control_height)
                                                        .label(crate::locale::text("浏览", "Browse"))
                                                        .icon(IconName::Image)
                                                        .disabled(controls_locked)
                                                        .on_click(cx.listener(
                                                            |panel, _: &ClickEvent, _, cx| {
                                                                panel.choose_background_image(cx)
                                                            },
                                                        )),
                                                ),
                                            None,
                                            theme,
                                        )),
                                    )
                                    .child(
                                        div().id("background-fit-controls").child(settings_field(
                                            crate::locale::text("背景铺放", "Image fit"),
                                            settings_grid_rows(
                                                background_fit_cards,
                                                if multi_column {
                                                    &[1.0, 1.0, 1.0]
                                                } else {
                                                    &[1.0]
                                                },
                                                SettingsGridGap::Compact,
                                                false,
                                            ),
                                            None,
                                            theme,
                                        )),
                                    )
                                    .child(div().id("background-opacity-control").child(
                                        percentage_control(
                                            crate::locale::text(
                                                "背景透明度",
                                                "Background opacity",
                                            ),
                                            &self.background_opacity_slider,
                                            settings.background_opacity,
                                            controls_locked,
                                            theme,
                                        ),
                                    )),
                            ),
                    ),
            );

        settings_scroll_page("preferences-appearance", &self.content_scroll, theme)
            .child(basic_section)
            .child(background_section)
            .when(!issue_rows.is_empty() || !input_errors.is_empty(), |page| {
                page.child(
                    settings_block()
                        .gap_1()
                        .children(issue_rows)
                        .children(input_errors),
                )
            })
            .child(settings_block().child(self.render_save_notice(theme)))
    }

    /// 设置暂未成功读取时显示错误或加载进度，不构造虚假的默认表单。
    ///
    /// @author kongweiguang
    pub(in crate::features::preferences) fn render_settings_loading(
        &self,
        theme: ThemeTokens,
    ) -> gpui_kit::Stateful<gpui_kit::Div> {
        let message = self.settings_error.clone().unwrap_or_else(|| {
            if self.loading_settings {
                crate::locale::text("正在读取设置…", "Loading preferences…").to_string()
            } else {
                crate::locale::text("设置快照不可用。", "Settings snapshot is unavailable.")
                    .to_string()
            }
        });
        div()
            .id("preferences-settings-loading")
            .flex_1()
            .w_full()
            .px(gpui_kit::rems(super::layout::SETTINGS_PAGE_PAD_X_REMS))
            .flex()
            .items_center()
            .justify_center()
            .text_size(theme.text_sm)
            .text_color(if self.settings_error.is_some() {
                theme.error
            } else {
                theme.muted
            })
            .child(message)
    }
}

/// 输入修改后立即更新格式/冲突问题，让错误在保存之前显示。
impl PreferencesPanel {
    /// @author kongweiguang
    pub(super) fn refresh_settings_issues(&mut self) {
        if let Some(settings) = &self.settings {
            self.settings_issues = validate_settings(settings.value(), keyboard_platform());
        }
    }
}

/// 已由内容宽度断点选定列数后再顺序分行，避免子控件最小宽度决定列数并裁切内容。
///
/// @author kongweiguang
#[derive(Clone, Copy)]
pub(super) enum SettingsGridGap {
    Compact,
    Standard,
}

/// 顺序分行并填充空槽以保留固定列宽；末行不扩展单元格，也不改变阅读顺序。
///
/// @author kongweiguang
pub(super) fn settings_grid_rows(
    items: Vec<gpui_kit::AnyElement>,
    column_weights: &[f32],
    gap: SettingsGridGap,
    align_items_end: bool,
) -> gpui_kit::Div {
    // Preserve CSS grid's column widths on the final row instead of stretching its remaining item.
    let columns = column_weights.len().max(1);
    let mut items = items.into_iter();
    let mut rows = Vec::new();

    loop {
        let mut controls = items.by_ref().take(columns).collect::<Vec<_>>();
        if controls.is_empty() {
            break;
        }
        while controls.len() < columns {
            controls.push(div().into_any_element());
        }

        let cells = controls.into_iter().enumerate().map(|(column, control)| {
            let weight = column_weights
                .get(column)
                .copied()
                .filter(|weight| weight.is_finite() && *weight > 0.0)
                .unwrap_or(1.0);
            div()
                .flex()
                .flex_grow(weight)
                .flex_basis(px(0.))
                .min_w(px(0.))
                .child(control)
        });
        let mut row = div().w_full().flex().flex_row();
        row = match gap {
            SettingsGridGap::Compact => row.gap_2(),
            SettingsGridGap::Standard => row.gap_3(),
        };
        if align_items_end {
            row = row.items_end();
        }
        rows.push(row.children(cells));
    }

    let mut grid = div().w_full().flex().flex_col();
    grid = match gap {
        SettingsGridGap::Compact => grid.gap_2(),
        SettingsGridGap::Standard => grid.gap_3(),
    };
    grid.children(rows)
}

/// Kit's Custom variant retains 20% of its normal color; compensate only its input alpha to match the intended muted fill.
/// Hover and active colors remain untouched so pointer feedback keeps the component's native state transitions.
///
/// @author kongweiguang
pub(super) fn settings_choice_variant_fill(fill: gpui_kit::Hsla) -> gpui_kit::Hsla {
    fill.alpha((fill.a / 0.2).min(1.0))
}

/// 将百分比标签与当前值并排呈现，保留 Kit 滑块的键鼠行为。
///
/// @author kongweiguang
fn percentage_control(
    label: impl Into<SharedString>,
    slider: &Entity<SliderState>,
    value: u8,
    disabled: bool,
    theme: ThemeTokens,
) -> impl IntoElement {
    div()
        .w_full()
        .min_w(px(0.))
        .flex()
        .flex_col()
        .gap_2()
        .child(
            div()
                .w_full()
                .flex()
                .items_center()
                .justify_between()
                .gap_3()
                .child(
                    div()
                        .text_size(theme.text_xs)
                        .font_weight(theme.settings_medium_font_weight())
                        .text_color(theme.field_label)
                        .child(label.into()),
                )
                .child(
                    div()
                        .text_size(theme.text_sm)
                        .text_color(theme.foreground)
                        .child(format!("{value}%")),
                ),
        )
        .child(
            // 直接消费 kit.rs 投影的 slider_bar 与白色 slider_thumb，避免页面覆写把圆钮糊成轨道同色。
            Slider::new(slider)
                .w_full()
                .min_w(px(0.))
                .h(px(16.))
                .disabled(disabled),
        )
}

/// 校验项使用语义错误色，在浅深主题中保留同等可读性。
///
/// @author kongweiguang
pub(in crate::features::preferences) fn issue_row(
    message: &str,
    theme: ThemeTokens,
) -> impl IntoElement {
    div()
        .w_full()
        .px_2()
        .py_1()
        .text_size(theme.text_xs)
        .text_color(theme.error)
        .child(message.to_owned())
}

/// 兼容性未知 action 以提示色呈现，其余会阻止保存的问题继续使用错误色。
///
/// @author kongweiguang
pub(in crate::features::preferences) fn settings_issue_row(
    issue: &super::SettingsIssue,
    theme: ThemeTokens,
) -> impl IntoElement {
    div()
        .w_full()
        .px_2()
        .py_1()
        .text_size(theme.text_xs)
        .text_color(if issue.blocks_save() {
            theme.error
        } else {
            theme.muted
        })
        .child(issue.message.clone())
}

#[cfg(test)]
#[path = "../../../tests/unit/preferences_appearance.rs"]
mod appearance_tests;
