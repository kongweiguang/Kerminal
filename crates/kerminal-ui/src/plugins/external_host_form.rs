//! External host schema form; secret input is converted into host Vault candidates on save.
//! @author kongweiguang

use super::{
    external_settings::{FieldKind, FieldSpec, collect_fields, parse_integer, set_field},
    host_forms::{HostFormFactory, HostFormInstance, HostFormPrepare, HostFormSeed, HostFormTest},
};
use gpui_kit::{
    AnyView, App, AppContext as _, Context, Entity, Focusable as _, IntoElement, Render,
    SharedString, Subscription, Window,
    assets::IconName,
    base::StyledExt as _,
    component::{
        Disableable as _, Icon, Sizable as _,
        button::{Button, ButtonVariants as _},
        input::{Input, InputContentType, InputEvent, InputState},
        searchable_list::SearchableListItem,
        select::{Select, SelectState},
        spinner::Spinner,
        switch::Switch,
    },
    div,
    prelude::*,
};
use kerminal_application::{
    AppError, AppResult,
    connections::host_types::{
        ExternalHostSecretService, PluginHost, PluginHostDraft, host_configuration_from_json,
    },
    executor::ApplicationTaskExecutor,
    external_contributions::PreparedPlugin,
    plugin_runtime::PluginRuntimeService,
    plugin_settings::{PluginSecretEdit, PluginSecretRepository},
};
use kerminal_domain::identity::HostId;
use kerminal_plugin_protocol::ConfigurationSchema;
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
    time::{Duration, Instant},
};
use tokio_util::sync::CancellationToken;
use zeroize::Zeroizing;

/// Auto forms cannot edit dynamic fields or object secrets; refuse upfront to avoid silently losing configuration or exposing secrets.
fn validate_host_form_schema(schema: &Value) -> AppResult<()> {
    let object = schema
        .as_object()
        .ok_or_else(|| AppError::unsupported("主机 schema 包含不支持的结构"))?;
    if [
        "propertyNames",
        "unevaluatedProperties",
        "$dynamicAnchor",
        "$recursiveAnchor",
    ]
    .iter()
    .any(|key| object.contains_key(*key))
        || object
            .get("additionalProperties")
            .is_some_and(|value| value == &Value::Bool(true))
        || object.get("x-secret") == Some(&Value::Bool(true))
            && object.get("type").and_then(Value::as_str) != Some("string")
    {
        return Err(AppError::unsupported(
            "主机 schema 的动态字段或秘密类型暂不支持自动表单",
        ));
    }
    if let Some(properties) = object.get("properties").and_then(Value::as_object) {
        for child in properties.values() {
            validate_host_form_schema(child)?;
        }
    }
    Ok(())
}

#[derive(Clone)]
struct HostChoice {
    index: String,
    label: SharedString,
}

impl SearchableListItem for HostChoice {
    type Value = String;

    /// Option identity is separated from display copy, so language switches never affect the raw enum values written to configuration.
    fn value(&self) -> &String {
        &self.index
    }

    /// Displays localized enum copy.
    fn title(&self) -> SharedString {
        self.label.clone()
    }
}

#[derive(Clone)]
enum HostControl {
    Text(Entity<InputState>),
    Boolean(bool),
    Choice(Entity<SelectState<Vec<HostChoice>>>),
}

#[derive(Clone)]
struct SecretLoadContext {
    host: PluginHost,
    secrets: ExternalHostSecretService,
    executor: ApplicationTaskExecutor,
}

/// Resolves `%key%` in-package localization placeholders for the given language (with English fallback); other text is returned verbatim.
///
/// @author kongweiguang
fn resolve_localized(plugin: &PreparedPlugin, text: &str, locale: &str) -> String {
    let Some(key) = text
        .strip_prefix('%')
        .and_then(|text| text.strip_suffix('%'))
    else {
        return text.to_owned();
    };
    plugin
        .localizations
        .get(locale)
        .and_then(|items| items.get(key))
        .or_else(|| {
            plugin
                .localizations
                .get("en")
                .and_then(|items| items.get(key))
        })
        .cloned()
        .unwrap_or_else(|| text.to_owned())
}

/// The factory only holds frozen declarations and services; window instances independently keep controls and drafts.
pub struct ExternalHostFormFactory {
    plugin: Arc<PreparedPlugin>,
    type_id: String,
    local_type: String,
    runtime: Arc<PluginRuntimeService>,
    executor: ApplicationTaskExecutor,
    raw_title: String,
    title: String,
    preferred_locale: String,
    initial_kit_locale: String,
    schema: ConfigurationSchema,
    secrets: ExternalHostSecretService,
}

