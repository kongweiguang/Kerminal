//! In the right rail, the Fill section only writes data to the Paste section. The Run section is responsible for submitting the data. Both the target and the UI binding are determined by the UI bindings captured at the time of clicking.
//!
//! @author kongweiguang

use std::{collections::BTreeMap, future::Future, sync::Arc, time::Duration};

use gpui_kit::{
    AppContext as _, ClickEvent, Context, Entity, IntoElement, Render, Subscription, Window,
    component::{
        ActiveTheme as _, Disableable as _, WindowExt as _,
        button::{Button, ButtonVariants},
        input::{Input, InputEvent, InputState},
    },
    div,
    prelude::*,
};
use kerminal_application::{
    ApplicationTaskExecutor, PublicErrorCode,
    commands::{
        SnippetRenderResult, SnippetRunHistory, direct_snippet_catalog_command,
        direct_snippet_command,
    },
    sessions::UiSessionBinding,
};
use kerminal_domain::commands::{
    SnippetCatalogItem, SnippetCatalogOrigin, SnippetDefaultAction, SnippetDefinition,
    SnippetPreferenceKey, SnippetRisk, SnippetUsageAction, SnippetUsageRecordRequest,
    SnippetVariable, SnippetVariableKind, SnippetVariableRenderStrategy,
};
use regex::Regex;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;
use zeroize::Zeroize;

use super::{CommandsView, SnippetTerminalFillCompleted, command_message};
use crate::theme::ThemeTokens;

/// The cancel button will be displayed only when the terminal fills/operates beyond the threshold without returning, to avoid disrupting the list layout due to routine instantaneous operations.
const TERMINAL_FILL_CANCEL_BAR_DELAY: Duration = Duration::from_millis(350);

/// It indicates whether the data being transmitted to the terminal is intended for storage or execution. This helps ensure that the loading feedback is displayed immediately, without any delay.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum TerminalFillAction {
    Fill,
    Run,
}

/// The original terminal identity is retained during the cancel operation. Only after a clear
/// verification can it be written back again. The in-transit cancel handle binds to the exact
/// request generation, preventing the cancellation of subsequent requests due to delayed callbacks
/// from affecting the execution locks of the next generation of requests.
#[derive(Default)]
pub(super) struct TerminalFillState {
    pub(super) generation: Option<u64>,
    pub(super) action: Option<TerminalFillAction>,
    pub(super) show_cancel_bar: bool,
    pub(super) cancellation: Option<CancellationToken>,
    pub(super) unknown_target: Option<UiSessionBinding>,
}

/// During the confirmation process, the text, risk level, and complete target generation will be frozen. The sensitive commands will be cleared after expansion.
pub(super) struct PendingSnippetRun {
    command: String,
    sensitive: bool,
    key: Option<SnippetPreferenceKey>,
    title: String,
    target_label: String,
    requires_strong_confirmation: bool,
    binding: UiSessionBinding,
    snippet_generation: u64,
    session_view_generation: u64,
    snippet_editor_generation: u64,
}

impl PendingSnippetRun {
    /// It is necessary to ensure that the pane binding, segment identity, and UI generation remain consistent when the application is open, to prevent old preview data from being written to the new target.
    fn matches_current(&self, view: &CommandsView) -> bool {
        view.ui_session_binding.as_ref() == Some(&self.binding)
            && view.session_id.as_ref() == Some(&self.binding.session_id)
            && view.snippet_generation == self.snippet_generation
            && view.session_view_generation == self.session_view_generation
            && view.snippet_editor_generation == self.snippet_editor_generation
            && selected_preference_key(view) == self.key
    }
}

impl Drop for PendingSnippetRun {
    /// Confirm the cancelation, invalidate the target, or remove the frozen copy of the command as soon as possible after submission.
    fn drop(&mut self) {
        self.command.zeroize();
    }
}

/// To perform volume rewrites, a Tokio reactor is required. Therefore, even the creation of futures is handled by the shared application’s executor. If the rewrite fails, any confirmed terminal actions cannot be revoked.
///
/// @author kongweiguang
pub(super) async fn record_snippet_usage_best_effort<Build, Usage>(
    executor: ApplicationTaskExecutor,
    build: Build,
) where
    Build: FnOnce() -> Usage + Send + 'static,
    Usage: Future<Output = kerminal_application::AppResult<()>> + Send + 'static,
{
    let _ = executor.run(move |_| build()).await;
}

/// The “Run” button indicates that the system is in a partial input phase. Only when the target name matches exactly will a destructive submission be initiated.
struct SnippetRunConfirmationView {
    parent: Entity<CommandsView>,
    title: String,
    target_label: String,
    command_preview: String,
    requires_strong_confirmation: bool,
    target_confirmation: Entity<InputState>,
    confirmation_matches: bool,
    _target_subscription: Subscription,
}

impl SnippetRunConfirmationView {
    /// The dialog box independently handles confirmation inputs, preventing the need to reuse variables from the main process or writing confirmation texts into a draft section.
    fn new(
        parent: Entity<CommandsView>,
        title: String,
        target_label: String,
        command_preview: String,
        requires_strong_confirmation: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let target_confirmation = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(crate::locale::text("输入目标名称", "Enter the target name"))
        });
        let target_subscription = cx.subscribe_in(
            &target_confirmation,
            window,
            |view, _, event: &InputEvent, _, cx| {
                if matches!(event, InputEvent::Change) {
                    view.confirmation_matches =
                        view.target_confirmation.read(cx).value() == view.target_label;
                    cx.notify();
                }
            },
        );
        Self {
            parent,
            title,
            target_label,
            command_preview,
            requires_strong_confirmation,
            target_confirmation,
            confirmation_matches: !requires_strong_confirmation,
            _target_subscription: target_subscription,
        }
    }
}

