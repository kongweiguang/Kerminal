//! The native input controls and associated drafts are encrypted; the secrets are only stored in the controls and those with short-lived Vault requests.
//!
//! @author kongweiguang

#[cfg(test)]
#[path = "../../../tests/unit/external_native_inputs.rs"]
mod tests;

use crate::gpui::Focusable as _;
use gpui_kit::{
    AppContext as _, Context, Entity, SharedString, Window,
    component::{
        input::{EditorState, InputEvent, InputState, TextareaState},
        searchable_list::{SearchableListItem, SearchableVec},
        select::{SelectEvent, SelectState},
    },
};
use kerminal_plugin_protocol::native::{NativeNode, NativeNodeKind, SelectOption};
use serde_json::{Number, Value};
use std::{
    cell::Cell,
    collections::BTreeSet,
    rc::Rc,
    time::{Duration, Instant},
};
use zeroize::Zeroizing;

use super::{
    renderer::NativeRenderer,
    state::BindingPath,
    view::{NativeViewProjection, display_value},
};

/// The runtime options come from instance data, not static views. Therefore, it is necessary to
/// limit the number of items and the size of individual values before rendering, to prevent plugins
/// from overwhelming the drop-down list with overly large patches or exceeding the allowed range
/// specified in the protocol.
const MAX_RUNTIME_SELECT_OPTIONS: usize = 500;
const MAX_RUNTIME_OPTION_LABEL_CHARS: usize = 512;
const MAX_RUNTIME_OPTION_VALUE_BYTES: usize = 512;

#[derive(Clone, PartialEq)]
pub(super) struct NativeChoice {
    // For static options, location strings are used to ensure that duplicate values can still be
    // selected individually. For runtime options, the original values are directly saved. This
    // eliminates the need to re-check the option list, which might have been updated since the last
    // time the event was processed. This helps prevent the use of outdated capture indices.
    index: String,
    label: SharedString,
    // The index of static options represents the position number, and does not participate in search matching. The index of runtime options represents protocol values (such as IP addresses/host IDs), and these values are used for search operations.
    match_value: bool,
}

impl SearchableListItem for NativeChoice {
    type Value = String;

    /// For static options, the position string is retained; for runtime options, it’s simply the protocol value. Confirmation events don’t require any further checking against the variable list.
    fn value(&self) -> &String {
        &self.index
    }

    /// The title is only for display purposes, and the JSON values of the protocol are retained by the host.
    fn title(&self) -> SharedString {
        self.label.clone()
    }

    /// Supports searching for multiple keywords without distinguishing between uppercase and lowercase characters. The runtime options can be used to match both the displayed description and the underlying values (such as host name, IP address, or group identifier).
    ///
    /// @author kongweiguang
    fn matches(&self, query: &str) -> bool {
        crate::ui_popup::matches_multi_term_query(
            query,
            self.label.as_ref(),
            self.match_value.then_some(self.index.as_str()),
        )
    }
}

/// For control synchronization, it is necessary to borrow both `fields` and the rendering function.
/// Therefore, the button search is implemented as a free function, allowing the caller to
/// explicitly borrow only the `projection` field, thereby avoiding the need to borrow the entire
/// renderer again.
fn bound_value<'a>(projection: &'a NativeViewProjection, bind: &str) -> Option<&'a Value> {
    BindingPath::parse(bind)
        .ok()
        .and_then(|path| projection.state().value(&path))
}

/// The Text Control and Selection Control share the same display format. Missing values are represented as empty strings, rather than `null` text.
fn bound_text(projection: &NativeViewProjection, bind: &str) -> String {
    bound_value(projection, bind)
        .map(display_value)
        .unwrap_or_default()
}

/// Only replace with null when the path actually exists. If the parent level is not an object or
/// the key is missing, the original snapshot remains intact. This prevents the creation of
/// unnecessary fields just to hide invalid values.
fn null_out_path(root: &mut Value, segments: &[String]) {
    let Some((last, parents)) = segments.split_last() else {
        return;
    };
    let mut current = root;
    for segment in parents {
        let Some(next) = current.get_mut(segment.as_str()) else {
            return;
        };
        current = next;
    }
    let Some(object) = current.as_object_mut() else {
        return;
    };
    if object.contains_key(last) {
        object.insert(last.clone(), Value::Null);
    }
}

