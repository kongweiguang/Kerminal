//! 偏好设置 Tab 页的共享布局度量与无状态界面原语。
//!
//! 统一全高分栏骨架、限宽表单画布、扁平分组容器、标准左右设置行与折叠区，
//! 消除各分类页重复的卡片模板与过期弹框像素假设，同时保持 `ScrollHandle::scroll_to_top_of_item`
//! 所需的直接子项结构不变。
//!
//! @author kongweiguang

use gpui_kit::{
    AnyElement, ClickEvent, Div, FontWeight, Hsla, IntoElement, ScrollHandle, SharedString,
    Stateful, Window,
    assets::IconName,
    base::Selectable,
    component::{
        Disableable as _, FocusableExt as _, Icon,
        button::{Button, ButtonCustomVariant, ButtonVariants as _},
    },
    div,
    prelude::*,
    px, rems,
};

use crate::theme::ThemeTokens;

use super::render_settings::{settings_choice_variant_fill, settings_ghost_variant};

/// 左侧全高导航栏宽度（随 `rem` 缩放），兼顾 14 个分类标签与中英文搜索结果。
pub(super) const SETTINGS_SIDEBAR_WIDTH_REMS: f32 = 13.75;
/// 表单类设置页的最大可读内容宽度，避免超宽显示器横向拉成稀疏长条。
pub(crate) const SETTINGS_CONTENT_MAX_WIDTH_REMS: f32 = 56.0;
/// 表单类页面正文水平留白（每侧）。
pub(crate) const SETTINGS_PAGE_PAD_X_REMS: f32 = 2.0;
/// 表单类页面正文垂直留白（顶底）。
pub(crate) const SETTINGS_PAGE_PAD_Y_REMS: f32 = 1.5;

/// 计算设置右侧内容区的真实可用宽度（逻辑像素）。
/// 优先取 `content_scroll` 上一帧已测得的视口宽度；首帧尚未绘制时扣除左侧导航栏估算，
/// 彻底摆脱旧版 1152px 模态弹框假设。
///
/// @author kongweiguang
pub(super) fn settings_content_width(scroll: &ScrollHandle, window: &Window) -> f32 {
    let measured = scroll.bounds().size.width.as_f32();
    if measured > 0.0 {
        return measured;
    }
    let rem = window.rem_size().as_f32().max(12.0);
    let viewport = window.viewport_size().width.as_f32();
    (viewport - rem * SETTINGS_SIDEBAR_WIDTH_REMS).max(rem * 20.0)
}

/// 表单页面内部可读列的有效宽度（扣除左右留白并按 `SETTINGS_CONTENT_MAX_WIDTH_REMS` 封顶），
/// 用于在宽窄窗口下稳定决策 1/2/3 列网格断点。
///
/// @author kongweiguang
pub(super) fn settings_readable_width(scroll: &ScrollHandle, window: &Window) -> f32 {
    let rem = window.rem_size().as_f32().max(12.0);
    let inner = (settings_content_width(scroll, window) - rem * SETTINGS_PAGE_PAD_X_REMS * 2.0)
        .max(rem * 16.0);
    inner.min(rem * SETTINGS_CONTENT_MAX_WIDTH_REMS)
}

/// 左侧导航栏表面：不透明窗口使用侧栏语义色拉开层级；壁纸或透明窗口退化为轻衬底，
/// 避免实色块遮挡底层材质。
///
/// @author kongweiguang
pub(super) fn settings_sidebar_surface(theme: ThemeTokens) -> Hsla {
    if theme.materials.image_visible || !theme.materials.compositing_is_opaque {
        theme.content_surface()
    } else {
        theme.sidebar
    }
}

