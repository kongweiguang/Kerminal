//! Declarative settings for blocks and form builders. Unified `56rem` for setting content width, label alignment, validation rules, and error handling.
//!
//! The design follows `design.md`:
//! - The form-related settings page has a default width limit of `56rem`. The scrolling container will remain positioned at the right edge.
//! - Use detailed dividing lines and blank spaces for layering. It is prohibited to use card sleeves or external borders around each row of elements.
//! - When there are no errors, no additional notification messages are displayed. In case of errors, an icon along with semantic warning colors will be used, accompanied by clear and understandable recovery instructions.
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

/// The maximum width of the text content on the settings page, as specified by `design.md` (the scroll bar remains positioned at the right edge of the outer container).
///
/// @author kongweiguang
pub(crate) const SETTINGS_CONTENT_MAX_WIDTH: Rems = rems(56.);

/// A unified maximum width container for the page form area is provided, without any additional background cards or scroll bars.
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

/// Render consistent form/block-level validation or transaction recovery error messages (not called in the absence of errors to prevent empty slots from disrupting the layout).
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

/// Setting the stateless descriptor for the block: includes the title, description, right-side slot for the page header, row collection, and optional error messages.
///
/// Levels are determined using a single bottom separator line, thereby avoiding any duplication in the assembly process for rounded corners and spacing parameters.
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
    /// Create a block that follows the current settings for themes and density.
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

    /// Set the description text for the block.
    ///
    /// @author kongweiguang
    pub(crate) fn description(mut self, description: impl Into<SharedString>) -> Self {
        self.description = Some(description.into());
        self
    }

    /// Mount lightweight auxiliary actions on the right side of the block title row (such as "Reset This Group").
    ///
    /// @author kongweiguang
    pub(crate) fn trailing(mut self, element: impl IntoElement) -> Self {
        self.trailing = Some(element.into_any_element());
        self
    }

    /// Set up block-level error messages; when `None` is passed in, it does not occupy any vertical space.
    ///
    /// @author kongweiguang
    pub(crate) fn error(mut self, error: Option<SharedString>) -> Self {
        self.error = error;
        self
    }

    /// Limit the maximum width of this block (usually used in conjunction with `SETTINGS_CONTENT_MAX_WIDTH`).
    ///
    /// @author kongweiguang
    pub(crate) fn max_width(mut self, width: Rems) -> Self {
        self.max_width = Some(width);
        self
    }

    /// Determine whether a separator line should be drawn at the bottom of the control block. Usually, the last group is set to `false` to avoid double lines.
    ///
    /// @author kongweiguang
    pub(crate) fn bordered(mut self, bordered: bool) -> Self {
        self.bordered = bordered;
        self
    }

    /// Add individual setting rows or custom form elements.
    ///
    /// @author kongweiguang
    pub(crate) fn row(mut self, row: impl IntoElement) -> Self {
        self.rows.push(row.into_any_element());
        self
    }

    /// Add rows in bulk.
    ///
    /// @author kongweiguang
    pub(crate) fn rows(mut self, rows: impl IntoIterator<Item = AnyElement>) -> Self {
        self.rows.extend(rows);
        self
    }
}

impl RenderOnce for SettingSection {
    /// It provides a pure declarative output for the flat configuration block, with no additional cards nested within it, and no side effects related to state changes.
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

/// Single-line settings: The label on the left side and the description can be displayed on different lines. The control on the right side is arranged in a fixed width layout, with all elements centered vertically.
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
    /// Create a single-line setting entry; arrange the items in a chain using `.description()`, `.error()`, and `.control()`.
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

    /// Set up additional instructions at the line level.
    ///
    /// @author kongweiguang
    pub(crate) fn description(mut self, description: impl Into<SharedString>) -> Self {
        self.description = Some(description.into());
        self
    }

    /// Failed to set up row-level validation prompts. The instructions have been moved to a red-colored area for easy identification, thereby avoiding sudden changes in height between different rows.
    ///
    /// @author kongweiguang
    pub(crate) fn error(mut self, error: Option<SharedString>) -> Self {
        self.error = error;
        self
    }

