//! Plugin settings form: uses the declared schema and application-layer CAS, never touching configuration files on the window thread.
//!
//! @author kongweiguang

use crate::{
    PluginUiRegistration,
    features::preferences::layout::{
        SETTINGS_PAGE_PAD_X_REMS, SETTINGS_PAGE_PAD_Y_REMS, settings_block, settings_group,
        settings_page_header, settings_row,
    },
    plugins::external::{
        factories::ExternalViewServices,
        renderer::{NativeRenderer, NativeRendererConfig},
    },
};
use gpui_kit::{
    AnyView, App, AppContext as _, Context, Entity, IntoElement, Render, SharedString,
    Subscription, Window,
    assets::IconName,
    component::{
        Disableable as _, Icon, Sizable as _,
        button::{Button, ButtonVariants as _},
        input::{Input, InputContentType, InputEvent, InputState},
        searchable_list::SearchableListItem,
        select::{Select, SelectEvent, SelectState},
        switch::Switch,
    },
    div,
    prelude::*,
    px, rems,
};

/// Uniform readable width for external plugin settings inline dropdown controls (scales with `rem`).
const CHOICE_CONTROL_WIDTH_REMS: f32 = 13.5;
/// Uniform compact width for external plugin settings inline number inputs (scales with `rem`).
const NUMBER_CONTROL_WIDTH_REMS: f32 = 8.5;
use kerminal_application::{
    AppError, AppResult, PublicErrorCode,
    executor::ApplicationTaskExecutor,
    plugin_ports::{PluginViewIdentity, PreparedPlugin},
    plugin_settings::{
        EditablePluginSettingsSnapshot, PluginSecretEdit, PluginSettingsSave,
        PluginSettingsService, PluginSettingsSnapshot,
    },
};
use kerminal_domain::plugins::PluginId;
use kerminal_plugin_protocol::{ConfigurationSchema, SettingsContribution, ValidatedPackage};
use serde_json::{Map, Number, Value, json};
use std::{collections::BTreeMap, sync::Arc};
use tokio_util::sync::CancellationToken;
use zeroize::Zeroizing;

#[derive(Clone)]
pub(super) enum FieldKind {
    Text,
    Number { integer: bool },
    Boolean,
    Choice(Vec<Value>),
    Secret,
}
#[derive(Clone)]
pub(super) struct FieldSpec {
    pub(super) segments: Vec<String>,
    pub(super) pointer: String,
    pub(super) label: String,
    pub(super) description: Option<String>,
    pub(super) default: Option<Value>,
    pub(super) kind: FieldKind,
}
#[derive(Clone)]
struct Choice {
    index: String,
    label: SharedString,
}
impl SearchableListItem for Choice {
    type Value = String;
    /// Option values are separated from copy, so language switches never change the saved JSON.
    fn value(&self) -> &String {
        &self.index
    }
    /// Displays the protocol enum value when no separate label is provided.
    fn title(&self) -> SharedString {
        self.label.clone()
    }
}
enum Control {
    Text(Entity<InputState>),
    Choice(Entity<SelectState<Vec<Choice>>>),
}

/// The settings schema is frozen during package validation; native plugins are not required to duplicate it in the web resource snapshot.
fn settings_schema(package: &ValidatedPackage, path: &str) -> AppResult<ConfigurationSchema> {
    package
        .configuration_schemas
        .get(path)
        .cloned()
        .ok_or_else(|| AppError::not_found("插件设置 schema 资源"))
}

/// Computes the submit action from the echoed secret baseline: unchanged keeps the original reference, cleared deletes, new value replaces.
/// @author kongweiguang
fn secret_edit(
    secret: Zeroizing<String>,
    loaded: Option<&Zeroizing<String>>,
) -> Option<PluginSecretEdit> {
    if let Some(saved) = loaded {
        if secret.as_str() == saved.as_str() {
            None
        } else if secret.is_empty() {
            Some(PluginSecretEdit::Remove)
        } else {
            Some(PluginSecretEdit::Replace(secret))
        }
    } else if secret.is_empty() {
        None
    } else {
        Some(PluginSecretEdit::Replace(secret))
    }
}

/// Try the signed range first, then accept the larger unsigned integers JSON numbers support, avoiding floating-point precision loss.
pub(super) fn parse_integer(text: &str) -> Option<Value> {
    text.parse::<i64>()
        .map(Number::from)
        .or_else(|_| text.parse::<u64>().map(Number::from))
        .ok()
        .map(Value::Number)
}