/// 标准表单设置页的滚动画布：滚动条紧贴右侧面板边缘，直接子项通过 `settings_block` 限宽居中，
/// 从而同时兼顾超宽屏可读性、贴边滚动条与 `scroll_to_top_of_item(index)` 搜索跳转索引。
///
/// @author kongweiguang
pub(super) fn settings_scroll_page(
    id: impl Into<gpui_kit::ElementId>,
    scroll: &ScrollHandle,
    theme: ThemeTokens,
) -> Stateful<Div> {
    div()
        .id(id)
        .flex_1()
        .w_full()
        .min_w(px(0.))
        .min_h(px(0.))
        .overflow_y_scroll()
        .track_scroll(scroll)
        .px(rems(SETTINGS_PAGE_PAD_X_REMS))
        .py(rems(SETTINGS_PAGE_PAD_Y_REMS))
        .flex()
        .flex_col()
        .items_center()
        .gap(theme.metrics.section_gap)
}

/// 表单页滚动画布中的单个直接分段包装器，复用 `primitives::SETTINGS_CONTENT_MAX_WIDTH` 约束最大可读宽度。
///
/// @author kongweiguang
pub(crate) fn settings_block() -> Div {
    div()
        .w_full()
        .max_w(crate::primitives::SETTINGS_CONTENT_MAX_WIDTH)
        .min_w(px(0.))
        .flex()
        .flex_col()
}

/// 统一设置页页头：左侧呈现页面标题与可选简短说明，右侧可选挂载页级局部操作（如恢复默认、平台切换）。
///
/// @author kongweiguang
pub(crate) fn settings_page_header(
    title: impl Into<SharedString>,
    description: Option<SharedString>,
    actions: Option<AnyElement>,
    theme: ThemeTokens,
) -> Div {
    div()
        .w_full()
        .min_w(px(0.))
        .flex()
        .flex_wrap()
        .items_start()
        .justify_between()
        .gap(theme.metrics.gap)
        .child(
            div()
                .flex_1()
                .min_w(px(0.))
                .flex()
                .flex_col()
                .gap_1()
                .child(
                    div()
                        .text_size(theme.text_heading)
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(theme.foreground)
                        .child(title.into()),
                )
                .when_some(description, |col, description| {
                    col.child(
                        div()
                            .text_size(theme.text_xs)
                            .text_color(theme.muted)
                            .child(description),
                    )
                }),
        )
        .when_some(actions, |row, actions| {
            row.child(
                div()
                    .flex_shrink_0()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap(theme.metrics.gap / 2.)
                    .child(actions),
            )
        })
}

/// 分组区块标题行（位于扁平分组容器上方），用于清晰切分同页不同职责块，避免把标题和正文塞进双层卡片。
///
/// @author kongweiguang
pub(super) fn settings_section_heading(
    title: impl Into<SharedString>,
    trailing: Option<AnyElement>,
    theme: ThemeTokens,
) -> Div {
    div()
        .w_full()
        .min_w(px(0.))
        .flex()
        .items_center()
        .justify_between()
        .gap(theme.metrics.gap)
        .child(
            div()
                .min_w(px(0.))
                .flex_1()
                .text_size(theme.text_sm)
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(theme.foreground)
                .child(title.into()),
        )
        .when_some(trailing, |row, trailing| {
            row.child(div().flex_shrink_0().child(trailing))
        })
}

/// 计算分组容器内部悬停行或折叠触发器的同心圆角（`外圆角 − 1px 边框`），
/// 避免 GPUI 直角裁剪导致首尾行悬停底色溢出圆角外框或展开态底角出现缺口。
///
/// @author kongweiguang
pub(super) fn settings_group_inner_radius(theme: ThemeTokens) -> gpui_kit::Pixels {
    (theme.radius_panel - px(1.)).max(px(0.))
}

/// 单层扁平分组容器：承载多条细线分隔的设置行或对齐表单网格，不产生卡片套卡片。
///
/// @author kongweiguang
pub(crate) fn settings_group(theme: ThemeTokens) -> Div {
    div()
        .w_full()
        .min_w(px(0.))
        .flex()
        .flex_col()
        .bg(theme.content_surface())
        .border_1()
        .border_color(theme.border)
        .rounded(theme.radius_panel)
}