#[derive(Clone, Copy)]
pub(super) struct NumberLimits {
    min: Option<f64>,
    max: Option<f64>,
    step: Option<f64>,
}

pub(super) enum FieldControl {
    Input {
        state: Entity<InputState>,
        bind: String,
        secret: bool,
        secret_write: Option<Rc<SecretWriteState>>,
        placeholder: Option<String>,
    },
    Textarea {
        state: Entity<TextareaState>,
        bind: String,
        placeholder: Option<String>,
    },
    Select {
        state: Entity<SelectState<SearchableVec<NativeChoice>>>,
        bind: String,
        source: SelectSource,
        searchable: bool,
    },
}

/// Static options are frozen during view loading; runtime options refer to instance data. When
/// patches are applied, the views need to be re-projected. However, both types of options share the
/// same Select entity, allowing them to maintain their focus and interactivity states.
pub(super) enum SelectSource {
    Static(Vec<SelectOption>),
    Runtime {
        binding: String,
        choices: Vec<NativeChoice>,
        // When a non-empty value cannot be found in the dropdown candidates (including candidates
        // that are missing or currently empty), the action snapshot must hide this value to prevent
        // users from submitting old values that they can no longer see.
        stale: bool,
    },
}

/// Only explicit read-only bindings are accepted. If the format does not match, regular text input
/// will be used as a fallback option, preventing the loss of editable capabilities due to incorrect
/// field entries.
/// @author kongweiguang
fn runtime_select_binding(select_options: Option<&str>) -> Option<String> {
    let binding = select_options?.strip_prefix('$')?;
    BindingPath::parse(binding).ok()?;
    Some(binding.to_owned())
}

/// The runtime options only accept the `{label, value}` string object. Null values, duplicate
/// values, and items exceeding the limit will be skipped. No placeholder options will be generated,
/// and non-string JSON values will not be implicitly converted into form values.
fn runtime_select_choices(value: Option<&Value>) -> Vec<NativeChoice> {
    let Some(rows) = value.and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut seen = BTreeSet::new();
    rows.iter()
        .take(MAX_RUNTIME_SELECT_OPTIONS)
        .filter_map(|row| {
            let row = row.as_object()?;
            let label = row.get("label")?.as_str()?;
            let value = row.get("value")?.as_str()?;
            if label.is_empty()
                || label.chars().count() > MAX_RUNTIME_OPTION_LABEL_CHARS
                || value.is_empty()
                || value.len() > MAX_RUNTIME_OPTION_VALUE_BYTES
                || !seen.insert(value.to_owned())
            {
                return None;
            }
            Some(NativeChoice {
                index: value.to_owned(),
                label: label.into(),
                match_value: true,
            })
        })
        .collect()
}

/// The window thread only retains the flags related to writing, editing, and saving receipts. It does not save secret plaintext data for comparison purposes.
#[derive(Default)]
pub(super) struct SecretWriteState {
    pending: Cell<bool>,
    changed: Cell<bool>,
    saved: Cell<bool>,
}

impl SecretWriteState {
    /// Only one vault can have write operations per input, to prevent outdated receipts from overwriting newer entries.
    fn begin(&self) -> bool {
        if self.pending.replace(true) {
            return false;
        }
        self.changed.set(false);
        self.saved.set(false);
        true
    }

    /// Any edits made during the writing process or after saving must be retained, and the “Saved” notification should be cleared.
    fn edited(&self) {
        if self.pending.get() {
            self.changed.set(true);
        }
        self.saved.set(false);
    }

    /// After the receipt is completed, the gate will be activated, and it will be informed to the caller whether it is still safe to clear the input.
    fn finish(&self) -> bool {
        self.pending.set(false);
        !self.changed.get()
    }

    /// If no further edits are performed, the secret will be recorded and stored in the vault, along with a simple feedback message for the user.
    ///
    /// @author kongweiguang
    fn mark_saved(&self) {
        self.saved.set(true);
    }

    /// Closing and performing actions requires waiting for the Vault to send a confirmation message. This helps prevent the use of unconfirmed references.
    pub(super) fn is_pending(&self) -> bool {
        self.pending.get()
    }

