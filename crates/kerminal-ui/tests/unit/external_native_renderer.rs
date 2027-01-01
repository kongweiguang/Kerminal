//! It has been verified that the cached identities are not overwritten by those of sibling items or items arranged in a different order.
//! @author kongweiguang

use std::collections::BTreeMap;

use kerminal_plugin_protocol::runtime::{ViewFetchSort, ViewSortDirection};

use super::{CollectionQuery, collection_cache_key};

/// Only those actual new values that have been confirmed can trigger any actions. Controls cannot pretend to be user interactions.
#[gpui_kit::test]
fn select_on_change_ignores_synchronization_and_dispatches_confirmed_value(
    app: &mut gpui_kit::TestAppContext,
) {
    use gpui_kit::component::select::SelectEvent;
    use kerminal_application::{ApplicationTaskExecutor, plugin_ports::PluginViewIdentity};
    use serde_json::json;
    use std::{cell::RefCell, rc::Rc, sync::Arc};

    let runtime_guard = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let prepared = pending_open_plugin();
    let identity = PluginViewIdentity {
        plugin: prepared.id.clone(),
        view: "main".into(),
        instance: "on-change".into(),
        generation: 1,
    };
    let view = Arc::new(kerminal_plugin_protocol::native::parse_native_view(
        br#"{"schema":1,"data":{"address":"a","options":[{"label":"A","value":"a"},{"label":"B","value":"b"}]},"root":{"type":"input","bind":"address","select_options":"$options","on_change":"changed"}}"#,
    ).unwrap());
    let backend = Arc::new(PendingOpenRuntime::default());
    let config = super::NativeRendererConfig {
        prepared,
        view,
        identity,
        scope: json!({}),
        saved_state: None,
        initial_data: None,
        runtime: backend.clone(),
        executor: ApplicationTaskExecutor::new(runtime_guard.handle().clone()),
        locale: "en".into(),
        content_identity: None,
        embedded_form: None,
    };
    app.update(crate::init);
    let slot = Rc::new(RefCell::new(None));
    let mounted = slot.clone();
    let (_, visual) = app.add_window_view(move |window, cx| {
        let renderer = super::NativeRenderer::mount(config, window, cx).unwrap();
        *mounted.borrow_mut() = Some(renderer.clone());
        gpui_kit::base::Root::new(renderer, window, cx)
    });
    let renderer = slot.borrow_mut().take().unwrap();
    visual.update(|window, cx| {
        renderer.update(cx, |renderer, cx| {
            renderer.process_generation = Some(1);
            renderer.status = super::OpenStatus::Ready;
            renderer.edit_field("address", json!("b"), cx);
            renderer.sync_controls(window, cx);
        })
    });
    visual.run_until_parked();
    runtime_guard.block_on(async { tokio::task::yield_now().await });
    assert!(backend.actions.lock().unwrap().is_empty());
    visual.update(|_, cx| {
        renderer.update(cx, |renderer, cx| {
            let super::FieldControl::Select { state, .. } = &renderer.fields["root"] else {
                panic!("expected select")
            };
            assert_eq!(
                state.read(cx).selected_value().map(String::as_str),
                Some("b")
            );
            state.update(cx, |_, cx| {
                cx.emit(SelectEvent::Confirm(Some("a".to_owned())))
            });
        })
    });
    visual.run_until_parked();
    runtime_guard.block_on(async { tokio::task::yield_now().await });
    let actions = backend.actions.lock().unwrap();
    assert_eq!(actions.len(), 1);
    assert_eq!(actions[0]["action"], json!("changed"));
    assert_eq!(actions[0]["data"]["address"], json!("a"));
    drop(actions);
    visual.update(|_, cx| renderer.update(cx, |renderer, _| renderer.cancellation.cancel()));
}

/// Only the inline content that is consistent with the current business confirmation can replace the host feedback.
#[test]
fn inline_action_error_must_match_current_business_reply() {
    use kerminal_application::{AppError, plugin_ports::PluginBusinessError};
    use serde_json::json;

    use super::{inline_action_error_path, matches_inline_action_error};

    let root = serde_json::from_value(json!({
        "type": "scroll",
        "child": { "type": "text", "text": "$feedback.error" },
        "action_error": "$feedback.error"
    }))
    .expect("valid scroll");
    let path = inline_action_error_path(&root).expect("explicit error binding");
    assert_eq!(path.segments(), &["feedback", "error"]);
    let inline = json!("请选择有效的共享目录");
    let business = AppError::infrastructure_with_source(
        "插件请求失败",
        PluginBusinessError::new(-32103, "请选择有效的共享目录").expect("business code"),
    );
    assert!(matches_inline_action_error(Some(&inline), &business));
    assert!(!matches_inline_action_error(
        Some(&json!("旧提示")),
        &business
    ));
    assert!(!matches_inline_action_error(None, &business));
    assert!(!matches_inline_action_error(
        Some(&inline),
        &AppError::unsupported("插件权限不足")
    ));
}

/// Both the parent node, sorting column, and direction are considered elements of the query identity. The comparison rules must be consistent with those used for equality judgments.
#[test]
fn collection_queries_keep_parent_and_sort_as_separate_keys() {
    let root = CollectionQuery::default();
    let child = CollectionQuery {
        parent_key: Some("parent".into()),
        sort: None,
    };
    let ascending = CollectionQuery {
        parent_key: None,
        sort: Some(ViewFetchSort {
            column: "name".into(),
            direction: ViewSortDirection::Asc,
        }),
    };
    let descending = CollectionQuery {
        parent_key: None,
        sort: Some(ViewFetchSort {
            column: "name".into(),
            direction: ViewSortDirection::Desc,
        }),
    };
    let other_column = CollectionQuery {
        parent_key: None,
        sort: Some(ViewFetchSort {
            column: "size".into(),
            direction: ViewSortDirection::Asc,
        }),
    };
    let queries = [root, child, ascending.clone(), descending, other_column];
    let pages: BTreeMap<_, _> = queries
        .into_iter()
        .enumerate()
        .map(|(n, q)| (q, n))
        .collect();
    assert_eq!(pages.len(), 5);
    assert_eq!(pages.get(&ascending), Some(&2));
}

/// Delimiters, empty parent keys, Unicode encoding, and sorting methods cannot result in the same cache key. Additionally, the original node ID remains unchanged.
#[test]
fn collection_cache_key_is_unambiguous_for_arbitrary_parent_keys() {
    let no_parent = CollectionQuery::default();
    let empty_parent = CollectionQuery {
        parent_key: Some(String::new()),
        sort: None,
    };
    let unusual_parent = CollectionQuery {
        parent_key: Some("|:中0:".into()),
        sort: None,
    };
    assert_ne!(
        collection_cache_key("node", &no_parent),
        collection_cache_key("node", &empty_parent)
    );
    assert_ne!(
        collection_cache_key("node", &unusual_parent),
        collection_cache_key("node|:中0:", &no_parent)
    );
    let sorted = CollectionQuery {
        parent_key: Some("|:中0:".into()),
        sort: Some(ViewFetchSort {
            column: "name".into(),
            direction: ViewSortDirection::Asc,
        }),
    };
    let descending = CollectionQuery {
        sort: Some(ViewFetchSort {
            column: "name".into(),
            direction: ViewSortDirection::Desc,
        }),
        ..sorted.clone()
    };
    assert_ne!(
        collection_cache_key("node", &sorted),
        collection_cache_key("node", &descending)
    );
}

/// Icons only support SVG files from the built-in list or those included in the frozen packages. Resources are not loaded from paths or URLs.
#[test]
fn icon_resolution_stays_inside_builtin_and_frozen_resources() {
    use super::super::layout::{PluginIconSource, icon_source};
    use std::{collections::BTreeMap, sync::Arc};
    let resources = BTreeMap::from([
        (
            "icons/custom.svg".to_owned(),
            Arc::<[u8]>::from(&b"<svg/>"[..]),
        ),
        (
            "../secret.svg".to_owned(),
            Arc::<[u8]>::from(&b"<svg/>"[..]),
        ),
        (
            "https://example.test/image.svg".to_owned(),
            Arc::<[u8]>::from(&b"<svg/>"[..]),
        ),
    ]);
    let lower = icon_source(&resources, "search");
    assert!(matches!(lower, Some(PluginIconSource::Builtin(_))));
    assert_eq!(lower, icon_source(&resources, "Search"));
    assert_eq!(
        icon_source(&resources, "icons/custom.svg"),
        Some(PluginIconSource::Package(b"<svg/>"))
    );
    for forbidden in [
        "../secret.svg",
        "https://example.test/image.svg",
        "missing.svg",
        "icons/custom.png",
        "not-a-real-icon",
    ] {
        assert!(icon_source(&resources, forbidden).is_none(), "{forbidden}");
    }
}

/// Suspend the process that simulates the opening request and wait for it to start slowly. Record
/// other requests to check whether there is any preemptive shutdown. The action parameters are
/// recorded separately to ensure that the selected values during runtime actually result in the
/// execution of the corresponding actions.
#[derive(Default)]
struct PendingOpenRuntime {
    requests: std::sync::Mutex<Vec<String>>,
    actions: std::sync::Mutex<Vec<serde_json::Value>>,
}

struct PendingSubscription;

impl super::RuntimeSubscription for PendingSubscription {
    /// Subscriptions only wait for the entity to cancel, to avoid testing fake plugin events or background tasks.
    fn recv(
        &mut self,
        cancellation: tokio_util::sync::CancellationToken,
    ) -> super::super::runtime::RuntimeEventFuture<'_> {
        Box::pin(async move {
            cancellation.cancelled().await;
            Ok(None)
        })
    }
}

impl super::AsyncViewRuntime for PendingOpenRuntime {
    /// Record the actual conditions and wait for the cancel command to be issued, ensuring that the test does not mask the opening and closing of race conditions with an immediate return.
    fn request(
        &self,
        request: super::RuntimeRequest,
    ) -> super::super::runtime::RuntimeFuture<super::RuntimeReply> {
        self.requests.lock().unwrap().push(request.method.clone());
        if request.method == "view.action" {
            self.actions.lock().unwrap().push(request.params.clone());
        }
        Box::pin(async move {
            request.cancellation.cancelled().await;
            Err(kerminal_application::AppError::cancelled("测试请求已取消"))
        })
    }

    /// This use case does not send any notifications. In case of unexpected notifications, an error must be reported instead of falsely reporting success.
    fn notify(&self, _: super::RuntimeRequest) -> super::super::runtime::RuntimeFuture<()> {
        Box::pin(async { Err(kerminal_application::AppError::unsupported("测试通知")) })
    }

    /// Each instance has its own subscription, and its lifecycle ends with the cancel token from the renderer.
    fn subscribe(
        &self,
        _: &kerminal_application::plugin_ports::PluginViewIdentity,
    ) -> kerminal_application::AppResult<Box<dyn super::RuntimeSubscription>> {
        Ok(Box::new(PendingSubscription))
    }

