//! The popover for adding and editing segments has been added; the draft remains held by CommandsView. The view is only displayed when it is turned off.
//!
//! @author kongweiguang

use gpui_kit::{
    ClickEvent, Context, IntoElement, Window,
    assets::IconName,
    component::{
        ActiveTheme, Disableable,
        button::{Button, ButtonVariants},
        checkbox::Checkbox,
        input::{Input, InputContentType, Textarea},
        select::Select,
    },
    div,
    prelude::*,
    px,
};
use kerminal_core::model::commands::{
    SnippetCatalogOrigin, SnippetDefaultAction, SnippetPreferenceKey,
};

use crate::theme::ThemeTokens;

use super::super::super::snippet_browser::{
    snippet_editor_close_blocked, snippet_preview_copy_is_allowed,
};
use super::super::super::snippet_fill::validate_selected_snippet_variables;
use super::super::CommandsView;

/// The cancel button has nothing to do with the layout: As long as you enter
/// `confirm_snippet_delete`, both wide and compact modes must render the cancel and confirm
/// buttons, to prevent a modal deadlock caused by closing the gate and hiding the cancel button.
///
/// @author kongweiguang
pub(in crate::features::commands) fn should_render_snippet_delete_confirmation(
    confirm_snippet_delete: bool,
) -> bool {
    confirm_snippet_delete
}

