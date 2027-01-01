//! 命令、片段、工作流与历史视图共用的语义尺寸常量、下拉选项与轻量表面构造器。
//!
//! 所有颜色、圆角、字号与间距统一取自 `ThemeTokens` 与 `UiMetrics`；
//! 后续 `primitives::FormBuilder` / `ConfirmHost` / `VirtualCollectionView` 就绪后可平滑替换。
//!
//! @author kongweiguang

use gpui_kit::{
    Div, ElementId, FontWeight, IntoElement, Pixels, SharedString, Stateful,
    component::searchable_list::SearchableListItem, div, prelude::*, px,
};

use crate::theme::ThemeTokens;

/// 弹窗与面板的命名语义尺寸常量，集中管理少数非 `UiMetrics` 派生预算。
pub(super) const HEADER_TARGET_MAX_WIDTH_COMPACT: Pixels = px(150.);
pub(super) const HEADER_TARGET_MAX_WIDTH_WIDE: Pixels = px(340.);
pub(super) const COMPOSER_ACTION_WIDTH: Pixels = px(88.);
pub(super) const SNIPPET_RUN_DIALOG_WIDTH: Pixels = px(480.);
pub(super) const SNIPPET_RUN_PREVIEW_MAX_HEIGHT: Pixels = px(160.);
pub(super) const SNIPPET_PREVIEW_MAX_HEIGHT: Pixels = px(180.);
pub(super) const SNIPPET_PREVIEW_SCROLL_MAX_HEIGHT: Pixels = px(96.);
pub(super) const SNIPPET_IMPORT_LIST_MAX_HEIGHT: Pixels = px(288.);
pub(super) const SNIPPET_EDITOR_COMMAND_HEIGHT: Pixels = px(128.);
pub(super) const SNIPPET_EDITOR_META_WIDTH_COMPACT: Pixels = px(144.);
pub(super) const SNIPPET_EDITOR_META_WIDTH_WIDE: Pixels = px(180.);
pub(super) const SNIPPET_DIALOG_FIELD_MIN_WIDTH: Pixels = px(220.);
pub(super) const SNIPPET_ADVANCED_FIELD_MIN_WIDTH: Pixels = px(180.);
pub(super) const SNIPPET_ADVANCED_WIDE_MIN_WIDTH: Pixels = px(250.);
pub(super) const SNIPPET_ADVANCED_WIDE_MAX_WIDTH: Pixels = px(310.);
pub(super) const WORKFLOW_STEP_EDITOR_HEIGHT: Pixels = px(120.);
pub(super) const WORKFLOW_LIST_WIDTH: Pixels = px(260.);
pub(super) const WORKFLOW_PREVIEW_MAX_HEIGHT: Pixels = px(200.);
pub(super) const STATUS_DOT_SIZE: Pixels = px(6.);
pub(super) const POPUP_OFFSET_Y: Pixels = px(6.);
pub(super) const SEGMENT_INSET: Pixels = px(4.);

/// 统一承载本地化标题与强类型领域枚举值的 Select 选项，消除重复的 `SearchableListItem` 包装类型。
///
/// @author kongweiguang
#[derive(Clone)]
pub(in crate::features) struct LabeledOption<T: Clone + PartialEq + 'static> {
    value: T,
    label: SharedString,
}

impl<T: Clone + PartialEq + 'static> LabeledOption<T> {
    /// 构造稳定的领域值与本地化展示文本，选择回调不再从界面文案反解析状态。
    ///
    /// @author kongweiguang
    pub(in crate::features) fn new(value: T, label: SharedString) -> Self {
        Self { value, label }
    }
}

impl<T: Clone + PartialEq + 'static> SearchableListItem for LabeledOption<T> {
    type Value = T;

    /// 标题单独表达选项含义，供下拉列表与辅助技术共用。
    ///
    /// @author kongweiguang
    fn title(&self) -> SharedString {
        self.label.clone()
    }

    /// 返回强类型领域值，保证跨语言切换不破坏选中状态。
    ///
    /// @author kongweiguang
    fn value(&self) -> &Self::Value {
        &self.value
    }
}

/// 命令与片段弹窗状态条的语义色调，禁止各视图散落自定义描边或底色逻辑。
///
/// @author kongweiguang
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum NoticeTone {
    Warning,
    Error,
}

/// 统一的字段标签样式，对齐 `design.md` 的 `text_xs` + `field_label` 规范。
///
/// @author kongweiguang
pub(super) fn command_field_label(theme: ThemeTokens, label: impl Into<SharedString>) -> Div {
    div()
        .text_size(theme.text_xs)
        .text_color(theme.field_label)
        .child(label.into())
}