/// 扁平分组内部带统一内边距的表单区（适合多列输入/选择网格）。
///
/// @author kongweiguang
pub(super) fn settings_group_body(theme: ThemeTokens) -> Div {
    div()
        .w_full()
        .min_w(px(0.))
        .p(theme.metrics.panel_padding)
        .flex()
        .flex_col()
        .gap(theme.metrics.gap * 1.5)
}

/// 分组内的标准左右设置行：左侧可选图标、标题与简短说明，右侧承载开关、按钮或紧凑控件。
/// `divider` 控制顶部 1px 细线，保证首行不重复画边框、其余行严格对齐。
///
/// @author kongweiguang
pub(crate) fn settings_row(
    icon: Option<IconName>,
    label: impl Into<SharedString>,
    description: Option<SharedString>,
    control: impl IntoElement,
    divider: bool,
    theme: ThemeTokens,
) -> Div {
    div()
        .w_full()
        .min_w(px(0.))
        .when(divider, |row| row.border_t_1().border_color(theme.border))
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
                .when_some(icon, |row, icon| {
                    row.child(
                        Icon::new(icon)
                            .size(theme.metrics.icon_size)
                            .text_color(theme.muted)
                            .flex_shrink_0(),
                    )
                })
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
                                .child(label.into()),
                        )
                        .when_some(description, |col, description| {
                            col.child(
                                div()
                                    .text_size(theme.text_xs)
                                    .text_color(theme.muted)
                                    .child(description),
                            )
                        }),
                ),
        )
        .child(
            div()
                .flex_shrink_0()
                .max_w_full()
                .min_w(px(0.))
                .child(control),
        )
}

/// 带次级标签与可选就近帮助/报错的标准表单字段容器，供 1/2/3 列网格统一消费。
///
/// @author kongweiguang
pub(super) fn settings_field(
    label: impl Into<SharedString>,
    control: impl IntoElement,
    help: Option<SharedString>,
    theme: ThemeTokens,
) -> Div {
    div()
        .w_full()
        .min_w(px(0.))
        .flex()
        .flex_col()
        .gap_1()
        .child(settings_field_label(label, theme))
        .child(div().w_full().min_w(px(0.)).child(control))
        .when_some(help, |col, help| {
            col.child(
                div()
                    .w_full()
                    .min_w(px(0.))
                    .text_size(theme.text_xs)
                    .text_color(theme.muted)
                    .child(help),
            )
        })
}

/// 统一折叠展开卡片的静态展示规格，避免高参数列表与位置错配。
///
/// @author kongweiguang
pub(super) struct SettingsDisclosureSpec {
    pub(super) button_id: gpui_kit::ElementId,
    pub(super) title: SharedString,
    pub(super) summary: Option<SharedString>,
    pub(super) expanded: bool,
    pub(super) disabled: bool,
}