/// Collects structures the form can edit accurately; complex compositions report explicit errors instead of silently dropping fields.
pub(super) fn collect_fields(
    schema: &Value,
    segments: &mut Vec<String>,
    fields: &mut Vec<FieldSpec>,
) -> AppResult<()> {
    let Some(object) = schema.as_object() else {
        return Err(AppError::unsupported("设置 schema 包含不支持的结构"));
    };
    if [
        "$ref",
        "$dynamicRef",
        "$recursiveRef",
        "allOf",
        "anyOf",
        "oneOf",
        "not",
        "if",
        "then",
        "else",
        "patternProperties",
        "dependentSchemas",
        "dependencies",
        "prefixItems",
    ]
    .iter()
    .any(|key| object.contains_key(*key))
    {
        return Err(AppError::unsupported(
            "设置 schema 的组合或引用暂不支持自动表单",
        ));
    }
    if object
        .get("additionalProperties")
        .is_some_and(Value::is_object)
    {
        return Err(AppError::unsupported(
            "设置 schema 的动态字段暂不支持自动表单",
        ));
    }
    if object.get("type").and_then(Value::as_str) == Some("object")
        || (segments.is_empty() && object.contains_key("properties"))
    {
        let properties = object
            .get("properties")
            .and_then(Value::as_object)
            .ok_or_else(|| AppError::unsupported("设置对象缺少属性声明"))?;
        for (name, child) in properties {
            segments.push(name.clone());
            collect_fields(child, segments, fields)?;
            segments.pop();
        }
        return Ok(());
    }
    if segments.is_empty() {
        return Err(AppError::unsupported("插件设置必须声明对象字段"));
    }
    let secret = object
        .get("x-secret")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let kind = if secret {
        if object.get("type").and_then(Value::as_str) != Some("string") {
            return Err(AppError::unsupported("秘密设置必须为字符串"));
        }
        FieldKind::Secret
    } else if let Some(values) = object.get("enum").and_then(Value::as_array) {
        if values.is_empty()
            || values
                .iter()
                .any(|value| value.is_object() || value.is_array())
        {
            return Err(AppError::unsupported("设置枚举类型暂不支持"));
        }
        FieldKind::Choice(values.clone())
    } else {
        match object.get("type").and_then(Value::as_str) {
            Some("string") => FieldKind::Text,
            Some("number") => FieldKind::Number { integer: false },
            Some("integer") => FieldKind::Number { integer: true },
            Some("boolean") => FieldKind::Boolean,
            _ => {
                return Err(AppError::unsupported(
                    "设置 schema 字段类型暂不支持自动表单",
                ));
            }
        }
    };
    let pointer = segments
        .iter()
        .map(|part| format!("/{}", part.replace('~', "~0").replace('/', "~1")))
        .collect();
    let label = object
        .get("title")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .unwrap_or_else(|| segments.last().cloned().unwrap_or_default());
    fields.push(FieldSpec {
        segments: segments.clone(),
        pointer,
        label,
        description: object
            .get("description")
            .and_then(Value::as_str)
            .map(str::to_owned),
        default: object.get("default").cloned(),
        kind,
    });
    Ok(())
}

/// Only creates parent objects for missing object keys; refuses to overwrite existing settings when a non-object is encountered.
pub(super) fn set_field(value: &mut Value, segments: &[String], new_value: Value) -> AppResult<()> {
    let Some((last, parents)) = segments.split_last() else {
        return Err(AppError::invalid("设置字段路径为空"));
    };
    let mut current = value;
    for part in parents {
        let object = current
            .as_object_mut()
            .ok_or_else(|| AppError::invalid("设置字段父级不是对象"))?;
        current = object
            .entry(part.clone())
            .or_insert_with(|| Value::Object(Map::new()));
    }
    current
        .as_object_mut()
        .ok_or_else(|| AppError::invalid("设置字段父级不是对象"))?
        .insert(last.clone(), new_value);
    Ok(())
}

/// Translation resolves only complete placeholders and never treats setting field values as translation keys.
pub(super) fn localized(prepared: &PreparedPlugin, text: &str) -> String {
    let Some(key) = text
        .strip_prefix('%')
        .and_then(|text| text.strip_suffix('%'))
    else {
        return text.to_owned();
    };
    let locale = gpui_kit::component::locale();
    prepared
        .localizations
        .get(&*locale)
        .and_then(|items| items.get(key))
        .or_else(|| {
            prepared
                .localizations
                .get("en")
                .and_then(|items| items.get(key))
        })
        .cloned()
        .unwrap_or_else(|| text.to_owned())
}

/// Both conflict and unknown-commit outcomes must be read back, but the former must never be misreported as an unknown commit having occurred.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum SettingsReadbackReason {
    Conflict,
    OutcomeUnknown,
}

/// The actual form entity may be embedded in the plugin custom view or serve as a standalone default page.
struct SettingsForm {
    prepared: Arc<PreparedPlugin>,
    schema: ConfigurationSchema,
    fields: Vec<FieldSpec>,
    service: PluginSettingsService,
    executor: ApplicationTaskExecutor,
    controls: BTreeMap<String, Control>,
    subscriptions: Vec<Subscription>,
    snapshot: Option<PluginSettingsSnapshot>,
    baseline_draft: Value,
    draft: Value,
    errors: BTreeMap<String, String>,
    loaded_secrets: BTreeMap<String, Zeroizing<String>>,
    cancellation: CancellationToken,
    standalone: bool,
    busy: bool,
    dirty: bool,
    require_readback: Option<SettingsReadbackReason>,
    locale: String,
    error: Option<String>,
}

impl SettingsForm {
    /// Before loading, build disabled input controls per the schema, avoiding layout jumps from inserting controls only when the snapshot arrives;
    /// after reading completes, sync values in place and clear the disabled state.
    ///
    /// @author kongweiguang
    #[allow(clippy::too_many_arguments)]
    fn new(
        prepared: Arc<PreparedPlugin>,
        schema: ConfigurationSchema,
        fields: Vec<FieldSpec>,
        service: PluginSettingsService,
        executor: ApplicationTaskExecutor,
        standalone: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let mut form = Self {
            prepared,
            schema,
            fields,
            service,
            executor,
            controls: BTreeMap::new(),
            subscriptions: Vec::new(),
            snapshot: None,
            baseline_draft: json!({}),
            draft: json!({}),
            errors: BTreeMap::new(),
            loaded_secrets: BTreeMap::new(),
            cancellation: CancellationToken::new(),
            standalone,
            busy: false,
            dirty: false,
            require_readback: None,
            locale: gpui_kit::component::locale().to_string(),
            error: None,
        };
        form.init_controls(window, cx);
        form.load(cx);
        form
    }