impl ExternalHostFormFactory {
    /// Rejects missing schemas; the form and the configuration directory use the same startup snapshot.
    pub fn new(
        plugin: Arc<PreparedPlugin>,
        local_type: &str,
        vault: Arc<dyn PluginSecretRepository>,
        runtime: Arc<PluginRuntimeService>,
        executor: ApplicationTaskExecutor,
        locale: &str,
    ) -> AppResult<Self> {
        let host = plugin
            .package
            .manifest
            .contributes
            .host_types
            .iter()
            .find(|host| host.id == local_type)
            .ok_or_else(|| AppError::invalid("插件主机类型未声明"))?;
        let schema = plugin
            .package
            .configuration_schemas
            .get(&host.schema)
            .cloned()
            .ok_or_else(|| AppError::invalid("插件主机 schema 缺失"))?;
        validate_host_form_schema(&schema.document)?;
        let mut fields = Vec::new();
        collect_fields(&schema.document, &mut Vec::new(), &mut fields)?;
        let raw_title = host.title.clone();
        let title = resolve_localized(&plugin, &raw_title, locale);
        let type_id = format!("{}/{}", plugin.id.as_str(), local_type);
        let secrets = ExternalHostSecretService::new(plugin.id.clone(), schema.clone(), vault);
        Ok(Self {
            plugin,
            type_id,
            local_type: local_type.to_owned(),
            runtime,
            executor,
            raw_title,
            title,
            preferred_locale: locale.to_owned(),
            initial_kit_locale: gpui_kit::component::locale().to_string(),
            schema,
            secrets,
        })
    }

    /// Preferably follows runtime global language changes; when unchanged, uses the factory initialization language.
    ///
    /// @author kongweiguang
    fn active_locale(&self) -> String {
        let kit_locale = gpui_kit::component::locale();
        if *kit_locale != self.initial_kit_locale {
            kit_locale.to_string()
        } else {
            self.preferred_locale.clone()
        }
    }
}