    /// Returning `true` after saving the data, without any further edits being made.
    ///
    /// @author kongweiguang
    pub(super) fn is_saved(&self) -> bool {
        self.saved.get()
    }
}

/// All input variants share the same window entity structure, but each only carries those constraints that are explicitly stated for it.
struct InputSpec<'a> {
    key: String,
    bind: &'a str,
    placeholder: Option<&'a str>,
    number: Option<NumberLimits>,
    secret: bool,
    on_submit: Option<String>,
}

impl NativeRenderer {
    /// Entities are only created during the loading of views. Subsequent patches will not re-create the focus or undo the changes made earlier.
    pub(super) fn prepare_controls(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let root = self.projection.view().root.clone();
        self.prepare_node_controls(&root, "root".into(), window, cx);
    }

    /// The static tree uses structured path-based indexing; duplicate bindings are still maintained as their original entities. Action extensions are only passed to the control that selected them.
    fn prepare_node_controls(
        &mut self,
        node: &NativeNode,
        key: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        use NativeNodeKind::*;
        match &node.kind {
            Stack { children, .. }
            | Row { children, .. }
            | Section { children, .. }
            | Split { children, .. }
            | Toolbar { children, .. } => {
                for (index, child) in children.iter().enumerate() {
                    self.prepare_node_controls(child, format!("{key}.{index}"), window, cx);
                }
            }
            Scroll { child, .. } => {
                self.prepare_node_controls(child, format!("{key}.0"), window, cx)
            }
            Tabs { tabs, .. } => {
                for (index, tab) in tabs.iter().enumerate() {
                    self.prepare_node_controls(&tab.content, format!("{key}.{index}"), window, cx);
                }
            }
            Form { schema, bind, .. } => {
                if self
                    .embedded_form
                    .as_ref()
                    .is_some_and(|(expected, _)| schema == expected && bind.is_none())
                {
                    return;
                }
                let form = super::forms::NativeForm::from_resource(
                    &self.prepared,
                    schema,
                    bind.as_deref(),
                )
                .map_err(|error| error.public_message().to_owned());
                if let Ok(form) = &form {
                    self.prepare_node_controls(&form.root, format!("{key}.form"), window, cx);
                }
                self.forms.insert(key, form);
            }
            Code { code, language, .. } => {
                let initial = self.projection.text(code);
                let language = language.clone();
                let state = cx.new(|cx| {
                    let mut state = EditorState::new(window, cx).default_value(initial);
                    state.set_readonly(true, cx);
                    if let Some(language) = language {
                        state.set_highlighter(language, cx);
                    }
                    state
                });
                self.code_blocks.insert(key, (state, code.clone()));
            }
            Input {
                bind,
                placeholder,
                on_submit,
                select_options,
                on_change,
                ..
            } => {
                if let Some(binding) = runtime_select_binding(select_options.as_deref()) {
                    let choices = self.runtime_select_choices(&binding);
                    self.add_select(
                        key,
                        bind,
                        SelectSource::Runtime {
                            binding,
                            choices,
                            stale: false,
                        },
                        on_change
                            .as_deref()
                            .filter(|action| !action.trim().is_empty())
                            .map(str::to_owned),
                        window,
                        cx,
                    );
                } else {
                    self.add_input(
                        InputSpec {
                            key,
                            bind,
                            placeholder: placeholder.as_deref(),
                            number: None,
                            secret: false,
                            on_submit: on_submit.clone(),
                        },
                        window,
                        cx,
                    );
                }
            }
            Number {
                bind,
                min,
                max,
                step,
                ..
            } => self.add_input(
                InputSpec {
                    key,
                    bind,
                    placeholder: None,
                    number: Some(NumberLimits {
                        min: *min,
                        max: *max,
                        step: *step,
                    }),
                    secret: false,
                    on_submit: None,
                },
                window,
                cx,
            ),
            Path { bind, .. } => self.add_input(
                InputSpec {
                    key,
                    bind,
                    placeholder: None,
                    number: None,
                    secret: false,
                    on_submit: None,
                },
                window,
                cx,
            ),
            Secret { bind, .. } => self.add_input(
                InputSpec {
                    key,
                    bind,
                    placeholder: None,
                    number: None,
                    secret: true,
                    on_submit: None,
                },
                window,
                cx,
            ),
            Textarea {
                bind, placeholder, ..
            } => {
                let initial = self.field_text(bind);
                let placeholder_template = placeholder.clone();
                let placeholder = placeholder
                    .as_deref()
                    .map(|text| self.projection.text(text))
                    .unwrap_or_default();
                let state = cx.new(|cx| {
                    TextareaState::new(window, cx)
                        .placeholder(placeholder)
                        .auto_grow(2, 8)
                });
                state.update(cx, |input, cx| input.set_value(initial, window, cx));
                let path = bind.clone();
                let subscription =
                    cx.subscribe(&state, move |renderer, input, event: &InputEvent, cx| {
                        if matches!(event, InputEvent::Change) {
                            renderer.edit_field(
                                &path,
                                Value::String(input.read(cx).value().to_string()),
                                cx,
                            );
                        }
                    });
                self.subscriptions.push(subscription);
                self.fields.insert(
                    key,
                    FieldControl::Textarea {
                        state,
                        bind: bind.clone(),
                        placeholder: placeholder_template,
                    },
                );
            }
            Select {
                bind,
                options,
                on_change,
                ..
            } => self.add_select(
                key,
                bind,
                SelectSource::Static(options.clone()),
                on_change
                    .as_deref()
                    .filter(|action| !action.trim().is_empty())
                    .map(str::to_owned),
                window,
                cx,
            ),
            _ => {}
        }
    }