    /// Create input and dropdown control entities once and bind events; after save or refresh only sync values without rebuilding entities,
    /// preserving the user's caret position, focus state and undo history.
    ///
    /// @author kongweiguang
    fn init_controls(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.controls.is_empty() {
            return;
        }
        for field in self.fields.clone() {
            match &field.kind {
                FieldKind::Boolean => {}
                FieldKind::Choice(values) => {
                    let choices = values
                        .iter()
                        .enumerate()
                        .map(|(index, value)| Choice {
                            index: index.to_string(),
                            label: match value {
                                Value::String(text) => localized(&self.prepared, text),
                                _ => value.to_string(),
                            }
                            .into(),
                        })
                        .collect::<Vec<_>>();
                    let state = cx.new(|cx| SelectState::new(choices, None, window, cx));
                    let values = values.clone();
                    let spec = field.clone();
                    self.subscriptions.push(cx.subscribe(
                        &state,
                        move |form, _, event: &SelectEvent<Vec<Choice>>, cx| {
                            if form.busy
                                || form.snapshot.is_none()
                                || form.require_readback.is_some()
                            {
                                return;
                            }
                            if let SelectEvent::Confirm(Some(index)) = event
                                && let Some(value) = index
                                    .parse::<usize>()
                                    .ok()
                                    .and_then(|index| values.get(index))
                            {
                                form.edit(&spec, value.clone(), cx);
                            }
                        },
                    ));
                    self.controls
                        .insert(field.pointer.clone(), Control::Choice(state));
                }
                _ => {
                    let secret = matches!(field.kind, FieldKind::Secret);
                    let state = cx.new(|cx| InputState::new(window, cx));
                    if secret {
                        state.update(cx, |input, cx| input.set_masked(true, window, cx));
                    }
                    let spec = field.clone();
                    self.subscriptions.push(cx.subscribe(
                        &state,
                        move |form, input, event: &InputEvent, cx| {
                            if !matches!(event, InputEvent::Change)
                                || form.busy
                                || form.snapshot.is_none()
                                || form.require_readback.is_some()
                            {
                                return;
                            }
                            if secret {
                                form.recompute_dirty(cx);
                                cx.notify();
                                return;
                            }
                            let text = input.read(cx).value().to_string();
                            let value = match spec.kind {
                                FieldKind::Number { integer: true } => parse_integer(&text),
                                FieldKind::Number { integer: false } => text
                                    .parse::<f64>()
                                    .ok()
                                    .and_then(Number::from_f64)
                                    .map(Value::Number),
                                _ => Some(Value::String(text)),
                            };
                            if let Some(value) = value {
                                form.errors.remove(&spec.pointer);
                                form.edit(&spec, value, cx);
                            } else {
                                form.errors.insert(
                                    spec.pointer.clone(),
                                    crate::locale::text("请输入有效数字", "Enter a valid number")
                                        .to_string(),
                                );
                                cx.notify();
                            }
                        },
                    ));
                    self.controls
                        .insert(field.pointer.clone(), Control::Text(state));
                }
            }
        }
    }

    /// Syncs existing controls' display values and selections in place without destroying input entities, preserving focus and undo stacks.
    ///
    /// @author kongweiguang
    fn sync_controls(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        for field in &self.fields {
            match (&field.kind, self.controls.get(&field.pointer)) {
                (FieldKind::Choice(values), Some(Control::Choice(state))) => {
                    let expected = values
                        .iter()
                        .position(|value| self.draft.pointer(&field.pointer) == Some(value))
                        .map(|index| index.to_string());
                    if state.read(cx).selected_value() != expected.as_ref() {
                        state.update(cx, |state, cx| match expected {
                            Some(index) => state.set_selected_value(&index, window, cx),
                            None => state.set_selected_index(None, window, cx),
                        });
                    }
                }
                (FieldKind::Secret, Some(Control::Text(input))) => {
                    let value = self
                        .loaded_secrets
                        .get(&field.pointer)
                        .map(|saved| saved.as_str().to_owned())
                        .unwrap_or_default();
                    if input.read(cx).value().as_ref() != value {
                        input.update(cx, |input, cx| input.set_value(value, window, cx));
                    }
                }
                (_, Some(Control::Text(input))) => {
                    let value = self
                        .draft
                        .pointer(&field.pointer)
                        .map(super_value)
                        .unwrap_or_default();
                    if input.read(cx).value().as_ref() != value {
                        input.update(cx, |input, cx| input.set_value(value, window, cx));
                    }
                }
                _ => {}
            }
        }
    }

    /// Recomputes dirty state from the current draft and saved secret baseline, ensuring correct zeroing after secrets are cleared or reverted.
    ///
    /// @author kongweiguang
    fn recompute_dirty(&mut self, cx: &App) {
        if self.snapshot.is_none() {
            self.dirty = false;
            return;
        }
        let draft_dirty = self.draft != self.baseline_draft;
        let secret_dirty = self.fields.iter().any(|field| {
            if !matches!(field.kind, FieldKind::Secret) {
                return false;
            }
            let saved = self
                .loaded_secrets
                .get(&field.pointer)
                .map(|value| value.as_str())
                .unwrap_or_default();
            matches!(
                self.controls.get(&field.pointer),
                Some(Control::Text(input)) if input.read(cx).value().as_ref() != saved
            )
        });
        self.dirty = draft_dirty || secret_dirty;
    }