/// 统一的垂直“标签 + 输入控件”布局，消除 `snippet_dialog` 与 `snippet_advanced` 中重复的 `field_label` 包装。
///
/// @author kongweiguang
pub(super) fn command_labeled_control(
    label: SharedString,
    input: impl IntoElement,
    theme: ThemeTokens,
    compact_layout: bool,
) -> Div {
    div()
        .flex()
        .flex_col()
        .gap(theme.metrics.gap / 2.)
        .child(
            command_field_label(theme, label).when(compact_layout, |label| {
                label.font_weight(FontWeight::NORMAL)
            }),
        )
        .child(input)
}

/// 统一的代码预览容器，保持实色阅读面与等宽字体，防止透明窗口下文字对比度下降。
///
/// @author kongweiguang
pub(super) fn command_code_box(
    id: impl Into<ElementId>,
    theme: ThemeTokens,
    mono_font: SharedString,
    max_height: Pixels,
) -> Stateful<Div> {
    div()
        .id(id)
        .w_full()
        .min_w_0()
        .max_h(max_height)
        .overflow_y_scroll()
        .rounded(theme.radius_sm)
        .bg(theme.code_surface())
        .px(theme.metrics.panel_padding)
        .py(theme.metrics.gap)
        .font_family(mono_font)
        .text_size(theme.text_xs)
        .text_color(theme.foreground)
}

/// 统一的弹窗标题栏几何，对齐 `dialog_padding` 与 `panel_padding`。
///
/// @author kongweiguang
pub(super) fn command_dialog_header(
    id: impl Into<ElementId>,
    theme: ThemeTokens,
    title: impl Into<SharedString>,
) -> Stateful<Div> {
    div()
        .id(id)
        .w_full()
        .flex()
        .items_center()
        .gap(theme.metrics.gap)
        .px(theme.metrics.dialog_padding)
        .py(theme.metrics.panel_padding)
        .border_b_1()
        .border_color(theme.border)
        .child(
            div()
                .flex_1()
                .min_w_0()
                .text_size(theme.text_heading)
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(theme.foreground)
                .child(title.into()),
        )
}

/// 统一的弹窗底部动作栏外壳；内部按钮行直接复用 `ui_surface::dialog_actions`。
///
/// @author kongweiguang
pub(super) fn command_dialog_footer(
    id: impl Into<ElementId>,
    theme: ThemeTokens,
    actions: impl IntoElement,
) -> Stateful<Div> {
    div()
        .id(id)
        .w_full()
        .px(theme.metrics.dialog_padding)
        .py(theme.metrics.panel_padding)
        .border_t_1()
        .border_color(theme.border)
        .bg(theme.materials.chrome)
        .child(actions)
}

/// 统一的语义提示条骨架；调用方可追加重试或核对按钮而不重绘外框样式。
///
/// @author kongweiguang
pub(super) fn command_notice_bar(
    id: impl Into<ElementId>,
    theme: ThemeTokens,
    tone: NoticeTone,
    message: impl Into<SharedString>,
) -> Stateful<Div> {
    let (border_color, bg_color, text_color) = match tone {
        NoticeTone::Warning => (
            theme.warning.opacity(0.45),
            theme.warning.opacity(0.08),
            theme.warning,
        ),
        NoticeTone::Error => (
            theme.error.opacity(0.45),
            theme.error.opacity(0.08),
            theme.error,
        ),
    };
    div()
        .id(id)
        .w_full()
        .min_w_0()
        .flex()
        .flex_wrap()
        .items_center()
        .gap(theme.metrics.gap)
        .rounded(theme.control_radius)
        .border_1()
        .border_color(border_color)
        .bg(bg_color)
        .px(theme.metrics.panel_padding)
        .py(theme.metrics.gap)
        .child(
            div()
                .flex_1()
                .min_w_0()
                .text_size(theme.text_xs)
                .text_color(text_color)
                .child(message.into()),
        )
}

/// 统一的小圆点状态指示器，替代各处重复手写 `px(6.)` 圆形节点。
///
/// @author kongweiguang
pub(super) fn status_dot(color: gpui_kit::Hsla) -> Div {
    div()
        .w(STATUS_DOT_SIZE)
        .h(STATUS_DOT_SIZE)
        .rounded_full()
        .bg(color)
        .flex_shrink_0()
}