impl Render for SnippetRunConfirmationView {
    /// Display fixed targets and running snapshots; the confirmation option is only available when the input target name matches exactly.
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = ThemeTokens::current(window, cx);
        let title = self.title.clone();
        let target = self.target_label.clone();
        let confirm_disabled = !self.confirmation_matches;
        let mono_font = cx.theme().mono_font_family.clone();
        let command_lines = self
            .command_preview
            .split('\n')
            .map(|line| {
                div()
                    .w_full()
                    .whitespace_normal()
                    .child(line.strip_suffix('\r').unwrap_or(line).to_owned())
            })
            .collect::<Vec<_>>();
        let mut body = div()
            .id("snippet-run-confirmation-content")
            .w_full()
            .flex()
            .flex_col()
            .gap(theme.metrics.gap)
            .text_color(theme.foreground)
            .child(div().text_size(theme.text_sm).child(crate::locale::text(
                format!("片段：{title} · 目标：{target}"),
                format!("Snippet: {title} · Target: {target}"),
            )))
            .child(
                super::ui_helpers::command_code_box(
                    "snippet-run-confirmation-preview",
                    theme,
                    mono_font,
                    super::ui_helpers::SNIPPET_RUN_PREVIEW_MAX_HEIGHT,
                )
                .border_l_2()
                .border_color(theme.warning)
                .children(command_lines),
            );
        if self.requires_strong_confirmation {
            body = body.child(
                div()
                    .w_full()
                    .flex()
                    .flex_col()
                    .gap(theme.metrics.gap / 2.)
                    .child(super::ui_helpers::command_field_label(
                        theme,
                        crate::locale::text(
                            format!("输入目标名称“{target}”以确认"),
                            format!("Enter the target name “{target}” to confirm"),
                        ),
                    ))
                    .child(Input::new(&self.target_confirmation).w_full()),
            );
        }
        body.child(
            div()
                .text_size(theme.text_xs)
                .text_color(theme.muted)
                .child(crate::locale::text(
                    "命令将提交到显示的终端，请核对目标和参数。",
                    "This command will be submitted to the shown terminal. Check the target and arguments.",
                )),
        )
        .child(
            crate::ui_surface::dialog_actions(theme)
                .w_full()
                .child(
                    Button::new("snippet-run-cancel")
                        .compact()
                        .label(crate::locale::text("取消", "Cancel"))
                        .on_click(cx.listener(|view, _: &ClickEvent, window, cx| {
                            let parent = view.parent.clone();
                            parent.update(cx, |view, cx| {
                                view.cancel_snippet_run_confirmation(cx);
                            });
                            window.close_dialog(cx);
                        })),
                )
                .child(
                    Button::new("snippet-run-confirm")
                        .compact()
                        .when(self.requires_strong_confirmation, Button::danger)
                        .when(!self.requires_strong_confirmation, Button::primary)
                        .label(crate::locale::text("确认提交", "Confirm run"))
                        .disabled(confirm_disabled)
                        .on_click(cx.listener(|view, _: &ClickEvent, window, cx| {
                            let entered_target = view
                                .target_confirmation
                                .read(cx)
                                .value()
                                .to_string();
                            let parent = view.parent.clone();
                            let confirmed = parent.update(cx, |parent, cx| {
                                parent.confirm_snippet_run(&entered_target, cx)
                            });
                            if confirmed {
                                window.close_dialog(cx);
                            }
                        })),
                ),
        )
    }
}

impl TerminalFillState {
    /// Both active operations and unknown results must be prevented from being replayed. Manual inspections are only used to clear those situations where the target state is unknown.
    ///
    /// @author kongweiguang
    pub(super) fn blocks_new_send(&self) -> bool {
        self.cancellation.is_some() || self.unknown_target.is_some()
    }

    /// Bind the current request generation with the action type and issue a cancel token; subsequent acknowledgment receipts must be from the same generation to release the lock.
    ///
    /// @author kongweiguang
    pub(super) fn begin(
        &mut self,
        generation: u64,
        action: TerminalFillAction,
    ) -> CancellationToken {
        let cancellation = CancellationToken::new();
        self.generation = Some(generation);
        self.action = Some(action);
        self.show_cancel_bar = false;
        self.cancellation = Some(cancellation.clone());
        cancellation
    }

    /// Only the currently active generation allows clearing of in-transit handles, to avoid misunderstandings regarding late callbacks for old requests and the mutual exclusion locks for new requests.
    ///
    /// @author kongweiguang
    pub(super) fn finish(&mut self, generation: u64) -> bool {
        if self.generation != Some(generation) {
            return false;
        }
        self.generation = None;
        self.action = None;
        self.show_cancel_bar = false;
        self.cancellation = None;
        true
    }

    /// Only when the duration exceeds the threshold and it remains within the same active generation, will the cancel button above the list be displayed to eliminate the instantaneous jitter caused by quick operations.
    ///
    /// @author kongweiguang
    pub(super) fn mark_slow(&mut self, generation: u64) -> bool {
        if self.generation != Some(generation) || self.cancellation.is_none() {
            return false;
        }
        if self.show_cancel_bar {
            return false;
        }
        self.show_cancel_bar = true;
        true
    }

    /// Used to display a loading state when the button is clicked, rather than creating a new row above the list.
    ///
    /// @author kongweiguang
    pub(super) fn is_in_flight_action(&self, action: TerminalFillAction) -> bool {
        self.cancellation.is_some() && self.action == Some(action)
    }

    /// The feedback bar is only displayed when the unknown receipts require manual verification, the request has been canceled and needs to wait for completion, or the operation takes a long time.
    ///
    /// @author kongweiguang
    pub(super) fn should_show_feedback_bar(&self) -> bool {
        self.unknown_target.is_some()
            || self.show_cancel_bar
            || self
                .cancellation
                .as_ref()
                .is_some_and(CancellationToken::is_cancelled)
    }
}

/// Perform required field checks, type validation, enumeration verification, and optional security
/// regex checks on individual runtime variables. The results should be consistent with those
/// defined in the application rules. If the check passes, `None` will be returned; if not,
/// `Some(message)` will be returned, along with a human-readable explanation of the issue.
///
/// @author kongweiguang
pub(super) fn validate_snippet_variable_value(
    variable: &SnippetVariable,
    value: &str,
) -> Option<String> {
    if variable.required && value.trim().is_empty() {
        return Some(command_message("必填项不能为空", "This field is required"));
    }
    if value.is_empty() {
        return None;
    }
    if value.chars().count() > 4_000 || value.chars().any(char::is_control) {
        return Some(command_message(
            "不能包含控制字符或超过 4,000 字符",
            "Cannot contain control characters or exceed 4,000 characters",
        ));
    }
    let kind_error = match variable.kind {
        SnippetVariableKind::Text | SnippetVariableKind::Path | SnippetVariableKind::Secret => None,
        SnippetVariableKind::Port => {
            (!value.parse::<u16>().is_ok_and(|port| port > 0)).then(|| {
                command_message(
                    "请输入 1–65535 的端口号",
                    "Enter a port between 1 and 65535",
                )
            })
        }
        SnippetVariableKind::Integer => value
            .parse::<i64>()
            .is_err()
            .then(|| command_message("请输入有效整数", "Enter a valid integer")),
        SnippetVariableKind::Host => (!value
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '.' | '-' | ':')))
        .then(|| command_message("主机名格式无效", "Invalid host name format")),
        SnippetVariableKind::Url => {
            let valid = value.split_once("://").is_some_and(|(scheme, rest)| {
                !scheme.is_empty()
                    && scheme
                        .chars()
                        .next()
                        .is_some_and(|ch| ch.is_ascii_alphabetic())
                    && scheme
                        .chars()
                        .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '+' | '.' | '-'))
                    && !rest.is_empty()
                    && !rest.chars().any(char::is_whitespace)
            });
            (!valid).then(|| {
                command_message(
                    "请输入完整网址（含协议，如 https://）",
                    "Enter a full URL with scheme (e.g. https://)",
                )
            })
        }
        SnippetVariableKind::Service | SnippetVariableKind::Container => (!value
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '_' | '.' | '-')))
        .then(|| {
            command_message(
                "仅支持字母、数字、_、.、-",
                "Only letters, digits, _, ., and - are allowed",
            )
        }),
        SnippetVariableKind::Enum => (!variable.suggestions.is_empty()
            && !variable.suggestions.iter().any(|item| item == value))
        .then(|| {
            command_message(
                "请从预设选项中选择或输入匹配值",
                "Value must match one of the allowed choices",
            )
        }),
        SnippetVariableKind::Raw => (!value.chars().all(|ch| {
            ch.is_ascii_alphanumeric()
                || matches!(ch, '_' | '.' | '/' | ':' | '@' | '+' | ',' | '=' | '-')
        }))
        .then(|| {
            command_message(
                "包含不允许的特殊字符",
                "Contains disallowed special characters",
            )
        }),
    };
    if kind_error.is_some() {
        return kind_error;
    }
    if let Some(pattern) = variable
        .validation
        .as_deref()
        .map(str::trim)
        .filter(|p| !p.is_empty())
    {
        match Regex::new(&format!("^(?:{pattern})$")) {
            Ok(expression) => {
                if !expression.is_match(value) {
                    return Some(command_message(
                        "输入不符合校验规则",
                        "Value does not match validation pattern",
                    ));
                }
            }
            Err(_) => {
                return Some(command_message(
                    "变量校验正则无效",
                    "Variable validation regex is invalid",
                ));
            }
        }
    }
    if variable.render_strategy == SnippetVariableRenderStrategy::ValidatedRaw
        && !value.chars().all(|ch| {
            ch.is_ascii_alphanumeric()
                || matches!(ch, '_' | '.' | '/' | ':' | '@' | '+' | ',' | '=' | '-')
        })
    {
        return Some(command_message(
            "原样插值不能包含特殊 shell 字符",
            "Validated raw insertion cannot contain shell metacharacters",
        ));
    }
    None
}