    /// Reads use the shared executor; after unknown-commit or conflict, read-back must be explicitly requested by the user.
    /// Set busy and clear old errors, then notify the view immediately, so the disabled state and loading indicator take effect on the first frame.
    ///
    /// @author kongweiguang
    fn load(&mut self, cx: &mut Context<Self>) {
        if self.busy {
            return;
        }
        self.busy = true;
        self.error = None;
        cx.notify();
        let plugin = self.prepared.id.clone();
        let schema = self.schema.clone();
        let service = self.service.clone();
        let executor = self.executor.clone();
        let cancellation = self.cancellation.child_token();
        cx.spawn(async move |this, cx| {
            let result = executor
                .run_cancellable(cancellation, move |token| async move {
                    service.load_for_editing(&plugin, &schema, token).await
                })
                .await;
            let _ = this.update_in(cx, |form, window, cx| {
                form.busy = false;
                match result {
                    Ok(editable) => form.apply_snapshot(editable, window, cx),
                    Err(error) => {
                        form.error = Some(error.public_message().to_owned());
                        cx.notify();
                    }
                }
            });
        })
        .detach();
    }

    /// Only after the read is confirmed are draft and baseline replaced; schema defaults and saved secrets echo back as the display baseline,
    /// syncing existing controls in place without destroying input entities, preserving focus and undo history.
    /// @author kongweiguang
    fn apply_snapshot(
        &mut self,
        editable: EditablePluginSettingsSnapshot,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let EditablePluginSettingsSnapshot { snapshot, secrets } = editable;
        let mut draft = snapshot.values.clone();
        for field in &self.fields {
            if !matches!(field.kind, FieldKind::Secret)
                && draft.pointer(&field.pointer).is_none()
                && let Some(default) = &field.default
                && let Err(error) = set_field(&mut draft, &field.segments, default.clone())
            {
                self.error = Some(error.public_message().to_owned());
                cx.notify();
                return;
            }
        }
        self.baseline_draft = draft.clone();
        self.draft = draft;
        self.snapshot = Some(snapshot);
        self.errors.clear();
        self.loaded_secrets = secrets;
        self.require_readback = None;
        self.dirty = false;
        self.error = None;
        self.init_controls(window, cx);
        self.sync_controls(window, cx);
        cx.notify();
    }

    /// When updating enum copy, keep the same control and original selection; language never participates in settings data.
    fn refresh_translations(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        for field in &self.fields {
            let (FieldKind::Choice(values), Some(Control::Choice(state))) =
                (&field.kind, self.controls.get(&field.pointer))
            else {
                continue;
            };
            let choices = values
                .iter()
                .enumerate()
                .map(|(index, value)| Choice {
                    index: index.to_string(),
                    label: match value {
                        Value::String(text) => localized(&self.prepared, text),
                        _ => value.to_string(),
                    }
                    .into(),
                })
                .collect::<Vec<_>>();
            let selected = state.read(cx).selected_value().cloned();
            state.update(cx, |state, cx| {
                state.set_items(choices, window, cx);
                if let Some(selected) = selected {
                    state.set_selected_value(&selected, window, cx);
                }
            });
        }
    }

    /// Ordinary edits only modify the in-memory draft and recompute dirty state; final validity is still decided by full JSON Schema validation.
    fn edit(&mut self, field: &FieldSpec, value: Value, cx: &mut Context<Self>) {
        match set_field(&mut self.draft, &field.segments, value) {
            Ok(()) => {
                self.errors.remove(&field.pointer);
                self.recompute_dirty(cx);
            }
            Err(error) => {
                self.errors
                    .insert(field.pointer.clone(), error.public_message().to_owned());
            }
        }
        cx.notify();
    }

    /// Plaintext enters Zeroizing only at submission time; secrets the user did not change keep using their saved references.
    fn save(&mut self, cx: &mut Context<Self>) {
        if self.busy || self.require_readback.is_some() || !self.errors.is_empty() {
            return;
        }
        let Some(snapshot) = &self.snapshot else {
            return;
        };
        let mut values = self.draft.clone();
        let mut secrets = BTreeMap::new();
        for field in &self.fields {
            if !matches!(field.kind, FieldKind::Secret) {
                continue;
            }
            let Some(Control::Text(input)) = self.controls.get(&field.pointer) else {
                continue;
            };
            let secret = Zeroizing::new(input.read(cx).value().to_string());
            if let Some(edit) = secret_edit(secret, self.loaded_secrets.get(&field.pointer)) {
                if let Err(error) = set_field(&mut values, &field.segments, Value::Null) {
                    self.error = Some(error.public_message().to_owned());
                    cx.notify();
                    return;
                }
                secrets.insert(field.pointer.clone(), edit);
            }
        }
        let request = PluginSettingsSave {
            values,
            secrets,
            expected_revision: snapshot.revision.clone(),
        };
        let plugin = self.prepared.id.clone();
        let schema = self.schema.clone();
        let service = self.service.clone();
        let executor = self.executor.clone();
        let cancellation = self.cancellation.child_token();
        self.busy = true;
        self.error = None;
        cx.notify();
        cx.spawn(async move |this, cx| {
            let result = executor
                .run_cancellable(cancellation, move |token| async move {
                    service
                        .save_for_editing(&plugin, &schema, request, token)
                        .await
                })
                .await;
            let _ = this.update_in(cx, |form, window, cx| {
                form.busy = false;
                match result {
                    Ok(editable) => form.apply_snapshot(editable, window, cx),
                    Err(error) => {
                        form.require_readback = match error.public_code() {
                            PublicErrorCode::Conflict => Some(SettingsReadbackReason::Conflict),
                            PublicErrorCode::OutcomeUnknown => {
                                Some(SettingsReadbackReason::OutcomeUnknown)
                            }
                            _ => None,
                        };
                        form.error = Some(error.public_message().to_owned());
                        cx.notify();
                    }
                }
            });
        })
        .detach();
    }
}