impl CommandsView {
    /// The caller uniformly passes in a Window; the layout depends only on the Context. Window
    /// operations are handled by each event callback, which maintains its own Window. The text
    /// participates in the layout based on its inherent height; when the viewport reaches its
    /// maximum limit, the text shrinks and scrolls, while decision receipts and fixed operations
    /// remain visible. Metadata and command fields are displayed in the order of their primary
    /// branches; sensitive commands can still be previewed and executed, but the clipboard gate and
    /// click handling use the same strategy. The compact editor only saves definitions, while the
    /// wide workbench retains access to copy and execute non-sensitive drafts. The compact sidebar
    /// follows the main layout’s 36px control size, with disabled buttons having transparency, to
    /// prevent the Kit from defaulting to gray text for the main operations. The compact command
    /// box maintains the main layout’s minimum editing height of 128px; fixed modal viewports are
    /// accommodated by scrolling the text. During saving, variables are frozen along with their
    /// definitions, preventing new inputs from being overwritten during form reconstruction after
    /// successful receipt.
    ///
    /// @author kongweiguang
    pub(crate) fn render_snippet_dialog_content(
        &mut self,
        theme: ThemeTokens,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) -> gpui_kit::AnyElement {
        let compact_layout = self.compact_layout;
        let primary_background = cx.theme().primary;
        let primary_foreground = cx.theme().primary_foreground;
        let selected_title = if compact_layout {
            if self.snippet_is_new && self.snippet_new_from_command {
                crate::locale::text("保存当前终端命令", "Save current terminal command")
            } else if self.snippet_is_new {
                crate::locale::text("新建命令片段", "New command snippet")
            } else {
                crate::locale::text("编辑命令片段", "Edit command snippet")
            }
        } else if self.snippet_is_new {
            crate::locale::text("新建片段", "New snippet")
        } else {
            crate::locale::text("编辑片段", "Edit snippet")
        };
        let writable = self
            .selected_snippet
            .as_ref()
            .is_none_or(|snippet| snippet.revision.is_some());
        let can_delete = self
            .selected_snippet
            .as_ref()
            .is_some_and(|selected| selected.revision.is_some());
        let send_in_flight = self.snippet_terminal_fill_in_flight();
        let variables = if compact_layout {
            Vec::new()
        } else {
            self.render_snippet_runtime_variables(theme, cx)
        };
        let show_variable_definitions =
            !self.snippet_variables.is_empty() || (writable && !compact_layout);
        let scope_control =
            self.render_snippet_scope_control(theme, writable && !send_in_flight, cx);
        let metadata = self.render_snippet_editor_metadata(theme, writable && !send_in_flight, cx);
        let text_details =
            self.render_snippet_editor_text_details(theme, writable && !send_in_flight);
        let run_primary = self.snippet_default_action == SnippetDefaultAction::Run;
        let fill_primary = self.snippet_default_action == SnippetDefaultAction::Insert;
        let send_disabled = self.snippet_terminal_fill_blocked()
            || self.pending_snippet_run.is_some()
            || self.snippet_saving
            || self.confirm_snippet_delete
            || self.pending_snippet_transition.is_some()
            || (!self.snippet_is_new && self.selected_snippet.is_none())
            || self.ui_session_binding.is_none()
            || self.snippet_execution.is_none();
        let title_empty = self.snippet_title.read(cx).value().trim().is_empty();
        let command_empty = self
            .snippet_command
            .read(cx)
            .text()
            .to_string()
            .trim()
            .is_empty();
        let save_disabled = self.snippet_saving
            || self.pending_snippet_transition.is_some()
            || send_in_flight
            || title_empty
            || command_empty
            || (!self.snippet_is_new && self.selected_snippet.is_none());
        let copy_preview_sensitive = self.selected_snippet_sensitive
            || self.snippet_variables.iter().any(|field| {
                field.variable.sensitive
                    || field.variable.kind
                        == kerminal_core::model::commands::SnippetVariableKind::Secret
            });
        let copy_preview_visible = !compact_layout
            && !self.snippet_variables.is_empty()
            && self.selected_snippet.is_some();
        let copy_preview_key = copy_preview_visible.then(|| {
            self.selected_snippet
                .as_ref()
                .map(|selected| SnippetPreferenceKey {
                    origin: if selected.revision.is_some() {
                        SnippetCatalogOrigin::User
                    } else {
                        SnippetCatalogOrigin::Builtin
                    },
                    snippet_id: selected.definition.id.clone(),
                })
        });
        let copy_preview_key = copy_preview_key.flatten();
        let copy_preview_disabled =
            self.snippet_saving || !snippet_preview_copy_is_allowed(copy_preview_sensitive);
        let pending_transition = self.pending_snippet_transition.is_some();
        let locked = snippet_editor_close_blocked(
            self.snippet_saving,
            self.confirm_snippet_delete,
            pending_transition,
        );
        let save_disabled = save_disabled || self.confirm_snippet_delete;
        let builtin_reconciling = !writable && self.builtin_copy_requires_reconciliation();
        let terminal_feedback = (!compact_layout && self.snippet_terminal_fill_feedback_visible())
            .then(|| {
                self.render_snippet_fill_feedback(theme, cx)
                    .into_any_element()
            });
        let fixed_feedback = if pending_transition {
            Some(self.render_snippet_transition(theme, cx).into_any_element())
        } else if should_render_snippet_delete_confirmation(self.confirm_snippet_delete) {
            Some(
                self.render_snippet_delete_confirmation(theme, can_delete, cx)
                    .into_any_element(),
            )
        } else {
            let conflict = self.configuration_conflict.clone();
            let status = self.snippet_editor_status.clone();
            (conflict.is_some() || status.is_some()).then(|| {
                div()
                    .id("snippet-editor-status-fixed")
                    .w_full()
                    .flex_shrink_0()
                    .max_h(super::super::super::ui_helpers::SNIPPET_PREVIEW_SCROLL_MAX_HEIGHT)
                    .overflow_y_scroll()
                    .px(theme.metrics.panel_padding)
                    .py(theme.metrics.gap / 2.)
                    .flex()
                    .flex_col()
                    .gap(theme.metrics.gap / 2.)
                    .when_some(conflict, |feedback, conflict| {
                        feedback.child(
                            div()
                                .w_full()
                                .p(theme.metrics.gap)
                                .rounded(theme.radius_sm)
                                .bg(theme.warning.opacity(0.12))
                                .text_size(theme.text_xs)
                                .text_color(theme.warning)
                                .child(conflict),
                        )
                    })
                    .when_some(status, |feedback, status| {
                        feedback.child(
                            div()
                                .w_full()
                                .p(theme.metrics.gap)
                                .rounded(theme.radius_sm)
                                .bg(theme.error.opacity(0.10))
                                .text_size(theme.text_xs)
                                .text_color(theme.error)
                                .child(status),
                        )
                    })
                    .into_any_element()
            })
        };

        div()
            .id("snippet-editor-dialog")
            .w_full()
            .min_w(px(0.))
            .min_h(px(0.))
            .flex()
            .flex_col()
            .overflow_hidden()
            .text_color(theme.foreground)
            .child(
                super::super::super::ui_helpers::command_dialog_header(
                    "snippet-editor-header",
                    theme,
                    selected_title,
                )
                .flex_shrink_0()
                .child(
                    crate::ui_button::icon_button(
                        "snippet-editor-close",
                        IconName::X,
                        crate::locale::text("关闭片段编辑器", "Close snippet editor"),
                    )
                    .compact()
                    .w(theme.metrics.control_height)
                    .h(theme.metrics.control_height)
                    .rounded(theme.control_radius)
                    .tooltip(crate::locale::text("关闭", "Close"))
                    .disabled(locked)
                    .on_click(cx.listener(|view, _: &ClickEvent, _, cx| {
                        view.close_snippet_editor(cx);
                    })),
                ),
            )
            .child(
                div()
                    .id("snippet-editor-body")
                    .flex_auto()
                    .min_h(px(0.))
                    .overflow_y_scroll()
                    .px(theme.metrics.dialog_padding)
                    .py(theme.metrics.panel_padding)
                    .flex()
                    .flex_col()
                    .gap(theme.metrics.section_gap)
                    .when_some(terminal_feedback, |body, feedback| body.child(feedback))
                    .child(
                        div()
                            .w_full()
                            .flex()
                            .flex_wrap()
                            .gap(theme.metrics.gap)
                            .child(
                                div().flex_1().min_w(px(0.)).child(field_label(
                                    crate::locale::text("标题", "Title"),
                                    Input::new(&self.snippet_title)
                                        .disabled(
                                            !writable || self.snippet_saving || send_in_flight,
                                        )
                                        .w_full()
                                        .when(compact_layout, |input| {
                                            compact_snippet_field(input, theme)
                                        }),
                                    theme,
                                    compact_layout,
                                )),
                            )
                            .child(
                                div()
                                    .w(if compact_layout {
                                        super::super::super::ui_helpers::SNIPPET_EDITOR_META_WIDTH_COMPACT
                                    } else {
                                        super::super::super::ui_helpers::SNIPPET_EDITOR_META_WIDTH_WIDE
                                    })
                                    .flex_shrink_0()
                                    .child(field_label(
                                        crate::locale::text("作用域", "Scope"),
                                        scope_control,
                                        theme,
                                        compact_layout,
                                    )),
                            ),
                    )
                    .child(metadata)
                    .child(field_label(
                        crate::locale::text("命令模板", "Command template"),
                        // Both wide and compact modes support explicit height adjustment, ensuring that the desktop doesn’t shrink into a single line after removing `auto_grow`.
                        Textarea::new(&self.snippet_command)
                            .disabled(!writable || self.snippet_saving || send_in_flight)
                            .w_full()
                            .h(super::super::super::ui_helpers::SNIPPET_EDITOR_COMMAND_HEIGHT)
                            .when(compact_layout, |field| {
                                compact_snippet_control(field, theme)
                            }),
                        theme,
                        compact_layout,
                    ))
                    .when(!variables.is_empty(), |body| {
                        body.child(
                            div()
                                .w_full()
                                .flex()
                                .flex_col()
                                .gap(theme.metrics.gap)
                                .child(section_title(
                                    crate::locale::text("运行时变量", "Runtime values"),
                                    theme,
                                ))
                                .children(variables),
                        )
                    })
                    .when(show_variable_definitions, |body| {
                        body.child(
                            div()
                                .w_full()
                                .flex()
                                .items_center()
                                .gap(theme.metrics.gap)
                                .child(div().flex_1().min_w(px(0.)).child(section_title(
                                    if compact_layout {
                                        crate::locale::text("参数", "Parameters")
                                    } else if writable {
                                        crate::locale::text("模板变量定义", "Variable definitions")
                                    } else {
                                        crate::locale::text("变量定义", "Variable definitions")
                                    },
                                    theme,
                                )))
                                .when(writable && !compact_layout, |section| {
                                    section.child(
                                        Button::new("snippet-variable-add")
                                            .compact()
                                            .label(crate::locale::text("添加变量", "Add variable"))
                                            .disabled(self.snippet_saving || send_in_flight)
                                            .on_click(cx.listener(
                                                |view, _: &ClickEvent, window, cx| {
                                                    view.add_snippet_variable(window, cx);
                                                },
                                            )),
                                    )
                                }),
                        )
                    })
                    .when(show_variable_definitions, |body| {
                        body.children(self.render_snippet_variable_definitions(
                            theme,
                            writable && !self.snippet_saving && !send_in_flight,
                            compact_layout,
                            cx,
                        ))
                    })
                    .child(text_details)
                    .into_any_element(),
            )
            .when_some(fixed_feedback, |dialog, feedback| dialog.child(feedback))
            .child(
                crate::ui_surface::dialog_actions(theme)
                    .id("snippet-editor-footer")
                    .w_full()
                    .px(theme.metrics.dialog_padding)
                    .py(theme.metrics.panel_padding)
                    .border_t_1()
                    .border_color(theme.border)
                    .bg(theme.materials.chrome)
                    .rounded_b(theme.radius_dialog)
                    .when(compact_layout, |footer| {
                        let save_label = if self.snippet_saving {
                            if builtin_reconciling {
                                crate::locale::text("核对中…", "Checking…")
                            } else {
                                crate::locale::text("保存中…", "Saving…")
                            }
                        } else if !writable {
                            if builtin_reconciling {
                                crate::locale::text("查询保存结果", "Check save result")
                            } else {
                                crate::locale::text("保存到我的", "Save to My")
                            }
                        } else {
                            crate::locale::text("保存", "Save")
                        };
                        let save_icon = if builtin_reconciling {
                            IconName::RefreshCw
                        } else {
                            IconName::Save
                        };
                        footer
                            .when(can_delete && !self.confirm_snippet_delete, |footer| {
                                footer.child(
                                    Button::new("snippet-delete")
                                        .compact()
                                        .ghost()
                                        .mr_auto()
                                        .h(theme.metrics.control_height)
                                        .text_color(theme.error)
                                        .icon(IconName::Trash)
                                        .label(crate::locale::text("删除", "Delete"))
                                        .disabled(locked || send_in_flight)
                                        .on_click(cx.listener(
                                            |view, _: &ClickEvent, window, cx| {
                                                view.delete_snippet(window, cx);
                                            },
                                        )),
                                )
                            })
                            .child(
                                Button::new("snippet-cancel")
                                    .ghost()
                                    .h(theme.metrics.control_height)
                                    .text_size(theme.text_sm)
                                    .text_color(theme.muted)
                                    .label(crate::locale::text("取消", "Cancel"))
                                    .disabled(locked)
                                    .on_click(cx.listener(|view, _: &ClickEvent, _, cx| {
                                        view.close_snippet_editor(cx);
                                    })),
                            )
                            .child(
                                Button::new("snippet-save")
                                    .primary()
                                    .h(theme.metrics.control_height)
                                    .text_size(theme.text_sm)
                                    .when(save_disabled, |button| {
                                        button
                                            .bg(primary_background)
                                            .border_color(primary_background)
                                            .text_color(primary_foreground)
                                            .opacity(0.5)
                                    })
                                    .loading(self.snippet_saving)
                                    .icon(save_icon)
                                    .label(save_label)
                                    .disabled(save_disabled)
                                    .on_click(cx.listener(|view, _: &ClickEvent, window, cx| {
                                        if view
                                            .selected_snippet
                                            .as_ref()
                                            .is_some_and(|selected| selected.revision.is_none())
                                        {
                                            view.save_builtin_snippet_as_user(window, cx);
                                        } else {
                                            view.save_snippet(window, cx);
                                        }
                                    })),
                            )
                    })
                    .when(!compact_layout, |footer| {
                        footer.child(
                            Button::new("snippet-fill")
                                .compact()
                                .when(fill_primary, Button::primary)
                                .when(!fill_primary, Button::secondary)
                                .label(crate::locale::text("填入草稿", "Fill draft"))
                                .disabled(
                                    self.snippet_saving
                                        || self.confirm_snippet_delete
                                        || pending_transition
                                        || send_in_flight,
                                )
                                .on_click(cx.listener(|view, _: &ClickEvent, window, cx| {
                                    view.fill_snippet(window, cx);
                                })),
                        )
                    })
                    .when_some(copy_preview_key, |footer, key| {
                        footer.child(
                            Button::new("snippet-copy-preview")
                                .compact()
                                .ghost()
                                .label(crate::locale::text("复制展开命令", "Copy rendered command"))
                                .accessibility_label(crate::locale::text(
                                    "复制展开命令",
                                    "Copy rendered command",
                                ))
                                .tooltip(if copy_preview_sensitive {
                                    crate::locale::text(
                                        "含敏感值的命令不能复制",
                                        "Commands with sensitive values cannot be copied",
                                    )
                                } else {
                                    crate::locale::text("复制展开命令", "Copy rendered command")
                                })
                                .disabled(copy_preview_disabled)
                                .on_click(cx.listener(move |view, _: &ClickEvent, _, cx| {
                                    view.copy_snippet_preview(key.clone(), cx);
                                })),
                        )
                    })
                    .when(!compact_layout, |footer| {
                        footer.child(
                            Button::new("snippet-send")
                                .compact()
                                .when(run_primary, Button::primary)
                                .when(!run_primary, Button::secondary)
                                .label(crate::locale::text("发送", "Send"))
                                .disabled(send_disabled)
                                .on_click(cx.listener(|view, _: &ClickEvent, window, cx| {
                                    view.send_snippet_terminal(window, cx);
                                })),
                        )
                    })
                    .when(writable && !compact_layout, |footer| {
                        footer
                            .child(
                                Button::new("snippet-delete")
                                    .compact()
                                    .danger()
                                    .label(crate::locale::text("删除", "Delete"))
                                    .disabled(
                                        !can_delete
                                            || self.snippet_saving
                                            || self.confirm_snippet_delete
                                            || send_in_flight,
                                    )
                                    .on_click(cx.listener(|view, _: &ClickEvent, window, cx| {
                                        view.delete_snippet(window, cx);
                                    })),
                            )
                            .child(
                                Button::new("snippet-save")
                                    .compact()
                                    .secondary()
                                    .label(crate::locale::text("保存", "Save"))
                                    .disabled(
                                        self.snippet_saving
                                            || self.confirm_snippet_delete
                                            || self.pending_snippet_transition.is_some()
                                            || send_in_flight,
                                    )
                                    .on_click(cx.listener(|view, _: &ClickEvent, window, cx| {
                                        view.save_snippet(window, cx);
                                    })),
                            )
                    })
                    .when(!writable && !compact_layout, |footer| {
                        footer.child(
                            Button::new("snippet-save-as-user")
                                .compact()
                                .primary()
                                .label(if self.builtin_copy_requires_reconciliation() {
                                    crate::locale::text("查询保存结果", "Check save result")
                                } else {
                                    crate::locale::text("保存到我的", "Save to My")
                                })
                                .disabled(locked || send_in_flight)
                                .on_click(cx.listener(|view, _: &ClickEvent, window, cx| {
                                    view.save_builtin_snippet_as_user(window, cx);
                                })),
                        )
                    }),
            )
            .into_any_element()
    }

