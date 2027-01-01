//! 声明式设置区块与表单构造器，统一 `56rem` 设置内容限宽、标签对齐、校验与固定错误槽。
//!
//! 设计遵循 `design.md`：
//! - 表单类设置页默认限宽 `56rem`，滚动容器保持贴右边缘；
//! - 使用细分隔线与留白分层，禁止卡片套卡片或每行外框；
//! - 无错误时不额外占用提示高度，有错误时使用图标 + 语义危险色 + 清晰恢复文案。
//!
//! @author kongweiguang

use gpui_kit::{
    AnyElement, App, Axis, Div, ElementId, IntoElement, Pixels, Rems, RenderOnce, SharedString,
    Window,
    assets::IconName,
    component::{
        Icon,
        form::{Field, Form, field, h_form, v_form},
    },
    div,
    prelude::*,
    rems,
};

use crate::{theme::ThemeTokens, ui_surface};

/// `design.md` 规定的设置页表单类正文最大宽度（滚动条仍贴外层容器右边缘）。
///
/// @author kongweiguang
pub(crate) const SETTINGS_CONTENT_MAX_WIDTH: Rems = rems(56.);

/// 为设置页表单区域提供统一的 `56rem` 内容宽度上限容器，不附加额外背景卡片或滚动条。
///
/// @author kongweiguang
pub(crate) fn settings_page_container(theme: ThemeTokens) -> Div {
    div()
        .w_full()
        .max_w(SETTINGS_CONTENT_MAX_WIDTH)
        .min_w_0()
        .flex()
        .flex_col()
        .gap(theme.metrics.section_gap)
}

/// 渲染一致的表单/区块级校验或事务恢复错误条（无错误时不调用，防止空槽挤动布局）。
///
/// @author kongweiguang
pub(super) fn render_error_notice(theme: ThemeTokens, message: SharedString) -> Div {
    div()
        .w_full()
        .min_w_0()
        .flex()
        .items_start()
        .gap(theme.metrics.gap)
        .px(theme.metrics.panel_padding)
        .py(theme.metrics.gap)
        .rounded(theme.control_radius)
        .border_1()
        .border_color(theme.error.opacity(0.45))
        .bg(theme.error.opacity(0.08))
        .text_size(theme.text_xs)
        .text_color(theme.error)
        .child(
            Icon::new(IconName::TriangleAlert)
                .size(theme.metrics.icon_size)
                .flex_shrink_0()
                .text_color(theme.error),
        )
        .child(div().flex_1().min_w_0().child(message))
}

/// 设置区块的无状态描述符：承载标题、说明、页头右槽、行集合与可选错误提示。
///
/// 通过单条底部分隔线划分层级，避免各设置子页重复拼装圆角容器和间距常量。
///
/// @author kongweiguang
#[derive(IntoElement)]
pub(crate) struct SettingSection {
    id: ElementId,
    theme: ThemeTokens,
    title: SharedString,
    description: Option<SharedString>,
    trailing: Option<AnyElement>,
    error: Option<SharedString>,
    max_width: Option<Rems>,
    bordered: bool,
    rows: Vec<AnyElement>,
}

impl SettingSection {
    /// 创建一个遵循当前主题与密度的设置区块。
    ///
    /// @author kongweiguang
    pub(crate) fn new(
        id: impl Into<ElementId>,
        title: impl Into<SharedString>,
        theme: ThemeTokens,
    ) -> Self {
        Self {
            id: id.into(),
            theme,
            title: title.into(),
            description: None,
            trailing: None,
            error: None,
            max_width: None,
            bordered: true,
            rows: Vec::new(),
        }
    }

    /// 设置区块说明文案。
    ///
    /// @author kongweiguang
    pub(crate) fn description(mut self, description: impl Into<SharedString>) -> Self {
        self.description = Some(description.into());
        self
    }

    /// 在区块标题行右侧挂载轻量辅助动作（如“重置本组”）。
    ///
    /// @author kongweiguang
    pub(crate) fn trailing(mut self, element: impl IntoElement) -> Self {
        self.trailing = Some(element.into_any_element());
        self
    }

