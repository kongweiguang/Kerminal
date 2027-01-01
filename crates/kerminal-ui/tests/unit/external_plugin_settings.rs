//! The plugin also tests the boundaries regarding how schema projections are applied, as well as how object paths are written to the database.
//!
//! @author kongweiguang

use super::{ExternalSettingsCloseState, FieldKind, collect_fields, set_field};
use serde_json::json;

/// Fields that contain slashes or commas must be escaped using JSON Pointer notation, and cannot be combined with other field strings.
#[test]
fn nested_fields_keep_escaped_json_pointers_and_secret_types() {
    let schema = json!({"type":"object", "properties": {
        "auth/name": {"type":"object", "properties": {
            "api~token": {"type":"string", "x-secret":true},
            "enabled": {"type":"boolean"},
            "mode": {"type":"string", "enum":["one", "two"]}
        }}
    }});
    let mut fields = Vec::new();
    collect_fields(&schema, &mut Vec::new(), &mut fields).unwrap();
    let secret = fields
        .iter()
        .find(|field| field.pointer == "/auth~1name/api~0token")
        .unwrap();
    assert!(matches!(secret.kind, FieldKind::Secret));
    assert!(
        fields
            .iter()
            .any(|field| field.pointer == "/auth~1name/enabled"
                && matches!(field.kind, FieldKind::Boolean))
    );
    assert!(
        fields
            .iter()
            .any(|field| field.pointer == "/auth~1name/mode"
                && matches!(&field.kind, FieldKind::Choice(values) if values.len() == 2))
    );
    let mut document = json!({});
    set_field(&mut document, &secret.segments, json!(null)).unwrap();
    assert_eq!(document.pointer(&secret.pointer), Some(&json!(null)));
}

/// Complex combinations cannot be displayed as forms with missing fields. Additionally, non-object parent nodes cannot be overwritten.
#[test]
fn rejects_unrepresentable_schema_and_preserves_existing_values() {
    for schema in [
        json!({"type":"object", "properties": {"value": {"$ref":"#/defs/value"}}}),
        json!({"type":"object", "properties": {"value": {"oneOf":[{"type":"string"},{"type":"number"}]}}}),
        json!({"type":"object", "additionalProperties":{"type":"string"}, "properties":{}}),
        json!({"type":"object", "properties": {"password": {"type":"number", "x-secret":true}}}),
    ] {
        assert!(collect_fields(&schema, &mut Vec::new(), &mut Vec::new()).is_err());
    }
    let mut document = json!({"nested":"preserve"});
    assert!(set_field(&mut document, &["nested".into(), "value".into()], json!(1)).is_err());
    assert_eq!(document, json!({"nested":"preserve"}));
}

/// Invalid inputs also count as unsaved drafts; only when the user confirms to discard can they pass through the regular draft gate.
#[test]
fn close_requires_an_explicit_discard_for_edited_or_invalid_fields() {
    use ExternalSettingsCloseState as State;

    let clean = State::for_form(false, None, false, false);
    assert_eq!(clean, State::Ready);
    assert!(clean.ensure_allowed(false).is_ok());
    for (dirty, invalid) in [(true, false), (false, true), (true, true)] {
        let state = State::for_form(false, None, dirty, invalid);
        assert_eq!(state, State::UnsavedChanges);
        assert!(state.ensure_allowed(false).is_err());
        assert!(state.ensure_allowed(true).is_ok());
    }
}

/// In-transit saves and unknown receipts cannot be discarded; it is recommended to bypass them. The draft will be re-evaluated only after the read-back is completed.
#[test]
fn close_waits_for_operations_and_mandatory_readback() {
    use ExternalSettingsCloseState as State;
    use kerminal_application::PublicErrorCode;

    let saving = State::for_form(
        true,
        Some(super::SettingsReadbackReason::OutcomeUnknown),
        true,
        true,
    );
    assert_eq!(saving, State::Working);
    assert!(saving.ensure_allowed(true).is_err());

    let conflict = State::for_form(
        false,
        Some(super::SettingsReadbackReason::Conflict),
        true,
        false,
    );
    assert_eq!(conflict, State::ReadbackRequired);
    assert_eq!(
        conflict.ensure_allowed(true).unwrap_err().public_code(),
        PublicErrorCode::Conflict
    );

    let unknown = State::for_form(
        false,
        Some(super::SettingsReadbackReason::OutcomeUnknown),
        true,
        false,
    );
    assert_eq!(unknown, State::OutcomeUnknown);
    assert_eq!(
        unknown.ensure_allowed(true).unwrap_err().public_code(),
        PublicErrorCode::OutcomeUnknown
    );
    assert_eq!(
        State::for_form(false, None, true, false),
        State::UnsavedChanges
    );
    assert!(
        State::for_form(false, None, false, false)
            .ensure_allowed(false)
            .is_ok()
    );
}