    /// The editor and list preview share the same set of operating input entities, to avoid
    /// duplicate control states or loss of focus/IME. Remove unnecessary frames and redundant
    /// "optional" labels, display variable descriptions, provide quick selection options for
    /// enumerations, and mark errors in red when they occur.
    ///
    /// @author kongweiguang
    pub(super) fn render_snippet_runtime_variables(
        &self,
        theme: ThemeTokens,
        cx: &mut Context<Self>,
    ) -> Vec<gpui_kit::AnyElement> {
        let send_in_flight = self.snippet_terminal_fill_in_flight();
        let validation_errors =
            validate_selected_snippet_variables(self, self.snippet_validation_attempted, cx);
        self.snippet_variables
            .iter()
            .enumerate()
            .map(|(index, field)| {
                let sensitive = field.variable.sensitive;
                let required = field.variable.required;
                let edited_label = field.label.read(cx).value().trim().to_owned();
                let runtime_label = if edited_label.is_empty() {
                    let edited_name = field.name.read(cx).value().trim().to_owned();
                    if edited_name.is_empty() {
                        field.variable.name.clone()
                    } else {
                        edited_name
                    }
                } else {
                    edited_label
                };
                let description = field.description.read(cx).value().trim().to_owned();
                let current_value = field.input.read(cx).value().to_string();
                let suggestions = if sensitive {
                    Vec::new()
                } else {
                    let edited = field
                        .suggestions
                        .read(cx)
                        .value()
                        .split([',', '，', '\n'])
                        .map(str::trim)
                        .filter(|item| !item.is_empty())
                        .map(str::to_owned)
                        .collect::<Vec<_>>();
                    if edited.is_empty() {
                        field.variable.suggestions.clone()
                    } else {
                        edited
                    }
                };
                let error_message = validation_errors
                    .iter()
                    .find(|(id, _)| *id == field.id)
                    .map(|(_, message)| message.clone());
                let has_error = error_message.is_some();
                let input_entity = field.input.clone();
                let disabled = self.snippet_saving || send_in_flight;
                let suggestion_chips =
                    (!suggestions.is_empty()).then(|| {
                        div()
                            .w_full()
                            .flex()
                            .flex_wrap()
                            .items_center()
                            .gap(theme.metrics.gap / 2.)
                            .children(suggestions.into_iter().enumerate().map(
                                |(opt_idx, option)| {
                                    let is_active = current_value == option;
                                    let target_input = input_entity.clone();
                                    let value_to_set = option.clone();
                                    Button::new(format!(
                                        "snippet-runtime-var-{index}-opt-{opt_idx}"
                                    ))
                                    .compact()
                                    .when(is_active, Button::secondary)
                                    .when(!is_active, Button::ghost)
                                    .text_size(theme.text_xs)
                                    .disabled(disabled)
                                    .label(option)
                                    .on_click(cx.listener(
                                        move |_, _: &ClickEvent, window, cx| {
                                            target_input.update(cx, |input, cx| {
                                                input.set_value(value_to_set.clone(), window, cx);
                                            });
                                            cx.notify();
                                        },
                                    ))
                                },
                            ))
                    });

                div()
                    .id(format!("snippet-runtime-variable-{index}"))
                    .w_full()
                    .flex()
                    .flex_col()
                    .gap(theme.metrics.gap / 2.)
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(theme.metrics.gap / 2.)
                            .child(
                                div()
                                    .flex_1()
                                    .min_w(px(0.))
                                    .text_size(theme.text_xs)
                                    .font_weight(gpui_kit::FontWeight::MEDIUM)
                                    .text_color(if has_error {
                                        theme.error
                                    } else {
                                        theme.field_label
                                    })
                                    .child(runtime_label),
                            )
                            .when(required, |row| {
                                row.child(
                                    div()
                                        .flex_shrink_0()
                                        .text_size(theme.text_xs)
                                        .text_color(if has_error {
                                            theme.error
                                        } else {
                                            theme.warning
                                        })
                                        .child(crate::locale::text("必填", "Required")),
                                )
                            }),
                    )
                    .when(!description.is_empty(), |group| {
                        group.child(
                            div()
                                .w_full()
                                .text_size(theme.text_xs)
                                .text_color(theme.muted)
                                .child(description),
                        )
                    })
                    .child(
                        Input::new(&field.input)
                            .disabled(disabled)
                            .when(sensitive, |input| {
                                input.content_type(InputContentType::Password).mask_toggle()
                            })
                            .when(has_error, |input| input.border_color(theme.error))
                            .w_full(),
                    )
                    .when_some(suggestion_chips, |group, chips| group.child(chips))
                    .when_some(error_message, |group, message| {
                        group.child(
                            div()
                                .id(format!("snippet-runtime-variable-error-{index}"))
                                .w_full()
                                .text_size(theme.text_xs)
                                .text_color(theme.error)
                                .child(message),
                        )
                    })
                    .into_any_element()
            })
            .collect()
    }

    /// The name of the compact parameter is derived from the template and reused from the main
    /// metadata fields. The wide workspace retains the ability to manage names and variables.
    /// Non-sensitive variables are uniformly provided with default values, forming a complete
    /// end-to-end loop with `collect_snippet_draft_values`.
    ///
    /// @author kongweiguang
    pub(in crate::features::commands::render) fn render_snippet_variable_definitions(
        &self,
        theme: ThemeTokens,
        writable: bool,
        compact_layout: bool,
        cx: &mut Context<Self>,
    ) -> Vec<impl IntoElement> {
        self.snippet_variables
            .iter()
            .enumerate()
            .map(|(index, field)| {
                let sensitive = field.variable.sensitive;
                let required = field.variable.required;
                let identity_fields = if compact_layout {
                    vec![
                        field_label(
                            crate::locale::text(
                                format!("{} 显示名", field.variable.name),
                                format!("{} display name", field.variable.name),
                            ),
                            compact_snippet_field(
                                Input::new(&field.label).disabled(!writable).w_full(),
                                theme,
                            ),
                            theme,
                            compact_layout,
                        )
                        .into_any_element(),
                    ]
                } else {
                    vec![
                        field_label(
                            crate::locale::text("变量名", "Variable name"),
                            Input::new(&field.name).disabled(!writable).w_full(),
                            theme,
                            compact_layout,
                        )
                        .into_any_element(),
                        field_label(
                            crate::locale::text("显示名称", "Display label"),
                            Input::new(&field.label).disabled(!writable).w_full(),
                            theme,
                            compact_layout,
                        )
                        .into_any_element(),
                    ]
                };
                let kind_selector = Select::new(&field.kind_select)
                    .w_full()
                    .disabled(!writable)
                    .accessibility_label(crate::locale::text("变量类型", "Variable kind"));
                let kind_selector = if compact_layout {
                    compact_snippet_field(kind_selector, theme)
                } else {
                    kind_selector.h(theme.metrics.control_height)
                };
                let strategy_selector = Select::new(&field.render_strategy_select)
                    .w_full()
                    .disabled(!writable)
                    .accessibility_label(crate::locale::text(
                        "变量插值策略",
                        "Variable rendering strategy",
                    ));
                let strategy_selector = if compact_layout {
                    compact_snippet_field(strategy_selector, theme)
                } else {
                    strategy_selector.h(theme.metrics.control_height)
                };
                let default_value_field = (!sensitive).then(|| {
                    field_label(
                        crate::locale::text("默认值", "Default value"),
                        Input::new(&field.default_value)
                            .disabled(!writable)
                            .w_full()
                            .when(compact_layout, |input| compact_snippet_field(input, theme)),
                        theme,
                        compact_layout,
                    )
                    .into_any_element()
                });
                let suggestions = (!sensitive).then(|| {
                    field_label(
                        crate::locale::text(
                            "建议选项（逗号分隔；枚举类型用作可选值）",
                            "Suggestions (comma separated; Enum uses them as choices)",
                        ),
                        Input::new(&field.suggestions)
                            .disabled(!writable)
                            .w_full()
                            .when(compact_layout, |input| compact_snippet_field(input, theme)),
                        theme,
                        compact_layout,
                    )
                    .into_any_element()
                });
                let mut card = div()
                    .id(format!("snippet-variable-definition-{index}"))
                    .w_full()
                    .p(theme.metrics.panel_padding)
                    .flex()
                    .flex_col()
                    .gap(theme.metrics.gap)
                    .rounded(theme.control_radius)
                    .bg(theme.subtle_background())
                    .children(identity_fields)
                    .child(
                        div()
                            .w_full()
                            .flex()
                            .flex_wrap()
                            .gap(theme.metrics.gap)
                            .child(div().flex_1().min_w(super::super::super::ui_helpers::SNIPPET_DIALOG_FIELD_MIN_WIDTH).child(field_label(
                                crate::locale::text("类型", "Kind"),
                                kind_selector,
                                theme,
                                compact_layout,
                            )))
                            .child(div().flex_1().min_w(super::super::super::ui_helpers::SNIPPET_DIALOG_FIELD_MIN_WIDTH).child(field_label(
                                crate::locale::text("插值方式", "Rendering"),
                                strategy_selector,
                                theme,
                                compact_layout,
                            ))),
                    )
                    .when_some(default_value_field, |card, field| card.child(field))
                    .child(field_label(
                        crate::locale::text("变量说明", "Variable description"),
                        Input::new(&field.description)
                            .disabled(!writable)
                            .w_full()
                            .when(compact_layout, |input| compact_snippet_field(input, theme)),
                        theme,
                        compact_layout,
                    ))
                    .child(field_label(
                        crate::locale::text(
                            "验证规则（可选安全正则）",
                            "Validation pattern (optional safe regex)",
                        ),
                        Input::new(&field.validation)
                            .disabled(!writable)
                            .w_full()
                            .when(compact_layout, |input| compact_snippet_field(input, theme)),
                        theme,
                        compact_layout,
                    ));

                if compact_layout {
                    let owner = cx.entity();
                    let variable_id = field.id;
                    card = card.child(
                        div()
                            .w_full()
                            .flex()
                            .items_end()
                            .gap(theme.metrics.panel_padding)
                            .when_some(suggestions, |row, suggestions| {
                                row.child(div().flex_1().min_w(px(0.)).child(suggestions))
                            })
                            .child(
                                Checkbox::new(format!("snippet-variable-required-{index}"))
                                    .checked(required)
                                    .disabled(!writable)
                                    .label(crate::locale::text("必填", "Required"))
                                    .on_change(move |checked, _, app| {
                                        owner.update(app, |view, cx| {
                                            view.set_snippet_variable_required(
                                                variable_id,
                                                *checked,
                                                cx,
                                            );
                                        });
                                    }),
                            ),
                    );
                } else {
                    card = card
                        .when_some(suggestions, |row, suggestions| row.child(suggestions))
                        .child(
                            div()
                                .flex()
                                .flex_wrap()
                                .gap(theme.metrics.gap)
                                .child(
                                    Button::new(format!("snippet-variable-required-{index}"))
                                        .compact()
                                        .label(crate::locale::text(
                                            if required { "必填" } else { "可选" },
                                            if required { "Required" } else { "Optional" },
                                        ))
                                        .disabled(!writable)
                                        .on_click(cx.listener(
                                            move |view, _: &ClickEvent, _, cx| {
                                                view.toggle_snippet_variable_required(index, cx);
                                            },
                                        )),
                                )
                                .child(
                                    Button::new(format!("snippet-variable-sensitive-{index}"))
                                        .compact()
                                        .label(crate::locale::text(
                                            if sensitive {
                                                "敏感值"
                                            } else {
                                                "设为敏感"
                                            },
                                            if sensitive { "Secret" } else { "Mark secret" },
                                        ))
                                        .disabled(!writable)
                                        .on_click(cx.listener(
                                            move |view, _: &ClickEvent, window, cx| {
                                                view.toggle_snippet_variable_sensitive(
                                                    index, window, cx,
                                                );
                                            },
                                        )),
                                )
                                .child(
                                    Button::new(format!("snippet-variable-remove-{index}"))
                                        .compact()
                                        .label(crate::locale::text("移除变量", "Remove variable"))
                                        .disabled(!writable)
                                        .on_click(cx.listener(
                                            move |view, _: &ClickEvent, _, cx| {
                                                view.remove_snippet_variable(index, cx);
                                            },
                                        )),
                                ),
                        );
                }
                card
            })
            .collect()
    }

    /// Fix the decision-making for the displayed version and explain the lifecycle of running variables. Save, abandon, or cancel—the process still follows the existing state transitions.
    ///
    /// @author kongweiguang
    fn render_snippet_transition(
        &mut self,
        theme: ThemeTokens,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        div()
            .id("snippet-transition-decision")
            .w_full()
            .flex_shrink_0()
            .p(theme.metrics.panel_padding)
            .flex()
            .flex_col()
            .gap(theme.metrics.gap)
            .rounded_md()
            .bg(theme.materials.chrome)
            .child(crate::locale::text(
                "切换片段会清空本次运行变量；保存只保存片段定义。",
                "Switching snippets clears this run's variable values; saving only saves the snippet definition.",
            ))
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .gap(theme.metrics.gap)
                    .child(
                        Button::new("snippet-transition-save")
                            .compact()
                            .primary()
                            .label(crate::locale::text(
                                "保存定义并继续",
                                "Save definition and continue",
                            ))
                            .disabled(self.snippet_saving)
                            .on_click(cx.listener(|view, _: &ClickEvent, window, cx| {
                                view.save_snippet(window, cx);
                            })),
                    )
                    .child(
                        Button::new("snippet-transition-discard")
                            .compact()
                            .label(crate::locale::text(
                                "放弃本次输入并继续",
                                "Discard these inputs and continue",
                            ))
                            .disabled(self.snippet_saving)
                            .on_click(cx.listener(|view, _: &ClickEvent, window, cx| {
                                view.discard_snippet_transition(window, cx);
                            })),
                    )
                    .child(
                        Button::new("snippet-transition-cancel")
                            .compact()
                            .label(crate::locale::text("取消切换", "Cancel switch"))
                            .on_click(cx.listener(|view, _: &ClickEvent, _, cx| {
                                view.cancel_snippet_transition(cx);
                            })),
                    ),
            )
    }

    /// Delete the secondary confirmation that still uses the saved revision. The wide and compact states share a fixed decision-making area to avoid long forms blocking each other or causing deadlocks.
    ///
    /// @author kongweiguang
    fn render_snippet_delete_confirmation(
        &mut self,
        theme: ThemeTokens,
        can_delete: bool,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        div()
            .id("snippet-delete-confirmation")
            .w_full()
            .flex_shrink_0()
            .px(theme.metrics.dialog_padding)
            .py(theme.metrics.panel_padding)
            .border_t_1()
            .border_color(theme.border)
            .bg(theme.error.opacity(0.08))
            .flex()
            .flex_wrap()
            .items_center()
            .justify_between()
            .gap(theme.metrics.gap)
            .child(
                div()
                    .flex_1()
                    .min_w(px(0.))
                    .text_size(theme.text_xs)
                    .text_color(theme.foreground)
                    .child(crate::locale::text(
                        "确认删除此用户片段？此操作不会删除内置片段。",
                        "Delete this user snippet? Built-in snippets cannot be deleted.",
                    )),
            )
            .child(
                crate::ui_surface::dialog_actions(theme)
                    .child(
                        Button::new("snippet-delete-cancel")
                            .compact()
                            .ghost()
                            .label(crate::locale::text("取消", "Cancel"))
                            .disabled(self.snippet_saving)
                            .on_click(cx.listener(|view, _: &ClickEvent, _, cx| {
                                view.cancel_snippet_delete(cx);
                            })),
                    )
                    .child(
                        Button::new("snippet-delete-confirm")
                            .compact()
                            .danger()
                            .loading(self.snippet_saving)
                            .label(crate::locale::text("确认删除", "Delete"))
                            .disabled(!can_delete || self.snippet_saving)
                            .on_click(cx.listener(|view, _: &ClickEvent, window, cx| {
                                view.confirm_delete_snippet(window, cx);
                            })),
                    ),
            )
    }
}