impl Drop for SettingsForm {
    /// Releasing the page cancels uncommitted reads; real results of already-started submissions are adjudicated by the application repository.
    fn drop(&mut self) {
        self.cancellation.cancel();
    }
}

/// Resolves the plugin manifest's multilingual name or description per current UI language, falling back to English or the first entry.
///
/// @author kongweiguang
fn resolve_manifest_text(map: &BTreeMap<String, String>, fallback: &str) -> String {
    let locale = match crate::locale::current_language() {
        crate::locale::UiLanguage::ZhCn => "zh-CN",
        crate::locale::UiLanguage::EnUs => "en-US",
    };
    map.get(locale)
        .or_else(|| map.get("en"))
        .or_else(|| map.values().next())
        .cloned()
        .unwrap_or_else(|| fallback.to_owned())
}

impl Render for SettingsForm {
    /// Reuses the main preferences page's width-limited canvas, single-layer group surface and standard settings rows, avoiding edge-stretched plugin settings in ultra-wide windows;
    /// switches/dropdowns/numbers use left-right aligned rows, text and secret fields own the input width inside group rows, with a bottom-aligned action bar.
    ///
    /// @author kongweiguang
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let locale = gpui_kit::component::locale().to_string();
        if locale != self.locale {
            self.locale = locale;
            self.refresh_translations(window, cx);
        }
        let theme = crate::theme::ThemeTokens::current(window, cx).for_settings();
        let disabled = self.busy || self.require_readback.is_some() || self.snapshot.is_none();

        let mut group = settings_group(theme);
        for (index, field) in self.fields.iter().enumerate() {
            let divider = index > 0;
            let label = localized(&self.prepared, &field.label);
            let description = field
                .description
                .as_deref()
                .map(|text| SharedString::from(localized(&self.prepared, text)));
            let field_error = self.errors.get(&field.pointer).cloned();

            match &field.kind {
                FieldKind::Boolean => {
                    let checked = self
                        .draft
                        .pointer(&field.pointer)
                        .and_then(Value::as_bool)
                        .unwrap_or(false);
                    let spec = field.clone();
                    let switch = Switch::new(format!("plugin-setting-{}", field.pointer))
                        .checked(checked)
                        .disabled(disabled)
                        .on_change(cx.listener(move |form, checked: &bool, _, cx| {
                            if form.busy
                                || form.snapshot.is_none()
                                || form.require_readback.is_some()
                            {
                                return;
                            }
                            form.edit(&spec, Value::Bool(*checked), cx)
                        }));
                    group = group.child(settings_row(
                        None,
                        label,
                        description,
                        switch,
                        divider,
                        theme,
                    ));
                }
                FieldKind::Choice(_) => {
                    if let Some(Control::Choice(state)) = self.controls.get(&field.pointer) {
                        let control = div()
                            .w(rems(CHOICE_CONTROL_WIDTH_REMS))
                            .max_w_full()
                            .child(Select::new(state).disabled(disabled).w_full());
                        group = group.child(settings_row(
                            None,
                            label,
                            description,
                            control,
                            divider,
                            theme,
                        ));
                    }
                }
                FieldKind::Number { .. } => {
                    if let Some(Control::Text(input)) = self.controls.get(&field.pointer) {
                        let control = div()
                            .flex()
                            .flex_col()
                            .items_end()
                            .gap_1()
                            .child(
                                div()
                                    .w(rems(NUMBER_CONTROL_WIDTH_REMS))
                                    .max_w_full()
                                    .child(Input::new(input).disabled(disabled).w_full()),
                            )
                            .when_some(field_error, |col, error| {
                                col.child(
                                    div()
                                        .text_size(theme.text_xs)
                                        .text_color(theme.error)
                                        .child(error),
                                )
                            });
                        group = group.child(settings_row(
                            None,
                            label,
                            description,
                            control,
                            divider,
                            theme,
                        ));
                    }
                }
                FieldKind::Text | FieldKind::Secret => {
                    if let Some(Control::Text(input)) = self.controls.get(&field.pointer) {
                        let is_secret = matches!(field.kind, FieldKind::Secret);
                        let row = div()
                            .w_full()
                            .min_w(px(0.))
                            .when(divider, |row| row.border_t_1().border_color(theme.border))
                            .px(theme.metrics.panel_padding)
                            .py(theme.metrics.gap * 1.25)
                            .flex()
                            .flex_col()
                            .gap(theme.metrics.gap * 0.75)
                            .child(
                                div()
                                    .w_full()
                                    .min_w(px(0.))
                                    .flex()
                                    .flex_col()
                                    .gap(px(2.))
                                    .child(
                                        div()
                                            .text_size(theme.text_sm)
                                            .font_weight(theme.settings_medium_font_weight())
                                            .text_color(theme.foreground)
                                            .child(label),
                                    )
                                    .when_some(description, |col, description| {
                                        col.child(
                                            div()
                                                .text_size(theme.text_xs)
                                                .text_color(theme.muted)
                                                .whitespace_normal()
                                                .child(description),
                                        )
                                    }),
                            )
                            .child(
                                Input::new(input)
                                    .when(is_secret, |input| {
                                        input.mask_toggle().content_type(InputContentType::Password)
                                    })
                                    .disabled(disabled)
                                    .w_full(),
                            )
                            .when_some(field_error, |col, error| {
                                col.child(
                                    div()
                                        .text_size(theme.text_xs)
                                        .text_color(theme.error)
                                        .child(error),
                                )
                            });
                        group = group.child(row);
                    }
                }
            }
        }