    /// Testing does not preserve the saved state of the data, to avoid mistaking the test results for real closure of the receipt.
    fn cached_state(
        &self,
        _: &kerminal_application::plugin_ports::PluginViewIdentity,
    ) -> kerminal_application::AppResult<
        Option<kerminal_application::plugin_ports::PluginViewSavedState>,
    > {
        Ok(None)
    }

    /// When the snapshot is opened while it is still suspended, no confirmed snapshot exists, so it cannot be falsely marked as successful in advance.
    fn cached_data(
        &self,
        _: &kerminal_application::plugin_ports::PluginViewIdentity,
    ) -> kerminal_application::AppResult<Option<serde_json::Value>> {
        Ok(None)
    }

    /// Tests do not write any credentials, thereby preventing accidental successes from being incorrectly identified as actual successes.
    fn store_secret(
        &self,
        _: kerminal_application::plugin_ports::PluginViewIdentity,
        _: String,
        _: zeroize::Zeroizing<String>,
        _: std::time::Instant,
        _: tokio_util::sync::CancellationToken,
    ) -> super::super::runtime::RuntimeFuture<String> {
        Box::pin(async { Err(kerminal_application::AppError::unsupported("测试凭据")) })
    }
}

/// Uses the smallest list obtained through protocol parsing. Ensures that testing dependencies on disks or actual plugins are not activated during testing.
fn pending_open_plugin() -> std::sync::Arc<kerminal_application::plugin_ports::PreparedPlugin> {
    use kerminal_application::plugin_ports::PreparedPlugin;
    use kerminal_domain::plugins::{PluginId, PluginVersion};
    use kerminal_plugin_protocol::{ManifestPolicy, ValidatedPackage, parse_manifest};
    use std::{path::PathBuf, sync::Arc};

    let manifest = serde_json::json!({
        "schema":1, "id":"acme.notes", "name":{"en":"Notes"},
        "description":{"en":"Notes"}, "version":"1.0.0", "api":"^1.0",
        "publisher":"acme", "runtime":{"kind":"none"},
        "views":{"main":{"kind":"native","file":"views/main.json"}}
    });
    let manifest = parse_manifest(
        &serde_json::to_vec(&manifest).unwrap(),
        ManifestPolicy::ThirdParty,
    )
    .unwrap();
    Arc::new(PreparedPlugin {
        id: PluginId::parse("acme.notes").unwrap(),
        version: PluginVersion::parse("1.0.0").unwrap(),
        directory: PathBuf::from("fixture"),
        package: Arc::new(ValidatedPackage {
            manifest,
            files: BTreeMap::new(),
            views: BTreeMap::new(),
            configuration_schemas: BTreeMap::new(),
        }),
        native_views: BTreeMap::new(),
        localizations: BTreeMap::new(),
        resources: BTreeMap::new(),
    })
}

/// Even if the process reports failure first, the opened resources still cannot be closed properly, thereby preventing late registration errors from occurring.
#[gpui_kit::test]
fn close_waits_for_open_receipt_after_process_failure(app: &mut gpui_kit::TestAppContext) {
    use kerminal_application::{
        ApplicationTaskExecutor, PublicErrorCode, plugin_ports::PluginViewIdentity,
    };
    use kerminal_domain::plugins::PluginRuntimeState;
    use std::{
        cell::RefCell,
        rc::Rc,
        sync::Arc,
        time::{Duration, Instant},
    };

    let runtime_guard = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let executor = ApplicationTaskExecutor::new(runtime_guard.handle().clone());
    let backend = Arc::new(PendingOpenRuntime::default());
    let prepared = pending_open_plugin();
    let identity = PluginViewIdentity {
        plugin: prepared.id.clone(),
        view: "main".into(),
        instance: "instance-1".into(),
        generation: 1,
    };
    let view = Arc::new(
        kerminal_plugin_protocol::native::parse_native_view(
            br#"{"schema":1,"root":{"type":"text","text":"Hello"}}"#,
        )
        .unwrap(),
    );
    let config = super::NativeRendererConfig {
        prepared,
        view,
        identity: identity.clone(),
        scope: serde_json::json!({}),
        saved_state: None,
        initial_data: None,
        runtime: backend.clone(),
        executor,
        locale: "en".into(),
        content_identity: None,
        embedded_form: None,
    };
    app.update(crate::init);
    let slot = Rc::new(RefCell::new(None));
    let mounted = slot.clone();
    let (_, visual) = app.add_window_view(move |window, cx| {
        let renderer = super::NativeRenderer::mount(config, window, cx).unwrap();
        *mounted.borrow_mut() = Some(renderer.clone());
        gpui_kit::base::Root::new(renderer, window, cx)
    });
    let renderer = slot.borrow_mut().take().expect("renderer mounted");
    visual.run_until_parked();
    runtime_guard.block_on(async { tokio::task::yield_now().await });
    assert!(
        backend
            .requests
            .lock()
            .unwrap()
            .iter()
            .any(|method| method == "view.open")
    );
    visual.update(|window, cx| {
        renderer.update(cx, |renderer, cx| {
            renderer.event(
                super::RuntimeEvent::ProcessState {
                    plugin: identity.plugin,
                    state: PluginRuntimeState::Failed,
                },
                window,
                cx,
            );
        });
        let future = renderer
            .read(cx)
            .close(Instant::now() + Duration::from_secs(5));
        let error = futures::executor::block_on(future).unwrap_err();
        assert_eq!(error.public_code(), PublicErrorCode::Conflict);
        renderer.update(cx, |renderer, _| renderer.cancellation.cancel());
    });
    runtime_guard.block_on(async { tokio::task::yield_now().await });
    visual.run_until_parked();
    assert!(
        !backend
            .requests
            .lock()
            .unwrap()
            .iter()
            .any(|method| method == "view.close")
    );
}

/// The failure of single-instance recovery must be visible. Late failures should not overwrite the recovered generations. Other instances should not affect the current draft.
#[gpui_kit::test]
fn reopen_failure_is_scoped_to_the_instance_and_preserves_drafts(
    app: &mut gpui_kit::TestAppContext,
) {
    use kerminal_application::{ApplicationTaskExecutor, plugin_ports::PluginViewIdentity};
    use std::{cell::RefCell, rc::Rc, sync::Arc};
    let runtime_guard = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let prepared = pending_open_plugin();
    let identity = PluginViewIdentity {
        plugin: prepared.id.clone(),
        view: "main".into(),
        instance: "instance-1".into(),
        generation: 1,
    };
    let view = Arc::new(
        kerminal_plugin_protocol::native::parse_native_view(
            br#"{"schema":1,"data":{"name":"old"},"root":{"type":"text","text":"Hello"}}"#,
        )
        .unwrap(),
    );
    let config = super::NativeRendererConfig {
        prepared,
        view,
        identity: identity.clone(),
        scope: serde_json::json!({}),
        saved_state: None,
        initial_data: None,
        runtime: Arc::new(PendingOpenRuntime::default()),
        executor: ApplicationTaskExecutor::new(runtime_guard.handle().clone()),
        locale: "en".into(),
        content_identity: None,
        embedded_form: None,
    };
    app.update(crate::init);
    let slot = Rc::new(RefCell::new(None));
    let mounted = slot.clone();
    let (_, visual) = app.add_window_view(move |window, cx| {
        let renderer = super::NativeRenderer::mount(config, window, cx).unwrap();
        *mounted.borrow_mut() = Some(renderer.clone());
        gpui_kit::base::Root::new(renderer, window, cx)
    });
    let renderer = slot.borrow_mut().take().unwrap();
    visual.update(|window, cx| {
        renderer.update(cx, |renderer, cx| {
            renderer.opened = true;
            renderer.open_in_flight = false;
            renderer.status = super::OpenStatus::Recovering;
            let path = super::super::state::BindingPath::parse("name").unwrap();
            renderer
                .projection
                .state_mut()
                .edit(&path, serde_json::json!("draft"))
                .unwrap();
            let mut other = identity.clone();
            other.instance = "instance-2".into();
            renderer.event(
                super::RuntimeEvent::ViewReopenFailed {
                    identity: other,
                    process_generation: 2,
                    message: "other".into(),
                },
                window,
                cx,
            );
            assert_eq!(renderer.status, super::OpenStatus::Recovering);
            renderer.event(
                super::RuntimeEvent::ViewReopenFailed {
                    identity: identity.clone(),
                    process_generation: 2,
                    message: "failed".into(),
                },
                window,
                cx,
            );
            assert_eq!(renderer.status, super::OpenStatus::Failed("failed".into()));
            assert_eq!(
                renderer.projection.state().value(&path),
                Some(&serde_json::json!("draft"))
            );
            renderer.process_generation = Some(2);
            renderer.status = super::OpenStatus::Ready;
            renderer.event(
                super::RuntimeEvent::ViewReopenFailed {
                    identity: identity.clone(),
                    process_generation: 2,
                    message: "late".into(),
                },
                window,
                cx,
            );
            assert_eq!(renderer.status, super::OpenStatus::Ready);
            renderer.cancellation.cancel();
        });
    });
}