    /// Both static and runtime options share the searchable “Select” entities. Search functionality
    /// is enabled by default for runtime sources; long static lists also automatically enable
    /// search. Confirmed events carry actual values, preventing the form from being rewritten based
    /// on outdated index data after patch updates. Only actions are triggered if changes are
    /// successful.
    ///
    /// @author kongweiguang
    fn add_select(
        &mut self,
        key: String,
        bind: &str,
        source: SelectSource,
        on_change: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let (choices, searchable) = match &source {
            SelectSource::Static(options) => (
                self.static_choices(options),
                options.len() >= crate::ui_popup::SEARCHABLE_STATIC_SELECT_THRESHOLD,
            ),
            SelectSource::Runtime { choices, .. } => (choices.clone(), true),
        };
        let selected = self.select_selection(&source, bind);
        let state = cx.new(|cx| crate::ui_popup::select_state(choices, searchable, window, cx));
        if let Some(selected) = selected {
            state.update(cx, |state, cx| {
                state.set_selected_value(&selected, window, cx)
            });
        }
        let path = bind.to_owned();
        let node_key = key.clone();
        // Static options remain unchanged after the view is loaded. It’s safe to capture the
        // mapping between values and indices. On the other hand, runtime options do not store
        // values in a list; instead, the actual value needs to be written back into the bound
        // string.
        let static_values = match &source {
            SelectSource::Static(options) => Some(
                options
                    .iter()
                    .map(|option| option.value.clone())
                    .collect::<Vec<_>>(),
            ),
            SelectSource::Runtime { .. } => None,
        };
        let subscription = cx.subscribe(
            &state,
            move |renderer, _, event: &SelectEvent<SearchableVec<NativeChoice>>, cx| {
                let SelectEvent::Confirm(Some(choice)) = event else {
                    return;
                };
                let value = match &static_values {
                    Some(values) => choice
                        .parse::<usize>()
                        .ok()
                        .and_then(|index| values.get(index))
                        .cloned(),
                    None => {
                        // During confirmation, verify the values against the current list, rather
                        // than relying on the indices used during loading. Once the confirmed
                        // values are valid, any unavailability caused by patches will be resolved,
                        // allowing actions like “Start” to function again.
                        let Some(FieldControl::Select {
                            source: SelectSource::Runtime { choices, stale, .. },
                            ..
                        }) = renderer.fields.get_mut(&node_key)
                        else {
                            return;
                        };
                        if !choices.iter().any(|candidate| candidate.index == *choice) {
                            *stale = true;
                            return;
                        }
                        *stale = false;
                        Some(Value::String(choice.clone()))
                    }
                };
                if let Some(value) = value {
                    let changed = renderer.field_value(&path) != Some(&value);
                    renderer.edit_field(&path, value.clone(), cx);
                    if changed
                        && renderer.field_value(&path) == Some(&value)
                        && !renderer.field_errors.contains_key(&path)
                        && let Some(action) = &on_change
                    {
                        renderer.action(node_key.clone(), action.clone(), None, cx);
                    }
                }
            },
        );
        self.subscriptions.push(subscription);
        self.fields.insert(
            key,
            FieldControl::Select {
                state,
                bind: bind.to_owned(),
                source,
                searchable,
            },
        );
    }