        let mut actions = div().flex().items_center().gap(theme.metrics.gap);
        if self.require_readback.is_some() || self.snapshot.is_none() && self.error.is_some() {
            actions = actions.child(
                Button::new("plugin-settings-reload")
                    .label(crate::locale::text("重新读取", "Reload"))
                    .disabled(self.busy)
                    .on_click(cx.listener(|form, _, _, cx| form.load(cx))),
            );
        }
        actions = actions.child(
            Button::new("plugin-settings-save")
                .primary()
                .label(crate::locale::text("保存", "Save"))
                .loading(self.busy)
                .disabled(disabled || !self.dirty || !self.errors.is_empty())
                .on_click(cx.listener(|form, _, _, cx| form.save(cx))),
        );

        let footer = div()
            .w_full()
            .flex()
            .items_center()
            .justify_between()
            .gap(theme.metrics.gap)
            .child(div().min_w(px(0.)).when(self.dirty, |slot| {
                slot.text_size(theme.text_xs)
                    .text_color(theme.muted)
                    .child(crate::locale::text("有未保存的更改", "Unsaved changes"))
            }))
            .child(actions);

        let mut content = div()
            .w_full()
            .min_w(px(0.))
            .flex()
            .flex_col()
            .gap(theme.metrics.section_gap);

        if self.standalone {
            let manifest = &self.prepared.package.manifest;
            let title = resolve_manifest_text(&manifest.name, self.prepared.id.as_str());
            let subtitle = resolve_manifest_text(&manifest.description, "");
            let description = (!subtitle.trim().is_empty()).then(|| SharedString::from(subtitle));
            content = content.child(settings_page_header(title, description, None, theme));
        }

        content = content.child(group);

        if let Some(error) = &self.error {
            content = content.child(
                div()
                    .w_full()
                    .px(theme.metrics.panel_padding)
                    .py(theme.metrics.gap)
                    .rounded(theme.control_radius)
                    .border_1()
                    .border_color(theme.error.opacity(0.3))
                    .bg(theme.error.opacity(0.08))
                    .flex()
                    .items_center()
                    .gap(theme.metrics.gap)
                    .child(
                        Icon::new(IconName::CircleAlert)
                            .small()
                            .text_color(theme.error)
                            .flex_shrink_0(),
                    )
                    .child(
                        div()
                            .min_w_0()
                            .flex_1()
                            .text_size(theme.text_sm)
                            .text_color(theme.error)
                            .whitespace_normal()
                            .child(error.clone()),
                    ),
            );
        }

        content = content.child(footer);

        if self.standalone {
            div()
                .id("plugin-settings-form-scroll")
                .size_full()
                .min_w(px(0.))
                .min_h(px(0.))
                .overflow_y_scroll()
                .px(rems(SETTINGS_PAGE_PAD_X_REMS))
                .py(rems(SETTINGS_PAGE_PAD_Y_REMS))
                .flex()
                .flex_col()
                .items_center()
                .child(settings_block().child(content))
                .into_any_element()
        } else {
            content.into_any_element()
        }
    }
}

/// Scalars keep their original JSON type, only converted into display text editable by inputs.
fn super_value(value: &Value) -> String {
    match value {
        Value::Null => String::new(),
        Value::String(value) => value.clone(),
        _ => value.to_string(),
    }
}

/// The settings page composes the custom native view with the same application-layer settings form.
pub struct ExternalSettingsPage {
    form: Entity<SettingsForm>,
    custom: Option<Entity<NativeRenderer>>,
    _registration: Option<PluginUiRegistration>,
}

/// Before closing, the settings page distinguishes in-flight work, unknown writes and unsaved drafts, letting the host choose to wait or confirm discarding.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ExternalSettingsCloseState {
    Ready,
    Working,
    ReadbackRequired,
    OutcomeUnknown,
    UnsavedChanges,
}

impl ExternalSettingsCloseState {
    /// In-flight writes and unknown results take precedence; only ordinary drafts allow the user to explicitly discard.
    fn for_form(
        busy: bool,
        require_readback: Option<SettingsReadbackReason>,
        dirty: bool,
        has_errors: bool,
    ) -> Self {
        if busy {
            return Self::Working;
        }
        match require_readback {
            Some(SettingsReadbackReason::Conflict) => Self::ReadbackRequired,
            Some(SettingsReadbackReason::OutcomeUnknown) => Self::OutcomeUnknown,
            None if dirty || has_errors => Self::UnsavedChanges,
            None => Self::Ready,
        }
    }