/// After removing version zero envelopes, the state snapshot directly passes through the plugin’s opaque state. `dirty` drafts remain protected during remote patching, and secret inputs do not fall into the snapshot.
/// @author kongweiguang
#[gpui_kit::test]
fn native_content_preserves_opaque_state_secret_isolation_and_dirty_drafts(
    app: &mut gpui_kit::TestAppContext,
) {
    use kerminal_application::{
        ApplicationTaskExecutor,
        plugin_ports::{PluginViewIdentity, PluginViewSavedState},
    };
    use serde_json::json;
    use std::{cell::RefCell, rc::Rc, sync::Arc};
    let runtime_guard = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let prepared = pending_open_plugin();
    let view = Arc::new(kerminal_plugin_protocol::native::parse_native_view(
        br#"{"schema":1,"data":{"text":"default","count":0},"root":{"type":"stack","children":[{"type":"textarea","bind":"text"},{"type":"secret","bind":"password"},{"type":"number","bind":"count"}]}}"#,
    ).unwrap());
    let executor = ApplicationTaskExecutor::new(runtime_guard.handle().clone());
    let backend = Arc::new(PendingOpenRuntime::default());
    let config = move |instance: &str, saved_state| super::NativeRendererConfig {
        prepared: prepared.clone(),
        view: view.clone(),
        identity: PluginViewIdentity {
            plugin: prepared.id.clone(),
            view: "main".into(),
            instance: instance.into(),
            generation: 1,
        },
        scope: json!({"kind":"tab","tab":instance}),
        saved_state,
        initial_data: None,
        runtime: backend.clone(),
        executor: executor.clone(),
        locale: "en".into(),
        content_identity: None,
        embedded_form: None,
    };
    let plugin_state = PluginViewSavedState {
        state_version: 1,
        state: json!(["opaque", {"stored":"old"}]),
    };
    let first_configs = [
        config("tab-one", Some(plugin_state.clone())),
        config("tab-two", Some(plugin_state.clone())),
    ];
    app.update(crate::init);
    let slot = Rc::new(RefCell::new(Vec::new()));
    let mounted = slot.clone();
    let (_, visual) = app.add_window_view(move |window, cx| {
        let renderers: Vec<_> = first_configs
            .into_iter()
            .map(|config| super::NativeRenderer::mount(config, window, cx).unwrap())
            .collect();
        *mounted.borrow_mut() = renderers.clone();
        gpui_kit::base::Root::new(renderers[0].clone(), window, cx)
    });
    let renderers = slot.borrow_mut().drain(..).collect::<Vec<_>>();
    let snapshots = visual.update(|window, cx| {
        renderers
            .iter()
            .enumerate()
            .map(|(index, entity)| {
                entity.update(cx, |renderer, cx| {
                    renderer.edit_field("text", json!(format!("LOCAL_DRAFT_{index}")), cx);
                    renderer.edit_field("count", json!(7), cx);
                    renderer
                        .field_errors
                        .insert("count".into(), "invalid number".into());
                    if let super::FieldControl::Input { state, .. } = &renderer.fields["root.1"] {
                        state.update(cx, |state, cx| {
                            state.set_value("NEVER_PERSIST_SECRET", window, cx)
                        });
                    } else {
                        panic!("secret input missing");
                    }
                    let snapshot = renderer.content_saved_state().unwrap().unwrap();
                    assert_eq!(snapshot, plugin_state);
                    assert_ne!(snapshot.state_version, 0);
                    assert!(!snapshot.state.to_string().contains("NEVER_PERSIST_SECRET"));
                    assert!(
                        !renderer
                            .projection
                            .state()
                            .data()
                            .to_string()
                            .contains("NEVER_PERSIST_SECRET")
                    );
                    renderer.cancellation.cancel();
                    snapshot
                })
            })
            .collect::<Vec<_>>()
    });
    visual.update(|window, cx| {
        for (index, snapshot) in snapshots.into_iter().enumerate() {
            let restored = super::NativeRenderer::mount(
                config(&format!("new-tab-{index}"), Some(snapshot)),
                window,
                cx,
            )
            .unwrap();
            restored.update(cx, |renderer, cx| {
                assert_eq!(renderer.saved_state.as_ref(), Some(&plugin_state));
                let path = super::super::state::BindingPath::parse("text").unwrap();
                let draft = format!("LOCAL_DRAFT_{index}");
                renderer.edit_field("text", json!(draft), cx);
                renderer.sync_controls(window, cx);
                renderer.process_generation = Some(1);
                renderer.status = super::OpenStatus::Ready;
                renderer.event(
                    super::RuntimeEvent::ViewUpdate {
                        identity: renderer.identity.clone(),
                        process_generation: 1,
                        patch: json!({"text":"REMOTE_UPDATE","count":0}),
                    },
                    window,
                    cx,
                );
                assert!(renderer.projection.state().is_dirty(&path));
                assert!(renderer.projection.state().has_new_value(&path));
                if let super::FieldControl::Textarea { state, .. } = &renderer.fields["root.0"] {
                    assert_eq!(state.read(cx).value().as_ref(), draft);
                } else {
                    panic!("textarea missing");
                }
                assert_eq!(renderer.cached_state().unwrap(), Some(plugin_state.clone()));
                renderer.cancellation.cancel();
            });
        }
    });
    runtime_guard.block_on(async { tokio::task::yield_now().await });
}

/// After declaring the runtime options for the input node, it will be projected as a native Select
/// structure. When using the patch replacement option, only those options that still match will be
/// retained. Confirmation events are directly written back to the actual string values, without
/// relying on the option indices captured during loading.
#[gpui_kit::test]
fn runtime_select_tracks_patched_options_and_commits_confirmed_value(
    app: &mut gpui_kit::TestAppContext,
) {
    use gpui_kit::component::select::SelectEvent;
    use kerminal_application::{ApplicationTaskExecutor, plugin_ports::PluginViewIdentity};
    use serde_json::json;
    use std::{cell::RefCell, rc::Rc, sync::Arc};

    let runtime_guard = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let prepared = pending_open_plugin();
    let identity = PluginViewIdentity {
        plugin: prepared.id.clone(),
        view: "main".into(),
        instance: "runtime-select".into(),
        generation: 1,
    };
    let view = Arc::new(
        kerminal_plugin_protocol::native::parse_native_view(
            br#"{"schema":1,"data":{"address":"192.168.1.10","address_options":[{"label":"Ethernet","value":"192.168.1.10"},{"label":"Wi-Fi","value":"10.0.0.2"}]},"root":{"type":"input","bind":"address","label":"Listen address","placeholder":"Select an address","select_options":"$address_options"}}"#,
        )
        .unwrap(),
    );
    let backend = Arc::new(PendingOpenRuntime::default());
    let runtime = backend.clone();
    let config = super::NativeRendererConfig {
        prepared,
        view,
        identity: identity.clone(),
        scope: json!({}),
        saved_state: None,
        initial_data: None,
        runtime,
        executor: ApplicationTaskExecutor::new(runtime_guard.handle().clone()),
        locale: "en".into(),
        content_identity: None,
        embedded_form: None,
    };
    app.update(crate::init);
    let slot = Rc::new(RefCell::new(None));
    let mounted = slot.clone();
    let (_, visual) = app.add_window_view(move |window, cx| {
        let renderer = super::NativeRenderer::mount(config, window, cx).unwrap();
        *mounted.borrow_mut() = Some(renderer.clone());
        gpui_kit::base::Root::new(renderer, window, cx)
    });
    let renderer = slot.borrow_mut().take().expect("renderer mounted");
    visual.update(|_, cx| {
        renderer.update(cx, |renderer, cx| {
            let state = match &renderer.fields["root"] {
                super::FieldControl::Select { state, .. } => state.clone(),
                _ => panic!("runtime select was not projected"),
            };
            assert_eq!(
                state.read(cx).selected_value().map(String::as_str),
                Some("192.168.1.10")
            );
            state.update(cx, |_, cx| {
                cx.emit(SelectEvent::Confirm(Some("10.0.0.2".to_owned())))
            });
        });
    });
    // The event is distributed through the “Pending Handling” mechanism. First, let the test window complete its execution, and then we can check the results.
    visual.run_until_parked();

    visual.update(|window, cx| {
        renderer.update(cx, |renderer, cx| {
            assert_eq!(renderer.field_value("address"), Some(&json!("10.0.0.2")));
            renderer.process_generation = Some(1);
            renderer.status = super::OpenStatus::Ready;
            renderer.event(
                super::RuntimeEvent::ViewUpdate {
                    identity: identity.clone(),
                    process_generation: 1,
                    patch: json!({"address_options":[{"label":"Ethernet","value":"192.168.1.10"}]}),
                },
                window,
                cx,
            );
            let super::FieldControl::Select { state, .. } = &renderer.fields["root"] else {
                panic!("runtime select was not projected");
            };
            assert_eq!(state.read(cx).selected_value(), None);
            assert_eq!(renderer.field_value("address"), Some(&json!("10.0.0.2")));
            assert!(renderer.is_stale_runtime_binding("address"));
            // The invalid drop-down option does not trigger any actions. However, in the snapshot,
            // this binding must be set to null. It is not allowed to continue using the old value
            // that has disappeared from the drop-down list after it is no longer available.
            assert_eq!(renderer.action_data()["address"], json!(null));

            // The candidate list is cleared temporarily, but old values are not considered still valid. They will be restored during the next patch update.
            renderer.event(
                super::RuntimeEvent::ViewUpdate {
                    identity: identity.clone(),
                    process_generation: 1,
                    patch: json!({"address_options":[]}),
                },
                window,
                cx,
            );
            assert!(renderer.is_stale_runtime_binding("address"));
            assert_eq!(renderer.action_data()["address"], json!(null));
        });
    });

    visual.update(|window, cx| {
        renderer.update(cx, |renderer, cx| {
            renderer.event(
                super::RuntimeEvent::ViewUpdate {
                    identity: identity.clone(),
                    process_generation: 1,
                    patch: json!({"address_options":[{"label":"Ethernet","value":"192.168.1.10"},{"label":"Wi-Fi 6","value":"10.0.0.2"}]}),
                },
                window,
                cx,
            );
            let super::FieldControl::Select { state, .. } = &renderer.fields["root"] else {
                panic!("runtime select was not projected");
            };
            assert!(!renderer.is_stale_runtime_binding("address"));
            assert_eq!(
                state.read(cx).selected_value().map(String::as_str),
                Some("10.0.0.2")
            );
            state.update(cx, |_, cx| {
                cx.emit(SelectEvent::Confirm(Some("192.168.1.10".to_owned())))
            });
        });
    });
    visual.run_until_parked();

    visual.update(|_, cx| {
        renderer.update(cx, |renderer, cx| {
            assert_eq!(
                renderer.field_value("address"),
                Some(&json!("192.168.1.10"))
            );
            assert_eq!(renderer.action_data()["address"], json!("192.168.1.10"));
            renderer.action("start".into(), "start".into(), None, cx);
        });
    });
    // Action tasks are first polled by the GPUI executor, and then the request parameters are passed to the application’s runtime for processing.
    visual.run_until_parked();
    runtime_guard.block_on(async { tokio::task::yield_now().await });
    let actions = backend.actions.lock().unwrap();
    assert_eq!(actions.len(), 1);
    assert_eq!(actions[0]["action"], json!("start"));
    assert_eq!(actions[0]["data"]["address"], json!("192.168.1.10"));
    drop(actions);
    visual.update(|_, cx| {
        renderer.update(cx, |renderer, _| renderer.cancellation.cancel());
    });
}