/// Explicit tag fields make their meanings clear at a glance. The input values can be recognized without relying solely on placeholders.
///
/// @author kongweiguang
fn field_label(
    label: gpui_kit::SharedString,
    input: impl IntoElement,
    theme: ThemeTokens,
    compact_layout: bool,
) -> impl IntoElement {
    super::super::super::ui_helpers::command_labeled_control(label, input, theme, compact_layout)
        .w_full()
}

/// The fields on the right rail are uniformly designed with font sizes that match the theme, and a solid color surface is used to prevent text from drifting when there are light or dark themes or transparent windows present.
///
/// @author kongweiguang
pub(super) fn compact_snippet_control<T: gpui_kit::Styled>(control: T, theme: ThemeTokens) -> T {
    control
        .text_size(theme.text_body)
        .font_weight(gpui_kit::FontWeight::NORMAL)
        .bg(theme.field_surface())
        .border_color(theme.strong_border())
}

/// The inherent `h` of single-line input only controls multi-line mode. Therefore, the height of the right rail frame must be set through Styled refinement.
///
/// @author kongweiguang
pub(in crate::features::commands::render) fn compact_snippet_field<T: gpui_kit::Styled>(
    control: T,
    theme: ThemeTokens,
) -> T {
    gpui_kit::Styled::h(
        compact_snippet_control(control, theme),
        theme.metrics.control_height,
    )
}

/// The subheading of the popover follows the regular font size of the current theme, without being expanded into a high-contrast card.
///
/// @author kongweiguang
fn section_title(label: gpui_kit::SharedString, theme: ThemeTokens) -> impl IntoElement {
    div()
        .text_size(theme.text_sm)
        .font_weight(gpui_kit::FontWeight::SEMIBOLD)
        .text_color(theme.foreground)
        .child(label)
}
