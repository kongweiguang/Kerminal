//! A tool for binding fragment supplementary metadata with the context.
//!
//! @author kongweiguang

use gpui_kit::{
    ClickEvent, Context, IntoElement,
    component::{
        Disableable,
        button::{Button, ButtonVariants},
        input::Input,
        menu::{DropdownMenu as _, PopupMenuItem},
        select::Select,
    },
    div,
    prelude::*,
};
use kerminal_core::model::commands::{
    SnippetContextBindingKind, SnippetDefaultAction, SnippetRisk, SnippetScope,
};

use crate::theme::ThemeTokens;

use super::super::CommandsView;
use super::snippets::compact_snippet_field;

impl CommandsView {
    /// The range and the title both belong to the first line of the editor. The erase button is of the opaque type, which prevents Rust 2024 from implicitly capturing the borrow of `self/cx`.
    ///
    /// @author kongweiguang
    pub(super) fn render_snippet_scope_control(
        &mut self,
        theme: ThemeTokens,
        writable: bool,
        cx: &mut Context<Self>,
    ) -> gpui_kit::AnyElement {
        let scope = self.snippet_scope;
        let scope_label = scope_label(scope);
        let disabled = !writable || self.snippet_saving;
        if self.compact_layout {
            return compact_snippet_field(
                Select::new(&self.snippet_scope_select)
                    .id("snippet-scope-select")
                    .w_full()
                    .placeholder(crate::locale::text("选择作用域", "Choose scope"))
                    .accessibility_label(crate::locale::text("作用域", "Scope"))
                    .disabled(disabled),
                theme,
            )
            .into_any_element();
        }
        let scope_view = cx.entity().clone();
        Button::new("snippet-scope-cycle")
            .compact()
            .ghost()
            .dropdown_caret(true)
            .label(crate::locale::text(
                format!("范围 · {scope_label}"),
                format!("Scope · {scope_label}"),
            ))
            .disabled(disabled)
            .dropdown_menu(move |mut menu, _, _| {
                for (candidate, label) in [
                    (SnippetScope::Any, crate::locale::text("通用", "Any")),
                    (SnippetScope::Local, crate::locale::text("本地", "Local")),
                    (SnippetScope::Ssh, crate::locale::text("SSH", "SSH")),
                ] {
                    let target = scope_view.clone();
                    menu = menu.item(
                        PopupMenuItem::new(label)
                            .checked(candidate == scope)
                            .on_click(move |_, window, app| {
                                target.update(app, |view, cx| {
                                    view.set_snippet_scope(candidate, cx);
                                    view.sync_snippet_editor_selects(window, cx);
                                });
                            }),
                    );
                }
                menu
            })
            .into_any_element()
    }

    /// The segment metadata is displayed directly before the command template. The compact context group uses the same 16px spacing as the main form group.
    ///
    /// @author kongweiguang
    pub(super) fn render_snippet_editor_metadata(
        &mut self,
        theme: ThemeTokens,
        writable: bool,
        cx: &mut Context<Self>,
    ) -> gpui_kit::AnyElement {
        let saving = self.snippet_saving;
        if self.compact_layout {
            let disabled = !writable || saving;
            let context_bindings = self.render_snippet_context_bindings(theme, writable, true, cx);
            div()
                .id("snippet-editor-metadata")
                .w_full()
                .flex()
                .flex_col()
                .gap(theme.metrics.section_gap)
                .child(
                    div()
                        .w_full()
                        .flex()
                        .flex_wrap()
                        .gap(theme.metrics.panel_padding)
                        .child(compact_field_label(
                            crate::locale::text("分类", "Category"),
                            compact_snippet_field(
                                Input::new(&self.snippet_category)
                                    .disabled(disabled)
                                    .w_full(),
                                theme,
                            ),
                            theme,
                        ))
                        .child(compact_field_label(
                            crate::locale::text("风险", "Risk"),
                            compact_snippet_field(
                                Select::new(&self.snippet_risk_select)
                                    .id("snippet-risk-select")
                                    .w_full()
                                    .placeholder(crate::locale::text("选择风险", "Choose risk"))
                                    .accessibility_label(crate::locale::text("风险", "Risk"))
                                    .disabled(disabled),
                                theme,
                            ),
                            theme,
                        ))
                        .child(compact_field_label(
                            crate::locale::text("默认动作", "Default action"),
                            compact_snippet_field(
                                Select::new(&self.snippet_default_action_select)
                                    .id("snippet-default-action-select")
                                    .w_full()
                                    .placeholder(crate::locale::text(
                                        "选择默认动作",
                                        "Choose default action",
                                    ))
                                    .accessibility_label(crate::locale::text(
                                        "默认动作",
                                        "Default action",
                                    ))
                                    .disabled(disabled),
                                theme,
                            ),
                            theme,
                        ))
                        .child(compact_field_label(
                            crate::locale::text("排序", "Sort order"),
                            compact_snippet_field(
                                Input::new(&self.snippet_sort_order)
                                    .disabled(disabled)
                                    .w_full(),
                                theme,
                            ),
                            theme,
                        )),
                )
                .child(context_bindings)
                .into_any_element()
        } else {
            div()
                .id("snippet-editor-metadata")
                .w_full()
                .flex()
                .flex_col()
                .gap(theme.metrics.panel_padding)
                .child(
                    div()
                        .w_full()
                        .flex()
                        .flex_wrap()
                        .gap(theme.metrics.panel_padding)
                        .child(field_label(
                            crate::locale::text("分类", "Category"),
                            Input::new(&self.snippet_category)
                                .disabled(!writable || saving)
                                .w_full(),
                            theme,
                            false,
                        ))
                        .child(self.render_snippet_policy_controls(theme, writable, cx))
                        .child(field_label(
                            crate::locale::text("排序值", "Sort order"),
                            Input::new(&self.snippet_sort_order)
                                .disabled(!writable || saving)
                                .w_full(),
                            theme,
                            false,
                        )),
                )
                .child(self.render_snippet_context_bindings(theme, writable, false, cx))
                .into_any_element()
        }
    }

