//! The external host’s automatic form rejects schemas that cannot be reliably edited.
//! @author kongweiguang

use super::{collect_fields, validate_host_form_schema};
use serde_json::json;

/// Combination, reference, and dynamic objects must be explicitly rejected to prevent unlisted fields from being silently overwritten.
#[test]
fn unsupported_host_schema_is_rejected() {
    for schema in [
        json!({"type":"object","properties":{"x":{"$ref":"#/$defs/x"}}}),
        json!({"type":"object","properties":{"x":{"oneOf":[{"type":"string"},{"type":"number"}]}}}),
        json!({"type":"object","properties":{},"unevaluatedProperties":false}),
        json!({"type":"object","properties":{},"additionalProperties":true}),
        json!({"type":"object","properties":{"x":{"type":"object","x-secret":true,"properties":{"v":{"type":"string"}}}}}),
    ] {
        assert!(
            validate_host_form_schema(&schema)
                .and_then(|_| collect_fields(&schema, &mut Vec::new(), &mut Vec::new()))
                .is_err()
        );
    }
}

/// Both ordinary static strings and secret fields are still supported. There is no requirement for explicitly declaring any properties or policies.
#[test]
fn static_host_schema_is_supported() {
    let schema = json!({"type":"object","properties":{"url":{"type":"string"},"token":{"type":"string","x-secret":true}}});
    validate_host_form_schema(&schema).unwrap();
    let mut fields = Vec::new();
    collect_fields(&schema, &mut Vec::new(), &mut fields).unwrap();
    assert_eq!(fields.len(), 2);
}

struct StubProcessPort;

#[async_trait::async_trait]
impl kerminal_application::plugin_ports::PluginProcessPort for StubProcessPort {
    fn register_host_router(
        &self,
        _: std::sync::Weak<dyn kerminal_application::plugin_ports::PluginHostRouter>,
    ) -> kerminal_application::AppResult<()> {
        Ok(())
    }

    fn state(
        &self,
        _: &kerminal_domain::plugins::PluginId,
    ) -> kerminal_application::AppResult<kerminal_domain::plugins::PluginRuntimeState> {
        Ok(kerminal_domain::plugins::PluginRuntimeState::Ready { generation: 1 })
    }

    async fn activate(
        &self,
        _: &kerminal_domain::plugins::PluginId,
        _: std::time::Instant,
    ) -> kerminal_application::AppResult<u64> {
        Ok(1)
    }

    async fn call(
        &self,
        _: &kerminal_domain::plugins::PluginId,
        _: u64,
        _: &str,
        _: serde_json::Value,
        _: std::time::Instant,
        _: tokio_util::sync::CancellationToken,
    ) -> kerminal_application::AppResult<serde_json::Value> {
        Err(kerminal_application::AppError::unsupported("unused"))
    }

    async fn notify(
        &self,
        _: &kerminal_domain::plugins::PluginId,
        _: u64,
        _: &str,
        _: serde_json::Value,
        _: std::time::Instant,
    ) -> kerminal_application::AppResult<()> {
        Ok(())
    }

    fn subscribe(
        &self,
    ) -> tokio::sync::broadcast::Receiver<kerminal_application::plugin_ports::PluginProcessMessage>
    {
        tokio::sync::broadcast::channel(1).1
    }

    async fn shutdown_until(&self, _: std::time::Instant) -> kerminal_application::AppResult<()> {
        Ok(())
    }
}

struct StubHostApi;

#[async_trait::async_trait]
impl kerminal_application::plugin_ports::PluginHostApi for StubHostApi {
    async fn invoke(
        &self,
        _: &kerminal_domain::plugins::PluginId,
        _: u64,
        _: Option<&kerminal_application::plugin_ports::PluginViewIdentity>,
        _: &str,
        _: serde_json::Value,
        _: tokio_util::sync::CancellationToken,
    ) -> Result<serde_json::Value, kerminal_application::plugin_ports::PluginHostError> {
        Err(kerminal_application::plugin_ports::PluginHostError {
            code: kerminal_plugin_protocol::error_code::INTERNAL_ERROR,
            message: "unused".into(),
        })
    }
}

struct FailingSecretVault;