/// 统一折叠展开卡片（用于高级参数、配置目录与密钥恢复等低频区域）：
/// 箭头 + 标题居左，当前配置摘要居右，展开后以 1px 顶细线无缝衔接正文。
///
/// @author kongweiguang
pub(super) fn settings_disclosure(
    spec: SettingsDisclosureSpec,
    on_toggle: impl Fn(&ClickEvent, &mut Window, &mut gpui_kit::App) + 'static,
    body: Option<AnyElement>,
    theme: ThemeTokens,
    cx: &gpui_kit::App,
) -> Div {
    let SettingsDisclosureSpec {
        button_id,
        title,
        summary,
        expanded,
        disabled,
    } = spec;
    let inner_radius = settings_group_inner_radius(theme);
    let trigger = Button::new(button_id)
        .compact()
        .custom(settings_ghost_variant(theme, cx))
        .w_full()
        .min_h(theme.metrics.toolbar_height)
        .h_auto()
        .px(theme.metrics.panel_padding)
        .py(theme.metrics.gap)
        .when(expanded, |button| {
            button.rounded_t(inner_radius).rounded_b(px(0.))
        })
        .when(!expanded, |button| button.rounded(inner_radius))
        .accessibility_label(title.clone())
        .disabled(disabled)
        .child(
            div()
                .w_full()
                .min_w(px(0.))
                .flex()
                .items_center()
                .justify_between()
                .gap(theme.metrics.gap)
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(theme.metrics.gap)
                        .child(
                            Icon::new(if expanded {
                                IconName::ChevronDown
                            } else {
                                IconName::ChevronRight
                            })
                            .size(theme.metrics.icon_size)
                            .text_color(theme.muted)
                            .flex_shrink_0(),
                        )
                        .child(
                            div()
                                .text_size(theme.text_sm)
                                .font_weight(theme.settings_medium_font_weight())
                                .text_color(theme.foreground)
                                .child(title),
                        ),
                )
                .when_some(summary, |row, summary| {
                    row.child(
                        div()
                            .flex_1()
                            .min_w(px(0.))
                            .truncate()
                            .text_right()
                            .text_size(theme.text_xs)
                            .text_color(theme.muted)
                            .child(summary),
                    )
                }),
        )
        .on_click(on_toggle);

    settings_group(theme)
        .child(trigger)
        .when(expanded, |container| {
            container.when_some(body, |container, body| {
                container.child(
                    div()
                        .w_full()
                        .min_w(px(0.))
                        .border_t_1()
                        .border_color(theme.border)
                        .p(theme.metrics.panel_padding)
                        .child(body),
                )
            })
        })
}

/// 紧凑型横向选项卡片的参数规格，供外观主题、密度、背景铺放等互斥选项复用。
///
/// @author kongweiguang
pub(super) struct SettingsChoiceTileSpec {
    pub(super) id: &'static str,
    pub(super) icon: Option<IconName>,
    pub(super) label: SharedString,
    pub(super) description: Option<SharedString>,
    pub(super) accessibility_label: SharedString,
    pub(super) selected: bool,
    pub(super) disabled: bool,
}

/// 紧凑型横向选择卡片：以内容与语义内边距驱动高度（不再写死 80px/96px），
/// 选中态使用 `surface_selected()` 与细强调边框，并显式开启键盘 `focus_ring`。
///
/// @author kongweiguang
pub(super) fn settings_choice_tile(
    spec: SettingsChoiceTileSpec,
    theme: ThemeTokens,
    on_click: impl Fn(&ClickEvent, &mut Window, &mut gpui_kit::App) + 'static,
    cx: &gpui_kit::App,
) -> Button {
    let SettingsChoiceTileSpec {
        id,
        icon,
        label,
        description,
        accessibility_label,
        selected,
        disabled,
    } = spec;
    let (border, fg, variant) = settings_choice_style(selected, theme, cx);

    Button::new(id)
        .flex_1()
        .flex_basis(px(0.))
        .min_w(px(0.))
        .h_auto()
        .px(theme.metrics.panel_padding)
        .py(theme.metrics.gap * 1.1)
        .rounded(theme.control_radius)
        .outline()
        .border_1()
        .border_color(border)
        .selected(selected)
        .toggled(selected)
        .accessibility_label(accessibility_label)
        .tab_stop(true)
        .tab_index(0)
        .focus_ring(true)
        .disabled(disabled)
        .on_click(on_click)
        .custom(variant)
        .child(
            div()
                .w_full()
                .min_w(px(0.))
                .flex()
                .flex_col()
                .items_start()
                .gap(px(2.))
                .child(
                    div()
                        .w_full()
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap(theme.metrics.gap)
                        .child(
                            div()
                                .min_w(px(0.))
                                .flex_1()
                                .flex()
                                .items_center()
                                .gap(theme.metrics.gap / 1.5)
                                .when_some(icon, |row, icon| {
                                    row.child(
                                        Icon::new(icon)
                                            .size(theme.metrics.icon_size)
                                            .text_color(if selected { theme.accent } else { fg })
                                            .flex_shrink_0(),
                                    )
                                })
                                .child(
                                    div()
                                        .min_w(px(0.))
                                        .text_left()
                                        .text_size(theme.text_sm)
                                        .font_weight(if selected {
                                            FontWeight::SEMIBOLD
                                        } else {
                                            theme.settings_medium_font_weight()
                                        })
                                        .text_color(fg)
                                        .child(label),
                                ),
                        )
                        .when(selected, |row| {
                            row.child(
                                Icon::new(IconName::Check)
                                    .size(theme.metrics.icon_size)
                                    .text_color(theme.accent)
                                    .flex_shrink_0(),
                            )
                        }),
                )
                .when_some(description, |col, description| {
                    col.child(
                        div()
                            .w_full()
                            .text_left()
                            .text_size(theme.text_xs)
                            .text_color(theme.muted)
                            .child(description),
                    )
                }),
        )
}