    /// The location of static options and related text is only reloaded when the view or language changes. The values and selected options remain unchanged.
    fn static_choices(&self, options: &[SelectOption]) -> Vec<NativeChoice> {
        options
            .iter()
            .enumerate()
            .map(|(index, option)| NativeChoice {
                index: index.to_string(),
                label: self.projection.text(&option.label).into(),
                match_value: false,
            })
            .collect()
    }

    /// Initially, only the values that can be represented by the current control are accepted.
    /// During operation, if no value has been returned yet, an empty selection is maintained. This
    /// empty state will be filled in later through subsequent patches. It is not possible to
    /// manipulate the current value options artificially.
    fn select_selection(&self, source: &SelectSource, bind: &str) -> Option<String> {
        let current = bound_value(&self.projection, bind);
        match source {
            SelectSource::Static(options) => options
                .iter()
                .position(|option| current == Some(&option.value))
                .map(|index| index.to_string()),
            SelectSource::Runtime { choices, .. } => current
                .and_then(Value::as_str)
                .filter(|value| choices.iter().any(|choice| choice.index == *value))
                .map(str::to_owned),
        }
    }

    /// The option binding only reads instance data. If there are any missing or incorrect data entries, an empty list will be returned, and the system will wait for the next patch to try again.
    fn runtime_select_choices(&self, binding: &str) -> Vec<NativeChoice> {
        bound_value(&self.projection, binding)
            .map(|value| runtime_select_choices(Some(value)))
            .unwrap_or_default()
    }

    /// Snapshot should not carry old values that are no longer visible in the dropdown list. Only
    /// the invalid bound values are set to null. Other fields and actions remain unchanged, to
    /// avoid blocking unrelated operations such as stop or menu functions due to invalid dropdown
    /// selections.
    pub(super) fn action_data(&self) -> Value {
        let mut data = self.projection.state().data().clone();
        for field in self.fields.values() {
            if let FieldControl::Select {
                bind,
                source: SelectSource::Runtime { stale: true, .. },
                ..
            } = field
                && let Ok(path) = BindingPath::parse(bind)
            {
                null_out_path(&mut data, path.segments());
            }
        }
        data
    }

    /// Actions that explicitly depend on `requires_text` only consider invalid drop-down choices as
    /// missing values. As a result, the “Start” action will be disabled, while other actions that
    /// do not have any dependencies will remain available.
    pub(super) fn is_stale_runtime_binding(&self, bind: &str) -> bool {
        self.fields.values().any(|field| {
            matches!(
                field,
                FieldControl::Select {
                    bind: field_bind,
                    source: SelectSource::Runtime { stale: true, .. },
                    ..
                } if field_bind == bind
            )
        })
    }