    /// Discarding drafts must never bypass in-flight transactions or unknown-commit read-back, avoiding treating unconfirmed writes as closed.
    fn ensure_allowed(self, discard_draft: bool) -> AppResult<()> {
        match self {
            Self::Ready => Ok(()),
            Self::UnsavedChanges if discard_draft => Ok(()),
            Self::UnsavedChanges => Err(AppError::conflict("插件设置有未保存的更改")),
            Self::Working => Err(AppError::conflict("插件设置操作尚未完成")),
            Self::ReadbackRequired => Err(AppError::conflict("插件设置冲突，请重新读取")),
            Self::OutcomeUnknown => {
                Err(AppError::outcome_unknown("插件设置需要重新读取后才能关闭"))
            }
        }
    }
}

impl ExternalSettingsPage {
    /// Acceptance observes the real form and custom view; secret fields only expose their type, never returning input or references.
    #[cfg(feature = "right-rail-acceptance")]
    pub(crate) fn external_plugin_acceptance_snapshot(&self, cx: &App) -> Value {
        let form = self.form.read(cx);
        let mut draft = form.draft.clone();
        for field in &form.fields {
            if matches!(field.kind, FieldKind::Secret) && draft.pointer(&field.pointer).is_some() {
                let _ = set_field(&mut draft, &field.segments, Value::Null);
            }
        }
        let fields: Vec<Value> = form
            .fields
            .iter()
            .map(|field| {
                let secret = matches!(field.kind, FieldKind::Secret);
                let value = if secret {
                    Value::Null
                } else {
                    form.draft
                        .pointer(&field.pointer)
                        .cloned()
                        .unwrap_or(Value::Null)
                };
                let input = if secret {
                    Value::Null
                } else {
                    match form.controls.get(&field.pointer) {
                        Some(Control::Text(state)) => json!(state.read(cx).value().to_string()),
                        Some(Control::Choice(state)) => json!(state.read(cx).selected_value()),
                        None => Value::Null,
                    }
                };
                json!({"pointer": field.pointer, "secret": secret, "value": value, "input": input})
            })
            .collect();
        json!({
            "ready": form.snapshot.is_some(), "loaded": form.snapshot.is_some(),
            "draft": draft, "busy": form.busy, "dirty": form.dirty,
            "closeState": format!("{:?}", self.close_state(cx)), "error": form.error,
            "fields": fields,
            "custom": self.custom.as_ref().map(|view| view.read(cx).external_plugin_acceptance_snapshot(cx)),
        })
    }

    /// Both schema and view are constructed from frozen resources; schemas that cannot be represented correctly are explicitly rejected.
    pub fn new(
        prepared: Arc<PreparedPlugin>,
        contribution: SettingsContribution,
        service: PluginSettingsService,
        services: ExternalViewServices,
        window: &mut Window,
        cx: &mut App,
    ) -> AppResult<Entity<Self>> {
        if prepared.package.manifest.contributes.settings.as_ref() != Some(&contribution) {
            return Err(AppError::invalid("插件设置贡献不属于清单"));
        }
        let schema = settings_schema(&prepared.package, &contribution.schema)?;
        let mut fields = Vec::new();
        collect_fields(&schema.document, &mut Vec::new(), &mut fields)?;
        let standalone = contribution.view.is_none();
        let form = cx.new(|cx| {
            SettingsForm::new(
                prepared.clone(),
                schema,
                fields,
                service,
                services.executor.clone(),
                standalone,
                window,
                cx,
            )
        });
        let (custom, registration) = if let Some(view_id) = &contribution.view {
            let view = super::external::factories::native_view(&prepared, view_id)?;
            let identity = PluginViewIdentity {
                plugin: prepared.id.clone(),
                view: view_id.clone(),
                instance: uuid::Uuid::new_v4().to_string(),
                generation: 1,
            };
            let registration = services
                .ui_bridge
                .as_ref()
                .map(|bridge| bridge.register_instance(identity.clone()))
                .transpose()?;
            let renderer = NativeRenderer::mount(
                NativeRendererConfig {
                    prepared: prepared.clone(),
                    view,
                    identity,
                    scope: json!({"kind":"settings"}),
                    saved_state: None,
                    initial_data: None,
                    runtime: services.runtime.clone(),
                    executor: services.executor.clone(),
                    locale: services.locale.clone(),
                    content_identity: None,
                    embedded_form: Some((contribution.schema.clone(), form.clone().into())),
                },
                window,
                cx,
            )?;
            (Some(renderer), registration)
        } else {
            (None, None)
        };
        Ok(cx.new(|_| Self {
            form,
            custom,
            _registration: registration,
        }))
    }

    /// Page switches reuse instances and notify the plugin of actual visibility; hidden pages must not retain focus state.
    pub fn visibility_changed(&self, visible: bool, focused: bool, cx: &mut App) {
        if let Some(renderer) = &self.custom {
            renderer.update(cx, |renderer, cx| {
                renderer.visibility_changed(visible, visible && focused, cx)
            });
        }
    }

    /// Exposes the form's close gate; the host must not drop the page or its secret drafts before the receipt.
    pub fn close_state(&self, cx: &App) -> ExternalSettingsCloseState {
        let form = self.form.read(cx);
        let custom = self.custom.as_ref().map(|renderer| renderer.read(cx));
        ExternalSettingsCloseState::for_form(
            form.busy || custom.is_some_and(|renderer| renderer.secret_write_pending()),
            form.require_readback,
            form.dirty || custom.is_some_and(|renderer| renderer.has_uncommitted_inputs(cx)),
            !form.errors.is_empty(),
        )
    }

    /// Normal close keeps drafts; the host must keep the page until the receipt and freeze its interaction.
    pub fn begin_close(
        &self,
        deadline: std::time::Instant,
        cx: &App,
    ) -> super::external::runtime::RuntimeFuture<()> {
        self.begin_close_with_policy(deadline, false, cx)
    }