    /// 设置区块级错误提示；传入 `None` 时不占用垂直空间。
    ///
    /// @author kongweiguang
    pub(crate) fn error(mut self, error: Option<SharedString>) -> Self {
        self.error = error;
        self
    }

    /// 限制该区块最大宽度（常配合 `SETTINGS_CONTENT_MAX_WIDTH`）。
    ///
    /// @author kongweiguang
    pub(crate) fn max_width(mut self, width: Rems) -> Self {
        self.max_width = Some(width);
        self
    }

    /// 控制区块底部是否绘制单条分隔线（最后一组通常设为 `false` 避免双线）。
    ///
    /// @author kongweiguang
    pub(crate) fn bordered(mut self, bordered: bool) -> Self {
        self.bordered = bordered;
        self
    }

    /// 追加单个设置行或自定义表单元素。
    ///
    /// @author kongweiguang
    pub(crate) fn row(mut self, row: impl IntoElement) -> Self {
        self.rows.push(row.into_any_element());
        self
    }

    /// 批量追加设置行。
    ///
    /// @author kongweiguang
    pub(crate) fn rows(mut self, rows: impl IntoIterator<Item = AnyElement>) -> Self {
        self.rows.extend(rows);
        self
    }
}

impl RenderOnce for SettingSection {
    /// 纯声明式输出扁平设置区块，无额外卡片嵌套与状态副作用。
    ///
    /// @author kongweiguang
    fn render(self, _: &mut Window, _: &mut App) -> impl IntoElement {
        let theme = self.theme;
        let has_header_text = !self.title.is_empty() || self.description.is_some();

        div()
            .id(self.id)
            .w_full()
            .min_w_0()
            .when_some(self.max_width, |this, max_w| this.max_w(max_w))
            .flex()
            .flex_col()
            .gap(theme.metrics.gap)
            .when(self.bordered, |this| {
                this.pb(theme.metrics.section_gap)
                    .border_b_1()
                    .border_color(theme.border)
            })
            .when(has_header_text || self.trailing.is_some(), |this| {
                this.child(
                    div()
                        .w_full()
                        .min_w_0()
                        .flex()
                        .items_start()
                        .justify_between()
                        .gap(theme.metrics.gap)
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .flex()
                                .flex_col()
                                .gap(theme.metrics.gap / 2.)
                                .when(!self.title.is_empty(), |col| {
                                    col.child(
                                        div()
                                            .text_size(theme.text_heading)
                                            .font_weight(theme.settings_medium_font_weight())
                                            .text_color(theme.foreground)
                                            .child(self.title),
                                    )
                                })
                                .when_some(self.description, |col, description| {
                                    col.child(
                                        div()
                                            .text_size(theme.text_xs)
                                            .text_color(theme.muted)
                                            .child(description),
                                    )
                                }),
                        )
                        .when_some(self.trailing, |row, trailing| {
                            row.child(div().flex_shrink_0().child(trailing))
                        }),
                )
            })
            .when_some(self.error, |this, error| {
                this.child(render_error_notice(theme, error))
            })
            .children(self.rows)
    }
}

/// 单行设置项：左侧标签与说明可换行，右侧控件保持稳定车道并垂直居中对齐。
///
/// @author kongweiguang
#[derive(IntoElement)]
pub(crate) struct SettingRow {
    id: ElementId,
    theme: ThemeTokens,
    label: SharedString,
    description: Option<SharedString>,
    error: Option<SharedString>,
    control: Option<AnyElement>,
}

impl SettingRow {
    /// 创建单行设置条目；通过 `.description()`、`.error()`、`.control()` 链式装配。
    ///
    /// @author kongweiguang
    pub(crate) fn new(
        id: impl Into<ElementId>,
        label: impl Into<SharedString>,
        theme: ThemeTokens,
    ) -> Self {
        Self {
            id: id.into(),
            theme,
            label: label.into(),
            description: None,
            error: None,
            control: None,
        }
    }

    /// 设置行级辅助说明。
    ///
    /// @author kongweiguang
    pub(crate) fn description(mut self, description: impl Into<SharedString>) -> Self {
        self.description = Some(description.into());
        self
    }