    /// Normal values are directly updated to the draft state. Numbers only enter the action snapshot when they are complete and meet the required boundaries.
    fn add_input(&mut self, spec: InputSpec<'_>, window: &mut Window, cx: &mut Context<Self>) {
        let InputSpec {
            key,
            bind,
            placeholder,
            number,
            secret,
            on_submit,
        } = spec;
        let initial = if secret {
            String::new()
        } else {
            self.field_text(bind)
        };
        let placeholder_template = placeholder.map(str::to_owned);
        let placeholder = placeholder
            .map(|text| self.projection.text(text))
            .unwrap_or_default();
        let state = cx.new(|cx| InputState::new(window, cx).placeholder(placeholder));
        state.update(cx, |input, cx| {
            input.set_value(initial, window, cx);
            if secret {
                input.set_masked(true, window, cx);
            }
        });
        let path = bind.to_owned();
        let node_key = key.clone();
        // The same binding can exist in multiple nodes; sharing the write access to the gate helps prevent these entries from overlapping each other.
        let secret_write = secret.then(|| {
            self.fields
                .values()
                .find_map(|field| match field {
                    FieldControl::Input {
                        bind: existing,
                        secret_write: Some(write),
                        ..
                    } if existing == bind => Some(Rc::clone(write)),
                    _ => None,
                })
                .unwrap_or_else(|| Rc::new(SecretWriteState::default()))
        });
        let secret_events = secret_write.clone();
        // The input method’s confirmation key may first terminate the combination before generating the Enter key. This action should be recorded before the input control is distributed.
        let suppress_enter = Rc::new(Cell::new(false));
        let composition_input = state.clone();
        if on_submit.is_some() {
            let focus = state.read(cx).focus_handle(cx);
            let input = state.clone();
            let suppress = Rc::clone(&suppress_enter);
            self.subscriptions
                .push(cx.intercept_keystrokes(move |event, window, app| {
                    if !event.keystroke.key.eq_ignore_ascii_case("enter")
                        || !focus.is_focused(window)
                    {
                        return;
                    }
                    if !input.read(app).is_composing() {
                        return;
                    }
                    suppress.set(true);
                    let cleanup = Rc::clone(&suppress);
                    window.defer(app, move |_, _| cleanup.set(false));
                }));
        }
        let subscription =
            cx.subscribe(
                &state,
                move |renderer, input, event: &InputEvent, cx| match event {
                    InputEvent::Change if secret => {
                        if let Some(write) = &secret_events {
                            write.edited();
                        }
                        cx.notify();
                    }
                    InputEvent::Change if !secret => {
                        let text = input.read(cx).value().to_string();
                        if let Some(limits) = number {
                            let parsed = text
                                .parse::<f64>()
                                .ok()
                                .filter(|value| value.is_finite())
                                .filter(|value| limits.min.is_none_or(|min| *value >= min))
                                .filter(|value| limits.max.is_none_or(|max| *value <= max))
                                .filter(|value| {
                                    limits.step.is_none_or(|step| {
                                        step > 0.0
                                            && (((*value - limits.min.unwrap_or(0.0)) / step)
                                                .round()
                                                - ((*value - limits.min.unwrap_or(0.0)) / step))
                                                .abs()
                                                < 1e-9
                                    })
                                })
                                .and_then(Number::from_f64);
                            if let Some(value) = parsed {
                                renderer.field_errors.remove(&path);
                                renderer.edit_field(&path, Value::Number(value), cx);
                            } else {
                                renderer.field_errors.insert(
                                    path.clone(),
                                    crate::locale::text(
                                        "数字无效或超出允许范围",
                                        "Invalid or out-of-range number",
                                    )
                                    .to_string(),
                                );
                                cx.notify();
                            }
                        } else {
                            renderer.edit_field(&path, Value::String(text), cx);
                        }
                    }
                    InputEvent::PressEnter {
                        secondary: false,
                        shift: false,
                    } if !secret => {
                        if suppress_enter.replace(false) {
                            return;
                        }
                        if !composition_input.read(cx).is_composing()
                            && let Some(action) = &on_submit
                        {
                            renderer.action(node_key.clone(), action.clone(), None, cx);
                        }
                    }
                    _ => {}
                },
            );
        self.subscriptions.push(subscription);
        self.fields.insert(
            key,
            FieldControl::Input {
                state,
                bind: bind.to_owned(),
                secret,
                secret_write,
                placeholder: placeholder_template,
            },
        );
    }

    /// Missing values are represented as empty strings. JSON’s null value is not treated as text and is not returned as such.
    pub(super) fn field_value(&self, bind: &str) -> Option<&Value> {
        bound_value(&self.projection, bind)
    }

    /// Only regular bindings are formatted; secret inputs are prohibited from being restored from data snapshots.
    fn field_text(&self, bind: &str) -> String {
        bound_text(&self.projection, bind)
    }

    /// Effective edits are saved to the existing workspace with notifications. Secret and invalid inputs do not become draft snapshots, nor are any additional RPC calls made.
    pub(super) fn edit_field(&mut self, bind: &str, value: Value, cx: &mut Context<Self>) {
        match BindingPath::parse(bind)
            .and_then(|path| self.projection.state_mut().edit(&path, value))
        {
            Ok(changed) => {
                self.field_errors.remove(bind);
                if changed {
                    self.notify_content_state_changed(cx);
                }
            }
            Err(_) => {
                self.field_errors.insert(
                    bind.to_owned(),
                    crate::locale::text("字段无法更新", "Cannot update field").to_string(),
                );
            }
        }
        cx.notify();
    }