/// Creating real-time expand commands for inline security preview:
/// - When the sensitive variable is not empty, it will be masked with `••••••`, and no plaintext information will be displayed;
/// - The unfilled placeholders are retained as `{{name}}`, allowing users to immediately identify which variables need to be filled in.
///
/// @author kongweiguang
pub(super) fn render_snippet_preview_command(
    definition: &SnippetDefinition,
    values: &BTreeMap<String, String>,
) -> String {
    let mut command = String::with_capacity(definition.command.len());
    let mut remaining = definition.command.as_str();

    while let Some(open) = remaining.find("{{") {
        command.push_str(&remaining[..open]);
        let after_open = &remaining[open + 2..];
        let Some(close) = after_open.find("}}") else {
            command.push_str(&remaining[open..]);
            remaining = "";
            break;
        };

        let placeholder_end = open + 2 + close + 2;
        let placeholder = &remaining[open..placeholder_end];
        let name = after_open[..close].trim();
        let variable = definition
            .variables
            .iter()
            .find(|variable| variable.name == name);
        let replacement = variable.and_then(|variable| {
            let sensitive = variable.sensitive || variable.kind == SnippetVariableKind::Secret;
            let raw = values
                .get(&variable.name)
                .map(String::as_str)
                .filter(|value| !value.is_empty())
                .or_else(|| {
                    (!sensitive)
                        .then_some(variable.default_value.as_deref())
                        .flatten()
                        .filter(|value| !value.is_empty())
                });
            raw.map(|value| {
                if sensitive {
                    "••••••"
                } else {
                    value
                }
            })
        });

        if let Some(replacement) = replacement {
            command.push_str(replacement);
        } else {
            command.push_str(placeholder);
        }
        remaining = &remaining[placeholder_end..];
    }
    command.push_str(remaining);
    command
}

/// Collects the latest definitions of all runtime variables associated with the current segment. This includes field names, regular expressions, and enumeration values that are not saved during editing. These information are used for verification and preview purposes.
///
/// @author kongweiguang
fn collect_runtime_variable_definitions(
    view: &CommandsView,
    cx: &mut Context<CommandsView>,
) -> Vec<(u64, SnippetVariable, String)> {
    view.snippet_variables
        .iter()
        .map(|field| {
            let mut variable = field.variable.clone();
            let edited_name = field.name.read(cx).value().trim().to_owned();
            if !edited_name.is_empty() {
                variable.name = edited_name;
            }
            let edited_default = field.default_value.read(cx).value().to_string();
            variable.default_value =
                (!edited_default.is_empty() && !variable.sensitive).then_some(edited_default);
            let edited_suggestions = field
                .suggestions
                .read(cx)
                .value()
                .split([',', '，', '\n'])
                .map(str::trim)
                .filter(|item| !item.is_empty())
                .map(str::to_owned)
                .collect::<Vec<_>>();
            if !variable.sensitive {
                variable.suggestions = edited_suggestions;
            }
            let edited_validation = field.validation.read(cx).value().trim().to_owned();
            variable.validation = (!edited_validation.is_empty()).then_some(edited_validation);
            let value = field.input.read(cx).value().to_string();
            (field.id, variable, value)
        })
        .collect()
}

/// Returns the verification errors indexed by variable IDs. `include_empty_required` determines whether to highlight empty required fields as well before submission.
///
/// @author kongweiguang
pub(super) fn validate_selected_snippet_variables(
    view: &CommandsView,
    include_empty_required: bool,
    cx: &mut Context<CommandsView>,
) -> Vec<(u64, String)> {
    let entries = collect_runtime_variable_definitions(view, cx);
    let mut errors = Vec::new();
    for (id, variable, mut value) in entries {
        let should_check = include_empty_required || !value.is_empty();
        if should_check && let Some(message) = validate_snippet_variable_value(&variable, &value) {
            errors.push((id, message));
        }
        value.zeroize();
    }
    errors
}

/// Generate real-time expansion commands with masked sensitive values for internal preview purposes. Nullify the temporary variable values before returning them.
///
/// @author kongweiguang
pub(super) fn render_selected_snippet_preview(
    view: &CommandsView,
    cx: &mut Context<CommandsView>,
) -> Option<(String, bool)> {
    let mut definition = view
        .selected_snippet
        .as_ref()
        .map(|snippet| snippet.definition.clone())
        .or_else(|| {
            view.snippet_is_new.then(|| SnippetDefinition {
                id: String::new(),
                title: String::new(),
                command: String::new(),
                description: None,
                tags: Vec::new(),
                sort_order: 0,
                scope: view.snippet_scope,
                category: None,
                risk: view.snippet_risk,
                default_action: view.snippet_default_action,
                variables: Vec::new(),
                context_bindings: Vec::new(),
                derived_from: None,
            })
        })?;
    let command = view.snippet_command.read(cx).text().to_string();
    definition.command.zeroize();
    definition.command = command;

    let entries = collect_runtime_variable_definitions(view, cx);
    let mut values = BTreeMap::new();
    definition.variables.clear();
    let mut sensitive = view.selected_snippet_sensitive;
    for (_, variable, value) in entries {
        sensitive |= variable.sensitive || variable.kind == SnippetVariableKind::Secret;
        values.insert(variable.name.clone(), value);
        definition.variables.push(variable);
    }
    let preview = render_snippet_preview_command(&definition, &values);
    definition.command.zeroize();
    values.values_mut().for_each(String::zeroize);
    Some((preview, sensitive))
}