impl HostFormFactory for ExternalHostFormFactory {
    /// Returns the frozen plugin identity, preventing the form from taking over another plugin's host.
    fn provider_id(&self) -> &str {
        self.plugin.id.as_str()
    }
    /// Returns a stable namespaced type identity.
    fn type_id(&self) -> &str {
        &self.type_id
    }
    /// Uses the manifest localized name, avoiding exposure of internal protocol identifiers as labels.
    fn display_name(&self) -> SharedString {
        let kit_locale = gpui_kit::component::locale();
        if *kit_locale != self.initial_kit_locale {
            resolve_localized(&self.plugin, &self.raw_title, &kit_locale).into()
        } else {
            self.title.clone().into()
        }
    }
    /// Controls hold each window's own input state: booleans use switches, enums use dropdowns, and secret fields are never prefilled with saved content.
    ///
    /// @author kongweiguang
    fn create(
        &self,
        seed: &HostFormSeed,
        window: &mut Window,
        cx: &mut App,
    ) -> AppResult<Box<dyn HostFormInstance>> {
        let mut fields = Vec::new();
        collect_fields(&self.schema.document, &mut Vec::new(), &mut fields)?;
        let mut values = seed
            .original
            .as_ref()
            .and_then(|host| host.configuration.as_ref())
            .map(serde_json::to_value)
            .transpose()
            .map_err(|_| AppError::invalid("插件主机配置无效"))?
            .unwrap_or_else(|| json!({}));
        for field in &fields {
            if values.pointer(&field.pointer).is_none() {
                let default = if matches!(field.kind, FieldKind::Secret) {
                    Value::String(String::new())
                } else {
                    field.default.clone().unwrap_or_else(|| match field.kind {
                        FieldKind::Boolean => Value::Bool(false),
                        FieldKind::Number { .. } => json!(0),
                        _ => Value::String(String::new()),
                    })
                };
                set_field(&mut values, &field.segments, default)?;
            }
        }
        let original = seed.original.clone();
        let initial_name = original
            .as_ref()
            .map_or_else(String::new, |host| host.name.clone());
        let active_locale = self.active_locale();
        let mut initial_texts = BTreeMap::new();
        let mut initial_values = BTreeMap::new();
        let view = cx.new(|cx| {
            let name = cx.new(|cx| InputState::new(window, cx).default_value(initial_name.clone()));
            let mut controls = BTreeMap::new();
            let mut subscriptions = Vec::new();
            for field in &fields {
                match &field.kind {
                    FieldKind::Boolean => {
                        let checked = values
                            .pointer(&field.pointer)
                            .and_then(Value::as_bool)
                            .unwrap_or(false);
                        initial_values.insert(field.pointer.clone(), Value::Bool(checked));
                        controls.insert(field.pointer.clone(), HostControl::Boolean(checked));
                    }
                    FieldKind::Choice(options) => {
                        let choices = options
                            .iter()
                            .enumerate()
                            .map(|(index, option)| HostChoice {
                                index: index.to_string(),
                                label: match option {
                                    Value::String(text) => {
                                        resolve_localized(&self.plugin, text, &active_locale)
                                    }
                                    _ => option.to_string(),
                                }
                                .into(),
                            })
                            .collect::<Vec<_>>();
                        let state = cx.new(|cx| SelectState::new(choices, None, window, cx));
                        if let Some(index) = options
                            .iter()
                            .position(|option| values.pointer(&field.pointer) == Some(option))
                        {
                            state.update(cx, |state, cx| {
                                state.set_selected_value(&index.to_string(), window, cx)
                            });
                            initial_values.insert(field.pointer.clone(), options[index].clone());
                        }
                        controls.insert(field.pointer.clone(), HostControl::Choice(state));
                    }
                    FieldKind::Secret => {
                        let input = cx.new(|cx| InputState::new(window, cx));
                        input.update(cx, |input, cx| input.set_masked(true, window, cx));
                        let pointer = field.pointer.clone();
                        subscriptions.push(cx.subscribe(
                            &input,
                            move |view: &mut HostFormView, input, event: &InputEvent, cx| {
                                if !matches!(event, InputEvent::Change) || view.secret_loading {
                                    return;
                                }
                                let current = input.read(cx).value();
                                if view
                                    .loaded_secrets
                                    .get(&pointer)
                                    .is_some_and(|saved| saved.as_str() == current.as_ref())
                                {
                                    return;
                                }
                                view.touched_secrets.insert(pointer.clone());
                            },
                        ));
                        controls.insert(field.pointer.clone(), HostControl::Text(input));
                    }
                    FieldKind::Text | FieldKind::Number { .. } => {
                        let value = match values.pointer(&field.pointer) {
                            Some(Value::String(text)) => text.clone(),
                            Some(value) => value.to_string(),
                            None => String::new(),
                        };
                        initial_texts.insert(field.pointer.clone(), value.clone());
                        let input = cx.new(|cx| InputState::new(window, cx).default_value(value));
                        controls.insert(field.pointer.clone(), HostControl::Text(input));
                    }
                }
            }
            let secret_reload = original
                .as_ref()
                .filter(|_| {
                    fields
                        .iter()
                        .any(|field| matches!(field.kind, FieldKind::Secret))
                })
                .map(|host| SecretLoadContext {
                    host: host.clone(),
                    secrets: self.secrets.clone(),
                    executor: self.executor.clone(),
                });
            let mut form_view = HostFormView {
                plugin: self.plugin.clone(),
                name,
                controls,
                fields: fields.clone(),
                loaded_secrets: BTreeMap::new(),
                touched_secrets: BTreeSet::new(),
                secret_reload,
                secret_loading: false,
                secret_load_error: None,
                enabled: true,
                locale: active_locale,
                preferred_locale: self.preferred_locale.clone(),
                initial_kit_locale: self.initial_kit_locale.clone(),
                cancellation: CancellationToken::new(),
                _subscriptions: subscriptions,
            };
            form_view.load_secrets(window, cx);
            form_view
        });
        Ok(Box::new(ExternalHostForm {
            view,
            plugin: self.plugin.clone(),
            type_id: self.type_id.clone(),
            local_type: self.local_type.clone(),
            runtime: self.runtime.clone(),
            original,
            default_group: seed.default_group.clone(),
            values,
            initial_name,
            initial_texts,
            initial_values,
            secrets: self.secrets.clone(),
        }))
    }
}

struct HostFormView {
    plugin: Arc<PreparedPlugin>,
    name: Entity<InputState>,
    controls: BTreeMap<String, HostControl>,
    fields: Vec<FieldSpec>,
    loaded_secrets: BTreeMap<String, Zeroizing<String>>,
    touched_secrets: BTreeSet<String>,
    secret_reload: Option<SecretLoadContext>,
    secret_loading: bool,
    secret_load_error: Option<String>,
    enabled: bool,
    locale: String,
    preferred_locale: String,
    initial_kit_locale: String,
    cancellation: CancellationToken,
    _subscriptions: Vec<Subscription>,
}

impl HostFormView {
    /// Gets the current effective language; synchronizes immediately when the global language changes.
    ///
    /// @author kongweiguang
    fn active_locale(&self) -> String {
        let kit_locale = gpui_kit::component::locale();
        if *kit_locale != self.initial_kit_locale {
            kit_locale.to_string()
        } else {
            self.preferred_locale.clone()
        }
    }