    /// Close only after the user confirms discarding; in-flight transactions and unknown commits must still complete or be read back first.
    pub fn begin_close_discarding_draft(
        &self,
        deadline: std::time::Instant,
        cx: &App,
    ) -> super::external::runtime::RuntimeFuture<()> {
        self.begin_close_with_policy(deadline, true, cx)
    }

    /// Form checking happens when creating the close future, avoiding sending close before discovering the page cannot be safely released.
    fn begin_close_with_policy(
        &self,
        deadline: std::time::Instant,
        discard_draft: bool,
        cx: &App,
    ) -> super::external::runtime::RuntimeFuture<()> {
        if let Err(error) = self.close_state(cx).ensure_allowed(discard_draft) {
            return Box::pin(async move { Err(error) });
        }
        match &self.custom {
            Some(renderer) => renderer.read(cx).close(deadline),
            None => Box::pin(async { Ok(()) }),
        }
    }
}
impl Render for ExternalSettingsPage {
    /// The custom view uses the same entity through the Form node; the default page displays the form directly.
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        let content: AnyView = self
            .custom
            .as_ref()
            .map(|view| view.clone().into())
            .unwrap_or_else(|| self.form.clone().into());
        div().size_full().min_w_0().min_h_0().child(content)
    }
}

/// The page cache belongs to the preferences host; drafts and instances survive navigation and must not be held by transient render values.
#[derive(Default)]
pub struct ExternalSettingsPages {
    pages: BTreeMap<PluginId, SettingsPageEntry>,
    next_close: u64,
}

struct SettingsPageEntry {
    page: Entity<ExternalSettingsPage>,
    closing: Option<u64>,
}

/// Close tokens bind the plugin and this operation; late receipts cannot release pages created later.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ExternalSettingsCloseTicket {
    plugin: PluginId,
    sequence: u64,
}

impl ExternalSettingsPages {
    /// Pages are reused per frozen plugin identity; re-displaying the same instance is refused while a close is in progress.
    pub fn get_or_open(
        &mut self,
        prepared: Arc<PreparedPlugin>,
        service: PluginSettingsService,
        services: ExternalViewServices,
        window: &mut Window,
        cx: &mut App,
    ) -> AppResult<Entity<ExternalSettingsPage>> {
        if let Some(entry) = self.pages.get(&prepared.id) {
            if entry.closing.is_some() {
                return Err(AppError::conflict("插件设置页面正在关闭"));
            }
            return Ok(entry.page.clone());
        }
        let contribution = prepared
            .package
            .manifest
            .contributes
            .settings
            .clone()
            .ok_or_else(|| AppError::not_found("插件未声明设置页面"))?;
        let plugin = prepared.id.clone();
        let page =
            ExternalSettingsPage::new(prepared, contribution, service, services, window, cx)?;
        self.pages.insert(
            plugin,
            SettingsPageEntry {
                page: page.clone(),
                closing: None,
            },
        );
        Ok(page)
    }

    /// Instances being closed are non-interactive; host repaints never pick them up as the active page again.
    pub fn page(&self, plugin: &PluginId) -> Option<Entity<ExternalSettingsPage>> {
        self.pages
            .get(plugin)
            .filter(|entry| entry.closing.is_none())
            .map(|entry| entry.page.clone())
    }

    /// On host exit, enumerate all still-held pages and run the same-deadline close flow for each.
    pub fn mounted_plugins(&self) -> Vec<PluginId> {
        self.pages.keys().cloned().collect()
    }

    /// Register the close only after the form gate passes; the caller must immediately remove the active page and await the matching receipt.
    pub fn begin_close(
        &mut self,
        plugin: &PluginId,
        deadline: std::time::Instant,
        discard_draft: bool,
        cx: &App,
    ) -> AppResult<(
        ExternalSettingsCloseTicket,
        super::external::runtime::RuntimeFuture<()>,
    )> {
        let entry = self
            .pages
            .get_mut(plugin)
            .ok_or_else(|| AppError::not_found("插件设置页面不存在"))?;
        if entry.closing.is_some() {
            return Err(AppError::conflict("插件设置页面正在关闭"));
        }
        let page = entry.page.read(cx);
        page.close_state(cx).ensure_allowed(discard_draft)?;
        let sequence = self
            .next_close
            .checked_add(1)
            .ok_or_else(|| AppError::infrastructure("插件设置关闭代次已耗尽"))?;
        let future = page.begin_close_with_policy(deadline, discard_draft, cx);
        self.next_close = sequence;
        entry.closing = Some(sequence);
        Ok((
            ExternalSettingsCloseTicket {
                plugin: plugin.clone(),
                sequence,
            },
            future,
        ))
    }

    /// Only a successful receipt releases the page; failures keep the same entity, letting the host notify and decide the recovery path.
    pub fn finish_close(
        &mut self,
        ticket: &ExternalSettingsCloseTicket,
        result: &AppResult<()>,
    ) -> AppResult<()> {
        let entry = self
            .pages
            .get_mut(&ticket.plugin)
            .filter(|entry| entry.closing == Some(ticket.sequence))
            .ok_or_else(|| AppError::conflict("插件设置关闭回执已过期"))?;
        if result.is_ok() {
            self.pages.remove(&ticket.plugin);
        } else {
            entry.closing = None;
        }
        Ok(())
    }
}

#[cfg(test)]
#[path = "../../tests/unit/external_plugin_settings.rs"]
mod tests;