/// Delayed focus only accepts successful tickets that still correspond to the current Fill request, right rail view, and edited popover generations, as well as those tied to the complete UI.
///
/// @author kongweiguang
pub(super) fn snippet_fill_completion_matches_current(
    event: &SnippetTerminalFillCompleted,
    binding: Option<&UiSessionBinding>,
    snippet_fill_generation: u64,
    session_view_generation: u64,
    snippet_editor_generation: Option<u64>,
) -> bool {
    event.snippet_fill_generation == snippet_fill_generation
        && event.session_view_generation == session_view_generation
        && binding == Some(&event.binding)
        && event.snippet_editor_generation == snippet_editor_generation
}

impl gpui_kit::EventEmitter<SnippetTerminalFillCompleted> for CommandsView {}

/// Generate a one-time render snapshot based on the current form entity. The selected definition
/// only provides identity and default metadata, without overwriting the unsaved content. The input
/// values are cleared when leaving this helper, and the sensitive flags inherit from both the
/// directory items and the current variable definitions.
///
/// @author kongweiguang
pub(super) fn render_selected_snippet_direct(
    view: &mut CommandsView,
    cx: &mut Context<CommandsView>,
) -> Option<SnippetRenderResult> {
    let mut definition = view
        .selected_snippet
        .as_ref()
        .map(|snippet| snippet.definition.clone())
        .or_else(|| {
            view.snippet_is_new.then(|| SnippetDefinition {
                id: String::new(),
                title: String::new(),
                command: String::new(),
                description: None,
                tags: Vec::new(),
                sort_order: 0,
                scope: view.snippet_scope,
                category: None,
                risk: view.snippet_risk,
                default_action: view.snippet_default_action,
                variables: Vec::new(),
                context_bindings: Vec::new(),
                derived_from: None,
            })
        })?;
    let command = view
        .snippet_command
        .update(cx, |input, _| input.text().to_string());
    definition.command.zeroize();
    definition.command = command;
    definition.variables = view
        .snippet_variables
        .iter()
        .map(|field| {
            let mut variable = field.variable.clone();
            variable.name = field
                .name
                .update(cx, |input, _| input.value().trim().to_string());
            let default_value = field
                .default_value
                .update(cx, |input, _| input.value().to_string());
            variable.default_value = (!default_value.is_empty()).then_some(default_value);
            variable
        })
        .collect();
    let mut values = view
        .snippet_variables
        .iter()
        .map(|field| {
            (
                field
                    .name
                    .update(cx, |input, _| input.value().trim().to_string()),
                field.input.update(cx, |input, _| input.value().to_string()),
            )
        })
        .collect::<std::collections::BTreeMap<_, _>>();
    let mut rendered = direct_snippet_command(&definition, &values);
    definition.command.zeroize();
    values.values_mut().for_each(String::zeroize);
    rendered.sensitive |= view.selected_snippet_sensitive
        || view.snippet_variables.iter().any(|field| {
            field.variable.sensitive || field.variable.kind == SnippetVariableKind::Secret
        });
    Some(rendered)
}

impl CommandsView {
    /// The unknown write result must be checked by the user on the original terminal before the gate is lifted, to prevent repeated transmission.
    ///
    /// @author kongweiguang
    pub(super) fn snippet_terminal_fill_blocked(&self) -> bool {
        self.snippet_terminal_fill.blocks_new_send()
    }

    /// The form is only frozen during the period when the writer is waiting. However, the recipient’s feedback can still be viewed and the segment content can still be modified.
    ///
    /// @author kongweiguang
    pub(super) fn snippet_terminal_fill_in_flight(&self) -> bool {
        self.snippet_terminal_fill.cancellation.is_some()
    }

    /// It is used to display a loading state directly on the original trigger button, thereby avoiding any sudden disruptions or rearrangements in the list when the search bar is used.
    ///
    /// @author kongweiguang
    pub(super) fn snippet_terminal_fill_action_in_flight(
        &self,
        action: TerminalFillAction,
    ) -> bool {
        self.snippet_terminal_fill.is_in_flight_action(action)
    }

    /// The top feedback bar is only displayed when the unknown receipts require manual verification, cancellation is in progress, or the processing time exceeds the threshold.
    ///
    /// @author kongweiguang
    pub(super) fn snippet_terminal_fill_feedback_visible(&self) -> bool {
        self.snippet_terminal_fill.should_show_feedback_bar()
    }