    /// On runtime language switch, refreshes enum dropdown copy in place while preserving the current selection.
    ///
    /// @author kongweiguang
    fn refresh_translations(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        for field in &self.fields {
            let (FieldKind::Choice(options), Some(HostControl::Choice(state))) =
                (&field.kind, self.controls.get(&field.pointer))
            else {
                continue;
            };
            let choices = options
                .iter()
                .enumerate()
                .map(|(index, option)| HostChoice {
                    index: index.to_string(),
                    label: match option {
                        Value::String(text) => resolve_localized(&self.plugin, text, &self.locale),
                        _ => option.to_string(),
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

    /// Before saving or testing, confirms the async secret baseline is ready; explicitly blocks while loading or after load failure,
    /// preventing unknown secret state from producing a silent `Remove` that deletes host Vault credentials.
    ///
    /// @author kongweiguang
    fn ensure_secrets_ready(&self) -> AppResult<()> {
        if self.secret_loading {
            return Err(AppError::conflict("主机秘密仍在加载，请稍候再试"));
        }
        if self.secret_load_error.is_some() {
            return Err(AppError::conflict(
                "主机秘密加载失败，请先重试加载成功后再继续",
            ));
        }
        Ok(())
    }

    /// When the user explicitly clicks retry, clears the `touched_secrets` marker for secret fields still empty,
    /// letting the next successful async receipt refill Vault credentials before starting a new load round.
    ///
    /// @author kongweiguang
    fn retry_load_secrets(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.secret_loading {
            return;
        }
        self.touched_secrets.retain(|pointer| {
            matches!(
                self.controls.get(pointer),
                Some(HostControl::Text(input)) if !input.read(cx).value().is_empty()
            )
        });
        self.load_secrets(window, cx);
    }

    /// Asynchronously echoes back secrets saved in the host Vault; immediately notifies the UI to refresh the loading state on start, and keeps the error banner for
    /// the retry button to show loading feedback. If a field was edited and is still an empty string, skip refilling and do not write into `loaded_secrets`,
    /// preventing a false baseline that would silently delete user credentials.
    ///
    /// @author kongweiguang
    fn load_secrets(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(ctx) = self.secret_reload.clone() else {
            return;
        };
        if self.secret_loading {
            return;
        }
        self.secret_loading = true;
        cx.notify();
        let token = self.cancellation.child_token();
        let window_handle = window.window_handle();
        cx.spawn(async move |this, cx| {
            let result = ctx
                .executor
                .run_cancellable(token, move |cancel| async move {
                    ctx.secrets
                        .load_secrets(&ctx.host.id, ctx.host.configuration.as_ref(), cancel)
                        .await
                })
                .await;
            let _ = cx.update_window(window_handle, |_, window, app| {
                let _ = this.update(app, |view: &mut HostFormView, cx| {
                    view.secret_loading = false;
                    match result {
                        Ok(loaded) => {
                            view.secret_load_error = None;
                            for (pointer, secret) in loaded {
                                let Some(HostControl::Text(input)) = view.controls.get(&pointer)
                                else {
                                    continue;
                                };
                                let touched = view.touched_secrets.contains(&pointer);
                                let current_empty = input.read(cx).value().is_empty();
                                if !touched {
                                    let value = secret.as_str().to_owned();
                                    view.loaded_secrets.insert(pointer, secret);
                                    input.update(cx, |input, cx| {
                                        input.set_value(value, window, cx);
                                    });
                                } else if !current_empty {
                                    view.loaded_secrets.insert(pointer, secret);
                                }
                            }
                        }
                        Err(error) => {
                            if !view.cancellation.is_cancelled() {
                                view.secret_load_error = Some(error.public_message().to_owned());
                            }
                        }
                    }
                    cx.notify();
                });
            });
        })
        .detach();
    }
}

impl Drop for HostFormView {
    /// Cancels unfinished secret refills when closing the plugin host form, and releases zeroized secret baselines.
    /// @author kongweiguang
    fn drop(&mut self) {
        self.cancellation.cancel();
    }
}

impl Render for HostFormView {
    /// The same entity continuously holds input; controls are disabled during async save instead of being replaced;
    /// uniformly uses `ThemeTokens` / `UiMetrics`, in-package `%key%` localization and native `Switch`/`Select` controls.
    ///
    /// @author kongweiguang
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let active_locale = self.active_locale();
        if active_locale != self.locale {
            self.locale = active_locale;
            self.refresh_translations(window, cx);
        }
        let theme = crate::theme::ThemeTokens::current(window, cx).for_workbench();
        let name_label = crate::locale::text("名称", "Name");
        let mut body = div()
            .flex()
            .flex_col()
            .gap(theme.metrics.gap)
            .w_full()
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .child(
                        div()
                            .text_size(theme.text_sm)
                            .font_medium()
                            .text_color(theme.foreground)
                            .child(name_label.clone()),
                    )
                    .child(
                        Input::new(&self.name)
                            .aria_label(name_label)
                            .disabled(!self.enabled)
                            .w_full(),
                    ),
            );
        if let Some(error) = self.secret_load_error.clone() {
            body = body.child(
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
                    .justify_between()
                    .gap(theme.metrics.gap)
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(theme.metrics.gap)
                            .min_w_0()
                            .flex_1()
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
                                    .child(error),
                            ),
                    )
                    .when(self.secret_reload.is_some(), |banner| {
                        banner.child(
                            Button::new("external-host-secret-retry")
                                .small()
                                .ghost()
                                .flex_shrink_0()
                                .label(crate::locale::text("重试", "Retry"))
                                .loading(self.secret_loading)
                                .disabled(!self.enabled || self.secret_loading)
                                .on_click(cx.listener(|view, _, window, cx| {
                                    view.retry_load_secrets(window, cx);
                                })),
                        )
                    }),
            );
        }
        for field in &self.fields {
            let Some(control) = self.controls.get(&field.pointer) else {
                continue;
            };
            let label = resolve_localized(&self.plugin, &field.label, &self.locale);
            let is_secret = matches!(field.kind, FieldKind::Secret);
            let mut row = div().flex().flex_col().gap_1().w_full().child(
                div()
                    .flex()
                    .items_center()
                    .gap(theme.metrics.gap / 2.)
                    .child(
                        div()
                            .text_size(theme.text_sm)
                            .font_medium()
                            .text_color(theme.foreground)
                            .child(label.clone()),
                    )
                    .when(is_secret && self.secret_loading, |header| {
                        header.child(Spinner::new().small().color(theme.muted))
                    }),
            );
            if let Some(description) = &field.description {
                row = row.child(
                    div()
                        .text_size(theme.text_xs)
                        .text_color(theme.muted)
                        .whitespace_normal()
                        .child(resolve_localized(&self.plugin, description, &self.locale)),
                );
            }
            let control_el = match control {
                HostControl::Text(input) => Input::new(input)
                    .aria_label(label)
                    .when(is_secret, |input| {
                        input.mask_toggle().content_type(InputContentType::Password)
                    })
                    .disabled(!self.enabled || (is_secret && self.secret_loading))
                    .w_full()
                    .into_any_element(),
                HostControl::Boolean(checked) => {
                    let pointer = field.pointer.clone();
                    Switch::new(format!("external-host-switch-{}", field.pointer))
                        .checked(*checked)
                        .accessibility_label(label)
                        .disabled(!self.enabled)
                        .on_change(cx.listener(move |view, value: &bool, _, cx| {
                            if let Some(HostControl::Boolean(slot)) =
                                view.controls.get_mut(&pointer)
                            {
                                *slot = *value;
                                cx.notify();
                            }
                        }))
                        .into_any_element()
                }
                HostControl::Choice(state) => Select::new(state)
                    .accessibility_label(label)
                    .disabled(!self.enabled)
                    .w_full()
                    .into_any_element(),
            };
            body = body.child(row.child(control_el));
        }
        body
    }
}

/// Computes the submit action from the echoed secret baseline: unchanged keeps the original reference, cleared removes, new value replaces.
/// @author kongweiguang
fn host_secret_edit(
    value: Zeroizing<String>,
    loaded: Option<&Zeroizing<String>>,
) -> Option<PluginSecretEdit> {
    if let Some(saved) = loaded {
        if value.as_str() == saved.as_str() {
            None
        } else if value.is_empty() {
            Some(PluginSecretEdit::Remove)
        } else {
            Some(PluginSecretEdit::Replace(value))
        }
    } else if value.is_empty() {
        None
    } else {
        Some(PluginSecretEdit::Replace(value))
    }
}

struct ExternalHostForm {
    view: Entity<HostFormView>,
    plugin: Arc<PreparedPlugin>,
    type_id: String,
    local_type: String,
    runtime: Arc<PluginRuntimeService>,
    original: Option<PluginHost>,
    default_group: Option<String>,
    values: Value,
    initial_name: String,
    initial_texts: BTreeMap<String, String>,
    initial_values: BTreeMap<String, Value>,
    secrets: ExternalHostSecretService,
}
impl HostFormInstance for ExternalHostForm {
    /// The host reuses the same view so repaints never drop fields being edited.
    fn view(&self) -> AnyView {
        self.view.clone().into()
    }
    /// Non-secret fields are converted into typed configuration; secret drafts carry only old references or empty placeholders.
    ///
    /// @author kongweiguang
    fn snapshot(&self, cx: &App) -> AppResult<PluginHostDraft> {
        let view = self.view.read(cx);
        let mut values = self.values.clone();
        for field in &view.fields {
            if matches!(field.kind, FieldKind::Secret) {
                continue;
            }
            let control = view
                .controls
                .get(&field.pointer)
                .ok_or_else(|| AppError::invalid("主机表单字段缺失"))?;
            let value = match (&field.kind, control) {
                (FieldKind::Boolean, HostControl::Boolean(checked)) => Value::Bool(*checked),
                (FieldKind::Choice(options), HostControl::Choice(state)) => state
                    .read(cx)
                    .selected_value()
                    .and_then(|index| index.parse::<usize>().ok())
                    .and_then(|index| options.get(index))
                    .cloned()
                    .ok_or_else(|| AppError::invalid("主机选项无效"))?,
                (FieldKind::Number { integer: true }, HostControl::Text(input)) => {
                    let text = input.read(cx).value();
                    parse_integer(text.trim())
                        .ok_or_else(|| AppError::invalid("主机字段类型无效"))?
                }
                (FieldKind::Number { integer: false }, HostControl::Text(input)) => input
                    .read(cx)
                    .value()
                    .trim()
                    .parse::<f64>()
                    .ok()
                    .filter(|value| value.is_finite())
                    .and_then(serde_json::Number::from_f64)
                    .map(Value::Number)
                    .ok_or_else(|| AppError::invalid("主机字段类型无效"))?,
                (_, HostControl::Text(input)) => Value::String(input.read(cx).value().to_string()),
                _ => return Err(AppError::invalid("主机表单控件类型不匹配")),
            };
            set_field(&mut values, &field.segments, value)?;
        }
        let name = view.name.read(cx).value().to_string();
        if name.trim().is_empty() {
            return Err(AppError::invalid("主机名称不能为空"));
        }
        Ok(PluginHostDraft {
            id: self.original.as_ref().map(|host| host.id.clone()),
            provider_id: self.plugin.id.as_str().to_owned(),
            type_id: self.type_id.clone(),
            name,
            group_id: self
                .original
                .as_ref()
                .map_or_else(|| self.default_group.clone(), |host| host.group_id.clone()),
            sort_order: self.original.as_ref().map_or(0, |host| host.sort_order),
            configuration_version: 1,
            configuration: host_configuration_from_json(values)?,
        })
    }
    /// Only captures secrets entered this time; explicitly blocks when secrets are still loading or failed to load, avoiding silent vault deletion.
    ///
    /// @author kongweiguang
    fn begin_prepare(&mut self, cx: &App) -> AppResult<HostFormPrepare> {
        let view = self.view.read(cx);
        view.ensure_secrets_ready()?;
        let mut edits = BTreeMap::new();
        let mut secret_paths = Vec::new();
        for field in &view.fields {
            if matches!(field.kind, FieldKind::Secret) {
                secret_paths.push(field.pointer.clone());
                let Some(HostControl::Text(input)) = view.controls.get(&field.pointer) else {
                    return Err(AppError::invalid("主机秘密字段缺失"));
                };
                let value = Zeroizing::new(input.read(cx).value().to_string());
                if let Some(edit) = host_secret_edit(value, view.loaded_secrets.get(&field.pointer))
                {
                    edits.insert(field.pointer.clone(), edit);
                }
            }
        }
        let secrets = self.secrets.clone();
        let previous = self
            .original
            .as_ref()
            .and_then(|host| host.configuration.clone());
        Ok(Box::new(move |mut draft, cancel| {
            Box::pin(async move {
                let host = draft
                    .id
                    .as_ref()
                    .ok_or_else(|| AppError::invalid("插件主机身份缺失"))?;
                let mut values = serde_json::to_value(&draft.configuration)
                    .map_err(|_| AppError::invalid("插件主机配置无效"))?;
                for path in &secret_paths {
                    if let Some(target) = values.pointer_mut(path) {
                        *target = Value::Null;
                    }
                }
                draft.configuration = secrets
                    .prepare(host, values, previous.as_ref(), edits, cancel)
                    .await?;
                Ok(draft)
            })
        }))
    }
    /// Only plugin forms callable at runtime provide the test entry.
    fn supports_test(&self) -> bool {
        true
    }