/// Even when native plugins don’t have any web resources available, the verified schema must still be used. Any missing declarations will result in an immediate failure.
#[test]
fn native_settings_use_validated_package_schema_without_web_resources() {
    use kerminal_plugin_protocol::{
        ConfigurationSchema, ManifestPolicy, ValidatedPackage, parse_manifest,
    };
    use std::collections::BTreeMap;

    let manifest = json!({
        "schema": 1, "id": "acme.notes", "name": {"en": "Notes"},
        "description": {"en": "Notes"}, "version": "1.0.0", "api": "^1.0",
        "publisher": "acme", "runtime": {"kind": "none"}
    });
    let manifest = parse_manifest(
        &serde_json::to_vec(&manifest).unwrap(),
        ManifestPolicy::ThirdParty,
    )
    .unwrap();
    let schema = ConfigurationSchema::parse(
        br#"{"type":"object","properties":{"showPreview":{"type":"boolean"}}}"#,
    )
    .unwrap();
    let package = ValidatedPackage {
        manifest,
        files: BTreeMap::new(),
        views: BTreeMap::new(),
        configuration_schemas: BTreeMap::from([("schemas/settings.json".into(), schema)]),
    };
    let loaded = super::settings_schema(&package, "schemas/settings.json").unwrap();
    let mut fields = Vec::new();
    collect_fields(&loaded.document, &mut Vec::new(), &mut fields).unwrap();
    assert!(fields.iter().any(|field| field.pointer == "/showPreview"));
    assert!(super::settings_schema(&package, "schemas/missing.json").is_err());
}

/// Click “Submit” after entering the plugin details. Options include: keeping the reference unchanged, clearing and deleting the data, or replacing the existing content.
/// @author kongweiguang
#[test]
fn secret_edit_respects_echoed_baseline_and_direct_edits() {
    use kerminal_application::plugin_settings::PluginSecretEdit;
    use zeroize::Zeroizing;

    let saved = Zeroizing::new("saved-secret".into());
    assert!(super::secret_edit(Zeroizing::new("saved-secret".into()), Some(&saved)).is_none());
    assert!(matches!(
        super::secret_edit(Zeroizing::new(String::new()), Some(&saved)),
        Some(PluginSecretEdit::Remove)
    ));
    assert!(matches!(
        super::secret_edit(Zeroizing::new("replacement".into()), Some(&saved)),
        Some(PluginSecretEdit::Replace(value)) if value.as_str() == "replacement"
    ));
    assert!(matches!(
        super::secret_edit(Zeroizing::new("fresh".into()), None),
        Some(PluginSecretEdit::Replace(value)) if value.as_str() == "fresh"
    ));
    assert!(super::secret_edit(Zeroizing::new(String::new()), None).is_none());
}

/// Both the signed boundary and the upper limit of the u64 range should maintain integer precision. Any inputs that exceed these limits must be rejected.
#[test]
fn integer_input_preserves_full_json_number_range() {
    assert_eq!(
        super::parse_integer("9223372036854775808"),
        Some(json!(9223372036854775808_u64))
    );
    assert_eq!(
        super::parse_integer("18446744073709551615"),
        Some(json!(u64::MAX))
    );
    assert_eq!(
        super::parse_integer("-9223372036854775808"),
        Some(json!(i64::MIN))
    );
    assert!(super::parse_integer("18446744073709551616").is_none());
    assert!(super::parse_integer("-9223372036854775809").is_none());
}