#[async_trait::async_trait]
impl kerminal_application::plugin_settings::PluginSecretRepository for FailingSecretVault {
    async fn create_setting(
        &self,
        _: &kerminal_domain::plugins::PluginId,
        _: &str,
        _: zeroize::Zeroizing<String>,
        _: tokio_util::sync::CancellationToken,
    ) -> kerminal_application::AppResult<String> {
        Err(kerminal_application::AppError::infrastructure(
            "vault locked",
        ))
    }

    async fn read_setting(
        &self,
        _: &kerminal_domain::plugins::PluginId,
        _: &str,
        _: &str,
        _: tokio_util::sync::CancellationToken,
    ) -> kerminal_application::AppResult<zeroize::Zeroizing<String>> {
        Err(kerminal_application::AppError::infrastructure(
            "vault locked",
        ))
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

struct SwitchableSecretVault {
    fail_reads: std::sync::atomic::AtomicBool,
    secret_value: String,
}

impl SwitchableSecretVault {
    fn new(secret_value: &str) -> Self {
        Self {
            fail_reads: std::sync::atomic::AtomicBool::new(true),
            secret_value: secret_value.to_owned(),
        }
    }
}

#[async_trait::async_trait]
impl kerminal_application::plugin_settings::PluginSecretRepository for SwitchableSecretVault {
    async fn create_setting(
        &self,
        _: &kerminal_domain::plugins::PluginId,
        _: &str,
        _: zeroize::Zeroizing<String>,
        _: tokio_util::sync::CancellationToken,
    ) -> kerminal_application::AppResult<String> {
        Ok("vault://new".into())
    }

    async fn read_setting(
        &self,
        _: &kerminal_domain::plugins::PluginId,
        _: &str,
        _: &str,
        _: tokio_util::sync::CancellationToken,
    ) -> kerminal_application::AppResult<zeroize::Zeroizing<String>> {
        if self.fail_reads.load(std::sync::atomic::Ordering::SeqCst) {
            return Err(kerminal_application::AppError::infrastructure(
                "vault locked",
            ));
        }
        Ok(zeroize::Zeroizing::new(self.secret_value.clone()))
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

fn host_form_fixture(
    executor: kerminal_application::ApplicationTaskExecutor,
    locale: &str,
) -> super::ExternalHostFormFactory {
    host_form_fixture_with_vault(executor, locale, std::sync::Arc::new(FailingSecretVault))
}

fn host_form_fixture_with_vault(
    executor: kerminal_application::ApplicationTaskExecutor,
    locale: &str,
    vault: std::sync::Arc<dyn kerminal_application::plugin_settings::PluginSecretRepository>,
) -> super::ExternalHostFormFactory {
    use kerminal_application::{
        plugin_ports::PreparedPlugin, plugin_runtime::PluginRuntimeService,
    };
    use kerminal_domain::plugins::{PluginId, PluginVersion};
    use kerminal_plugin_protocol::{
        ConfigurationSchema, ManifestPolicy, ValidatedPackage, parse_manifest,
    };
    use std::{collections::BTreeMap, path::PathBuf, sync::Arc};

    let manifest_json = json!({
        "schema": 1,
        "id": "acme.tunnel",
        "name": {"en": "Tunnel"},
        "description": {"en": "Tunnel"},
        "version": "1.0.0",
        "api": "^1.0",
        "publisher": "acme",
        "runtime": {"kind": "none"},
        "contributes": {
            "host_types": [{
                "id": "tunnel",
                "title": "%host_title%",
                "schema": "schemas/host.json"
            }]
        }
    });
    let manifest = parse_manifest(
        &serde_json::to_vec(&manifest_json).unwrap(),
        ManifestPolicy::ThirdParty,
    )
    .unwrap();
    let schema = ConfigurationSchema::parse(
        br#"{
            "type": "object",
            "properties": {
                "enabled": {"type": "boolean", "title": "%enabled_label%", "description": "%enabled_desc%", "default": false},
                "mode": {"type": "string", "title": "%mode_label%", "enum": ["%opt_fast%", "%opt_safe%"], "default": "%opt_fast%"},
                "port": {"type": "integer", "title": "Port", "default": 443},
                "token": {"type": "string", "title": "Token", "x-secret": true}
            }
        }"#,
    )
    .unwrap();
    let localizations = BTreeMap::from([
        (
            "en".to_owned(),
            BTreeMap::from([
                ("host_title".to_owned(), "Tunnel Host".to_owned()),
                ("enabled_label".to_owned(), "Enable Tunnel".to_owned()),
                ("enabled_desc".to_owned(), "Start automatically".to_owned()),
                ("mode_label".to_owned(), "Mode".to_owned()),
                ("opt_fast".to_owned(), "Fast".to_owned()),
                ("opt_safe".to_owned(), "Safe".to_owned()),
            ]),
        ),
        (
            "zh-CN".to_owned(),
            BTreeMap::from([
                ("host_title".to_owned(), "隧道主机".to_owned()),
                ("enabled_label".to_owned(), "启用隧道".to_owned()),
                ("enabled_desc".to_owned(), "连接后自动启动".to_owned()),
                ("mode_label".to_owned(), "模式".to_owned()),
                ("opt_fast".to_owned(), "快速".to_owned()),
                ("opt_safe".to_owned(), "安全".to_owned()),
            ]),
        ),
    ]);
    let prepared = Arc::new(PreparedPlugin {
        id: PluginId::parse("acme.tunnel").unwrap(),
        version: PluginVersion::parse("1.0.0").unwrap(),
        directory: PathBuf::from("fixture"),
        package: Arc::new(ValidatedPackage {
            manifest,
            files: BTreeMap::new(),
            views: BTreeMap::new(),
            configuration_schemas: BTreeMap::from([("schemas/host.json".into(), schema)]),
        }),
        native_views: BTreeMap::new(),
        localizations,
        resources: BTreeMap::new(),
    });
    let runtime = PluginRuntimeService::new(
        Vec::new(),
        Arc::new(StubProcessPort),
        Arc::new(StubHostApi),
        executor.clone(),
    )
    .unwrap();
    super::ExternalHostFormFactory::new(prepared, "tunnel", vault, runtime, executor, locale)
        .unwrap()
}

/// The external host form must convert boolean/enumerated fields into checkboxes and drop-down
/// menus. The localization text for `%key%` should be correctly parsed. It also supports the input
/// of focus names for `HostFormInstance::focus`, and displays visible error messages in case of
/// secret loading failures.
///
/// @author kongweiguang
#[gpui_kit::test]
fn host_form_upgrades_switch_select_focus_and_surfaces_secret_errors(
    app: &mut gpui_kit::TestAppContext,
) {
    use super::HostFormFactory as _;
    use gpui_kit::Focusable as _;
    use kerminal_application::{ApplicationTaskExecutor, connections::host_types::PluginHost};
    use kerminal_domain::{identity::HostId, preferences::ConfigRevision};
    use std::{cell::RefCell, rc::Rc};

    let runtime_guard = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let executor = ApplicationTaskExecutor::new(runtime_guard.handle().clone());
    let factory = host_form_fixture(executor, "zh-CN");
    assert_eq!(
        super::resolve_localized(&factory.plugin, &factory.raw_title, "zh-CN"),
        "隧道主机"
    );

    let original = PluginHost {
        id: HostId::new(),
        provider_id: "acme.tunnel".into(),
        type_id: "acme.tunnel/tunnel".into(),
        name: "My Tunnel".into(),
        group_id: None,
        sort_order: 0,
        configuration_version: 1,
        configuration: Some(
            toml::from_str(
                "enabled = false\nmode = \"%opt_fast%\"\nport = 443\ntoken = \"vault://broken\"",
            )
            .unwrap(),
        ),
        runtime_available: true,
        revision: ConfigRevision::from_sha256("rev-1".into()),
    };
    let seed = super::HostFormSeed {
        original: Some(original),
        default_group: None,
    };

    app.update(crate::init);
    let slot: Rc<RefCell<Option<Box<dyn super::HostFormInstance>>>> = Rc::new(RefCell::new(None));
    let mounted = slot.clone();
    let (_, visual) = app.add_window_view(move |window, cx| {
        let instance = factory.create(&seed, window, cx).unwrap();
        let view = instance.view();
        *mounted.borrow_mut() = Some(instance);
        gpui_kit::base::Root::new(view, window, cx)
    });
    let mut form = slot.borrow_mut().take().unwrap();
    for _ in 0..8 {
        runtime_guard.block_on(async { tokio::task::yield_now().await });
        visual.run_until_parked();
    }

    visual.update(|window, cx| {
        form.focus(window, cx);
        let view = form
            .view()
            .downcast::<super::HostFormView>()
            .expect("host form view");
        let read = view.read(cx);
        assert!(read.name.read(cx).focus_handle(cx).is_focused(window));
        assert!(read.secret_load_error.is_some());
        assert!(!read.secret_loading);
        assert!(!form.is_dirty(cx));
        assert_eq!(
            super::resolve_localized(&read.plugin, "%enabled_desc%", "zh-CN"),
            "连接后自动启动"
        );
        assert_eq!(
            super::resolve_localized(&read.plugin, "%enabled_desc%", "en"),
            "Start automatically"
        );
        assert_eq!(
            super::resolve_localized(&read.plugin, "%opt_safe%", "zh-CN"),
            "安全"
        );
        assert_eq!(
            super::resolve_localized(&read.plugin, "%opt_safe%", "en"),
            "Safe"
        );
        let mode_state = match &read.controls["/mode"] {
            super::HostControl::Choice(state) => state.clone(),
            _ => panic!("expected select control for mode"),
        };
        assert_eq!(
            mode_state.read(cx).selected_value().map(String::as_str),
            Some("0")
        );
        mode_state.update(cx, |state, cx| {
            state.set_selected_value(&"1".to_owned(), window, cx);
        });
        assert_eq!(
            mode_state.read(cx).selected_value().map(String::as_str),
            Some("1")
        );
        assert!(form.is_dirty(cx));
        assert!(matches!(
            view.read(cx).controls.get("/enabled"),
            Some(super::HostControl::Boolean(false))
        ));

        view.update(cx, |view, _| {
            if let Some(super::HostControl::Boolean(checked)) = view.controls.get_mut("/enabled") {
                *checked = true;
            }
        });
        assert!(form.is_dirty(cx));
        let draft = form.snapshot(cx).unwrap();
        let config = serde_json::to_value(&draft.configuration).unwrap();
        assert_eq!(config["enabled"], json!(true));
        assert_eq!(config["mode"], json!("%opt_safe%"));
        assert_eq!(config["port"], json!(443));
    });
}

/// Failed to load secrets asynchronously, or the loading process is interrupted. In such cases,
/// saving and testing must be abandoned. When a field is marked as edited, but the input remains
/// empty, the asynchronous notification should prevent the old secrets from being written to
/// `loaded_secrets`, thereby avoiding silent `Remove` errors. If a retry attempt is made
/// explicitly, the `touched_secrets` values associated with empty fields will be cleared, and all
/// saved credentials will be restored properly.
///
/// @author kongweiguang
#[gpui_kit::test]
fn host_form_secret_load_failure_and_retry_never_produce_silent_remove(
    app: &mut gpui_kit::TestAppContext,
) {
    use super::HostFormFactory as _;
    use kerminal_application::{
        ApplicationTaskExecutor, PublicErrorCode, connections::host_types::PluginHost,
    };
    use kerminal_domain::{identity::HostId, preferences::ConfigRevision};
    use std::{
        cell::RefCell,
        rc::Rc,
        sync::{Arc, atomic::Ordering},
    };
    use zeroize::Zeroizing;

    let runtime_guard = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let executor = ApplicationTaskExecutor::new(runtime_guard.handle().clone());
    let vault = Arc::new(SwitchableSecretVault::new("vault-secret-1"));
    let factory = host_form_fixture_with_vault(executor, "zh-CN", vault.clone());

    let original = PluginHost {
        id: HostId::new(),
        provider_id: "acme.tunnel".into(),
        type_id: "acme.tunnel/tunnel".into(),
        name: "My Tunnel".into(),
        group_id: None,
        sort_order: 0,
        configuration_version: 1,
        configuration: Some(
            toml::from_str(
                "enabled = false\nmode = \"%opt_fast%\"\nport = 443\ntoken = \"vault://existing\"",
            )
            .unwrap(),
        ),
        runtime_available: true,
        revision: ConfigRevision::from_sha256("rev-1".into()),
    };
    let seed = super::HostFormSeed {
        original: Some(original),
        default_group: None,
    };

    app.update(crate::init);
    let slot: Rc<RefCell<Option<Box<dyn super::HostFormInstance>>>> = Rc::new(RefCell::new(None));
    let mounted = slot.clone();
    let (_, visual) = app.add_window_view(move |window, cx| {
        let instance = factory.create(&seed, window, cx).unwrap();
        let view = instance.view();
        *mounted.borrow_mut() = Some(instance);
        gpui_kit::base::Root::new(view, window, cx)
    });
    let mut form = slot.borrow_mut().take().unwrap();
    for _ in 0..8 {
        runtime_guard.block_on(async { tokio::task::yield_now().await });
        visual.run_until_parked();
    }

    // 1. When the secret loading fails, both begin_prepare and begin_test must be explicitly blocked, and the database cannot be silently deleted.
    visual.update(|_, cx| {
        let view = form
            .view()
            .downcast::<super::HostFormView>()
            .expect("host form view");
        assert!(view.read(cx).secret_load_error.is_some());
        assert_eq!(
            form.begin_prepare(cx).err().map(|e| e.public_code()),
            Some(PublicErrorCode::Conflict)
        );
        assert_eq!(
            form.begin_test(cx).err().map(|e| e.public_code()),
            Some(PublicErrorCode::Conflict)
        );

        // During the simulation loading process, it is also necessary to block any attempts at submission or testing.
        view.update(cx, |view, _| view.secret_loading = true);
        assert_eq!(
            form.begin_prepare(cx).err().map(|e| e.public_code()),
            Some(PublicErrorCode::Conflict)
        );
        assert_eq!(
            form.begin_test(cx).err().map(|e| e.public_code()),
            Some(PublicErrorCode::Conflict)
        );
        view.update(cx, |view, _| {
            view.secret_loading = false;
            view.touched_secrets.insert("/token".to_owned());
        });
    });

    // 2. Allow vault access to reading operations. When triggering load_secrets directly, since
    // /token has been marked as “touched” but still contains an empty string, it is necessary to
    // skip the backup process and never write anything into loaded_secrets. This prevents the
    // creation of false “Remove” baseline states.
    vault.fail_reads.store(false, Ordering::SeqCst);
    visual.update(|window, cx| {
        let view = form
            .view()
            .downcast::<super::HostFormView>()
            .expect("host form view");
        view.update(cx, |view, cx| {
            view.load_secrets(window, cx);
            assert!(
                view.secret_load_error.is_some(),
                "重试加载启动时应保留错误横幅以展示按钮 loading 状态"
            );
            assert!(view.secret_loading);
        });
    });
    for _ in 0..8 {
        runtime_guard.block_on(async { tokio::task::yield_now().await });
        visual.run_until_parked();
    }
    visual.update(|_, cx| {
        let view = form
            .view()
            .downcast::<super::HostFormView>()
            .expect("host form view");
        let read = view.read(cx);
        assert!(read.secret_load_error.is_none());
        assert!(!read.secret_loading);
        assert!(
            !read.loaded_secrets.contains_key("/token"),
            "被 touched 且仍为空串的秘密绝不能写入 loaded_secrets 造成虚假 Remove"
        );
        assert!(
            super::host_secret_edit(
                Zeroizing::new(String::new()),
                read.loaded_secrets.get("/token")
            )
            .is_none()
        );
    });

    // 3. Explicit click to retry (retry_load_secrets) will clear the touched_secrets fields that contain empty strings, and correctly restore the credentials.
    visual.update(|window, cx| {
        let view = form
            .view()
            .downcast::<super::HostFormView>()
            .expect("host form view");
        view.update(cx, |view, cx| view.retry_load_secrets(window, cx));
    });
    for _ in 0..8 {
        runtime_guard.block_on(async { tokio::task::yield_now().await });
        visual.run_until_parked();
    }
    visual.update(|_, cx| {
        let view = form
            .view()
            .downcast::<super::HostFormView>()
            .expect("host form view");
        let read = view.read(cx);
        assert_eq!(
            read.loaded_secrets.get("/token").map(|s| s.as_str()),
            Some("vault-secret-1")
        );
        let super::HostControl::Text(input) = &read.controls["/token"] else {
            panic!("expected token input");
        };
        assert_eq!(input.read(cx).value().as_ref(), "vault-secret-1");
        assert!(!form.is_dirty(cx));
        assert!(form.begin_prepare(cx).is_ok());
    });
}