    /// Executes the real probe using the same draft and Vault binding; testing never creates secret candidates or saves the host;
    /// explicitly blocks when secrets are not ready or failed loading, preventing empty baselines from causing false deletion or invalid tests.
    ///
    /// @author kongweiguang
    fn begin_test(&mut self, cx: &mut App) -> AppResult<HostFormTest> {
        self.view.read(cx).ensure_secrets_ready()?;
        let draft = self.snapshot(cx)?;
        let view = self.view.read(cx);
        let mut edits = BTreeMap::new();
        let mut values = serde_json::to_value(&draft.configuration)
            .map_err(|_| AppError::invalid("插件主机配置无效"))?;
        for field in &view.fields {
            if matches!(field.kind, FieldKind::Secret) {
                if let Some(target) = values.pointer_mut(&field.pointer) {
                    *target = Value::Null;
                }
                let Some(HostControl::Text(input)) = view.controls.get(&field.pointer) else {
                    return Err(AppError::invalid("主机秘密字段缺失"));
                };
                let secret = Zeroizing::new(input.read(cx).value().to_string());
                if let Some(edit) =
                    host_secret_edit(secret, view.loaded_secrets.get(&field.pointer))
                {
                    edits.insert(field.pointer.clone(), edit);
                }
            }
        }
        let previous = self
            .original
            .as_ref()
            .and_then(|host| host.configuration.clone());
        let host = draft.id.unwrap_or_else(HostId::new);
        let service = self.secrets.clone();
        let runtime = self.runtime.clone();
        let plugin = self.plugin.id.clone();
        let local_type = self.local_type.clone();
        Ok(Box::new(move |cancel| {
            Box::pin(async move {
                let (config, secrets) = service
                    .preview(&host, values, previous.as_ref(), edits, cancel.clone())
                    .await?;
                let params = kerminal_plugin_protocol::HostOperationParams {
                    host_type: local_type,
                    config,
                    secrets: Value::Object(secrets),
                };
                let params = serde_json::to_value(params)
                    .map_err(|_| AppError::invalid("插件主机测试参数无效"))?;
                let response = runtime
                    .call_plugin(
                        plugin,
                        "host.test".into(),
                        params,
                        Instant::now() + Duration::from_secs(60),
                        cancel,
                    )
                    .await?;
                let result: kerminal_plugin_protocol::HostTestResult =
                    serde_json::from_value(response)
                        .map_err(|_| AppError::invalid("插件主机测试结果无效"))?;
                if result.ok {
                    Ok(())
                } else {
                    let message = result
                        .message
                        .as_deref()
                        .map(str::trim)
                        .filter(|text| !text.is_empty());
                    if let Some(business) = message.and_then(|text| {
                        kerminal_application::plugin_ports::PluginBusinessError::new(-32100, text)
                    }) {
                        Err(AppError::infrastructure_with_source(
                            "插件主机测试失败",
                            business,
                        ))
                    } else {
                        Err(AppError::infrastructure("插件主机测试失败"))
                    }
                }
            })
        }))
    }
    /// Contains uncommitted secret input so switching or closing never discards drafts; echoed and unmodified secrets do not count as dirty.
    ///
    /// @author kongweiguang
    fn is_dirty(&self, cx: &App) -> bool {
        let view = self.view.read(cx);
        if view.name.read(cx).value().as_ref() != self.initial_name {
            return true;
        }
        view.fields.iter().any(|field| {
            let Some(control) = view.controls.get(&field.pointer) else {
                return false;
            };
            match (&field.kind, control) {
                (FieldKind::Secret, HostControl::Text(input)) => {
                    let baseline = view
                        .loaded_secrets
                        .get(&field.pointer)
                        .map(|secret| secret.as_str())
                        .unwrap_or("");
                    input.read(cx).value().as_ref() != baseline
                }
                (FieldKind::Boolean, HostControl::Boolean(checked)) => {
                    let baseline = self
                        .initial_values
                        .get(&field.pointer)
                        .and_then(Value::as_bool)
                        .unwrap_or(false);
                    *checked != baseline
                }
                (FieldKind::Choice(options), HostControl::Choice(state)) => {
                    let current = state
                        .read(cx)
                        .selected_value()
                        .and_then(|index| index.parse::<usize>().ok())
                        .and_then(|index| options.get(index));
                    current != self.initial_values.get(&field.pointer)
                }
                (_, HostControl::Text(input)) => {
                    let baseline = self
                        .initial_texts
                        .get(&field.pointer)
                        .map(String::as_str)
                        .unwrap_or("");
                    input.read(cx).value().as_ref() != baseline
                }
                _ => false,
            }
        })
    }
    /// Disables all controls during save, preventing async receipts from overwriting new edits.
    fn set_enabled(&mut self, enabled: bool, _: &mut Window, cx: &mut App) {
        self.view.update(cx, |view, cx| {
            view.enabled = enabled;
            cx.notify();
        });
    }

