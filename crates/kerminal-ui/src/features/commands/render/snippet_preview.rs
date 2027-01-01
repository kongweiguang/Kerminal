//! The security preview and related operations are displayed in the directory row. The business status is still exclusively managed by CommandsView.
//!
//! @author kongweiguang

use gpui_kit::{
    ClickEvent, Context, InteractiveElement as _, IntoElement, StatefulInteractiveElement as _,
    assets::IconName,
    component::{
        ActiveTheme as _, Disableable as _,
        button::{Button, ButtonVariants},
    },
    div,
    prelude::*,
    px,
};
use kerminal_core::model::commands::{SnippetDefaultAction, SnippetPreferenceKey};
use zeroize::Zeroize;

use crate::theme::ThemeTokens;

use super::super::super::{
    CommandsView,
    snippet_browser::{SnippetInlinePreview, snippet_preview_copy_is_allowed},
    snippet_fill::{
        TerminalFillAction, render_selected_snippet_direct, render_selected_snippet_preview,
    },
};

impl CommandsView {
    /// The preview function reads the template from the form entity. It shares the same unsaved
    /// content with the actual submission, thereby avoiding the display of outdated definitions
    /// after the editor is closed. The wide workspace still retains a separate interface for
    /// entering draft information. Actions are organized by category, such as management and
    /// terminal operations, to prevent overcrowding of buttons on the wide panel. Loading
    /// operations is indicated by icons at the end of the list. No temporary detail rows are
    /// created to interfere with adjacent content. Only when an error occurs will the reasons for
    /// the failure and alternative solutions be displayed.
    ///
    /// @author kongweiguang
    pub(super) fn render_snippet_inline_preview(
        &mut self,
        key: &SnippetPreferenceKey,
        stale: bool,
        theme: ThemeTokens,
        cx: &mut Context<Self>,
    ) -> Option<gpui_kit::AnyElement> {
        if stale {
            return None;
        }

        let state = self.snippet_inline_preview.clone();
        match state {
            SnippetInlinePreview::Collapsed => None,
            SnippetInlinePreview::Failed {
                key: failed_key,
                message,
            } if failed_key == *key => Some(
                super::super::super::ui_helpers::command_notice_bar(
                    format!(
                        "snippet-preview-failed-{}-{}",
                        preview_origin(key),
                        key.snippet_id
                    ),
                    theme,
                    super::super::super::ui_helpers::NoticeTone::Error,
                    message,
                )
                .child(
                    Button::new(format!(
                        "snippet-preview-retry-{}-{}",
                        preview_origin(key),
                        key.snippet_id
                    ))
                    .compact()
                    .secondary()
                    .label(crate::locale::text("重试", "Retry"))
                    .on_click(cx.listener({
                        let key = key.clone();
                        move |view, _: &ClickEvent, window, cx| {
                            view.retry_snippet_preview(key.clone(), window, cx);
                        }
                    })),
                )
                .into_any_element(),
            ),
            SnippetInlinePreview::Ready(ready_key) if ready_key == *key => {
                if !self.selected_snippet_matches_key(key) {
                    return Some(
                        super::super::super::ui_helpers::command_notice_bar(
                            "snippet-preview-selection-mismatch",
                            theme,
                            super::super::super::ui_helpers::NoticeTone::Warning,
                            crate::locale::text(
                                "详情来源已变化。请收起并重新展开此条目。",
                                "The detail source changed. Collapse and reopen this entry.",
                            ),
                        )
                        .into_any_element(),
                    );
                }

                let (preview_command, preview_sensitive) =
                    render_selected_snippet_preview(self, cx).unwrap_or_else(|| {
                        (
                            self.snippet_command.read(cx).text().to_string(),
                            self.selected_snippet_sensitive,
                        )
                    });
                let rendered_for_fill = render_selected_snippet_direct(self, cx);
                let terminal_fill_multiline = rendered_for_fill
                    .as_ref()
                    .is_some_and(|rendered| terminal_fill_command_is_multiline(&rendered.command));
                let terminal_fill_command_valid = rendered_for_fill
                    .as_ref()
                    .is_some_and(|rendered| terminal_fill_command_is_valid(&rendered.command));
                if let Some(mut rendered) = rendered_for_fill {
                    rendered.command.zeroize();
                }
                let has_variables = !self.snippet_variables.is_empty();
                let copy_allowed = snippet_preview_copy_is_allowed(preview_sensitive);
                let copy_label = if !copy_allowed {
                    crate::locale::text(
                        "含敏感值的命令不能复制",
                        "Commands with sensitive values cannot be copied",
                    )
                } else if has_variables {
                    crate::locale::text("复制展开命令", "Copy rendered command")
                } else {
                    crate::locale::text("复制命令", "Copy command")
                };
                let mono_font = cx.theme().mono_font_family.clone();
                let variables = self.render_snippet_runtime_variables(theme, cx);
                let fill_primary = self.snippet_default_action == SnippetDefaultAction::Insert;
                let run_primary = self.snippet_default_action == SnippetDefaultAction::Run;
                let fill_blocked = self.snippet_terminal_fill_blocked();
                let fill_loading =
                    self.snippet_terminal_fill_action_in_flight(TerminalFillAction::Fill);
                let run_loading =
                    self.snippet_terminal_fill_action_in_flight(TerminalFillAction::Run);
                let builtin_reconciling = self.builtin_copy_requires_reconciliation();
                let has_target = self.ui_session_binding.is_some() && self.session_id.is_some();
                let can_edit = !self.snippet_saving
                    && !self.confirm_snippet_delete
                    && self.pending_snippet_transition.is_none()
                    && !self.snippet_terminal_fill_in_flight();
                let can_fill = !self.snippet_saving
                    && !self.confirm_snippet_delete
                    && self.pending_snippet_transition.is_none()
                    && !fill_blocked;
                let can_fill_terminal = can_fill
                    && has_target
                    && self.snippet_execution.is_some()
                    && self.selected_snippet.is_some()
                    && terminal_fill_command_valid;
                let can_send = has_target
                    && self.snippet_execution.is_some()
                    && !fill_blocked
                    && self.pending_snippet_run.is_none()
                    && !self.snippet_saving
                    && !self.confirm_snippet_delete
                    && self.pending_snippet_transition.is_none();
                let variable_body = (!variables.is_empty()).then(|| {
                    div()
                        .id("snippet-preview-runtime-variables")
                        .w_full()
                        .max_h(super::super::super::ui_helpers::SNIPPET_PREVIEW_MAX_HEIGHT)
                        .overflow_y_scroll()
                        .flex()
                        .flex_col()
                        .gap(theme.metrics.gap)
                        .children(variables)
                });

                Some(
                    div()
                        .id(format!(
                            "snippet-preview-ready-{}-{}",
                            preview_origin(key),
                            key.snippet_id
                        ))
                        .w_full()
                        .min_w(px(0.))
                        .px(theme.metrics.panel_padding)
                        .pb(theme.metrics.panel_padding)
                        .flex()
                        .flex_col()
                        .gap(theme.metrics.gap)
                        .child(
                            super::super::super::ui_helpers::command_code_box(
                                "snippet-preview-command-template",
                                theme,
                                mono_font,
                                super::super::super::ui_helpers::SNIPPET_PREVIEW_SCROLL_MAX_HEIGHT,
                            )
                            .overflow_x_scroll()
                            .child(preview_command),
                        )
                        .when_some(variable_body, |panel, variables| panel.child(variables))
                        .when(terminal_fill_multiline, |panel| {
                            panel.child(
                                div()
                                    .w_full()
                                    .text_size(theme.text_xs)
                                    .text_color(theme.warning)
                                    .child(crate::locale::text(
                                        "多行片段不能直接填入输入行；运行前会要求确认完整内容。",
                                        "Multiline snippets cannot be filled into the input line; review the full command before running.",
                                    )),
                            )
                        })
                        .child(
                            div()
                                .w_full()
                                .flex()
                                .flex_wrap()
                                .items_center()
                                .gap(theme.metrics.gap / 2.)
                                .pt(theme.metrics.gap / 2.)
                                .child(
                                    div()
                                        .flex()
                                        .items_center()
                                        .gap(theme.metrics.gap / 2.)
                                        .child(
                                            crate::ui_button::icon_button(
                                                format!(
                                                    "snippet-preview-copy-{}-{}",
                                                    preview_origin(key),
                                                    key.snippet_id
                                                ),
                                                IconName::Copy,
                                                copy_label.clone(),
                                            )
                                            .compact()
                                            .tooltip(copy_label)
                                            .disabled(!copy_allowed)
                                            .on_click(cx.listener({
                                                let key = key.clone();
                                                move |view, _: &ClickEvent, _, cx| {
                                                    if has_variables {
                                                        view.copy_snippet_preview(key.clone(), cx);
                                                    } else {
                                                        view.copy_snippet_inline_preview(
                                                            key.clone(),
                                                            cx,
                                                        );
                                                    }
                                                }
                                            })),
                                        )
                                        .when(
                                            key.origin
                                                == kerminal_core::model::commands::SnippetCatalogOrigin::Builtin,
                                            |actions| {
                                                let save_label = if builtin_reconciling {
                                                    crate::locale::text(
                                                        "查询保存结果",
                                                        "Check save result",
                                                    )
                                                } else {
                                                    crate::locale::text(
                                                        "保存到我的片段",
                                                        "Save to my snippets",
                                                    )
                                                };
                                                if builtin_reconciling {
                                                    actions.child(
                                                        Button::new(format!(
                                                            "snippet-preview-save-to-mine-{}",
                                                            key.snippet_id
                                                        ))
                                                        .compact()
                                                        .secondary()
                                                        .icon(IconName::RefreshCw)
                                                        .label(save_label.clone())
                                                        .tooltip(save_label)
                                                        .loading(self.snippet_saving)
                                                        .disabled(!can_edit)
                                                        .on_click(cx.listener(
                                                            |view, _: &ClickEvent, window, cx| {
                                                                view.save_builtin_snippet_as_user(
                                                                    window, cx,
                                                                );
                                                            },
                                                        )),
                                                    )
                                                } else {
                                                    actions.child(
                                                        crate::ui_button::icon_button(
                                                            format!(
                                                                "snippet-preview-save-to-mine-{}",
                                                                key.snippet_id
                                                            ),
                                                            IconName::Plus,
                                                            save_label.clone(),
                                                        )
                                                        .compact()
                                                        .tooltip(save_label)
                                                        .loading(self.snippet_saving)
                                                        .disabled(!can_edit)
                                                        .on_click(cx.listener(
                                                            |view, _: &ClickEvent, window, cx| {
                                                                view.save_builtin_snippet_as_user(
                                                                    window, cx,
                                                                );
                                                            },
                                                        )),
                                                    )
                                                }
                                            },
                                        )
                                        .when(
                                            key.origin
                                                == kerminal_core::model::commands::SnippetCatalogOrigin::User,
                                            |actions| {
                                                actions
                                                    .child(
                                                        Button::new(format!(
                                                            "snippet-preview-edit-{}-{}",
                                                            preview_origin(key),
                                                            key.snippet_id
                                                        ))
                                                        .compact()
                                                        .ghost()
                                                        .label(crate::locale::text("编辑", "Edit"))
                                                        .disabled(!can_edit)
                                                        .on_click(cx.listener({
                                                            let key = key.clone();
                                                            move |view, _: &ClickEvent, window, cx| {
                                                                view.open_snippet_key(
                                                                    key.clone(),
                                                                    window,
                                                                    cx,
                                                                );
                                                            }
                                                        })),
                                                    )
                                                    .child(
                                                        crate::ui_button::icon_button(
                                                            format!(
                                                                "snippet-preview-delete-{}-{}",
                                                                preview_origin(key),
                                                                key.snippet_id
                                                            ),
                                                            IconName::Trash,
                                                            crate::locale::text(
                                                                "删除我的片段",
                                                                "Delete my snippet",
                                                            ),
                                                        )
                                                        .compact()
                                                        .text_color(theme.error)
                                                        .tooltip(crate::locale::text(
                                                            "删除我的片段",
                                                            "Delete my snippet",
                                                        ))
                                                        .disabled(!can_edit)
                                                        .on_click(cx.listener({
                                                            let key = key.clone();
                                                            move |view, _: &ClickEvent, window, cx| {
                                                                view.open_snippet_key(
                                                                    key.clone(),
                                                                    window,
                                                                    cx,
                                                                );
                                                                if view.snippet_editor_open() {
                                                                    view.delete_snippet(window, cx);
                                                                }
                                                            }
                                                        })),
                                                    )
                                            },
                                        ),
                                )
                                .child(
                                    div()
                                        .ml_auto()
                                        .flex()
                                        .items_center()
                                        .gap(theme.metrics.gap / 2.)
                                        .when(!self.compact_layout, |actions| {
                                            actions.child(
                                                Button::new(format!(
                                                    "snippet-preview-fill-{}-{}",
                                                    preview_origin(key),
                                                    key.snippet_id
                                                ))
                                                .compact()
                                                .when(fill_primary, Button::primary)
                                                .when(!fill_primary, Button::secondary)
                                                .label(crate::locale::text("填入草稿", "Fill draft"))
                                                .tooltip(crate::locale::text(
                                                    "把展开后的命令填入工作台草稿",
                                                    "Put the rendered command in the workbench draft",
                                                ))
                                                .disabled(!can_fill)
                                                .on_click(
                                                    cx.listener(|view, _: &ClickEvent, window, cx| {
                                                        view.fill_snippet(window, cx);
                                                    }),
                                                ),
                                            )
                                        })
                                        .when(self.compact_layout, |actions| {
                                            actions.child(
                                                Button::new(format!(
                                                    "snippet-preview-terminal-fill-{}-{}",
                                                    preview_origin(key),
                                                    key.snippet_id
                                                ))
                                                .compact()
                                                .when(fill_primary, Button::primary)
                                                .when(!fill_primary, Button::secondary)
                                                .loading(fill_loading)
                                                .label(crate::locale::text("填入", "Fill"))
                                                .tooltip(crate::locale::text(
                                                    "填入当前终端输入行，不提交命令",
                                                    "Fill the terminal input without submitting the command",
                                                ))
                                                .disabled(!can_fill_terminal)
                                                .on_click(cx.listener(
                                                    |view, _: &ClickEvent, window, cx| {
                                                        view.fill_snippet(window, cx);
                                                    },
                                                )),
                                            )
                                        })
                                        .child(
                                            Button::new(format!(
                                                "snippet-preview-send-{}-{}",
                                                preview_origin(key),
                                                key.snippet_id
                                            ))
                                            .compact()
                                            .when(run_primary, Button::primary)
                                            .when(!run_primary, Button::secondary)
                                            .loading(run_loading)
                                            .label(if self.compact_layout {
                                                crate::locale::text("运行", "Run")
                                            } else {
                                                crate::locale::text("发送", "Send")
                                            })
                                            .tooltip(crate::locale::text(
                                                "运行片段到当前终端",
                                                "Run the snippet in the current terminal",
                                            ))
                                            .disabled(!can_send)
                                            .on_click(cx.listener(
                                                |view, _: &ClickEvent, window, cx| {
                                                    if view.compact_layout {
                                                        view.request_snippet_run_terminal(window, cx);
                                                    } else {
                                                        view.send_snippet_terminal(window, cx);
                                                    }
                                                },
                                            )),
                                        ),
                                ),
                        )
                        .into_any_element(),
                )
            }
            SnippetInlinePreview::Loading(_)
            | SnippetInlinePreview::Ready(_)
            | SnippetInlinePreview::Failed { .. } => None,
        }
    }
}

/// The element ID only distinguishes between preview hosts; the business identity is still verified using the complete origin+snippet_id key.
///
/// @author kongweiguang
fn preview_origin(key: &SnippetPreferenceKey) -> &'static str {
    match key.origin {
        kerminal_core::model::commands::SnippetCatalogOrigin::Builtin => "builtin",
        kerminal_core::model::commands::SnippetCatalogOrigin::User => "user",
    }
}

/// Both Fill and the application layer perform trimming operations first, then check the text after variable expansion for any CR/LF characters. The behavior of trailing line breaks is such that it does not cause any errors.
///
/// @author kongweiguang
fn terminal_fill_command_is_valid(command: &str) -> bool {
    let command = command.trim();
    !command.is_empty() && !command.contains(['\r', '\n'])
}

/// Only those variables that have been trimmed are displayed with multiple lines of text for context information. The display of these variables remains consistent with the preview of the main branch.
///
/// @author kongweiguang
fn terminal_fill_command_is_multiline(command: &str) -> bool {
    command.trim().contains(['\r', '\n'])
}

#[cfg(test)]
#[path = "../../../../tests/unit/commands_snippet_preview_gate.rs"]
mod terminal_fill_gate_tests;