struct InMemorySettingsStore {
    values: std::sync::Mutex<Option<serde_json::Value>>,
    revision: std::sync::Mutex<Option<kerminal_domain::preferences::ConfigRevision>>,
    secrets: std::sync::Mutex<std::collections::BTreeMap<String, zeroize::Zeroizing<String>>>,
    next_secret: std::sync::atomic::AtomicUsize,
}

impl Default for InMemorySettingsStore {
    fn default() -> Self {
        Self {
            values: std::sync::Mutex::new(Some(json!({"name": "alpha"}))),
            revision: std::sync::Mutex::new(Some(
                kerminal_domain::preferences::ConfigRevision::from_sha256("rev-1".into()),
            )),
            secrets: std::sync::Mutex::new(std::collections::BTreeMap::new()),
            next_secret: std::sync::atomic::AtomicUsize::new(1),
        }
    }
}

#[async_trait::async_trait]
impl kerminal_application::plugin_settings::PluginSettingsRepository for InMemorySettingsStore {
    async fn load(
        &self,
        _: &kerminal_domain::plugins::PluginId,
        _: tokio_util::sync::CancellationToken,
    ) -> kerminal_application::AppResult<kerminal_application::plugin_settings::StoredPluginSettings>
    {
        Ok(
            kerminal_application::plugin_settings::StoredPluginSettings {
                values: self.values.lock().unwrap().clone(),
                revision: self.revision.lock().unwrap().clone(),
            },
        )
    }

    async fn save(
        &self,
        _: &kerminal_domain::plugins::PluginId,
        values: serde_json::Value,
        expected: Option<kerminal_domain::preferences::ConfigRevision>,
        _: tokio_util::sync::CancellationToken,
    ) -> kerminal_application::AppResult<kerminal_domain::preferences::ConfigRevision> {
        let mut current_rev = self.revision.lock().unwrap();
        if *current_rev != expected {
            return Err(kerminal_application::AppError::conflict("conflict"));
        }
        *self.values.lock().unwrap() = Some(values);
        let next = kerminal_domain::preferences::ConfigRevision::from_sha256(format!(
            "rev-{}",
            self.next_secret
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
        ));
        *current_rev = Some(next.clone());
        Ok(next)
    }

    async fn delete(
        &self,
        _: &kerminal_domain::plugins::PluginId,
        expected: Option<kerminal_domain::preferences::ConfigRevision>,
        _: tokio_util::sync::CancellationToken,
    ) -> kerminal_application::AppResult<Option<kerminal_domain::preferences::ConfigRevision>> {
        let mut current_rev = self.revision.lock().unwrap();
        if *current_rev != expected {
            return Err(kerminal_application::AppError::conflict("conflict"));
        }
        *self.values.lock().unwrap() = None;
        *current_rev = None;
        Ok(None)
    }
}

#[async_trait::async_trait]
impl kerminal_application::plugin_settings::PluginStateRepository for InMemorySettingsStore {
    async fn get(
        &self,
        _: &kerminal_domain::plugins::PluginId,
        _: tokio_util::sync::CancellationToken,
    ) -> kerminal_application::AppResult<Option<serde_json::Value>> {
        Ok(None)
    }

    async fn set(
        &self,
        _: &kerminal_domain::plugins::PluginId,
        _: serde_json::Value,
        _: tokio_util::sync::CancellationToken,
    ) -> kerminal_application::AppResult<()> {
        Ok(())
    }

    async fn delete_data(
        &self,
        _: &kerminal_domain::plugins::PluginId,
        _: tokio_util::sync::CancellationToken,
    ) -> kerminal_application::AppResult<()> {
        Ok(())
    }
}

#[async_trait::async_trait]
impl kerminal_application::plugin_settings::PluginSecretRepository for InMemorySettingsStore {
    async fn create_setting(
        &self,
        _: &kerminal_domain::plugins::PluginId,
        _: &str,
        secret: zeroize::Zeroizing<String>,
        _: tokio_util::sync::CancellationToken,
    ) -> kerminal_application::AppResult<String> {
        let reference = format!(
            "vault://setting-{}",
            self.next_secret
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
        );
        self.secrets
            .lock()
            .unwrap()
            .insert(reference.clone(), secret);
        Ok(reference)
    }