    /// Focuses the name input when explicitly switching to or opening the host form, for immediate typing.
    ///
    /// @author kongweiguang
    fn focus(&mut self, window: &mut Window, cx: &mut App) {
        let focus = self.view.read(cx).name.read(cx).focus_handle(cx);
        window.focus(&focus, cx);
    }

    /// Acceptance writes reuse the real controls; `$name` denotes the name, others are schema pointers.
    ///
    /// @author kongweiguang
    #[cfg(feature = "right-rail-acceptance")]
    fn acceptance_set_field(
        &mut self,
        path: &str,
        value: &str,
        window: &mut Window,
        cx: &mut App,
    ) -> AppResult<()> {
        if path == "$name" {
            let name = self.view.read(cx).name.clone();
            name.update(cx, |input, cx| {
                input.set_value(value.to_owned(), window, cx)
            });
            self.view.update(cx, |_, cx| cx.notify());
            return Ok(());
        }
        let field = self
            .view
            .read(cx)
            .fields
            .iter()
            .find(|field| field.pointer == path)
            .cloned()
            .ok_or_else(|| AppError::not_found("主机表单字段不存在"))?;
        match &field.kind {
            FieldKind::Boolean => {
                let checked = match value {
                    "true" => true,
                    "false" => false,
                    _ => return Err(AppError::invalid("主机布尔字段值无效")),
                };
                self.view.update(cx, |view, cx| {
                    if let Some(HostControl::Boolean(slot)) = view.controls.get_mut(path) {
                        *slot = checked;
                    }
                    cx.notify();
                });
            }
            FieldKind::Choice(options) => {
                let index = options
                    .iter()
                    .position(|option| {
                        option.as_str() == Some(value) || option.to_string() == value
                    })
                    .ok_or_else(|| AppError::invalid("主机选项无效"))?;
                let Some(HostControl::Choice(state)) =
                    self.view.read(cx).controls.get(path).cloned()
                else {
                    return Err(AppError::not_found("主机表单字段不存在"));
                };
                state.update(cx, |state, cx| {
                    state.set_selected_value(&index.to_string(), window, cx)
                });
                self.view.update(cx, |_, cx| cx.notify());
            }
            _ => {
                let Some(HostControl::Text(input)) = self.view.read(cx).controls.get(path).cloned()
                else {
                    return Err(AppError::not_found("主机表单字段不存在"));
                };
                input.update(cx, |input, cx| {
                    input.set_value(value.to_owned(), window, cx)
                });
                self.view.update(cx, |_, cx| cx.notify());
            }
        }
        Ok(())
    }