    /// Explicitly adopt the latest values from the server, synchronize them with corresponding controls and collections, and clear any local validation errors.
    ///
    /// @author kongweiguang
    pub(super) fn accept_remote_field(
        &mut self,
        bind: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Ok(path) = BindingPath::parse(bind)
            && self.projection.state_mut().accept_remote(&path).is_ok()
        {
            self.field_errors.remove(bind);
            self.sync_controls(window, cx);
            self.sync_collections(cx);
            self.notify_content_state_changed(cx);
            cx.notify();
        }
    }

    /// Ignore any warnings regarding conflicts with new values. Keep the current local draft version until it can be submitted later, or manually overwritten.
    ///
    /// @author kongweiguang
    pub(super) fn dismiss_new_value_field(&mut self, bind: &str, cx: &mut Context<Self>) {
        if let Ok(path) = BindingPath::parse(bind) {
            self.projection.state_mut().acknowledge_new_value(&path);
            cx.notify();
        }
    }

    /// Only those fields that are not confidential and have no invalid values currently will be synchronized. This ensures that any backend patches do not overwrite the values entered by users.
    pub(super) fn sync_controls(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        for field in self.fields.values_mut() {
            match field {
                FieldControl::Input {
                    state,
                    bind,
                    secret,
                    ..
                } if !*secret && !self.field_errors.contains_key(bind.as_str()) => {
                    let value = bound_text(&self.projection, bind.as_str());
                    if state.read(cx).value().as_ref() != value {
                        state.update(cx, |input, cx| input.set_value(value, window, cx));
                    }
                }
                FieldControl::Textarea { state, bind, .. } => {
                    let value = bound_text(&self.projection, bind.as_str());
                    if state.read(cx).value().as_ref() != value {
                        state.update(cx, |input, cx| input.set_value(value, window, cx));
                    }
                }
                FieldControl::Select {
                    state,
                    bind,
                    source,
                    ..
                } => match source {
                    SelectSource::Static(options) => {
                        let current = bound_value(&self.projection, bind.as_str());
                        if let Some(index) = options
                            .iter()
                            .position(|option| current == Some(&option.value))
                        {
                            let value = index.to_string();
                            if state.read(cx).selected_value() != Some(&value) {
                                state.update(cx, |state, cx| {
                                    state.set_selected_value(&value, window, cx)
                                });
                            }
                        }
                    }
                    SelectSource::Runtime {
                        binding,
                        choices,
                        stale,
                    } => {
                        let raw = bound_value(&self.projection, bind.as_str());
                        let current = raw.and_then(Value::as_str).map(str::to_owned);
                        let next = bound_value(&self.projection, binding.as_str())
                            .map(|value| runtime_select_choices(Some(value)))
                            .unwrap_or_default();
                        // The dropdown list can only display the strings that are candidates. If
                        // the current value is not a string, or if the non-empty string is not
                        // among the candidates (including cases where the candidates have not been
                        // returned yet or are temporarily empty), then the action snapshot cannot
                        // continue to show this invisible value. null and empty strings are
                        // considered unselected.
                        let unrepresentable =
                            raw.is_some_and(|value| !value.is_null() && !value.is_string());
                        let current_value = current.as_deref().filter(|value| !value.is_empty());
                        let matched = current_value.is_some_and(|value| {
                            next.iter().any(|candidate| candidate.index == value)
                        });
                        *stale = unrepresentable || (current_value.is_some() && !matched);
                        if next != *choices {
                            // First, replace the current option, then select again using the current
                            // draft value. If the value still exists, the selection will be retained;
                            // if it has been removed, only the dropdown list will be cleared, and any
                            // drafts that the user has not yet submitted will not be discarded.
                            *choices = next.clone();
                            state.update(cx, |state, cx| {
                                state.set_items(SearchableVec::new(next), window, cx);
                                match &current {
                                    Some(value) => state.set_selected_value(value, window, cx),
                                    None => state.set_selected_index(None, window, cx),
                                }
                            });
                        } else {
                            let selected = state.read(cx).selected_value().cloned();
                            if selected != current {
                                state.update(cx, |state, cx| match &current {
                                    Some(value) => state.set_selected_value(value, window, cx),
                                    None => state.set_selected_index(None, window, cx),
                                });
                            }
                        }
                    }
                },
                _ => {}
            }
        }
        for (state, source) in self.code_blocks.values() {
            let value = self.projection.text(source);
            if state.read(cx).value().as_ref() != value {
                state.update(cx, |editor, cx| editor.set_value(value, window, cx));
            }
        }
    }