    /// 设置行级校验失败提示；替代说明位置并标红显示，避免双重高度跳变。
    ///
    /// @author kongweiguang
    pub(crate) fn error(mut self, error: Option<SharedString>) -> Self {
        self.error = error;
        self
    }

    /// 挂载右侧交互控件（如 `Switch`、`Select`、`Input` 或按钮组）。
    ///
    /// @author kongweiguang
    pub(crate) fn control(mut self, control: impl IntoElement) -> Self {
        self.control = Some(control.into_any_element());
        self
    }
}

impl RenderOnce for SettingRow {
    /// 渲染稳定两栏对齐的设置行，窄窗下自动保留标签可读空间不重叠控件。
    ///
    /// @author kongweiguang
    fn render(self, _: &mut Window, _: &mut App) -> impl IntoElement {
        let theme = self.theme;
        let supporting = if let Some(error) = self.error {
            Some(
                div()
                    .flex()
                    .items_center()
                    .gap(theme.metrics.gap / 2.)
                    .text_size(theme.text_xs)
                    .text_color(theme.error)
                    .child(
                        Icon::new(IconName::TriangleAlert)
                            .size(theme.text_xs)
                            .flex_shrink_0()
                            .text_color(theme.error),
                    )
                    .child(div().min_w_0().child(error)),
            )
        } else {
            self.description.map(|description| {
                div()
                    .text_size(theme.text_xs)
                    .text_color(theme.muted)
                    .child(description)
            })
        };

        div()
            .id(self.id)
            .w_full()
            .min_w_0()
            .min_h(theme.metrics.row_height)
            .py(theme.metrics.gap / 2.)
            .flex()
            .flex_wrap()
            .items_center()
            .justify_between()
            .gap(theme.metrics.gap)
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .gap(theme.metrics.gap / 2.)
                    .child(
                        div()
                            .text_size(theme.text_body)
                            .text_color(theme.foreground)
                            .child(self.label),
                    )
                    .when_some(supporting, |col, extra| col.child(extra)),
            )
            .when_some(self.control, |row, control| {
                row.child(div().flex_shrink_0().min_w_0().child(control))
            })
    }
}

/// 单个表单字段的声明式描述符，直接映射到底层 GPUI Kit `form::field()`。
///
/// @author kongweiguang
pub(crate) struct FormFieldSpec {
    label: SharedString,
    description: Option<SharedString>,
    error: Option<SharedString>,
    required: bool,
    visible: bool,
    control: AnyElement,
}

impl FormFieldSpec {
    /// 创建一个表单字段描述。
    ///
    /// @author kongweiguang
    pub(crate) fn new(label: impl Into<SharedString>, control: impl IntoElement) -> Self {
        Self {
            label: label.into(),
            description: None,
            error: None,
            required: false,
            visible: true,
            control: control.into_any_element(),
        }
    }

    /// 设置字段说明文案（无错误时显示）。
    ///
    /// @author kongweiguang
    pub(crate) fn description(mut self, description: impl Into<SharedString>) -> Self {
        self.description = Some(description.into());
        self
    }

    /// 设置字段校验错误；Kit `Field` 会自动替换说明并附加危险图标。
    ///
    /// @author kongweiguang
    pub(crate) fn error(mut self, error: Option<SharedString>) -> Self {
        self.error = error;
        self
    }

    /// 标记字段必填。
    ///
    /// @author kongweiguang
    pub(crate) fn required(mut self, required: bool) -> Self {
        self.required = required;
        self
    }

    /// 控制字段是否可见，适用于条件显现的协议配置项。
    ///
    /// @author kongweiguang
    pub(crate) fn visible(mut self, visible: bool) -> Self {
        self.visible = visible;
        self
    }

    /// 转换为原生 `gpui_kit::component::form::Field`。
    ///
    /// @author kongweiguang
    fn into_kit_field(self) -> Field {
        field()
            .label(self.label)
            .required(self.required)
            .visible(self.visible)
            .when_some(self.description, |f, desc| f.description(desc))
            .when_some(self.error, |f, err| f.error(err))
            .child(self.control)
    }
}