    /// Start the delay timer: The cancel button will only be displayed when requests of the same generation take longer than the threshold and still not completed.
    ///
    /// @author kongweiguang
    fn schedule_terminal_fill_slow_feedback(&self, generation: u64, cx: &mut Context<Self>) {
        cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(TERMINAL_FILL_CANCEL_BAR_DELAY)
                .await;
            let _ = this.update(cx, |view, cx| {
                if view.snippet_terminal_fill.mark_slow(generation) {
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// Before submitting the fill/run/preview results, all variables must pass validation checks
    /// for required fields, valid types, supported enumerations, and regular expressions. If any
    /// validation fails, a red box will be displayed near the relevant field, along with an error
    /// message, preventing the submission from proceeding. Null strings or invalid parameters will
    /// not be allowed to be passed to the terminal.
    ///
    /// @author kongweiguang
    pub(super) fn ensure_snippet_variables_valid(&mut self, cx: &mut Context<Self>) -> bool {
        let errors = validate_selected_snippet_variables(self, true, cx);
        if errors.is_empty() {
            return true;
        }
        self.snippet_validation_attempted = true;
        cx.notify();
        false
    }

    /// Cancel this request before the writer starts. After the writer starts, continue to wait for confirmation of the receipt; there is no need to cancel the signal to indicate that the message was not sent.
    ///
    /// @author kongweiguang
    pub(super) fn cancel_terminal_fill(&mut self) {
        if let Some(cancellation) = self.snippet_terminal_fill.cancellation.as_ref() {
            cancellation.cancel();
        }
    }

    /// Generation-based support allows for one-click input of variables from the list row (in
    /// compact mode) or command drafts (in wide workspace), eliminating the need to expand the list
    /// and then click on buttons. The binding, generation, single-row checking, and unknown reply
    /// gate mechanisms are still strictly utilized, without any attempts to bypass any security
    /// constraints.
    ///
    /// @author kongweiguang
    pub(super) fn quick_fill_catalog_item(
        &mut self,
        item: SnippetCatalogItem,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !item.variables.is_empty() {
            return;
        }
        if !self.compact_layout {
            if self.snippet_saving
                || self.confirm_snippet_delete
                || self.pending_snippet_transition.is_some()
            {
                return;
            }
            let mut rendered = direct_snippet_catalog_command(&item, &BTreeMap::new());
            if rendered.command.trim().is_empty() {
                if rendered.sensitive {
                    rendered.command.zeroize();
                }
                return;
            }
            self.clear_suggestions();
            self.command_input.update(cx, |input, cx| {
                input.set_value(rendered.command, window, cx)
            });
            self.record_command = !rendered.sensitive;
            self.select_section(super::CommandsSection::History, cx);
            cx.notify();
            return;
        }

        if self.snippet_terminal_fill_blocked()
            || self.snippet_saving
            || self.confirm_snippet_delete
            || self.pending_snippet_transition.is_some()
        {
            self.status = Some(command_message(
                "请先完成或核对当前片段操作",
                "Finish or review the current snippet action first",
            ));
            cx.notify();
            return;
        }
        let (Some(binding), Some(service)) = (
            self.ui_session_binding.clone(),
            self.snippet_execution.clone(),
        ) else {
            self.status = Some(command_message(
                "请先选择终端分屏再填入命令",
                "Select a terminal pane before filling a command",
            ));
            cx.notify();
            return;
        };
        if self.session_id.as_ref() != Some(&binding.session_id) {
            self.status = Some(command_message(
                "终端绑定已变化，请重新选择目标",
                "The terminal binding changed; select the target again",
            ));
            cx.notify();
            return;
        }
        let mut rendered = direct_snippet_catalog_command(&item, &BTreeMap::new());
        let trimmed = rendered.command.trim();
        if trimmed.is_empty() || trimmed.contains(['\r', '\n']) {
            if rendered.sensitive {
                rendered.command.zeroize();
            }
            return;
        }
        let key = SnippetPreferenceKey {
            origin: item.origin,
            snippet_id: item.id,
        };
        self.snippet_fill_generation = self.snippet_fill_generation.wrapping_add(1).max(1);
        let request_generation = self.snippet_fill_generation;
        let session_view_generation = self.session_view_generation;
        let expected_focus = window.focused(cx);
        let cancellation = self
            .snippet_terminal_fill
            .begin(request_generation, TerminalFillAction::Fill);
        self.schedule_terminal_fill_slow_feedback(request_generation, cx);
        let executor = self.executor.clone();
        let usage_commands = self.commands.clone();
        let fill_binding = binding.clone();
        cx.spawn_in(window, async move |this, cx| {
            let result = executor
                .run_cancellable(cancellation, move |operation_cancellation| async move {
                    service
                        .fill_direct(rendered, fill_binding, operation_cancellation)
                        .await
                        .map(|_| ())
                })
                .await;
            let record_usage = result.is_ok();
            let _ = cx.update(|_, app| {
                let _ = this.update(app, |view, cx| {
                    view.snippet_terminal_fill.finish(request_generation);
                    let context_matches = view.snippet_fill_generation == request_generation
                        && view.session_view_generation == session_view_generation
                        && view.ui_session_binding.as_ref() == Some(&binding);
                    match result {
                        Ok(()) if context_matches => {
                            cx.emit(SnippetTerminalFillCompleted {
                                binding: binding.clone(),
                                snippet_fill_generation: request_generation,
                                session_view_generation,
                                expected_focus,
                                snippet_editor_generation: None,
                            });
                        }
                        Ok(()) => {}
                        Err(error) if error.public_code() == PublicErrorCode::OutcomeUnknown => {
                            view.snippet_terminal_fill.unknown_target = Some(binding.clone());
                            view.status = Some(command_message(
                                "填入结果未知，请检查原终端",
                                "Fill result is unknown; check the original terminal",
                            ));
                        }
                        Err(error) if error.public_code() == PublicErrorCode::Cancelled => {}
                        Err(error) if context_matches => {
                            view.status = Some(error.public_message().to_owned());
                        }
                        Err(_) => {}
                    }
                    cx.notify();
                });
            });
            if record_usage {
                let request = SnippetUsageRecordRequest {
                    receipt_id: Uuid::new_v4().to_string(),
                    key,
                    action: SnippetUsageAction::Insert,
                };
                record_snippet_usage_best_effort(executor, move || async move {
                    usage_commands
                        .record_snippet_usage(request)
                        .await
                        .map(|_| ())
                })
                .await;
            }
        })
        .detach();
        cx.notify();
    }

    /// When entering values for runtime variables, pressing Enter will trigger the default action for submitting the data. This reduces the number of steps required to switch from keyboard input to mouse interaction.
    ///
    /// @author kongweiguang
    pub(super) fn submit_selected_snippet_default_action(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.snippet_editor_open {
            return;
        }
        match self.snippet_default_action {
            SnippetDefaultAction::Insert => self.fill_snippet(window, cx),
            SnippetDefaultAction::Run => {
                if self.compact_layout {
                    self.request_snippet_run_terminal(window, cx);
                } else {
                    self.send_snippet_terminal(window, cx);
                }
            }
        }
    }

    /// The "right rail" section follows the same principles as the "main" section, which involves
    /// pasting the current preview in a single line. No integration with the shell is required, and
    /// the original binding is still reviewed by the writer component. After successful completion,
    /// only the ticket with the focus at the time of clicking will be sent. The Root component will
    /// then decide whether to restore the focus to the terminal. In normal cases, no status bar is
    /// displayed after successful completion.
    ///
    /// @author kongweiguang
    pub(super) fn fill_snippet_terminal(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.snippet_terminal_fill_blocked()
            || self.snippet_saving
            || self.confirm_snippet_delete
            || self.pending_snippet_transition.is_some()
        {
            self.status = Some(command_message(
                "请先完成或核对当前片段操作",
                "Finish or review the current snippet action first",
            ));
            cx.notify();
            return;
        }
        let (Some(binding), Some(service), Some(selected)) = (
            self.ui_session_binding.clone(),
            self.snippet_execution.clone(),
            self.selected_snippet.clone(),
        ) else {
            self.status = Some(command_message(
                "请先选择已保存的片段并绑定终端",
                "Select a saved snippet and bind a terminal first",
            ));
            cx.notify();
            return;
        };
        if self.session_id.as_ref() != Some(&binding.session_id) {
            self.status = Some(command_message(
                "终端绑定已变化，请重新选择目标",
                "The terminal binding changed; select the target again",
            ));
            cx.notify();
            return;
        }
        if !self.ensure_snippet_variables_valid(cx) {
            return;
        }
        let key = preference_key(&selected.definition.id, selected.revision.is_some());
        let Some(rendered) = render_selected_snippet_direct(self, cx) else {
            return;
        };
        self.snippet_fill_generation = self.snippet_fill_generation.wrapping_add(1).max(1);
        let request_generation = self.snippet_fill_generation;
        let session_view_generation = self.session_view_generation;
        let snippet_generation = self.snippet_generation;
        let editor_generation = self.snippet_editor_generation;
        let expected_focus = window.focused(cx);
        let snippet_editor_generation = self.snippet_editor_open.then_some(editor_generation);
        let cancellation = self
            .snippet_terminal_fill
            .begin(request_generation, TerminalFillAction::Fill);
        self.schedule_terminal_fill_slow_feedback(request_generation, cx);
        let executor = self.executor.clone();
        let usage_commands = self.commands.clone();
        let fill_binding = binding.clone();
        cx.spawn_in(window, async move |this, cx| {
            let result = executor
                .run_cancellable(cancellation, move |operation_cancellation| async move {
                    service
                        .fill_direct(rendered, fill_binding, operation_cancellation)
                        .await
                        .map(|_| ())
                })
                .await;
            let record_usage = result.is_ok();
            let _ = cx.update(|_, app| {
                let _ = this.update(app, |view, cx| {
                    view.snippet_terminal_fill.finish(request_generation);
                    let context_matches = view.snippet_fill_generation == request_generation
                        && view.session_view_generation == session_view_generation
                        && view.snippet_generation == snippet_generation
                        && view.snippet_editor_generation == editor_generation
                        && view.ui_session_binding.as_ref() == Some(&binding);
                    match result {
                        Ok(()) if context_matches => {
                            cx.emit(SnippetTerminalFillCompleted {
                                binding: binding.clone(),
                                snippet_fill_generation: request_generation,
                                session_view_generation,
                                expected_focus,
                                snippet_editor_generation,
                            });
                        }
                        Ok(()) => {}
                        Err(error) if error.public_code() == PublicErrorCode::OutcomeUnknown => {
                            view.snippet_terminal_fill.unknown_target = Some(binding.clone());
                            view.status = Some(command_message(
                                "填入结果未知，请检查原终端",
                                "Fill result is unknown; check the original terminal",
                            ));
                        }
                        Err(error) if error.public_code() == PublicErrorCode::Cancelled => {}
                        Err(error) if context_matches => {
                            view.status = Some(error.public_message().to_owned());
                        }
                        Err(_) => {}
                    }
                    cx.notify();
                });
            });
            if record_usage {
                let request = SnippetUsageRecordRequest {
                    receipt_id: Uuid::new_v4().to_string(),
                    key,
                    action: SnippetUsageAction::Insert,
                };
                record_snippet_usage_best_effort(executor, move || async move {
                    usage_commands
                        .record_snippet_usage(request)
                        .await
                        .map(|_| ())
                })
                .await;
            }
        })
        .detach();
        cx.notify();
    }

    /// The root delay in confirming the success of the focus still belongs to the current request and is bound to it. This prevents asynchronous callbacks from preempting the new target.
    ///
    /// @author kongweiguang
    pub(crate) fn snippet_terminal_fill_completion_is_current(
        &self,
        event: &SnippetTerminalFillCompleted,
    ) -> bool {
        snippet_fill_completion_matches_current(
            event,
            self.ui_session_binding.as_ref(),
            self.snippet_fill_generation,
            self.session_view_generation,
            self.snippet_editor_open
                .then_some(self.snippet_editor_generation),
        )
    }

    /// In the right rail, click on “Run” based on the risks, sensitive values, time consumption,
    /// and multiple rules. Then, freeze the current text and the target snapshot. The confirmation
    /// layer follows a unified fade-in and reduced dynamic effect strategy. However, the submission
    /// process for the frozen plan remains unchanged.
    ///
    /// @author kongweiguang
    pub(super) fn request_snippet_run_terminal(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.snippet_terminal_fill_blocked()
            || self.pending_snippet_run.is_some()
            || self.snippet_saving
            || self.confirm_snippet_delete
            || self.pending_snippet_transition.is_some()
        {
            self.status = Some(command_message(
                "请先完成或核对当前片段操作",
                "Finish or review the current snippet action first",
            ));
            cx.notify();
            return;
        }
        let (Some(binding), Some(service)) = (
            self.ui_session_binding.clone(),
            self.snippet_execution.clone(),
        ) else {
            self.status = Some(command_message(
                "请选择片段并绑定终端",
                "Select a snippet and bind a terminal",
            ));
            cx.notify();
            return;
        };
        if self.session_id.as_ref() != Some(&binding.session_id) {
            self.status = Some(command_message(
                "终端绑定已变化，请重新选择目标",
                "The terminal binding changed; select the target again",
            ));
            cx.notify();
            return;
        }
        if !self.ensure_snippet_variables_valid(cx) {
            return;
        }
        let Some(mut rendered) = render_selected_snippet_direct(self, cx) else {
            self.status = Some(command_message("请先选择片段", "Select a snippet first"));
            cx.notify();
            return;
        };
        if rendered.command.trim().is_empty() {
            if rendered.sensitive || self.selected_snippet_sensitive {
                rendered.command.zeroize();
            }
            self.status = Some(command_message(
                "命令片段内容为空",
                "Snippet command is empty",
            ));
            cx.notify();
            return;
        }

        let key = selected_preference_key(self);
        let title = self.snippet_title.read(cx).value().to_string();
        let target_label = self
            .session_target_label()
            .map(str::to_owned)
            .or_else(|| self.session_info.as_ref().map(super::session_title))
            .unwrap_or_else(|| command_message("当前终端", "Current terminal"));
        let has_legacy_raw = self.snippet_variables.iter().any(|field| {
            field.variable.render_strategy == SnippetVariableRenderStrategy::ValidatedRaw
        });
        let non_instant = selected_snippet_duration_requires_confirmation(self);
        let multiline = rendered.command.contains(['\r', '\n']);
        let (requires_confirmation, requires_strong_confirmation) = snippet_run_confirmation_policy(
            self.snippet_risk,
            rendered.sensitive || self.selected_snippet_sensitive,
            has_legacy_raw,
            non_instant,
            multiline,
        );
        if !requires_confirmation {
            self.start_snippet_run(rendered, key, binding, service, cx);
            return;
        }

        let pending = PendingSnippetRun {
            command: rendered.command,
            sensitive: rendered.sensitive || self.selected_snippet_sensitive,
            key,
            title: if title.trim().is_empty() {
                command_message("未命名片段", "Untitled snippet")
            } else {
                title
            },
            target_label: target_label.clone(),
            requires_strong_confirmation,
            binding,
            snippet_generation: self.snippet_generation,
            session_view_generation: self.session_view_generation,
            snippet_editor_generation: self.snippet_editor_generation,
        };
        let preview = if pending.sensitive {
            command_message("[敏感命令已隐藏]", "[Sensitive command hidden]")
        } else {
            pending.command.clone()
        };
        let dialog_title = pending.title.clone();
        let dialog_target = pending.target_label.clone();
        let dialog_requires_strong = pending.requires_strong_confirmation;
        // First, extract the pop-up snapshot and then persist it to disk. This eliminates redundant panic branches and ensures consistency of state across all branches.
        self.pending_snippet_run = Some(pending);
        let parent = cx.entity().clone();
        let dialog_content = cx.new(|cx| {
            SnippetRunConfirmationView::new(
                parent.clone(),
                dialog_title,
                dialog_target,
                preview,
                dialog_requires_strong,
                window,
                cx,
            )
        });
        let dialog_theme = ThemeTokens::current(window, cx).for_tool_panel();
        window.open_dialog(cx, move |dialog, _, _| {
            let parent_for_close = parent.clone();
            dialog
                .entrance(gpui_kit::component::dialog::DialogEntrance::Fade)
                .backdrop_blur(dialog_theme.modal_blur_radius)
                .surface_backdrop_filter(
                    dialog_theme.floating_blur_radius,
                    dialog_theme.floating_saturation,
                )
                .bg(dialog_theme.floating_surface)
                .rounded(dialog_theme.radius_dialog)
                .title(crate::locale::text("确认运行命令", "Confirm command run"))
                .width(super::ui_helpers::SNIPPET_RUN_DIALOG_WIDTH)
                .max_w(super::ui_helpers::SNIPPET_RUN_DIALOG_WIDTH)
                .keyboard(true)
                .overlay_closable(true)
                .close_button(true)
                .on_close(move |_, _, app| {
                    parent_for_close.update(app, |view, cx| {
                        view.cancel_snippet_run_confirmation(cx);
                    });
                })
                .child(dialog_content.clone())
        });
        cx.notify();
    }

    /// When Dialog is closed, any frozen plans will be cleared; additionally, the command text that was previously stored will be deleted.
    ///
    /// @author kongweiguang
    pub(super) fn cancel_snippet_run_confirmation(&mut self, cx: &mut Context<Self>) {
        if self.pending_snippet_run.take().is_some() {
            cx.notify();
        }
    }

    /// Confirm that only those freeze plans that still match the current binding and segment generation will be submitted. Any expired targets will be closed and refused for sending.
    ///
    /// @author kongweiguang
    fn confirm_snippet_run(&mut self, entered_target: &str, cx: &mut Context<Self>) -> bool {
        let Some(pending) = self.pending_snippet_run.take() else {
            return true;
        };
        if pending.requires_strong_confirmation && entered_target != pending.target_label {
            self.pending_snippet_run = Some(pending);
            self.status = Some(command_message(
                "输入的目标名称不匹配",
                "The entered target name does not match",
            ));
            cx.notify();
            return false;
        }
        if !pending.matches_current(self) {
            self.status = Some(command_message(
                "终端或片段已变化，请重新核对后运行",
                "The terminal or snippet changed; review it before running",
            ));
            cx.notify();
            return true;
        }
        let Some(service) = self.snippet_execution.clone() else {
            self.status = Some(command_message(
                "片段运行服务当前不可用",
                "Snippet execution is unavailable",
            ));
            cx.notify();
            return true;
        };
        let rendered = SnippetRenderResult {
            command: pending.command.clone(),
            sensitive: pending.sensitive,
        };
        self.start_snippet_run(
            rendered,
            pending.key.clone(),
            pending.binding.clone(),
            service,
            cx,
        );
        true
    }

    /// Run the contract at the submission boundary, remove the leading and trailing blanks according to the main rules, then record the actual successful receipts; do not change the broadcast text of the use case that is directly sent without sharing.
    ///
    /// @author kongweiguang
    fn start_snippet_run(
        &mut self,
        mut rendered: SnippetRenderResult,
        key: Option<SnippetPreferenceKey>,
        binding: UiSessionBinding,
        service: Arc<kerminal_application::commands::SnippetExecutionService>,
        cx: &mut Context<Self>,
    ) {
        if self.snippet_terminal_fill_blocked()
            || self.ui_session_binding.as_ref() != Some(&binding)
            || self.session_id.as_ref() != Some(&binding.session_id)
        {
            self.status = Some(command_message(
                "终端绑定已变化，请重新选择目标",
                "The terminal binding changed; select the target again",
            ));
            cx.notify();
            return;
        }
        let normalized_command = rendered.command.trim().to_owned();
        rendered.command.zeroize();
        rendered.command = normalized_command;
        let sensitive = rendered.sensitive;
        let record_history = self.record_command && !sensitive;
        self.snippet_fill_generation = self.snippet_fill_generation.wrapping_add(1).max(1);
        let request_generation = self.snippet_fill_generation;
        let session_view_generation = self.session_view_generation;
        let snippet_generation = self.snippet_generation;
        let editor_generation = self.snippet_editor_generation;
        let cancellation = self
            .snippet_terminal_fill
            .begin(request_generation, TerminalFillAction::Run);
        self.schedule_terminal_fill_slow_feedback(request_generation, cx);
        let executor = self.executor.clone();
        let usage_commands = self.commands.clone();
        let send_binding = binding.clone();
        cx.spawn(async move |this, cx| {
            let result = executor
                .run_cancellable(cancellation, move |operation_cancellation| async move {
                    service
                        .send_direct(
                            rendered,
                            send_binding,
                            record_history,
                            operation_cancellation,
                        )
                        .await
                })
                .await;
            let record_usage = result.is_ok();
            let _ = this.update(cx, |view, cx| {
                view.snippet_terminal_fill.finish(request_generation);
                let context_matches = view.snippet_fill_generation == request_generation
                    && view.session_view_generation == session_view_generation
                    && view.snippet_generation == snippet_generation
                    && view.snippet_editor_generation == editor_generation
                    && view.ui_session_binding.as_ref() == Some(&binding);
                match result {
                    Ok(SnippetRunHistory::Failed { .. }) if context_matches => {
                        view.status = Some(command_message(
                            "命令已提交，历史记录失败",
                            "Command submitted; history could not be saved",
                        ));
                    }
                    Ok(_) => {}
                    Err(error) if error.public_code() == PublicErrorCode::OutcomeUnknown => {
                        view.snippet_terminal_fill.unknown_target = Some(binding.clone());
                        view.status = Some(command_message(
                            "运行结果未知，请检查原终端",
                            "Run result is unknown; check the original terminal",
                        ));
                    }
                    Err(error) if error.public_code() == PublicErrorCode::Cancelled => {}
                    Err(error) if context_matches => {
                        view.status = Some(error.public_message().to_owned());
                    }
                    Err(_) => {}
                }
                cx.notify();
            });
            if record_usage && let Some(key) = key {
                let request = SnippetUsageRecordRequest {
                    receipt_id: Uuid::new_v4().to_string(),
                    key,
                    action: SnippetUsageAction::Run,
                };
                record_snippet_usage_best_effort(executor, move || async move {
                    usage_commands
                        .record_snippet_usage(request)
                        .await
                        .map(|_| ())
                })
                .await;
            }
        })
        .detach();
        cx.notify();
    }

    /// When explicitly sending, only the necessary target identities and concurrent gate operations
    /// are performed. No detection of the platform, shell, or prompt is carried out, and the
    /// terminal focus is not changed. The “Unknown” status remains on the original target, and
    /// replay is not allowed before verification by the user. Variable copies and sensitive
    /// commands are handled by the zeroization boundary process.
    ///
    /// @author kongweiguang
    pub(super) fn send_snippet_terminal(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.snippet_terminal_fill_blocked()
            || self.snippet_saving
            || self.confirm_snippet_delete
            || self.pending_snippet_transition.is_some()
        {
            self.status = Some(command_message(
                "请先完成或核对当前片段操作",
                "Finish or review the current snippet action first",
            ));
            cx.notify();
            return;
        }
        let (Some(binding), Some(service)) = (
            self.ui_session_binding.clone(),
            self.snippet_execution.clone(),
        ) else {
            self.status = Some(command_message(
                "请选择片段并绑定终端",
                "Select a snippet and bind a terminal",
            ));
            cx.notify();
            return;
        };
        if self.session_id.as_ref() != Some(&binding.session_id) {
            self.status = Some(command_message(
                "终端绑定已变化，请重新选择目标",
                "The terminal binding changed; select the target again",
            ));
            cx.notify();
            return;
        }
        if !self.ensure_snippet_variables_valid(cx) {
            return;
        }
        let Some(rendered) = render_selected_snippet_direct(self, cx) else {
            self.status = Some(command_message("请先选择片段", "Select a snippet first"));
            cx.notify();
            return;
        };
        if rendered.command.trim().is_empty() {
            let mut rendered = rendered;
            if rendered.sensitive {
                rendered.command.zeroize();
            }
            self.status = Some(command_message(
                "命令片段内容为空",
                "Snippet command is empty",
            ));
            cx.notify();
            return;
        }
        self.snippet_fill_generation = self.snippet_fill_generation.wrapping_add(1).max(1);
        let request_generation = self.snippet_fill_generation;
        let session_view_generation = self.session_view_generation;
        let snippet_generation = self.snippet_generation;
        let editor_generation = self.snippet_editor_generation;
        let record_history = self.record_command && !rendered.sensitive;
        let cancellation = self
            .snippet_terminal_fill
            .begin(request_generation, TerminalFillAction::Run);
        self.schedule_terminal_fill_slow_feedback(request_generation, cx);
        let executor = self.executor.clone();
        let send_binding = binding.clone();
        let send_cancellation = cancellation.clone();
        cx.spawn_in(window, async move |this, cx| {
            let result = executor
                .run_cancellable(
                    send_cancellation,
                    move |operation_cancellation| async move {
                        service
                            .send_direct(
                                rendered,
                                send_binding,
                                record_history,
                                operation_cancellation,
                            )
                            .await
                    },
                )
                .await;
            let _ = cx.update(|_, app| {
                let _ = this.update(app, |view, cx| {
                    view.snippet_terminal_fill.finish(request_generation);
                    let context_matches = view.snippet_fill_generation == request_generation
                        && view.session_view_generation == session_view_generation
                        && view.snippet_generation == snippet_generation
                        && view.snippet_editor_generation == editor_generation
                        && view.ui_session_binding.as_ref() == Some(&binding);
                    match result {
                        Ok(SnippetRunHistory::Failed { .. }) => {
                            if context_matches {
                                view.status = Some(command_message(
                                    "已发送到终端，历史记录失败",
                                    "Sent to terminal; history could not be saved",
                                ));
                            }
                        }
                        Ok(_) => {}
                        Err(error) if error.public_code() == PublicErrorCode::OutcomeUnknown => {
                            view.snippet_terminal_fill.unknown_target = Some(binding.clone());
                            view.status = Some(command_message(
                                "发送结果未知，请检查原终端",
                                "Send result is unknown; check the original terminal",
                            ));
                        }
                        Err(error) if error.public_code() == PublicErrorCode::Cancelled => {}
                        Err(error) if context_matches => {
                            view.status = Some(error.public_message().to_owned())
                        }
                        Err(_) => {}
                    }
                    cx.notify();
                });
            });
        })
        .detach();
        cx.notify();
    }

    /// Cancel the ongoing terminal operations; buttons in an unknown state only cancel repeated submissions to the gate.
    ///
    /// @author kongweiguang
    pub(super) fn render_snippet_fill_feedback(
        &self,
        theme: ThemeTokens,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let mut content = div()
            .w_full()
            .flex()
            .flex_col()
            .gap(theme.metrics.gap / 2.)
            .px(theme.metrics.gap)
            .py(theme.metrics.gap / 2.)
            .rounded(theme.control_radius)
            .bg(theme.content_surface())
            .text_size(theme.text_xs)
            .text_color(theme.muted);
        if let Some(cancellation) = self.snippet_terminal_fill.cancellation.as_ref() {
            content = content.child(
                div()
                    .w_full()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(theme.metrics.gap)
                    .child(if cancellation.is_cancelled() {
                        crate::locale::text("正在等待终端回执…", "Waiting for terminal receipt…")
                    } else {
                        crate::locale::text("正在写入终端…", "Writing to terminal…")
                    })
                    .child(
                        Button::new("snippet-fill-cancel")
                            .compact()
                            .ghost()
                            .disabled(cancellation.is_cancelled())
                            .label(if cancellation.is_cancelled() {
                                crate::locale::text("取消中…", "Cancelling…")
                            } else {
                                crate::locale::text("取消", "Cancel")
                            })
                            .on_click(cx.listener(|view, _, _, cx| {
                                view.cancel_terminal_fill();
                                cx.notify();
                            })),
                    ),
            );
        }
        if self.snippet_terminal_fill.unknown_target.is_some() {
            content = content
                .child(div().text_color(theme.warning).child(crate::locale::text(
                    "终端操作结果未知，请检查原终端",
                    "Terminal action result is unknown; check the original terminal",
                )))
                .child(
                    Button::new("snippet-fill-reviewed")
                        .compact()
                        .secondary()
                        .label(crate::locale::text(
                            "已检查原终端，允许再次操作",
                            "I checked the original terminal; allow another action",
                        ))
                        .on_click(cx.listener(|view, _, _, cx| {
                            view.snippet_terminal_fill.unknown_target = None;
                            view.status = None;
                            cx.notify();
                        })),
                );
        }
        content
    }
}

/// Use the preference key based on the selected source and stable ID. The identity is determined not from the displayed title.
///
/// @author kongweiguang
fn preference_key(snippet_id: &str, user_defined: bool) -> SnippetPreferenceKey {
    SnippetPreferenceKey {
        origin: if user_defined {
            SnippetCatalogOrigin::User
        } else {
            SnippetCatalogOrigin::Builtin
        },
        snippet_id: snippet_id.to_owned(),
    }
}

/// The newly created draft does not have any directory keys that can be recorded. The selected definitions are determined based on the revision number, or from built-in sources.
///
/// @author kongweiguang
fn selected_preference_key(view: &CommandsView) -> Option<SnippetPreferenceKey> {
    view.selected_snippet
        .as_ref()
        .map(|selected| preference_key(&selected.definition.id, selected.revision.is_some()))
}

/// For cases where the duration information for directories is missing, it should be confirmed as needed to prevent silent skipping of the confirmation steps during runtime. This ensures that unknown runtime durations are properly handled.
///
/// @author kongweiguang
fn selected_snippet_duration_requires_confirmation(view: &CommandsView) -> bool {
    let Some(key) = selected_preference_key(view) else {
        return true;
    };
    view.snippet_page_items
        .iter()
        .find(|item| item.id == key.snippet_id && item.origin == key.origin)
        .is_none_or(|item| item.duration != "instant")
}

/// The "main" option requires confirmation only for read-only, non-sensitive, immediate-use templates that are not raw formats. For templates with destructive effects, it is necessary to enter the target name manually.
///
/// @author kongweiguang
fn snippet_run_confirmation_policy(
    risk: SnippetRisk,
    sensitive: bool,
    has_legacy_raw: bool,
    non_instant: bool,
    multiline: bool,
) -> (bool, bool) {
    let effective_risk = if has_legacy_raw && risk == SnippetRisk::Inspect {
        SnippetRisk::Change
    } else {
        risk
    };
    (
        sensitive || effective_risk != SnippetRisk::Inspect || non_instant || multiline,
        effective_risk == SnippetRisk::Destructive,
    )
}