/// The static area fixes four modules in position. The size of these modules is determined based on the device’s pixel resolution. The content within the matrix only affects the intensity of colors, and does not affect the overall size of the elements.
#[test]
fn qr_layout_adds_quiet_zone_and_snaps_modules_to_device_pixels() {
    use super::super::layout::qr_layout;
    use gpui_kit::{Bounds, point, px, size};

    let side = 21;
    let matrix = (0..side)
        .map(|row| {
            (0..side)
                .map(|column| if (row + column) % 2 == 0 { '1' } else { '0' })
                .collect::<String>()
        })
        .collect::<Vec<_>>()
        .join("\n");
    let bounds = Bounds::new(point(px(0.0), px(0.0)), size(px(145.0), px(145.0)));
    let layout = qr_layout(&matrix, bounds, 2.0).expect("valid layout");
    assert_eq!(layout.matrix_side(), 21);
    assert_eq!(layout.total_modules(), 29);
    assert!(layout.module_px() > 0.0);
    assert!((layout.module_px() * 2.0 - (layout.module_px() * 2.0).round()).abs() < 1e-6);
    let (x, y) = layout.origin();
    // The origin point also corresponds to the integer device pixels. The entire QR code, along with any static elements, remains within the canvas.
    assert!((x * 2.0 - (x * 2.0).round()).abs() < 1e-6);
    assert!((y * 2.0 - (y * 2.0).round()).abs() < 1e-6);
    let qr = layout.total_modules() as f32 * layout.module_px();
    assert!(x >= 0.0 && y >= 0.0);
    assert!(x + qr <= 145.0 + 1e-3 && y + qr <= 145.0 + 1e-3);
    for (column, row) in [(0, 0), (3, 3), (25, 25), (28, 0), (29, 29)] {
        assert!(!layout.is_dark(column, row), "{column},{row}");
    }
    assert!(layout.is_dark(4, 4));
    assert!(!layout.is_dark(4, 5));
    assert!(qr_layout("not a matrix", bounds, 1.0).is_none());
    let empty = Bounds::new(point(px(0.0), px(0.0)), size(px(0.0), px(145.0)));
    assert!(qr_layout(&matrix, empty, 1.0).is_none());
}

/// If there is a lack of modules, even the last pixel of a device may not be able to ensure that
/// the image remains intact at the original position. As a result, the fractional parts of the
/// image might be left blank or truncated, yet the entire image still appears to be a QR code.
///
/// 185 modules covering version 40: When the pixel size of the canvas device is less than 185,
/// there is no available integer-sized module width. In such cases, `None` should be returned. For
/// devices with a pixel size of 185, the module can only have a width of 1 pixel, with any
/// remaining space being zero. During the container query phase, it’s impossible to obtain the
/// absolute origin of the canvas. If the canvas is located on a fractional device pixel, then there
/// is no available integer-sized origin, and thus a shortage of space is detected. For devices with
/// a pixel size of 186, leaving a margin of 1 pixel ensures that there is at least one
/// integer-sized origin, allowing for full rendering.
#[test]
fn qr_layout_rejects_canvas_too_small_for_one_device_pixel_module() {
    use super::super::layout::{QrLayout, qr_layout};
    use gpui_kit::{Bounds, point, px, size};

    /// Construct a square canvas using a fixed origin, to avoid triggering variable escape limits when borrowing from closures.
    fn layout(matrix: &str, side_px: f32, scale: f32) -> Option<QrLayout<'_>> {
        let bounds = Bounds::new(point(px(0.0), px(0.0)), size(px(side_px), px(side_px)));
        qr_layout(matrix, bounds, scale)
    }

    let matrix = patterned_qr(177, 2);
    // 185 modules → At least 185 device pixels are required; for low DPIs and non-integer DPR values, the lower limit is determined based on the device’s available space.
    assert!(
        layout(&matrix, 184.0, 1.0).is_none(),
        "184 dev px must fail"
    );
    assert!(
        layout(&matrix, 144.0, 1.0).is_none(),
        "narrow sidebar @1x must fail"
    );
    // Under 1.25 DPR, 147.2 logical pixels correspond to only 184 physical pixels. This is still less than the width of a single module.
    assert!(
        layout(&matrix, 147.2, 1.25).is_none(),
        "184 dev px @1.25x must fail"
    );
    // Only one device pixel/module available, with zero margin: It’s impossible to ensure that the scoreboard origin lies within a valid grid cell. Therefore, a visible failure must be reported.
    assert!(
        layout(&matrix, 185.0, 1.0).is_none(),
        "185 dev px leaves no room for an integer origin"
    );
    // 186 Device pixels: 1 pixel per module, with a buffer of 1 pixel. The integer origin must be present.
    let minimal = layout(&matrix, 186.0, 1.0).expect("186 dev px guarantees an integer origin");
    assert_eq!(minimal.total_modules(), 185);
    assert!((minimal.module_px() - 1.0).abs() < 1e-6);
    // 2x DPR below 280 logical pixels = 560 device pixels. Each of the 185 modules contains 3 device pixels. The result is still an integer, and it cannot be zero.
    let scaled = layout(&matrix, 280.0, 2.0).expect("280px @2x fits");
    let module_dev = scaled.module_px() * 2.0;
    assert!((module_dev - 3.0).abs() < 1e-3);
    // If the canvas is not square, and the shorter side is used as the height, it will still fail.
    let narrow = Bounds::new(point(px(0.0), px(0.0)), size(px(280.0), px(120.0)));
    assert!(qr_layout(&matrix, narrow, 1.0).is_none());
}

/// Collect the actual output segments of the layout, so that the regression assertion can accurately determine the actual rendering range, rather than simply checking `is_dark`.
fn qr_runs(layout: &super::super::layout::QrLayout<'_>) -> Vec<super::super::layout::QrRun> {
    let mut runs = Vec::new();
    layout.for_each_run(|run| runs.push(run));
    runs
}

/// Determine whether a module containing static coordinates is actually covered by the drawn segments.
///
/// In the regression, it must be asserted that "the drawing has been completed" rather than "it was
/// determined to be dark-colored". The old implementation of `is_dark` itself is correct. The
/// problem lies in the range of checks performed; only by examining the drawn output can such
/// truncation defects be identified.
fn painted_module(
    layout: &super::super::layout::QrLayout<'_>,
    runs: &[super::super::layout::QrRun],
    column: usize,
    row: usize,
) -> bool {
    let module = layout.module_px();
    let (origin_x, origin_y) = layout.origin();
    let x = origin_x + column as f32 * module;
    let y = origin_y + row as f32 * module;
    runs.iter().any(|run| {
        (run.y - y).abs() < 1e-3 && run.x <= x + 1e-3 && run.x + run.width >= x + module - 1e-3
    })
}