    /// Descriptions and tags are kept at the end of the editing form, in line with the order of fields in the main branch, ensuring that they remain fully visible.
    ///
    /// @author kongweiguang
    pub(super) fn render_snippet_editor_text_details(
        &self,
        theme: ThemeTokens,
        writable: bool,
    ) -> gpui_kit::AnyElement {
        let saving = self.snippet_saving;
        let compact_layout = self.compact_layout;
        let tags_label = if self.compact_layout {
            crate::locale::text("标签", "Tags")
        } else {
            crate::locale::text("标签（逗号分隔）", "Tags (comma separated)")
        };
        div()
            .id("snippet-editor-text-details")
            .w_full()
            .flex()
            .flex_col()
            .gap(theme.metrics.panel_padding)
            .child(field_label(
                crate::locale::text("说明", "Description"),
                Input::new(&self.snippet_description)
                    .disabled(!writable || saving)
                    .w_full()
                    .when(compact_layout, |input| compact_snippet_field(input, theme)),
                theme,
                compact_layout,
            ))
            .child(field_label(
                tags_label,
                Input::new(&self.snippet_tags)
                    .disabled(!writable || saving)
                    .w_full()
                    .when(compact_layout, |input| compact_snippet_field(input, theme)),
                theme,
                compact_layout,
            ))
            .into_any_element()
    }

    /// The low-frequency metadata area is used to display strategies. The specific options are listed clearly in the menu, preventing users from having to guess them randomly.
    ///
    /// @author kongweiguang
    fn render_snippet_policy_controls(
        &mut self,
        theme: ThemeTokens,
        writable: bool,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let risk = self.snippet_risk;
        let action = self.snippet_default_action;
        let risk_label = risk_label(risk);
        let action_label = default_action_label(action);
        let disabled = !writable || self.snippet_saving;
        let risk_view = cx.entity().clone();
        let action_view = cx.entity().clone();
        div()
            .id("snippet-policy-controls")
            .w_full()
            .flex()
            .flex_wrap()
            .items_center()
            .gap(theme.metrics.gap)
            .text_color(theme.foreground)
            .child(
                Button::new("snippet-risk-cycle")
                    .compact()
                    .ghost()
                    .dropdown_caret(true)
                    .label(crate::locale::text(
                        format!("风险 · {risk_label}"),
                        format!("Risk · {risk_label}"),
                    ))
                    .disabled(disabled)
                    .dropdown_menu(move |mut menu, _, _| {
                        for (candidate, label) in [
                            (SnippetRisk::Inspect, crate::locale::text("只读", "Inspect")),
                            (SnippetRisk::Change, crate::locale::text("变更", "Change")),
                            (
                                SnippetRisk::Destructive,
                                crate::locale::text("破坏性", "Destructive"),
                            ),
                            (SnippetRisk::Unknown, crate::locale::text("未知", "Unknown")),
                        ] {
                            let target = risk_view.clone();
                            menu = menu.item(
                                PopupMenuItem::new(label)
                                    .checked(candidate == risk)
                                    .on_click(move |_, window, app| {
                                        target.update(app, |view, cx| {
                                            view.set_snippet_risk(candidate, cx);
                                            view.sync_snippet_editor_selects(window, cx);
                                        });
                                    }),
                            );
                        }
                        menu
                    }),
            )
            .child(
                Button::new("snippet-default-action-cycle")
                    .compact()
                    .ghost()
                    .dropdown_caret(true)
                    .label(crate::locale::text(
                        format!("默认动作 · {action_label}"),
                        format!("Default action · {action_label}"),
                    ))
                    .disabled(disabled)
                    .dropdown_menu(move |mut menu, _, _| {
                        for (candidate, label) in [
                            (
                                SnippetDefaultAction::Insert,
                                crate::locale::text("填入草稿", "Insert into draft"),
                            ),
                            (
                                SnippetDefaultAction::Run,
                                crate::locale::text("运行", "Run"),
                            ),
                        ] {
                            let target = action_view.clone();
                            menu = menu.item(
                                PopupMenuItem::new(label)
                                    .checked(candidate == action)
                                    .on_click(move |_, window, app| {
                                        target.update(app, |view, cx| {
                                            view.set_snippet_default_action(candidate, cx);
                                            view.sync_snippet_editor_selects(window, cx);
                                        });
                                    }),
                            );
                        }
                        menu
                    }),
            )
    }