    /// Mount the interactive controls on the right side (such as `Switch`, `Select`, `Input` or button groups).
    ///
    /// @author kongweiguang
    pub(crate) fn control(mut self, control: impl IntoElement) -> Self {
        self.control = Some(control.into_any_element());
        self
    }
}

impl RenderOnce for SettingRow {
    /// Set the render to align two columns stably. Automatically reserve space below the narrow window for labels to be readable, without overlapping controls.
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

/// A declarative descriptor for individual form fields, which directly maps to the underlying GPUI Kit `form::field()`.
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
    /// Create a description for the form field.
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

    /// Set descriptions for fields (displayed when there are no errors).
    ///
    /// @author kongweiguang
    pub(crate) fn description(mut self, description: impl Into<SharedString>) -> Self {
        self.description = Some(description.into());
        self
    }

    /// Field validation failed. The Kit `Field` will automatically replace the error message with a warning message, and also add a danger icon.
    ///
    /// @author kongweiguang
    pub(crate) fn error(mut self, error: Option<SharedString>) -> Self {
        self.error = error;
        self
    }

    /// The marked field is required.
    ///
    /// @author kongweiguang
    pub(crate) fn required(mut self, required: bool) -> Self {
        self.required = required;
        self
    }

    /// Determines whether the control field is visible. This setting is applicable to protocol configuration items that require conditional display.
    ///
    /// @author kongweiguang
    pub(crate) fn visible(mut self, visible: bool) -> Self {
        self.visible = visible;
        self
    }

    /// Converted to native `gpui_kit::component::form::Field` format.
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

/// Based on the GPUI Kit `Form` declarative form constructor, it unified the layout density, error checking, and the arrangement of cancel→submit actions.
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
    /// Create a vertical form with labels above the control.
    ///
    /// @author kongweiguang
    pub(crate) fn vertical(theme: ThemeTokens) -> Self {
        Self::with_layout(theme, Axis::Vertical)
    }

    /// Create a horizontal form with labels and controls arranged side by side.
    ///
    /// @author kongweiguang
    pub(crate) fn horizontal(theme: ThemeTokens) -> Self {
        Self::with_layout(theme, Axis::Horizontal)
    }

    /// Initialize the general form configuration in the specified direction.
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

    /// Set the number of grid columns (independent of the direction of labels and controls).
    ///
    /// @author kongweiguang
    pub(crate) fn columns(mut self, columns: usize) -> Self {
        self.columns = columns.max(1);
        self
    }

    /// Set the width of the horizontal form label columns.
    ///
    /// @author kongweiguang
    pub(crate) fn label_width(mut self, width: Pixels) -> Self {
        self.label_width = Some(width);
        self
    }

    /// Set the maximum width of the form. The value “`SETTINGS_CONTENT_MAX_WIDTH`” is typically passed when setting the page width.
    ///
    /// @author kongweiguang
    pub(crate) fn max_width(mut self, width: Rems) -> Self {
        self.max_width = Some(width);
        self
    }

    /// Set placeholder for form-level submission or transaction exception notifications; no placeholder if there are no errors.
    ///
    /// @author kongweiguang
    pub(crate) fn error(mut self, error: Option<SharedString>) -> Self {
        self.error = error;
        self
    }

    /// Add a field to the description.
    ///
    /// @author kongweiguang
    pub(crate) fn field_spec(mut self, spec: FormFieldSpec) -> Self {
        self.fields.push(spec.into_kit_field());
        self
    }

    /// Simply append the native `gpui_kit::component::form::Field` there.
    ///
    /// @author kongweiguang
    pub(crate) fn field(mut self, field: Field) -> Self {
        self.fields.push(field);
        self
    }

    /// Add the bottom action buttons in the order of “cancel → submit”, and `ui_surface::dialog_actions` will be automatically reused.
    ///
    /// @author kongweiguang
    pub(crate) fn action(mut self, action: impl IntoElement) -> Self {
        self.actions.push(action.into_any_element());
        self
    }
}

impl RenderOnce for FormBuilder {
    /// Reuse the GPUI Kit `v_form`/`h_form` and `ui_surface::dialog_actions` to construct forms without any side effects.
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