/// A matrix with `(row + column) % period == 0` colored in dark color is created, allowing for easy coverage of corners and edges associated with any version.
fn patterned_qr(side: usize, period: usize) -> String {
    (0..side)
        .map(|row| {
            (0..side)
                .map(|column| {
                    if (row + column) % period == 0 {
                        '1'
                    } else {
                        '0'
                    }
                })
                .collect::<String>()
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Create a 21×21 matrix with three positioning patterns and a time pattern, resembling the structure of a real QR code.
///
/// The positioning pattern and the data area in the lower right corner are the areas that are most
/// affected during scanning. These areas are also the locations that are impacted when the old
/// implementation is truncated. Therefore, the regression uses a structured matrix rather than a
/// pure checkerboard pattern.
fn realistic_qr() -> String {
    let side = 21;
    let mut cells = vec![vec!['0'; side]; side];
    for (top, left) in [(0, 0), (0, 14), (14, 0)] {
        for row in 0..7 {
            for column in 0..7 {
                let border = row == 0 || row == 6 || column == 0 || column == 6;
                let center = (2..=4).contains(&row) && (2..=4).contains(&column);
                cells[top + row][left + column] = if border || center { '1' } else { '0' };
            }
        }
    }
    // The time pattern connects with the positioning pattern, occupying the 6th row and 6th column.
    // It is written across rows and columns simultaneously. Using a single-axis iterator would
    // require two separate traversals. Therefore, it’s better to use a dual-axis approach based on
    // indices.
    #[allow(clippy::needless_range_loop)]
    for index in 8..13 {
        cells[6][index] = if index % 2 == 0 { '1' } else { '0' };
        cells[index][6] = if index % 2 == 0 { '1' } else { '0' };
    }
    // In the lower-right corner of the data section: In the old implementation, this entire area was simply omitted.
    cells[20][20] = '1';
    cells[20][19] = '1';
    cells
        .into_iter()
        .map(|row| row.into_iter().collect::<String>())
        .collect::<Vec<_>>()
        .join("\n")
}

/// The drawn lines must cover all the edges of the polygon, including those areas that contain static regions. The four corners of the matrix, as well as the corner at the bottom right, must be indeed within the drawn segment.
///
/// In the old implementation, the original side length (21) was used to traverse the coordinates
/// containing static areas (29). As a result, the four modules in the lower right corner were
/// completely truncated. At the same time, an assertion was made regarding the drawing width after
/// the merged pattern was created, ensuring that the continuous segments were not damaged during
/// the repair process.
#[test]
fn qr_paint_covers_finder_patterns_and_bottom_right_corner() {
    use super::super::layout::qr_layout;
    use gpui_kit::{Bounds, point, px, size};

    let matrix = realistic_qr();
    let bounds = Bounds::new(point(px(0.0), px(0.0)), size(px(145.0), px(145.0)));
    let layout = qr_layout(&matrix, bounds, 1.0).expect("valid layout");
    assert_eq!(layout.matrix_side(), 21);
    assert_eq!(layout.total_modules(), 29);
    let runs = qr_runs(&layout);
    let module = layout.module_px();
    let (origin_x, origin_y) = layout.origin();

    // The outer corners of the three positioning patterns correspond to the drawing coordinates for the static areas: (0,0), (0,20), and (20,0).
    for (column, row) in [(4, 4), (24, 4), (4, 24)] {
        assert!(
            painted_module(&layout, &runs, column, row),
            "finder corner {column},{row} not painted"
        );
    }
    // In the lower-right corner of the data panel: This area is definitely missing in the old implementation.
    for (column, row) in [(24, 24), (23, 24)] {
        assert!(
            painted_module(&layout, &runs, column, row),
            "bottom-right module {column},{row} not painted"
        );
    }
    // The top horizontal edge of the positioning pattern must be merged into a segment that is 7 modules in width.
    let finder_row = origin_y + 4.0 * module;
    let merged = runs.iter().any(|run| {
        (run.y - finder_row).abs() < 1e-3
            && (run.x - (origin_x + 4.0 * module)).abs() < 1e-3
            && (run.width - 7.0 * module).abs() < 1e-3
    });
    assert!(
        merged,
        "finder border row should merge into one 7-module run"
    );
    // The "quiet zone" should be left empty: No drawing segments are allowed to enter the area containing 4 modules on each of the left/upper sides.
    assert!(
        runs.iter()
            .all(|run| run.x >= origin_x + 4.0 * module - 1e-4
                && run.y >= origin_y + 4.0 * module - 1e-4)
    );
    // There are also 4 static module areas on the right side/bottom. You cannot draw the matrix all the way to the edge of the canvas.
    let quiet_end = origin_x + (layout.total_modules() - 4) as f32 * module;
    assert!(runs.iter().all(|run| run.x + run.width <= quiet_end + 1e-4));
    assert!(runs.iter().all(
        |run| run.y + module <= origin_y + (layout.total_modules() - 4) as f32 * module + 1e-4
    ));
    // The entire QR code within the static area must remain within the boundaries of the canvas.
    let qr = layout.total_modules() as f32 * module;
    assert!(origin_x >= 0.0 && origin_y >= 0.0);
    assert!(origin_x + qr <= 145.0 + 1e-3 && origin_y + qr <= 145.0 + 1e-3);
}

/// In Version 40, the maximum size of the matrix must still be sufficient to fully cover the area: no parts of the 177-by-280px canvas can be cut off or lost during the processing.
#[test]
fn qr_paint_runs_cover_the_largest_supported_matrix() {
    use super::super::layout::qr_layout;
    use gpui_kit::{Bounds, point, px, size};

    let side = 177;
    let matrix = patterned_qr(side, 2);
    let bounds = Bounds::new(point(px(0.0), px(0.0)), size(px(280.0), px(280.0)));
    let layout = qr_layout(&matrix, bounds, 1.0).expect("valid layout");
    assert_eq!(layout.matrix_side(), 177);
    assert_eq!(layout.total_modules(), 185);
    let runs = qr_runs(&layout);
    let module = layout.module_px();
    let (origin_x, origin_y) = layout.origin();
    let last = 176 + 4;
    // The grid cells at (176,176) are colored darkly. All rows and columns must be rendered accurately.
    for (column, row) in [(last, last), (4, last), (last, 4)] {
        assert!(
            painted_module(&layout, &runs, column, row),
            "module {column},{row} not painted"
        );
    }
    // The entire QR code within the static area must remain within the boundaries of the canvas. It cannot be cut off on the right side or bottom.
    let qr = layout.total_modules() as f32 * module;
    assert!(origin_x >= 0.0 && origin_y >= 0.0);
    assert!(origin_x + qr <= 280.0 + 1e-3);
    assert!(origin_y + qr <= 280.0 + 1e-3);
}

/// The origin is positioned based on the absolute coordinates of the canvas, relative to the device’s pixels. This ensures that non-integer DPR values and odd-numbered remaining pixels result in no half-pixel offsets.
///
/// The origin of the canvas, its dimensions, and the width of each module should all be converted
/// to device-specific units before rounding. The width of each module should be an integer number
/// of device pixels, and the origin should be located at an integer number of device pixels within
/// the canvas. In the past, when the width of the canvas exactly matched the width of a full QR
/// code, it was impossible to determine a precise origin. As a result, all modules ended up being
/// positioned half a device pixel away from the correct position, leading to gray edges and
/// unstable scanning. Now, this input is treated as a regression factor, meaning that reducing the
/// size of the modules by one level will ensure strict alignment.
#[test]
fn qr_origin_snaps_to_absolute_device_pixels() {
    use super::super::layout::qr_layout;
    use gpui_kit::{Bounds, point, px, size};

    let matrix = patterned_qr(21, 2);
    for (origin, side_px, scale) in [
        (0.0_f32, 145.0_f32, 1.25_f32),
        (0.0, 280.0, 1.0),
        (0.0, 175.0, 1.0),
        (0.5, 150.0, 1.0),
        // The width of the canvas is exactly 29 × 5 device pixels. It must be scaled down to 4
        // pixels per module, with all elements aligned precisely. No logical pixels of 0.5 units
        // should be retained; the entire image should be displayed on half of a device pixel size.
        (0.5, 145.0, 1.0),
        (0.3, 145.0, 1.5),
        (10.75, 233.0, 1.25),
        (1.5, 175.0, 2.0),
        (2.5, 177.0, 1.0),
        // Width and height are not equal: Both axes support independent rounding. The width of the module is determined by the shorter side, while the longer side only affects the margin around the center of the module.
        (3.25, 160.0, 1.5),
    ] {
        let bounds = Bounds::new(
            point(px(origin), px(origin)),
            size(px(side_px), px(side_px)),
        );
        let layout = qr_layout(&matrix, bounds, scale).expect("valid layout");
        let (x, y) = layout.origin();
        let qr = layout.total_modules() as f32 * layout.module_px();
        for value in [x, y] {
            let device = value * scale;
            // No matter how many pixels remain, they must all be located within the device’s pixel grid. It’s better to reduce the size of a module by one level than to accept any half-pixel sizes.
            assert!(
                (device - device.round()).abs() < 1e-3,
                "origin {value} at scale {scale} is off the device grid"
            );
        }
        // The adsorption mechanism cannot push the content out of the canvas’ boundaries; the content must remain within the specified borders, both horizontally and vertically.
        assert!(x >= origin - 1e-3 && y >= origin - 1e-3);
        assert!(x + qr <= origin + side_px + 1e-3);
        assert!(y + qr <= origin + side_px + 1e-3);
        // The dimensions of the modules are calculated based on the device’s pixel size; no edges will be less than half a pixel in length.
        let module_dev = layout.module_px() * scale;
        assert!((module_dev - module_dev.round()).abs() < 1e-3);
        assert!(module_dev >= 1.0);
    }
}

/// Alignment should only be used to minimize the size of modules to the necessary extent. There’s no point in reducing the number of levels unnecessarily when there’s still some extra space available.
///
/// The canvas has 150 device pixels and 29 modules. The maximum number of active modules is 5. Only
/// when the canvas size is exactly divisible by these numbers, with no remainder, does one level of
/// resources need to be released. At the same time, it’s important to ensure that both width and
/// height are used independently: the module size on the narrow side should be respected, while the
/// long side can remain unchanged.
#[test]
fn qr_layout_keeps_the_largest_aligned_module() {
    use super::super::layout::qr_layout;
    use gpui_kit::{Bounds, point, px, size};

    let matrix = patterned_qr(21, 2);
    let square = Bounds::new(point(px(0.0), px(0.0)), size(px(150.0), px(150.0)));
    let layout = qr_layout(&matrix, square, 1.0).expect("valid layout");
    assert!(
        (layout.module_px() - 5.0).abs() < 1e-6,
        "unused slack exists"
    );

    // It is better to give up one level when the result is a perfect division of 29 × 5 = 145. This way, any fraction can be aligned properly.
    let exact = Bounds::new(point(px(0.5), px(0.5)), size(px(145.0), px(145.0)));
    let layout = qr_layout(&matrix, exact, 1.0).expect("valid layout");
    assert!((layout.module_px() - 4.0).abs() < 1e-6);
    let (x, y) = layout.origin();
    assert!((x - x.round()).abs() < 1e-6 && (y - y.round()).abs() < 1e-6);

    // Width: 300 units; Height: 160 units. The width of the module is determined by the height. The width only affects the margin used for horizontal centering.
    let wide = Bounds::new(point(px(0.0), px(0.0)), size(px(300.0), px(160.0)));
    let layout = qr_layout(&matrix, wide, 1.0).expect("valid layout");
    assert!((layout.module_px() - 5.0).abs() < 1e-6);
    let (x, y) = layout.origin();
    assert!(x > 0.0, "horizontal slack must be centred");
    assert!((x - x.round()).abs() < 1e-6 && (y - y.round()).abs() < 1e-6);
}

/// The container query is performed based on a prediction of the zero origin, while the rendering is done at the actual origin. Both processes must yield consistent results.
///
/// During the prediction phase, if the absolute origin of the canvas cannot be determined, and if
/// it is allowed to proceed, but during the rendering phase, the integer origin cannot be found,
/// resulting in an empty interface with only labels and a blank canvas. It looks like the QR code
/// has been lost. Here, we list all possible scenarios: integer or non-integer DPR values, as well
/// as various fractional origins. It’s essential that the prediction phase succeeds, ensuring that
/// the rendering process goes smoothly, with everything being perfectly aligned and fully contained
/// within the canvas.
#[test]
fn qr_layout_probe_guarantees_fractional_origin_paint() {
    use super::super::layout::qr_layout;
    use gpui_kit::{Bounds, point, px, size};

    let matrix = patterned_qr(21, 2);
    for side in [145.0_f32, 146.0, 150.0, 174.0, 175.0, 176.0, 203.0] {
        for scale in [1.0_f32, 1.25, 1.5, 2.0] {
            let probe = Bounds::new(point(px(0.0), px(0.0)), size(px(side), px(side)));
            if qr_layout(&matrix, probe, scale).is_none() {
                continue;
            }
            for eighth in 0..8 {
                let offset = eighth as f32 / 8.0;
                let bounds = Bounds::new(point(px(offset), px(offset)), size(px(side), px(side)));
                let layout = qr_layout(&matrix, bounds, scale).unwrap_or_else(|| {
                    panic!("probe passed but paint failed at side {side}, scale {scale}, offset {offset}")
                });
                let (x, y) = layout.origin();
                let qr = layout.total_modules() as f32 * layout.module_px();
                for value in [x, y] {
                    assert!(
                        (value * scale - (value * scale).round()).abs() < 1e-3,
                        "offset {offset} scale {scale} produced a fractional device origin"
                    );
                }
                assert!(x >= offset - 1e-3 && y >= offset - 1e-3);
                assert!(x + qr <= offset + side + 1e-3);
                assert!(y + qr <= offset + side + 1e-3);
            }
        }
    }
}

/// Independent rounding at both axes: The x and y coordinates can take any fractional value, yet they will still remain within the canvas.
///
/// The canvas is usually square in shape. However, when sidebars are collapsed, or when labels or
/// inner margins are applied, the starting points of the two axes may differ. Using the same
/// adsorption result multiple times can lead to overshoot on one axis or leaving behind
/// half-pixels. Therefore, it’s necessary to solve these issues separately for each case.
#[test]
fn qr_origin_aligns_each_axis_independently() {
    use super::super::layout::qr_layout;
    use gpui_kit::{Bounds, point, px, size};

    let matrix = patterned_qr(21, 2);
    // Width: 150 → 5 units per device/module; Total width: 145 units. Height: 170 units. These dimensions affect the vertical centering margin.
    let bounds = Bounds::new(point(px(4.5), px(9.25)), size(px(150.0), px(170.0)));
    let layout = qr_layout(&matrix, bounds, 1.0).expect("valid layout");
    assert!((layout.module_px() - 5.0).abs() < 1e-6);
    let (x, y) = layout.origin();
    assert!((x - x.round()).abs() < 1e-6, "x is off the device grid");
    assert!((y - y.round()).abs() < 1e-6, "y is off the device grid");
    assert!(x >= 4.5 && x + 145.0 <= 154.5 + 1e-3);
    assert!(y >= 9.25 && y + 145.0 <= 179.25 + 1e-3);
}

/// The directory mode must disable file selection and retain directory selection options. The behavior of both open and save operations remains unchanged.
#[test]
fn directory_picker_disables_files_and_keeps_directory_selection() {
    use super::super::layout::path_prompt_options;
    use kerminal_plugin_protocol::native::PickerMode;

    let directory = path_prompt_options(PickerMode::Directory).expect("directory prompt");
    assert!(!directory.files);
    assert!(directory.directories);
    assert!(!directory.multiple);
    let open = path_prompt_options(PickerMode::Open).expect("open prompt");
    assert!(open.files && open.directories && !open.multiple);
    assert!(path_prompt_options(PickerMode::Save).is_none());
}

/// The path and QR code must be rendered with actual visual elements; if there is no static area matrix, the host will verify it and create a static area accordingly.
#[gpui_kit::test]
fn qrcode_and_directory_path_render_through_real_renderer(app: &mut gpui_kit::TestAppContext) {
    use kerminal_application::{ApplicationTaskExecutor, plugin_ports::PluginViewIdentity};
    use std::{cell::RefCell, rc::Rc, sync::Arc};

    let runtime_guard = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let executor = ApplicationTaskExecutor::new(runtime_guard.handle().clone());
    let prepared = pending_open_plugin();
    let identity = PluginViewIdentity {
        plugin: prepared.id.clone(),
        view: "main".into(),
        instance: "instance-qrcode".into(),
        generation: 1,
    };
    let matrix = (0..21)
        .map(|row| {
            (0..21)
                .map(|column| if (row + column) % 3 == 0 { '1' } else { '0' })
                .collect::<String>()
        })
        .collect::<Vec<_>>()
        .join("\n");
    let view_json = serde_json::json!({
        "schema":1,
        "data":{"qr":matrix,"share":{"dir":""}},
        "root":{"type":"stack","gap":"md","children":[
            {"type":"path","bind":"share.dir","label":"共享目录","mode":"directory"},
            {"type":"qrcode","matrix":"$qr","label":"扫码打开"}
        ]}
    });
    let view = Arc::new(
        kerminal_plugin_protocol::native::parse_native_view(
            &serde_json::to_vec(&view_json).unwrap(),
        )
        .unwrap(),
    );
    let config = super::NativeRendererConfig {
        prepared,
        view,
        identity,
        scope: serde_json::json!({}),
        saved_state: None,
        initial_data: None,
        runtime: Arc::new(PendingOpenRuntime::default()),
        executor,
        locale: "en".into(),
        content_identity: None,
        embedded_form: None,
    };
    app.update(crate::init);
    let slot = Rc::new(RefCell::new(None));
    let mounted = slot.clone();
    let (_, visual) = app.add_window_view(move |window, cx| {
        let renderer = super::NativeRenderer::mount(config, window, cx).unwrap();
        *mounted.borrow_mut() = Some(renderer.clone());
        gpui_kit::base::Root::new(renderer, window, cx)
    });
    let renderer = slot.borrow_mut().take().expect("renderer mounted");
    visual.run_until_parked();
    visual.update(|_, cx| {
        assert!(renderer.read(cx).error.is_none());
        renderer.update(cx, |renderer, _| renderer.cancellation.cancel());
    });
}

/// The external content factory only accepts the `state_version` specified in the manifest. Version zero hosts are no longer allowed to restore envelopes.
/// @author kongweiguang
#[test]
fn external_content_factory_rejects_state_version_zero_and_mismatched_versions() {
    use super::super::factories::{ExternalContentFactory, ExternalViewServices};
    use crate::plugins::content::ContentFactory;
    use kerminal_application::{ApplicationTaskExecutor, plugin_ports::PreparedPlugin};
    use kerminal_domain::plugins::{PluginId, PluginVersion};
    use kerminal_plugin_protocol::{ManifestPolicy, ValidatedPackage, parse_manifest};
    use std::{path::PathBuf, sync::Arc};

    let runtime_guard = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let manifest_json = serde_json::json!({
        "schema":1, "id":"acme.notes", "name":{"en":"Notes"},
        "description":{"en":"Notes"}, "version":"1.0.0", "api":"^1.0",
        "publisher":"acme", "runtime":{"kind":"none"},
        "views":{"main":{"kind":"native","file":"views/main.json"}},
        "contributes":{"tabs":[{"id":"editor","title":"Editor","view":"main","state_version":2}]}
    });
    let manifest = parse_manifest(
        &serde_json::to_vec(&manifest_json).unwrap(),
        ManifestPolicy::ThirdParty,
    )
    .unwrap();
    let contribution = manifest.contributes.tabs[0].clone();
    let prepared = Arc::new(PreparedPlugin {
        id: PluginId::parse("acme.notes").unwrap(),
        version: PluginVersion::parse("1.0.0").unwrap(),
        directory: PathBuf::from("fixture"),
        package: Arc::new(ValidatedPackage {
            manifest,
            files: BTreeMap::new(),
            views: BTreeMap::new(),
            configuration_schemas: BTreeMap::new(),
        }),
        native_views: BTreeMap::from([(
            "main".to_owned(),
            Arc::new(serde_json::json!({"schema":1,"root":{"type":"text","text":"Hello"}})),
        )]),
        localizations: BTreeMap::new(),
        resources: BTreeMap::new(),
    });
    let services = ExternalViewServices::new(
        Arc::new(PendingOpenRuntime::default()),
        ApplicationTaskExecutor::new(runtime_guard.handle().clone()),
        "en",
    );
    let factory = ExternalContentFactory::new(prepared, contribution, services).unwrap();
    assert!(factory.supports_state_version(2));
    assert!(!factory.supports_state_version(0));
    assert!(!factory.supports_state_version(1));
    assert!(!factory.supports_state_version(3));
}

/// `KeyValue` nodes and all typed appearance fields can be properly mounted and rendered using real rendering entities.
/// @author kongweiguang
#[gpui_kit::test]
fn keyvalue_and_typed_appearance_nodes_render_through_real_renderer(
    app: &mut gpui_kit::TestAppContext,
) {
    use kerminal_application::{ApplicationTaskExecutor, plugin_ports::PluginViewIdentity};
    use std::{cell::RefCell, rc::Rc, sync::Arc};

    let runtime_guard = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let executor = ApplicationTaskExecutor::new(runtime_guard.handle().clone());
    let prepared = pending_open_plugin();
    let identity = PluginViewIdentity {
        plugin: prepared.id.clone(),
        view: "main".into(),
        instance: "instance-keyvalue".into(),
        generation: 1,
    };
    let view_json = serde_json::json!({
        "schema": 1,
        "data": {
            "endpoint": "127.0.0.1:8080",
            "selected": "eth0",
            "copied": "",
            "feedback": {"error": ""},
            "rows": [
                {"id": "eth0", "title": "192.168.1.10", "group": "LAN"}
            ]
        },
        "root": {
            "type": "scroll",
            "appearance": "inset",
            "action_error": "$feedback.error",
            "child": {
                "type": "section",
                "title": "Status",
                "appearance": "grouped",
                "children": [
                    {
                        "type": "keyvalue",
                        "label": "Endpoint",
                        "value": "$endpoint",
                        "copyable": true,
                        "monospace": true,
                        "tone": "success"
                    },
                    {
                        "type": "list",
                        "items": "$rows",
                        "key": "id",
                        "title": "title",
                        "subtitle": "group",
                        "appearance": "flat-copy-list",
                        "selected_binding": "$selected",
                        "copied_binding": "$copied",
                        "row_action": "copy",
                        "on_activate": "select"
                    },
                    {
                        "type": "button",
                        "label": "Open",
                        "action": "open",
                        "requires_text": "$endpoint"
                    }
                ]
            }
        }
    });
    let view = Arc::new(
        kerminal_plugin_protocol::native::parse_native_view(
            &serde_json::to_vec(&view_json).unwrap(),
        )
        .unwrap(),
    );
    let config = super::NativeRendererConfig {
        prepared,
        view,
        identity,
        scope: serde_json::json!({}),
        saved_state: None,
        initial_data: None,
        runtime: Arc::new(PendingOpenRuntime::default()),
        executor,
        locale: "en".into(),
        content_identity: None,
        embedded_form: None,
    };
    app.update(crate::init);
    let slot = Rc::new(RefCell::new(None));
    let mounted = slot.clone();
    let (_, visual) = app.add_window_view(move |window, cx| {
        let renderer = super::NativeRenderer::mount(config, window, cx).unwrap();
        *mounted.borrow_mut() = Some(renderer.clone());
        gpui_kit::base::Root::new(renderer, window, cx)
    });
    let renderer = slot.borrow_mut().take().expect("renderer mounted");
    visual.run_until_parked();
    visual.update(|_, cx| {
        assert!(renderer.read(cx).error.is_none());
        renderer.update(cx, |renderer, _| renderer.cancellation.cancel());
    });
}

struct ChannelSubscription {
    rx: tokio::sync::mpsc::UnboundedReceiver<Option<super::RuntimeEvent>>,
}

impl super::RuntimeSubscription for ChannelSubscription {
    /// Receiving events or disconnection signals from the controllable channel (`None`), to accurately reproduce the event flow after reconnection.
    ///
    /// @author kongweiguang
    fn recv(
        &mut self,
        cancellation: tokio_util::sync::CancellationToken,
    ) -> super::super::runtime::RuntimeEventFuture<'_> {
        Box::pin(async move {
            tokio::select! {
                _ = cancellation.cancelled() => Ok(None),
                event = self.rx.recv() => Ok(event.flatten()),
            }
        })
    }
}

struct InteractiveTestRuntime {
    subscribes: std::sync::atomic::AtomicUsize,
    sender:
        std::sync::Mutex<Option<tokio::sync::mpsc::UnboundedSender<Option<super::RuntimeEvent>>>>,
    cached: std::sync::Mutex<serde_json::Value>,
}

impl InteractiveTestRuntime {
    fn new(initial: serde_json::Value) -> Self {
        Self {
            subscribes: std::sync::atomic::AtomicUsize::new(0),
            sender: std::sync::Mutex::new(None),
            cached: std::sync::Mutex::new(initial),
        }
    }

    fn push_event(&self, event: Option<super::RuntimeEvent>) {
        if let Some(tx) = self.sender.lock().unwrap().as_ref() {
            let _ = tx.send(event);
        }
    }
}

impl super::AsyncViewRuntime for InteractiveTestRuntime {
    fn request(
        &self,
        request: super::RuntimeRequest,
    ) -> super::super::runtime::RuntimeFuture<super::RuntimeReply> {
        let method = request.method;
        Box::pin(async move {
            if method == "view.open" || method == "view.visibility" {
                Ok(super::RuntimeReply {
                    process_generation: 1,
                    value: serde_json::json!({}),
                })
            } else {
                Err(kerminal_application::AppError::unsupported(
                    "unexpected request",
                ))
            }
        })
    }

    fn notify(&self, _: super::RuntimeRequest) -> super::super::runtime::RuntimeFuture<()> {
        Box::pin(async { Ok(()) })
    }

    fn subscribe(
        &self,
        _: &kerminal_application::plugin_ports::PluginViewIdentity,
    ) -> kerminal_application::AppResult<Box<dyn super::RuntimeSubscription>> {
        self.subscribes
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        *self.sender.lock().unwrap() = Some(tx);
        Ok(Box::new(ChannelSubscription { rx }))
    }

    fn cached_state(
        &self,
        _: &kerminal_application::plugin_ports::PluginViewIdentity,
    ) -> kerminal_application::AppResult<
        Option<kerminal_application::plugin_ports::PluginViewSavedState>,
    > {
        Ok(None)
    }

    fn cached_data(
        &self,
        _: &kerminal_application::plugin_ports::PluginViewIdentity,
    ) -> kerminal_application::AppResult<Option<serde_json::Value>> {
        Ok(Some(self.cached.lock().unwrap().clone()))
    }

    fn store_secret(
        &self,
        _: kerminal_application::plugin_ports::PluginViewIdentity,
        _: String,
        _: zeroize::Zeroizing<String>,
        _: std::time::Instant,
        _: tokio_util::sync::CancellationToken,
    ) -> super::super::runtime::RuntimeFuture<String> {
        Box::pin(async { Ok("vault://secret/ref-1".to_owned()) })
    }
}

/// After the event flow is interrupted and enters `Failed`, `retry()` must re-call `subscribe()` to
/// rebuild `watch()` subscriptions. It is not possible to simply restore the snapshot and then let
/// subsequent `ViewUpdate`s be permanently lost.
///
/// @author kongweiguang
#[gpui_kit::test]
fn retry_recreates_subscription_after_event_stream_disconnect(app: &mut gpui_kit::TestAppContext) {
    use kerminal_application::{ApplicationTaskExecutor, plugin_ports::PluginViewIdentity};
    use serde_json::json;
    use std::{cell::RefCell, rc::Rc, sync::Arc};

    let runtime_guard = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let prepared = pending_open_plugin();
    let identity = PluginViewIdentity {
        plugin: prepared.id.clone(),
        view: "main".into(),
        instance: "retry-rewatch".into(),
        generation: 1,
    };
    let view = Arc::new(
        kerminal_plugin_protocol::native::parse_native_view(
            br#"{"schema":1,"data":{"status":"initial"},"root":{"type":"text","text":"$status"}}"#,
        )
        .unwrap(),
    );
    let backend = Arc::new(InteractiveTestRuntime::new(json!({"status": "initial"})));
    let config = super::NativeRendererConfig {
        prepared,
        view,
        identity: identity.clone(),
        scope: json!({}),
        saved_state: None,
        initial_data: None,
        runtime: backend.clone(),
        executor: ApplicationTaskExecutor::new(runtime_guard.handle().clone()),
        locale: "en".into(),
        content_identity: None,
        embedded_form: None,
    };
    app.update(crate::init);
    let slot = Rc::new(RefCell::new(None));
    let mounted = slot.clone();
    let (_, visual) = app.add_window_view(move |window, cx| {
        let renderer = super::NativeRenderer::mount(config, window, cx).unwrap();
        *mounted.borrow_mut() = Some(renderer.clone());
        gpui_kit::base::Root::new(renderer, window, cx)
    });
    let renderer = slot.borrow_mut().take().unwrap();
    for _ in 0..8 {
        runtime_guard.block_on(async { tokio::task::yield_now().await });
        visual.run_until_parked();
    }
    visual.update(|_, cx| {
        let read = renderer.read(cx);
        assert_eq!(read.status, super::OpenStatus::Ready);
        assert!(read.watch_active);
    });
    assert_eq!(
        backend.subscribes.load(std::sync::atomic::Ordering::SeqCst),
        1
    );

    backend.push_event(None);
    for _ in 0..8 {
        runtime_guard.block_on(async { tokio::task::yield_now().await });
        visual.run_until_parked();
    }
    visual.update(|window, cx| {
        let read = renderer.read(cx);
        assert!(matches!(read.status, super::OpenStatus::Failed(_)));
        assert!(!read.watch_active);
        *backend.cached.lock().unwrap() = json!({"status": "recovered"});
        renderer.update(cx, |renderer, cx| renderer.retry(window, cx));
    });
    assert_eq!(
        backend.subscribes.load(std::sync::atomic::Ordering::SeqCst),
        2
    );
    visual.update(|_, cx| {
        let read = renderer.read(cx);
        assert_eq!(read.status, super::OpenStatus::Ready);
        assert!(read.watch_active);
        assert_eq!(read.projection.state().data()["status"], json!("recovered"));
    });

    backend.push_event(Some(super::RuntimeEvent::ViewUpdate {
        identity,
        process_generation: 1,
        patch: json!({"status": "live-after-retry"}),
    }));
    for _ in 0..8 {
        runtime_guard.block_on(async { tokio::task::yield_now().await });
        visual.run_until_parked();
    }
    visual.update(|_, cx| {
        assert_eq!(
            renderer.read(cx).projection.state().data()["status"],
            json!("live-after-retry")
        );
        renderer.update(cx, |renderer, _| renderer.cancellation.cancel());
    });
}

/// After connecting to `accept_remote` / `acknowledge_new_value`, it should correctly synchronize
/// input and errors. After successful secret storage, the control will be cleared, references will
/// be written, and a "saved" feedback will be displayed. Additionally, nodes
/// `Tabs`/`Badge`/`Notice`/`FlatCopyList`/`KeyValue` can be fully mounted and rendered through the
/// real renderer.
///
/// @author kongweiguang
#[gpui_kit::test]
fn conflict_actions_secret_feedback_and_typed_nodes_render(app: &mut gpui_kit::TestAppContext) {
    use gpui_kit::component::input::InputEvent;
    use kerminal_application::{ApplicationTaskExecutor, plugin_ports::PluginViewIdentity};
    use serde_json::json;
    use std::{cell::RefCell, rc::Rc, sync::Arc};

    let runtime_guard = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let prepared = pending_open_plugin();
    let identity = PluginViewIdentity {
        plugin: prepared.id.clone(),
        view: "main".into(),
        instance: "conflict-and-secret".into(),
        generation: 1,
    };
    let view_json = json!({
        "schema": 1,
        "data": {
            "name": "initial",
            "token": "",
            "endpoint": "127.0.0.1:9000",
            "feedback": {"error": ""},
            "rows": [{"id": "row-1", "title": "10.0.0.1", "group": "Tailscale"}]
        },
        "root": {
            "type": "stack",
            "children": [
                {"type": "input", "bind": "name", "label": "Name"},
                {"type": "secret", "bind": "token", "label": "Token"},
                {"type": "notice", "text": "$feedback.error", "tone": "danger"},
                {"type": "notice", "text": "Heads up", "tone": "warning"},
                {"type": "badge", "text": "Active", "tone": "success"},
                {"type": "text", "text": "Label", "appearance": "label", "tone": "success"},
                {"type": "keyvalue", "label": "Endpoint", "value": "$endpoint", "copyable": true, "monospace": true},
                {"type": "tabs", "tabs": [
                    {"id": "a", "title": "Endpoints", "content": {
                        "type": "list",
                        "items": "$rows",
                        "key": "id",
                        "title": "title",
                        "subtitle": "group",
                        "appearance": "flat-copy-list",
                        "on_activate": "select"
                    }},
                    {"id": "b", "title": "About", "content": {"type": "text", "text": "Details", "appearance": "value", "tone": "muted"}}
                ]}
            ]
        }
    });
    let view = Arc::new(
        kerminal_plugin_protocol::native::parse_native_view(
            &serde_json::to_vec(&view_json).unwrap(),
        )
        .unwrap(),
    );
    let backend = Arc::new(InteractiveTestRuntime::new(view_json["data"].clone()));
    let config = super::NativeRendererConfig {
        prepared,
        view,
        identity: identity.clone(),
        scope: json!({}),
        saved_state: None,
        initial_data: None,
        runtime: backend,
        executor: ApplicationTaskExecutor::new(runtime_guard.handle().clone()),
        locale: "en".into(),
        content_identity: None,
        embedded_form: None,
    };
    app.update(crate::init);
    let slot = Rc::new(RefCell::new(None));
    let mounted = slot.clone();
    let (_, visual) = app.add_window_view(move |window, cx| {
        let renderer = super::NativeRenderer::mount(config, window, cx).unwrap();
        *mounted.borrow_mut() = Some(renderer.clone());
        gpui_kit::base::Root::new(renderer, window, cx)
    });
    let renderer = slot.borrow_mut().take().unwrap();
    for _ in 0..8 {
        runtime_guard.block_on(async { tokio::task::yield_now().await });
        visual.run_until_parked();
    }

    let name_path = super::super::state::BindingPath::parse("name").unwrap();
    visual.update(|window, cx| {
        renderer.update(cx, |renderer, cx| {
            renderer.edit_field("name", json!("local-draft"), cx);
            renderer.sync_controls(window, cx);
            renderer.event(
                super::RuntimeEvent::ViewUpdate {
                    identity: identity.clone(),
                    process_generation: 1,
                    patch: json!({"name": "remote-1"}),
                },
                window,
                cx,
            );
            assert!(renderer.projection.state().has_new_value(&name_path));
            renderer.dismiss_new_value_field("name", cx);
            assert!(!renderer.projection.state().has_new_value(&name_path));
            assert_eq!(renderer.field_value("name"), Some(&json!("local-draft")));

            renderer.event(
                super::RuntimeEvent::ViewUpdate {
                    identity: identity.clone(),
                    process_generation: 1,
                    patch: json!({"name": "remote-2"}),
                },
                window,
                cx,
            );
            assert!(renderer.projection.state().has_new_value(&name_path));
            renderer.field_errors.insert("name".into(), "err".into());
            renderer.accept_remote_field("name", window, cx);
            assert!(!renderer.projection.state().has_new_value(&name_path));
            assert!(!renderer.projection.state().is_dirty(&name_path));
            assert!(!renderer.field_errors.contains_key("name"));
            if let super::FieldControl::Input { state, .. } = &renderer.fields["root.0"] {
                assert_eq!(state.read(cx).value().as_ref(), "remote-2");
            } else {
                panic!("expected name input");
            }

            if let super::FieldControl::Input { state, .. } = &renderer.fields["root.1"] {
                state.update(cx, |input, cx| {
                    input.set_value("top-secret", window, cx);
                });
            } else {
                panic!("expected secret input");
            }
            renderer.save_secret("root.1", cx);
        });
    });
    for _ in 0..8 {
        runtime_guard.block_on(async { tokio::task::yield_now().await });
        visual.run_until_parked();
    }
    visual.update(|_, cx| {
        renderer.update(cx, |renderer, cx| {
            assert_eq!(
                renderer.field_value("token"),
                Some(&json!("vault://secret/ref-1"))
            );
            if let super::FieldControl::Input {
                state,
                secret_write: Some(write),
                ..
            } = &renderer.fields["root.1"]
            {
                assert_eq!(state.read(cx).value().as_ref(), "");
                assert!(write.is_saved());
                state.update(cx, |_, cx| cx.emit(InputEvent::Change));
            } else {
                panic!("expected secret input with write state");
            }
        });
    });
    visual.run_until_parked();
    visual.update(|_, cx| {
        renderer.update(cx, |renderer, _cx| {
            if let super::FieldControl::Input {
                secret_write: Some(write),
                ..
            } = &renderer.fields["root.1"]
            {
                assert!(!write.is_saved());
            }
            renderer.cancellation.cancel();
        });
    });
}

/// When the snapshot recovery fails, only `OpenStatus::Failed` is updated, and `error` is cleared. This prevents two error messages from being displayed on the interface simultaneously.
///
/// @author kongweiguang
#[gpui_kit::test]
fn retry_resync_failure_replaces_failed_status_without_duplicate_error_banner(
    app: &mut gpui_kit::TestAppContext,
) {
    use kerminal_application::{ApplicationTaskExecutor, plugin_ports::PluginViewIdentity};
    use serde_json::json;
    use std::{cell::RefCell, rc::Rc, sync::Arc};

    let runtime_guard = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let prepared = pending_open_plugin();
    let identity = PluginViewIdentity {
        plugin: prepared.id.clone(),
        view: "main".into(),
        instance: "retry-single-banner".into(),
        generation: 1,
    };
    let view = Arc::new(
        kerminal_plugin_protocol::native::parse_native_view(
            br#"{"schema":1,"root":{"type":"text","text":"Hello"}}"#,
        )
        .unwrap(),
    );
    let backend = Arc::new(PendingOpenRuntime::default());
    let config = super::NativeRendererConfig {
        prepared,
        view,
        identity,
        scope: json!({}),
        saved_state: None,
        initial_data: None,
        runtime: backend,
        executor: ApplicationTaskExecutor::new(runtime_guard.handle().clone()),
        locale: "en".into(),
        content_identity: None,
        embedded_form: None,
    };
    app.update(crate::init);
    let slot = Rc::new(RefCell::new(None));
    let mounted = slot.clone();
    let (_, visual) = app.add_window_view(move |window, cx| {
        let renderer = super::NativeRenderer::mount(config, window, cx).unwrap();
        *mounted.borrow_mut() = Some(renderer.clone());
        gpui_kit::base::Root::new(renderer, window, cx)
    });
    let renderer = slot.borrow_mut().take().unwrap();
    visual.update(|window, cx| {
        renderer.update(cx, |renderer, cx| {
            renderer.opened = true;
            renderer.process_generation = Some(1);
            renderer.status = super::OpenStatus::Failed("old failure".into());
            renderer.error = Some("stale inline error".into());
            renderer.retry(window, cx);
            assert!(matches!(renderer.status, super::OpenStatus::Failed(_)));
            assert!(
                renderer.error.is_none(),
                "retry resync 失败后不得同时保留 error 叠加两条错误横幅"
            );
            renderer.cancellation.cancel();
        });
    });
}

/// After the first attempt fails, clicking "Retry" requires reaching `retry_open` to clear the
/// supervisor's error status. When `ProcessState::Failed` is reached first, `finish_open` retains
/// more detailed error messages for startup. Once ready, receiving `Failed` requires clearing the
/// generation to prevent false recoveries.
///
/// @author kongweiguang
#[gpui_kit::test]
fn retry_after_initial_open_failure_uses_retry_open_and_preserves_specific_error(
    app: &mut gpui_kit::TestAppContext,
) {
    use kerminal_application::{
        AppError, ApplicationTaskExecutor, plugin_ports::PluginViewIdentity,
    };
    use kerminal_domain::plugins::PluginRuntimeState;
    use serde_json::json;
    use std::{
        cell::RefCell,
        rc::Rc,
        sync::{
            Arc, Mutex,
            atomic::{AtomicUsize, Ordering},
        },
    };

    #[derive(Default)]
    struct RetryOpenRuntime {
        normal_opens: AtomicUsize,
        retry_opens: AtomicUsize,
        retry_reopens: AtomicUsize,
        cached: Mutex<Option<serde_json::Value>>,
    }

    impl super::AsyncViewRuntime for RetryOpenRuntime {
        fn retry_open(
            &self,
            _request: super::RuntimeRequest,
        ) -> super::super::runtime::RuntimeFuture<super::RuntimeReply> {
            self.retry_opens.fetch_add(1, Ordering::SeqCst);
            *self.cached.lock().unwrap() = Some(json!({"top_badge": "空闲"}));
            Box::pin(async {
                Ok(super::RuntimeReply {
                    process_generation: 2,
                    value: json!({"data": {"top_badge": "空闲"}}),
                })
            })
        }

        fn retry_reopen(
            &self,
            _: PluginViewIdentity,
            _: std::time::Instant,
            _: tokio_util::sync::CancellationToken,
        ) -> super::super::runtime::RuntimeFuture<u64> {
            self.retry_reopens.fetch_add(1, Ordering::SeqCst);
            Box::pin(async { Ok(3) })
        }

        fn request(
            &self,
            request: super::RuntimeRequest,
        ) -> super::super::runtime::RuntimeFuture<super::RuntimeReply> {
            if request.method == "view.open" {
                self.normal_opens.fetch_add(1, Ordering::SeqCst);
                return Box::pin(async {
                    Err(AppError::infrastructure(
                        "插件缺少系统运行库（DLL），无法启动（0xC0000135）",
                    ))
                });
            }
            Box::pin(async {
                Ok(super::RuntimeReply {
                    process_generation: 2,
                    value: json!({}),
                })
            })
        }

        fn notify(&self, _: super::RuntimeRequest) -> super::super::runtime::RuntimeFuture<()> {
            Box::pin(async { Ok(()) })
        }

        fn subscribe(
            &self,
            _: &PluginViewIdentity,
        ) -> kerminal_application::AppResult<Box<dyn super::RuntimeSubscription>> {
            Ok(Box::new(PendingSubscription))
        }

        fn cached_state(
            &self,
            _: &PluginViewIdentity,
        ) -> kerminal_application::AppResult<
            Option<kerminal_application::plugin_ports::PluginViewSavedState>,
        > {
            Ok(None)
        }

        fn cached_data(
            &self,
            _: &PluginViewIdentity,
        ) -> kerminal_application::AppResult<Option<serde_json::Value>> {
            Ok(self.cached.lock().unwrap().clone())
        }

        fn store_secret(
            &self,
            _: PluginViewIdentity,
            _: String,
            _: zeroize::Zeroizing<String>,
            _: std::time::Instant,
            _: tokio_util::sync::CancellationToken,
        ) -> super::super::runtime::RuntimeFuture<String> {
            Box::pin(async { Err(AppError::unsupported("测试凭据")) })
        }
    }

    let runtime_guard = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let prepared = pending_open_plugin();
    let identity = PluginViewIdentity {
        plugin: prepared.id.clone(),
        view: "main".into(),
        instance: "retry-initial-open".into(),
        generation: 1,
    };
    let view = Arc::new(
        kerminal_plugin_protocol::native::parse_native_view(
            br#"{"schema":1,"data":{"top_badge":""},"root":{"type":"badge","text":"$top_badge"}}"#,
        )
        .unwrap(),
    );
    let backend = Arc::new(RetryOpenRuntime::default());
    let config = super::NativeRendererConfig {
        prepared,
        view,
        identity: identity.clone(),
        scope: json!({}),
        saved_state: None,
        initial_data: None,
        runtime: backend.clone(),
        executor: ApplicationTaskExecutor::new(runtime_guard.handle().clone()),
        locale: "zh-CN".into(),
        content_identity: None,
        embedded_form: None,
    };
    app.update(crate::init);
    let slot = Rc::new(RefCell::new(None));
    let mounted = slot.clone();
    let (_, visual) = app.add_window_view(move |window, cx| {
        let renderer = super::NativeRenderer::mount(config, window, cx).unwrap();
        *mounted.borrow_mut() = Some(renderer.clone());
        gpui_kit::base::Root::new(renderer, window, cx)
    });
    let renderer = slot.borrow_mut().take().unwrap();

    // Simulates the scenario where the ProcessState::Failed event occurs before the failure notification is sent upon view.open.
    visual.update(|window, cx| {
        renderer.update(cx, |renderer, cx| {
            assert!(!renderer.is_node_visible(&renderer.projection.view().root));
            renderer.event(
                super::RuntimeEvent::ProcessState {
                    plugin: identity.plugin.clone(),
                    state: PluginRuntimeState::Failed,
                },
                window,
                cx,
            );
        });
    });
    for _ in 0..8 {
        runtime_guard.block_on(async { tokio::task::yield_now().await });
        visual.run_until_parked();
    }
    visual.update(|window, cx| {
        renderer.update(cx, |renderer, cx| {
            assert_eq!(backend.normal_opens.load(Ordering::SeqCst), 1);
            assert!(!renderer.opened);
            assert_eq!(
                renderer.status,
                super::OpenStatus::Failed(
                    "插件缺少系统运行库（DLL），无法启动（0xC0000135）".into()
                )
            );
            // If the first attempt fails, click “Retry”. In this case, a retry_open operation should be performed instead of a regular request.
            renderer.retry(window, cx);
        });
    });
    for _ in 0..8 {
        runtime_guard.block_on(async { tokio::task::yield_now().await });
        visual.run_until_parked();
    }
    visual.update(|window, cx| {
        renderer.update(cx, |renderer, cx| {
            assert_eq!(backend.retry_opens.load(Ordering::SeqCst), 1);
            assert_eq!(renderer.status, super::OpenStatus::Ready);
            assert_eq!(renderer.process_generation, Some(2));
            assert!(renderer.is_node_visible(&renderer.projection.view().root));

            // When the system is in the ready state, it still receives “ProcessState::Failed” as a result. In such cases, it’s necessary to clear the “process_generation” field and use “retry_reopen” for retrying the process.
            renderer.event(
                super::RuntimeEvent::ProcessState {
                    plugin: identity.plugin.clone(),
                    state: PluginRuntimeState::Failed,
                },
                window,
                cx,
            );
            assert!(renderer.process_generation.is_none());
            assert!(matches!(renderer.status, super::OpenStatus::Failed(_)));
            renderer.retry(window, cx);
        });
    });
    for _ in 0..8 {
        runtime_guard.block_on(async { tokio::task::yield_now().await });
        visual.run_until_parked();
    }
    visual.update(|_, cx| {
        renderer.update(cx, |renderer, _| {
            assert_eq!(backend.retry_reopens.load(Ordering::SeqCst), 1);
            assert_eq!(renderer.status, super::OpenStatus::Ready);
            assert_eq!(renderer.process_generation, Some(3));
            renderer.cancellation.cancel();
        });
    });
}