    async fn read_setting(
        &self,
        _: &kerminal_domain::plugins::PluginId,
        _: &str,
        reference: &str,
        _: tokio_util::sync::CancellationToken,
    ) -> kerminal_application::AppResult<zeroize::Zeroizing<String>> {
        self.secrets
            .lock()
            .unwrap()
            .get(reference)
            .cloned()
            .ok_or_else(|| kerminal_application::AppError::not_found("secret"))
    }

    async fn get(
        &self,
        _: &kerminal_domain::plugins::PluginId,
        _: &str,
        _: tokio_util::sync::CancellationToken,
    ) -> kerminal_application::AppResult<Option<zeroize::Zeroizing<String>>> {
        Ok(None)
    }

    async fn set(
        &self,
        _: &kerminal_domain::plugins::PluginId,
        _: &str,
        _: zeroize::Zeroizing<String>,
        _: tokio_util::sync::CancellationToken,
    ) -> kerminal_application::AppResult<()> {
        Ok(())
    }

    async fn delete(
        &self,
        _: &kerminal_domain::plugins::PluginId,
        _: &str,
        _: tokio_util::sync::CancellationToken,
    ) -> kerminal_application::AppResult<bool> {
        Ok(false)
    }

    async fn delete_all(
        &self,
        _: &kerminal_domain::plugins::PluginId,
        _: tokio_util::sync::CancellationToken,
    ) -> kerminal_application::AppResult<()> {
        Ok(())
    }
}