    /// The binding of targets and types is retained as independent inputs. The Global does not read or guess the targets from the current workspace.
    ///
    /// @author kongweiguang
    fn render_snippet_context_bindings(
        &mut self,
        theme: ThemeTokens,
        writable: bool,
        compact_layout: bool,
        cx: &mut Context<Self>,
    ) -> gpui_kit::AnyElement {
        if compact_layout {
            let kind = self
                .snippet_context_bindings
                .first()
                .map_or(SnippetContextBindingKind::Global, |binding| {
                    binding.binding.kind
                });
            let target = self
                .snippet_context_bindings
                .first()
                .filter(|_| kind != SnippetContextBindingKind::Global)
                .map(|binding| {
                    compact_field_label(
                        crate::locale::text("绑定目标 ID", "Binding target ID"),
                        compact_snippet_field(
                            Input::new(&binding.target_id)
                                .disabled(!writable || self.snippet_saving)
                                .w_full(),
                            theme,
                        ),
                        theme,
                    )
                    .into_any_element()
                });
            return div()
                .id("snippet-context-bindings")
                .w_full()
                .flex()
                .flex_wrap()
                .gap(theme.metrics.panel_padding)
                .child(compact_field_label(
                    crate::locale::text("上下文绑定", "Context binding"),
                    compact_snippet_field(
                        Select::new(&self.snippet_context_select)
                            .id("snippet-context-binding-kind")
                            .w_full()
                            .placeholder(binding_kind_label(kind))
                            .accessibility_label(crate::locale::text(
                                "上下文绑定",
                                "Context binding",
                            ))
                            .disabled(!writable || self.snippet_saving),
                        theme,
                    ),
                    theme,
                ))
                .when_some(target, |row, target| row.child(target))
                .into_any_element();
        }

        let bindings = self
            .snippet_context_bindings
            .iter()
            .enumerate()
            .map(|(index, binding)| {
                let kind = binding.binding.kind;
                let target_required = kind != SnippetContextBindingKind::Global;
                div()
                    .id(format!("snippet-context-binding-{index}"))
                    .w_full()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap(theme.metrics.gap)
                    .child(
                        Button::new(format!("snippet-context-binding-kind-{index}"))
                            .compact()
                            .label(binding_kind_label(kind))
                            .disabled(!writable || self.snippet_saving)
                            .on_click(cx.listener(move |view, _: &ClickEvent, window, cx| {
                                view.cycle_snippet_context_binding(index, window, cx);
                            })),
                    )
                    .when(target_required, |row| {
                        row.child(
                            Input::new(&binding.target_id)
                                .disabled(!writable || self.snippet_saving)
                                .w_full(),
                        )
                    })
                    .child(
                        Button::new(format!("snippet-context-binding-remove-{index}"))
                            .compact()
                            .ghost()
                            .label(crate::locale::text("移除", "Remove"))
                            .disabled(!writable || self.snippet_saving)
                            .on_click(cx.listener(move |view, _: &ClickEvent, window, cx| {
                                view.remove_snippet_context_binding(index, window, cx);
                            })),
                    )
            })
            .collect::<Vec<_>>();
        let can_add = writable && !self.snippet_saving;

        div()
            .id("snippet-context-bindings")
            .w_full()
            .flex()
            .flex_col()
            .gap(theme.metrics.gap)
            .child(
                div()
                    .w_full()
                    .flex()
                    .items_center()
                    .gap(theme.metrics.gap)
                    .child(
                        div()
                            .flex_1()
                            .text_size(theme.text_sm)
                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                            .text_color(theme.foreground)
                            .child(crate::locale::text("上下文绑定", "Context bindings")),
                    )
                    .child(
                        Button::new("snippet-context-binding-add")
                            .compact()
                            .label(crate::locale::text("添加绑定", "Add binding"))
                            .disabled(!can_add)
                            .on_click(cx.listener(|view, _: &ClickEvent, window, cx| {
                                view.add_snippet_context_binding(window, cx);
                            })),
                    ),
            )
            .children(bindings)
            .when(
                bindings_is_empty(&self.snippet_context_bindings),
                |section| {
                    section.child(
                        div()
                            .text_size(theme.text_xs)
                            .text_color(theme.muted)
                            .child(crate::locale::text(
                                "未添加绑定时沿用目录默认范围。",
                                "Without bindings, the catalog default scope applies.",
                            )),
                    )
                },
            )
            .into_any_element()
    }
}

