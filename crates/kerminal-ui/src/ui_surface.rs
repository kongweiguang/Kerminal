//! 只组合共享几何与层级，不接管业务状态、滚动容器或事件。
//!
//! @author kongweiguang

use gpui_kit::{Div, SharedString, assets::IconName, component::Icon, div, prelude::*, px};

use crate::theme::ThemeTokens;

/// 面板头保留内容自然高度，长标题或多行工具仍能展开；动作槽由调用方保持不收缩。
pub(crate) fn panel_header(theme: ThemeTokens) -> Div {
    div()
        .flex()
        .items_center()
        .min_w_0()
        .flex_shrink_0()
        .px(theme.metrics.panel_padding)
        .py(theme.metrics.gap / 2.)
        .gap(theme.metrics.gap)
        .border_b_1()
        .border_color(theme.border)
        .text_size(theme.text_sm)
        .text_color(theme.foreground)
}

/// 正文只提供一致内边距，最小尺寸允许父级收缩，滚动和草稿仍归原模块维护。
pub(crate) fn panel_content(theme: ThemeTokens) -> Div {
    div()
        .flex()
        .flex_col()
        .min_w_0()
        .min_h_0()
        .p(theme.metrics.panel_padding)
        .gap(theme.metrics.gap)
        .text_size(theme.text_body)
        .text_color(theme.foreground)
}

/// 跨面板共用的紧凑分段页签外槽，遵循同心圆角（外 `control_radius` + `2px` 光学内距 + 内 `radius_sm`）。
/// 不附加静态阴影，避免各右栏工具混用 `.primary()` 或各自拼装圆角容器。
///
/// @author kongweiguang
pub(crate) fn segmented_tab_bar(theme: ThemeTokens) -> Div {
    div()
        .flex()
        .items_center()
        .min_w_0()
        .flex_shrink_0()
        .p(px(2.))
        .gap(px(2.))
        .rounded(theme.control_radius)
        .bg(theme.secondary)
}

/// 面板无数据时的统一结构化空态/无匹配/错误态容器；调用方可按需追加单个直接恢复动作。
/// 仅用于无可用快照的正文区，禁止在已有数据列表上方插队挤动布局。
///
/// @author kongweiguang
pub(crate) fn panel_empty_state(
    theme: ThemeTokens,
    icon: IconName,
    title: SharedString,
    detail: Option<SharedString>,
) -> Div {
    div()
        .w_full()
        .min_w_0()
        .flex()
        .flex_col()
        .items_center()
        .justify_center()
        .gap(theme.metrics.gap)
        .px(theme.metrics.panel_padding)
        .py(theme.metrics.section_gap)
        .text_center()
        .child(
            Icon::new(icon)
                .size(theme.metrics.icon_size)
                .text_color(theme.muted),
        )
        .child(
            div()
                .w_full()
                .min_w_0()
                .text_size(theme.text_sm)
                .font_weight(gpui_kit::FontWeight::MEDIUM)
                .text_color(theme.foreground)
                .child(title),
        )
        .when_some(detail, |this, detail| {
            this.child(
                div()
                    .w_full()
                    .min_w_0()
                    .text_size(theme.text_xs)
                    .text_color(theme.muted)
                    .child(detail),
            )
        })
}

/// 表单动作按取消到提交排列；窄窗口及文字放大时允许换行，不以裁切隐藏恢复入口。
pub(crate) fn dialog_actions(theme: ThemeTokens) -> Div {
    div()
        .flex()
        .flex_wrap()
        .items_center()
        .justify_end()
        .min_w_0()
        .flex_shrink_0()
        .gap(theme.metrics.gap)
}

#[cfg(test)]
#[path = "../tests/unit/ui_surface.rs"]
mod tests;