    /// Acceptance reads name, field types and current control values; secret fields only report whether filled, never echo plaintext.
    ///
    /// @author kongweiguang
    #[cfg(feature = "right-rail-acceptance")]
    fn acceptance_snapshot(&self, cx: &App) -> AppResult<Value> {
        let view = self.view.read(cx);
        let fields = view
            .fields
            .iter()
            .map(|field| {
                let (kind, filled, value) = match (&field.kind, view.controls.get(&field.pointer)) {
                    (FieldKind::Boolean, Some(HostControl::Boolean(checked))) => {
                        ("boolean", true, Value::Bool(*checked))
                    }
                    (FieldKind::Choice(options), Some(HostControl::Choice(state))) => {
                        let selected = state
                            .read(cx)
                            .selected_value()
                            .and_then(|index| index.parse::<usize>().ok())
                            .and_then(|index| options.get(index))
                            .cloned();
                        (
                            "choice",
                            selected.is_some(),
                            selected.unwrap_or(Value::Null),
                        )
                    }
                    (FieldKind::Secret, Some(HostControl::Text(input))) => {
                        ("secret", !input.read(cx).value().is_empty(), Value::Null)
                    }
                    (kind, Some(HostControl::Text(input))) => {
                        let text = input.read(cx).value().to_string();
                        let kind = match kind {
                            FieldKind::Text => "text",
                            FieldKind::Number { .. } => "number",
                            FieldKind::Boolean => "boolean",
                            FieldKind::Choice(_) => "choice",
                            FieldKind::Secret => "secret",
                        };
                        (kind, !text.is_empty(), Value::String(text))
                    }
                    _ => ("unknown", false, Value::Null),
                };
                json!({
                    "path": field.pointer,
                    "kind": kind,
                    "filled": filled,
                    "value": value,
                })
            })
            .collect::<Vec<_>>();
        Ok(json!({
            "name": view.name.read(cx).value().to_string(),
            "enabled": view.enabled,
            "fields": fields,
        }))
    }
}

#[cfg(test)]
#[path = "../../tests/unit/external_host_form.rs"]
mod tests;