    /// The language changes only involve replacing the prompts and option texts. The input values, selected items, and drafts remain unchanged.
    pub(super) fn refresh_locale(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        for field in self.fields.values() {
            match field {
                FieldControl::Input {
                    state,
                    placeholder: Some(text),
                    ..
                } => {
                    let text = self.projection.text(text);
                    state.update(cx, |state, cx| state.set_placeholder(text, window, cx));
                }
                FieldControl::Textarea {
                    state,
                    placeholder: Some(text),
                    ..
                } => {
                    let text = self.projection.text(text);
                    state.update(cx, |state, cx| state.set_placeholder(text, window, cx));
                }
                FieldControl::Select {
                    state,
                    source: SelectSource::Static(options),
                    ..
                } => {
                    // Static option texts come from localized key values and need to be recreated.
                    // Runtime options, on the other hand, are already provided by the plugin as
                    // displayed text. After changing the language, these options will be updated
                    // based on the field labels and accessibility names shown in the diagram.
                    let choices = self.static_choices(options);
                    let selected = state.read(cx).selected_value().cloned();
                    state.update(cx, |state, cx| {
                        state.set_items(SearchableVec::new(choices), window, cx);
                        if let Some(selected) = selected {
                            state.set_selected_value(&selected, window, cx);
                        }
                    });
                }
                _ => {}
            }
        }
        self.sync_controls(window, cx);
    }

    /// The plaintext is only sent to the Vault. After successful completion, the control will be
    /// cleared and a new reference will be submitted, provided that it comes from the same
    /// generation and has not been rewritten. If there are any modifications or failures during the
    /// process, the user input will be retained for re-save purposes. The old reference will never
    /// be used to overwrite the newly entered information.
    ///
    /// @author kongweiguang
    pub(super) fn save_secret(&mut self, key: &str, cx: &mut Context<Self>) {
        let Some(FieldControl::Input {
            state,
            bind,
            secret: true,
            secret_write: Some(write),
            ..
        }) = self.fields.get(key)
        else {
            return;
        };
        let state = state.clone();
        let bind = bind.clone();
        let write = Rc::clone(write);
        let secret = Zeroizing::new(state.read(cx).value().to_string());
        if secret.is_empty() || !write.begin() {
            return;
        }
        cx.notify();
        let generation = self.process_generation;
        let identity = self.identity.clone();
        let runtime = self.runtime.clone();
        let executor = self.executor.clone();
        let cancellation = self.cancellation.child_token();
        let deadline = Instant::now() + Duration::from_secs(15);
        cx.spawn(async move |this, cx| {
            let result = executor
                .run_cancellable(cancellation, move |token| async move {
                    runtime
                        .store_secret(identity, bind.clone(), secret, deadline, token)
                        .await
                        .map(|reference| (bind, reference))
                })
                .await;
            let _ = this.update_in(cx, |renderer, window, cx| {
                let unchanged = write.finish();
                if renderer.process_generation != generation {
                    return;
                }
                match result {
                    Ok((bind, reference)) => {
                        if unchanged {
                            state.update(cx, |input, cx| input.set_value("", window, cx));
                            write.mark_saved();
                            renderer.edit_field(&bind, Value::String(reference), cx);
                        } else {
                            // During the writing process, the user continued to modify the input field. It is recommended to abandon the old references and keep the latest version of the text, so that it can be saved again by the user.
                            cx.notify();
                        }
                    }
                    Err(error) => {
                        renderer.error = Some(error.public_message().to_owned());
                        cx.notify();
                    }
                }
            });
        })
        .detach();
    }
}