/// Provide permanent names for low-frequency options in the right rail, so users don't have to
/// guess placeholders. Use distinct semantic colors for field names, and maintain the same contrast
/// between the root popover in the right rail and the embedded form.
///
/// @author kongweiguang
fn field_label(
    label: gpui_kit::SharedString,
    input: impl IntoElement,
    theme: ThemeTokens,
    compact_layout: bool,
) -> impl IntoElement {
    super::super::ui_helpers::command_labeled_control(label, input, theme, compact_layout)
        .flex_1()
        .min_w(super::super::ui_helpers::SNIPPET_ADVANCED_FIELD_MIN_WIDTH)
}

/// The Compact format requires two columns of metadata. The narrowest field width is used to accommodate labels, while the maximum width allows for a separate “Global” control to occupy half a line.
///
/// @author kongweiguang
fn compact_field_label(
    label: gpui_kit::SharedString,
    input: impl IntoElement,
    theme: ThemeTokens,
) -> impl IntoElement {
    super::super::ui_helpers::command_labeled_control(label, input, theme, true)
        .flex_1()
        .min_w(super::super::ui_helpers::SNIPPET_ADVANCED_WIDE_MIN_WIDTH)
        .max_w(super::super::ui_helpers::SNIPPET_ADVANCED_WIDE_MAX_WIDTH)
}

/// The source tags only correspond to specific categories. Unknown values will not be represented as general ranges.
///
/// @author kongweiguang
fn binding_kind_label(kind: SnippetContextBindingKind) -> gpui_kit::SharedString {
    match kind {
        SnippetContextBindingKind::Global => crate::locale::text("全局", "Global"),
        SnippetContextBindingKind::Workspace => crate::locale::text("工作区", "Workspace"),
        SnippetContextBindingKind::Host => crate::locale::text("主机", "Host"),
        SnippetContextBindingKind::HostGroup => crate::locale::text("主机组", "Host group"),
    }
}

/// The range text directly corresponds to the allowed target species, without changing any underlying constraints.
///
/// @author kongweiguang
fn scope_label(scope: SnippetScope) -> gpui_kit::SharedString {
    match scope {
        SnippetScope::Any => crate::locale::text("通用", "Any"),
        SnippetScope::Local => crate::locale::text("本地", "Local"),
        SnippetScope::Ssh => crate::locale::text("SSH", "SSH"),
    }
}

/// The risk levels correspond one-to-one with the respective domain values, including explicitly unknown states.
///
/// @author kongweiguang
fn risk_label(risk: SnippetRisk) -> gpui_kit::SharedString {
    match risk {
        SnippetRisk::Inspect => crate::locale::text("只读", "Inspect"),
        SnippetRisk::Change => crate::locale::text("变更", "Change"),
        SnippetRisk::Destructive => crate::locale::text("破坏性", "Destructive"),
        SnippetRisk::Unknown => crate::locale::text("未知", "Unknown"),
    }
}

/// By default, only the declaration values are displayed, and no insertion or execution actions are performed.
///
/// @author kongweiguang
fn default_action_label(action: SnippetDefaultAction) -> gpui_kit::SharedString {
    match action {
        SnippetDefaultAction::Insert => crate::locale::text("填入草稿", "Insert"),
        SnippetDefaultAction::Run => crate::locale::text("运行", "Run"),
    }
}

/// The empty binding description appears only when there are no items available for binding. This prevents missing any existing target bindings.
///
/// @author kongweiguang
fn bindings_is_empty(bindings: &[super::super::SnippetContextBindingInput]) -> bool {
    bindings.is_empty()
}