/// When setting up forms independently, it is necessary to pre-create controls before the initial
/// launch to avoid layout inconsistencies. After secret input clears the baseline, the dirty state
/// must be resolved. After saving successfully, existing controls should be synchronized in place
/// without destroying the entities or losing the input focus.
///
/// @author kongweiguang
#[gpui_kit::test]
fn settings_form_prebuilds_controls_clears_reverted_secret_dirty_and_preserves_focus_on_save(
    app: &mut gpui_kit::TestAppContext,
) {
    use gpui_kit::{AppContext as _, component::input::InputEvent};
    use kerminal_application::{
        ApplicationTaskExecutor, plugin_ports::PreparedPlugin,
        plugin_settings::PluginSettingsService,
    };
    use kerminal_domain::plugins::{PluginId, PluginVersion};
    use kerminal_plugin_protocol::{
        ConfigurationSchema, ManifestPolicy, ValidatedPackage, parse_manifest,
    };
    use std::{cell::RefCell, collections::BTreeMap, path::PathBuf, rc::Rc, sync::Arc};

    let runtime_guard = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let executor = ApplicationTaskExecutor::new(runtime_guard.handle().clone());
    let manifest_json = json!({
        "schema": 1, "id": "acme.notes", "name": {"en": "Notes"},
        "description": {"en": "Notes"}, "version": "1.0.0", "api": "^1.0",
        "publisher": "acme", "runtime": {"kind": "none"},
        "contributes": {"settings": {"schema": "schemas/settings.json"}}
    });
    let manifest = parse_manifest(
        &serde_json::to_vec(&manifest_json).unwrap(),
        ManifestPolicy::ThirdParty,
    )
    .unwrap();
    let schema = ConfigurationSchema::parse(
        br#"{"type":"object","properties":{"name":{"type":"string"},"token":{"type":"string","x-secret":true}}}"#,
    )
    .unwrap();
    let prepared = Arc::new(PreparedPlugin {
        id: PluginId::parse("acme.notes").unwrap(),
        version: PluginVersion::parse("1.0.0").unwrap(),
        directory: PathBuf::from("fixture"),
        package: Arc::new(ValidatedPackage {
            manifest,
            files: BTreeMap::new(),
            views: BTreeMap::new(),
            configuration_schemas: BTreeMap::from([(
                "schemas/settings.json".into(),
                schema.clone(),
            )]),
        }),
        native_views: BTreeMap::new(),
        localizations: BTreeMap::new(),
        resources: BTreeMap::new(),
    });
    let mut fields = Vec::new();
    collect_fields(&schema.document, &mut Vec::new(), &mut fields).unwrap();
    let store = Arc::new(InMemorySettingsStore::default());
    let service = PluginSettingsService::new(store.clone(), store.clone(), store);

    app.update(crate::init);
    let slot = Rc::new(RefCell::new(None));
    let mounted = slot.clone();
    let (_, visual) = app.add_window_view(move |window, cx| {
        let form = cx.new(|cx| {
            super::SettingsForm::new(
                prepared, schema, fields, service, executor, true, window, cx,
            )
        });
        *mounted.borrow_mut() = Some(form.clone());
        gpui_kit::base::Root::new(form, window, cx)
    });
    let form = slot.borrow_mut().take().unwrap();
    let (name_id, token_id) = visual.update(|_, cx| {
        let read = form.read(cx);
        assert!(read.standalone);
        let name_id = match &read.controls["/name"] {
            super::Control::Text(input) => input.entity_id(),
            _ => panic!("expected text control"),
        };
        let token_id = match &read.controls["/token"] {
            super::Control::Text(input) => input.entity_id(),
            _ => panic!("expected secret control"),
        };
        (name_id, token_id)
    });

    for _ in 0..8 {
        runtime_guard.block_on(async { tokio::task::yield_now().await });
        visual.run_until_parked();
    }

    visual.update(|window, cx| {
        let read = form.read(cx);
        assert!(read.snapshot.is_some());
        assert!(!read.dirty);
        let super::Control::Text(token_input) = &read.controls["/token"] else {
            panic!("expected secret control");
        };
        let token_input = token_input.clone();
        token_input.update(cx, |input, cx| {
            input.set_value("temp-secret", window, cx);
            cx.emit(InputEvent::Change);
        });
    });
    visual.run_until_parked();
    visual.update(|window, cx| {
        assert!(form.read(cx).dirty);
        let super::Control::Text(token_input) = &form.read(cx).controls["/token"] else {
            panic!("expected secret control");
        };
        let token_input = token_input.clone();
        token_input.update(cx, |input, cx| {
            input.set_value("", window, cx);
            cx.emit(InputEvent::Change);
        });
    });
    visual.run_until_parked();
    visual.update(|window, cx| {
        use gpui_kit::Focusable as _;
        assert!(
            !form.read(cx).dirty,
            "clearing secret input back to empty baseline must clear dirty"
        );
        let super::Control::Text(name_input) = &form.read(cx).controls["/name"] else {
            panic!("expected name control");
        };
        let name_input = name_input.clone();
        let focus = name_input.read(cx).focus_handle(cx);
        window.focus(&focus, cx);
        name_input.update(cx, |input, cx| {
            input.set_value("beta", window, cx);
            cx.emit(InputEvent::Change);
        });
    });
    visual.run_until_parked();
    visual.update(|_, cx| {
        assert!(form.read(cx).dirty);
        form.update(cx, |form, cx| form.save(cx));
    });
    for _ in 0..8 {
        runtime_guard.block_on(async { tokio::task::yield_now().await });
        visual.run_until_parked();
    }
    visual.update(|window, cx| {
        use gpui_kit::Focusable as _;
        let read = form.read(cx);
        assert!(!read.dirty);
        let super::Control::Text(name_input) = &read.controls["/name"] else {
            panic!("expected name control");
        };
        let super::Control::Text(token_input) = &read.controls["/token"] else {
            panic!("expected token control");
        };
        assert_eq!(name_input.entity_id(), name_id);
        assert_eq!(token_input.entity_id(), token_id);
        assert!(name_input.read(cx).focus_handle(cx).is_focused(window));
        assert_eq!(name_input.read(cx).value().as_ref(), "beta");

        // In the busy/require_readback/snapshot.is_none state, control events must not contaminate the draft or dirty states of the system.
        let name_input = name_input.clone();
        form.update(cx, |form, _| {
            form.require_readback = Some(super::SettingsReadbackReason::Conflict);
        });
        name_input.update(cx, |input, cx| {
            input.set_value("blocked-edit", window, cx);
            cx.emit(InputEvent::Change);
        });
    });
    visual.run_until_parked();
    visual.update(|_, cx| {
        let read = form.read(cx);
        assert_eq!(read.draft["name"], json!("beta"));
        assert!(!read.dirty);
    });
}