/// 克制的页内状态/提示条（支持警告、错误或中性语义），替代各页面散落的自定义提示盒。
///
/// @author kongweiguang
pub(super) fn settings_inline_notice(
    icon: IconName,
    message: impl Into<SharedString>,
    tone: Hsla,
    theme: ThemeTokens,
) -> Div {
    div()
        .w_full()
        .min_w(px(0.))
        .rounded(theme.control_radius)
        .border_1()
        .border_color(tone.opacity(0.24))
        .bg(tone.opacity(0.08))
        .px(theme.metrics.panel_padding)
        .py(theme.metrics.gap)
        .flex()
        .items_start()
        .gap(theme.metrics.gap)
        .child(
            Icon::new(icon)
                .size(theme.metrics.icon_size)
                .text_color(tone)
                .flex_shrink_0(),
        )
        .child(
            div()
                .flex_1()
                .min_w(px(0.))
                .text_size(theme.text_xs)
                .text_color(tone)
                .child(message.into()),
        )
}

/// 统一设置页字段标签样式，确保表单控件前缘与字重保持同一定义源。
///
/// @author kongweiguang
pub(super) fn settings_field_label(label: impl Into<SharedString>, theme: ThemeTokens) -> Div {
    div()
        .w_full()
        .min_w(px(0.))
        .text_size(theme.text_xs)
        .font_weight(theme.settings_medium_font_weight())
        .text_color(theme.field_label)
        .child(label.into())
}

/// 统一设置页中性与语义状态胶囊徽标，替代各页重复的圆角描边徽标构建。
///
/// @author kongweiguang
pub(super) fn settings_badge(
    label: impl Into<SharedString>,
    tone: Option<Hsla>,
    monospace: bool,
    theme: ThemeTokens,
) -> Div {
    let mut badge = div()
        .px_2()
        .py(px(2.))
        .rounded_full()
        .border_1()
        .text_size(theme.text_xs);
    if let Some(tone) = tone {
        badge = badge
            .border_color(tone.opacity(0.25))
            .bg(tone.opacity(0.1))
            .text_color(tone);
    } else {
        badge = badge
            .border_color(theme.border)
            .bg(theme.muted_surface())
            .text_color(theme.muted);
    }
    if monospace {
        badge = badge.font_family("monospace");
    }
    badge.child(label.into())
}