/// 基于 GPUI Kit `Form` 的声明式表单构造器，统一布局密度、校验错误区与取消→提交动作排布。
///
/// @author kongweiguang
#[derive(IntoElement)]
pub(crate) struct FormBuilder {
    theme: ThemeTokens,
    layout: Axis,
    columns: usize,
    label_width: Option<Pixels>,
    max_width: Option<Rems>,
    error: Option<SharedString>,
    fields: Vec<Field>,
    actions: Vec<AnyElement>,
}

impl FormBuilder {
    /// 创建标签在控件上方的纵向表单。
    ///
    /// @author kongweiguang
    pub(crate) fn vertical(theme: ThemeTokens) -> Self {
        Self::with_layout(theme, Axis::Vertical)
    }

    /// 创建标签与控件并排的横向表单。
    ///
    /// @author kongweiguang
    pub(crate) fn horizontal(theme: ThemeTokens) -> Self {
        Self::with_layout(theme, Axis::Horizontal)
    }

    /// 按指定方向初始化通用表单配置。
    ///
    /// @author kongweiguang
    fn with_layout(theme: ThemeTokens, layout: Axis) -> Self {
        Self {
            theme,
            layout,
            columns: 1,
            label_width: None,
            max_width: None,
            error: None,
            fields: Vec::new(),
            actions: Vec::new(),
        }
    }

    /// 设置网格列数（独立于标签与控件方向）。
    ///
    /// @author kongweiguang
    pub(crate) fn columns(mut self, columns: usize) -> Self {
        self.columns = columns.max(1);
        self
    }

    /// 设置横向表单标签列宽度。
    ///
    /// @author kongweiguang
    pub(crate) fn label_width(mut self, width: Pixels) -> Self {
        self.label_width = Some(width);
        self
    }

    /// 设置表单最大宽度（设置页通常传入 `SETTINGS_CONTENT_MAX_WIDTH`）。
    ///
    /// @author kongweiguang
    pub(crate) fn max_width(mut self, width: Rems) -> Self {
        self.max_width = Some(width);
        self
    }

    /// 设置表单级提交或事务异常提示；无错误时不占位。
    ///
    /// @author kongweiguang
    pub(crate) fn error(mut self, error: Option<SharedString>) -> Self {
        self.error = error;
        self
    }

    /// 通过描述符追加一个字段。
    ///
    /// @author kongweiguang
    pub(crate) fn field_spec(mut self, spec: FormFieldSpec) -> Self {
        self.fields.push(spec.into_kit_field());
        self
    }

    /// 直接追加原生 `gpui_kit::component::form::Field`。
    ///
    /// @author kongweiguang
    pub(crate) fn field(mut self, field: Field) -> Self {
        self.fields.push(field);
        self
    }

    /// 按“取消 → 提交”顺序追加底部动作按钮，自动复用 `ui_surface::dialog_actions`。
    ///
    /// @author kongweiguang
    pub(crate) fn action(mut self, action: impl IntoElement) -> Self {
        self.actions.push(action.into_any_element());
        self
    }
}

impl RenderOnce for FormBuilder {
    /// 复用 GPUI Kit `v_form`/`h_form` 与 `ui_surface::dialog_actions`，无副作用地构建表单。
    ///
    /// @author kongweiguang
    fn render(self, _: &mut Window, _: &mut App) -> impl IntoElement {
        let theme = self.theme;
        let base_form: Form = match self.layout {
            Axis::Vertical => v_form(),
            Axis::Horizontal => h_form(),
        };
        let form = base_form
            .columns(self.columns)
            .when_some(self.label_width, |f, width| f.label_width(width))
            .children(self.fields);

        let form = if self.actions.is_empty() {
            form
        } else {
            form.footer(ui_surface::dialog_actions(theme).children(self.actions))
        };

        div()
            .w_full()
            .min_w_0()
            .when_some(self.max_width, |this, max_w| this.max_w(max_w))
            .flex()
            .flex_col()
            .gap(theme.metrics.gap)
            .when_some(self.error, |this, error| {
                this.child(render_error_notice(theme, error))
            })
            .child(form)
    }
}

#[cfg(test)]
#[path = "../../tests/unit/primitives_form_builder.rs"]
mod tests;