/// 计算互斥选择卡/按钮的统一填充、边框与前景配色，避免各模块各自重复 `opacity(0.45)` 与补偿逻辑。
///
/// @author kongweiguang
pub(super) fn settings_choice_style(
    selected: bool,
    theme: ThemeTokens,
    cx: &gpui_kit::App,
) -> (Hsla, Hsla, ButtonCustomVariant) {
    let (fill, border, hover, active) = if selected {
        (
            theme.surface_selected(),
            theme.accent.opacity(0.45),
            theme.surface_selected(),
            theme.surface_selected(),
        )
    } else {
        (
            theme.muted_surface(),
            theme.border,
            theme.surface_hover(),
            theme.muted_surface(),
        )
    };
    let fg = theme.settings_choice_foreground(selected);
    let variant = ButtonCustomVariant::new(cx)
        .color(settings_choice_variant_fill(fill))
        .foreground(fg)
        .hover(hover)
        .active(active);
    (border, fg, variant)
}

/// 统一扁平分组内的整行开关规格，支持可选前导图标、说明文案、调试选择器及同心首尾圆角。
///
/// @author kongweiguang
pub(super) struct SettingsSwitchRowSpec {
    pub(super) id: SharedString,
    pub(super) row_id: SharedString,
    pub(super) debug_selector: Option<SharedString>,
    pub(super) icon: Option<IconName>,
    pub(super) label: SharedString,
    pub(super) description: Option<SharedString>,
    pub(super) checked: bool,
    pub(super) disabled: bool,
    pub(super) divider: bool,
    pub(super) first: bool,
    pub(super) last: bool,
}

/// 扁平分组整行开关：整行与 Switch 共用回调并阻断冒泡，禁用时不注册行点击，
/// 避免重复提交与焦点误落。
///
/// @author kongweiguang
pub(super) fn settings_switch_row(
    spec: SettingsSwitchRowSpec,
    theme: ThemeTokens,
    on_change: impl Fn(bool, &mut Window, &mut gpui_kit::App) + 'static,
) -> Stateful<Div> {
    let SettingsSwitchRowSpec {
        id,
        row_id,
        debug_selector,
        icon,
        label,
        description,
        checked,
        disabled,
        divider,
        first,
        last,
    } = spec;
    let inner_radius = settings_group_inner_radius(theme);
    let switch_label = label.clone();
    let on_change = std::rc::Rc::new(on_change);
    let switch_cb = std::rc::Rc::clone(&on_change);
    let row = div()
        .id(row_id)
        .when_some(debug_selector, |row, sel| {
            row.debug_selector(move || sel.to_string())
        })
        .w_full()
        .min_w(px(0.))
        .min_h(theme.metrics.toolbar_height)
        .when(divider, |row| row.border_t_1().border_color(theme.border))
        .when(first, |row| row.rounded_t(inner_radius))
        .when(last, |row| row.rounded_b(inner_radius))
        .px(theme.metrics.panel_padding)
        .py(theme.metrics.gap * 1.1)
        .flex()
        .items_center()
        .justify_between()
        .gap(theme.metrics.gap)
        .when_some(icon, |row, icon| {
            row.child(
                Icon::new(icon)
                    .size(theme.metrics.icon_size)
                    .text_color(theme.muted)
                    .flex_shrink_0(),
            )
        })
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
                        .whitespace_normal()
                        .text_left()
                        .text_color(theme.foreground)
                        .child(label),
                )
                .when_some(description, |col, description| {
                    col.child(
                        div()
                            .text_size(theme.text_xs)
                            .text_color(theme.muted)
                            .child(description),
                    )
                }),
        )
        .child(
            gpui_kit::component::switch::Switch::new(id)
                .track_size(theme.metrics.icon_size * 2.5, theme.metrics.icon_size * 1.5)
                .checked(checked)
                .disabled(disabled)
                .accessibility_label(switch_label)
                .flex_shrink_0()
                .on_change(move |next, window, cx| {
                    cx.stop_propagation();
                    switch_cb(*next, window, cx);
                }),
        );
    if disabled {
        row
    } else {
        row.hover(move |style| style.bg(theme.surface_hover()))
            .on_click(move |_, window, cx| on_change(!checked, window, cx))
    }
}
