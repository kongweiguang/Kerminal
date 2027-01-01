//! Isolate the lifecycle testing of use cases for operational applications.
//!
//! @author kongweiguang

use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, AtomicUsize, Ordering},
};

use async_trait::async_trait;
use kerminal_application::{
    AppError, AppResult, PublicErrorCode,
    operations::{
        PortForwardDefinition, PortForwardDefinitionRepository, PortForwardRuntime,
        PortForwardRuntimeHandle, PortForwardService,
    },
};
use kerminal_domain::{
    identity::HostId,
    operations::{
        ForwardEndpoint, ForwardKind, ForwardState, PortForwardConfig, ProxyApplicationOutcome,
        ProxyApplicationReason, ProxyApplyScope, ProxyProtocol,
    },
};
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

struct RuntimeFixture {
    handle: Arc<HandleFixture>,
}

struct LateRuntimeFixture {
    handle: Arc<HandleFixture>,
    entered: Arc<tokio::sync::Notify>,
    cancellation_observed: Arc<tokio::sync::Notify>,
    release: Arc<tokio::sync::Notify>,
}

#[async_trait]
impl PortForwardRuntime for LateRuntimeFixture {
    /// It simulates a situation where resources are created at the underlying level, but they are returned to the handle only after cancellation is performed. This exposes the race condition where the rollback process loses control of the owner.
    async fn start(
        &self,
        _id: String,
        _config: PortForwardConfig,
        cancel: CancellationToken,
    ) -> AppResult<Arc<dyn PortForwardRuntimeHandle>> {
        self.entered.notify_one();
        cancel.cancelled().await;
        self.cancellation_observed.notify_one();
        self.release.notified().await;
        Ok(self.handle.clone())
    }
}

struct HandleFixture {
    bind: ForwardEndpoint,
    failure: watch::Sender<Option<PublicErrorCode>>,
    close_count: AtomicUsize,
    fail_first_close: AtomicBool,
    fail_all_closes: AtomicBool,
    received_deadline: Mutex<Option<tokio::time::Instant>>,
}

#[async_trait]
impl PortForwardRuntime for RuntimeFixture {
    /// During testing, only counts of watch failures and closed listeners are generated, without creating actual network listeners.
    async fn start(
        &self,
        _id: String,
        _config: PortForwardConfig,
        _cancel: CancellationToken,
    ) -> AppResult<Arc<dyn PortForwardRuntimeHandle>> {
        Ok(self.handle.clone())
    }
}

#[async_trait]
impl PortForwardRuntimeHandle for HandleFixture {
    /// Returns the pre-configured actual binding endpoints within the fixture.
    fn actual_bind(&self) -> ForwardEndpoint {
        self.bind.clone()
    }

    /// Subscribe to the failure status of fixtures. Verifying that interruptions during activities can still update domain aggregates.
    fn subscribe_failure(&self) -> watch::Receiver<Option<PublicErrorCode>> {
        self.failure.subscribe()
    }

    /// During the counting process, requests are released to ensure that the termination operations actually shut down all underlying resources.
    async fn close_until(&self, deadline: tokio::time::Instant) -> AppResult<()> {
        self.close_count.fetch_add(1, Ordering::SeqCst);
        *self
            .received_deadline
            .lock()
            .expect("deadline mutex poisoned") = Some(deadline);
        if self.fail_first_close.swap(false, Ordering::SeqCst) {
            return Err(AppError::infrastructure("测试 forward 首次释放失败"));
        }
        if self.fail_all_closes.load(Ordering::SeqCst) {
            return Err(AppError::infrastructure("测试 forward 释放失败"));
        }
        Ok(())
    }
}

/// Verifying the status of the active tunnel will result in it being set to Failed. However, explicitly stopping the tunnel still releases the handle.
/// @author kongweiguang
#[tokio::test]
async fn active_forward_failure_remains_visible_and_can_be_stopped() {
    let (failure, _receiver) = watch::channel(None);
    let bind = endpoint(127, 0, 0, 1, 51001);
    let handle = Arc::new(HandleFixture {
        bind: bind.clone(),
        failure,
        close_count: AtomicUsize::new(0),
        fail_first_close: AtomicBool::new(false),
        fail_all_closes: AtomicBool::new(false),
        received_deadline: Mutex::new(None),
    });
    let service = PortForwardService::new(Arc::new(RuntimeFixture {
        handle: handle.clone(),
    }));
    let snapshot = service
        .start(config(), CancellationToken::new())
        .await
        .expect("fixture runtime starts");
    assert_eq!(snapshot.forward.state, ForwardState::Active);
    assert_eq!(snapshot.actual_bind, bind);

    handle
        .failure
        .send(Some(PublicErrorCode::Infrastructure))
        .expect("service monitor subscribes before failure");
    let failed = tokio::time::timeout(std::time::Duration::from_secs(1), async {
        loop {
            if let Some(snapshot) = service.get(&snapshot.forward.id).await
                && snapshot.forward.state == ForwardState::Failed
            {
                break snapshot;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("active failure observed");
    assert_eq!(failed.failure_code, Some(PublicErrorCode::Infrastructure));

    service
        .stop(&failed.forward.id)
        .await
        .expect("failed forward can be stopped");
    assert_eq!(handle.close_count.load(Ordering::SeqCst), 2);
    assert!(service.get(&failed.forward.id).await.is_none());
}

/// Verifying asynchronous disconnection will ensure that the directory revision is updated accordingly. This allows the UI to re-read the “Failed” status without requiring manual refreshing of the page.
#[tokio::test]
async fn asynchronous_forward_failure_publishes_snapshot_change() {
    let (failure, _receiver) = watch::channel(None);
    let handle = Arc::new(HandleFixture {
        bind: endpoint(127, 0, 0, 1, 51007),
        failure,
        close_count: AtomicUsize::new(0),
        fail_first_close: AtomicBool::new(false),
        fail_all_closes: AtomicBool::new(false),
        received_deadline: Mutex::new(None),
    });
    let service = PortForwardService::new(Arc::new(RuntimeFixture {
        handle: handle.clone(),
    }));
    let mut changes = service.subscribe_changes();
    let snapshot = service
        .start(config(), CancellationToken::new())
        .await
        .expect("fixture runtime starts");
    let _ = changes.borrow_and_update();

    handle
        .failure
        .send(Some(PublicErrorCode::Infrastructure))
        .expect("service monitor subscribes before failure");
    tokio::time::timeout(std::time::Duration::from_secs(1), changes.changed())
        .await
        .expect("async failure publishes promptly")
        .expect("service revision feed remains open");

    let current = service
        .get(&snapshot.forward.id)
        .await
        .expect("failed forward remains available for cleanup");
    assert_eq!(current.forward.state, ForwardState::Failed);
    service
        .stop(&snapshot.forward.id)
        .await
        .expect("fixture cleanup succeeds");
}

/// Canceling the request will not trigger the underlying runtime, nor will it create any active instances.
#[tokio::test]
async fn cancelled_start_is_rejected_before_runtime_creation() {
    let (failure, _receiver) = watch::channel(None);
    let handle = Arc::new(HandleFixture {
        bind: endpoint(127, 0, 0, 1, 51002),
        failure,
        close_count: AtomicUsize::new(0),
        fail_first_close: AtomicBool::new(false),
        fail_all_closes: AtomicBool::new(false),
        received_deadline: Mutex::new(None),
    });
    let service = PortForwardService::new(Arc::new(RuntimeFixture {
        handle: handle.clone(),
    }));
    let cancel = CancellationToken::new();
    cancel.cancel();
    let result = service.start(config(), cancel).await;
    assert!(matches!(result, Err(AppError::Cancelled { .. })));
    assert!(service.list().await.is_empty());
    assert_eq!(handle.close_count.load(Ordering::SeqCst), 0);
}

/// When shutting down and terminating concurrent forwarding, resources are tried one by one. If one attempt fails, the instance will be retained for retrying during the next shutdown process.
#[tokio::test]
async fn shutdown_continues_closing_forwards_after_one_failure() {
    let (failure, _receiver) = watch::channel(None);
    let handle = Arc::new(HandleFixture {
        bind: endpoint(127, 0, 0, 1, 51003),
        failure,
        close_count: AtomicUsize::new(0),
        fail_first_close: AtomicBool::new(true),
        fail_all_closes: AtomicBool::new(false),
        received_deadline: Mutex::new(None),
    });
    let service = PortForwardService::new(Arc::new(RuntimeFixture {
        handle: handle.clone(),
    }));
    service
        .start(config(), CancellationToken::new())
        .await
        .expect("第一个 fixture forward 已启动");
    service
        .start(config(), CancellationToken::new())
        .await
        .expect("第二个 fixture forward 已启动");

    let first_shutdown = service
        .shutdown_until(tokio::time::Instant::now() + std::time::Duration::from_secs(2))
        .await;
    assert!(first_shutdown.is_err());
    assert_eq!(handle.close_count.load(Ordering::SeqCst), 2);
    assert_eq!(service.list().await.len(), 1);
    assert!(matches!(
        service.start(config(), CancellationToken::new()).await,
        Err(AppError::Cancelled { .. })
    ));

    service
        .shutdown_until(tokio::time::Instant::now() + std::time::Duration::from_secs(2))
        .await
        .expect("残留 failed forward 可再次释放");
    assert_eq!(handle.close_count.load(Ordering::SeqCst), 3);
    assert!(service.list().await.is_empty());
}

/// If all attempts at verification and cleanup fail, the process will be aborted. The resulting errors can then be used as sources for diagnosis purposes.
#[tokio::test]
async fn shutdown_retains_all_concurrent_close_failures() {
    let (failure, _receiver) = watch::channel(None);
    let handle = Arc::new(HandleFixture {
        bind: endpoint(127, 0, 0, 1, 51006),
        failure,
        close_count: AtomicUsize::new(0),
        fail_first_close: AtomicBool::new(false),
        fail_all_closes: AtomicBool::new(true),
        received_deadline: Mutex::new(None),
    });
    let service = PortForwardService::new(Arc::new(RuntimeFixture {
        handle: handle.clone(),
    }));
    service
        .start(config(), CancellationToken::new())
        .await
        .expect("第一个 fixture forward 已启动");
    service
        .start(config(), CancellationToken::new())
        .await
        .expect("第二个 fixture forward 已启动");

    let error = service
        .shutdown_until(tokio::time::Instant::now() + std::time::Duration::from_secs(2))
        .await
        .expect_err("两个 forward 的资源关闭均失败");

    assert_eq!(handle.close_count.load(Ordering::SeqCst), 2);
    let source = std::error::Error::source(&error).expect("保留第二个关闭失败");
    assert!(source.downcast_ref::<AppError>().is_some());
}

/// After verification and exit, the same absolute deadline for the composition root is returned to the runtime resources.
#[tokio::test]
async fn shutdown_forwards_the_shared_absolute_deadline() {
    let (failure, _receiver) = watch::channel(None);
    let handle = Arc::new(HandleFixture {
        bind: endpoint(127, 0, 0, 1, 51004),
        failure,
        close_count: AtomicUsize::new(0),
        fail_first_close: AtomicBool::new(false),
        fail_all_closes: AtomicBool::new(false),
        received_deadline: Mutex::new(None),
    });
    let service = PortForwardService::new(Arc::new(RuntimeFixture {
        handle: handle.clone(),
    }));
    service
        .start(config(), CancellationToken::new())
        .await
        .expect("fixture forward starts");
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(2);

    service
        .shutdown_until(deadline)
        .await
        .expect("forward closes within the shared deadline");

    assert_eq!(
        *handle
            .received_deadline
            .lock()
            .expect("deadline mutex poisoned"),
        Some(deadline)
    );
}

/// Dynamic forwarding only returns the available URLs and indicates no reasons for the requests to be rejected. It does not attempt to mask the fact that the request scope has changed due to changes in the terminal environment.
#[tokio::test]
async fn dynamic_forward_exposes_proxy_url_without_claiming_application() {
    let (failure, _receiver) = watch::channel(None);
    let bind = ForwardEndpoint::new("0.0.0.0", 51005).expect("valid wildcard endpoint");
    let handle = Arc::new(HandleFixture {
        bind,
        failure,
        close_count: AtomicUsize::new(0),
        fail_first_close: AtomicBool::new(false),
        fail_all_closes: AtomicBool::new(false),
        received_deadline: Mutex::new(None),
    });
    let service = PortForwardService::new(Arc::new(RuntimeFixture { handle }));
    let mut config = config();
    config.name = "dynamic test".to_owned();
    config.kind = ForwardKind::Dynamic;
    config.bind = endpoint(0, 0, 0, 0, 51005);
    config.destination = None;
    config.proxy_protocol = Some(ProxyProtocol::Socks5);
    config.proxy_apply_scope = ProxyApplyScope::ToolOnly;

    let snapshot = service
        .start(config, CancellationToken::new())
        .await
        .expect("dynamic forward starts");

    assert_eq!(
        snapshot.proxy_url.as_deref(),
        Some("socks5h://127.0.0.1:51005")
    );
    assert_eq!(
        snapshot.proxy_application,
        ProxyApplicationOutcome {
            scope: ProxyApplyScope::ToolOnly,
            applied: false,
            reason: ProxyApplicationReason::CallerMustApplyProxyUrl,
        }
    );
    service
        .stop(&snapshot.forward.id)
        .await
        .expect("dynamic forward closes");
}

/// Configure local forwarding settings. Test values should not reference user configuration directories or external services.
fn config() -> PortForwardConfig {
    PortForwardConfig {
        host_id: HostId::new(),
        name: "test-forward".to_owned(),
        kind: ForwardKind::Local,
        bind: endpoint(127, 0, 0, 1, 51001),
        destination: Some(endpoint(127, 0, 0, 1, 5432)),
        proxy_protocol: None,
        remote_access_scope: None,
        proxy_apply_scope: ProxyApplyScope::None,
    }
}

/// Attempting to configure the IPv4 endpoint failed. It appears that the test constants are not valid.
fn endpoint(a: u8, b: u8, c: u8, d: u8, port: u16) -> ForwardEndpoint {
    ForwardEndpoint::new(format!("{a}.{b}.{c}.{d}"), port).expect("valid test endpoint")
}

#[derive(Default)]
struct DefinitionsFixture(Mutex<Vec<PortForwardDefinition>>, AtomicBool);

#[async_trait]
impl PortForwardDefinitionRepository for DefinitionsFixture {
    /// The storage fixture only copies the current definitions, without creating any tunnels or files.
    async fn list(&self) -> AppResult<Vec<PortForwardDefinition>> {
        Ok(self.0.lock().unwrap().clone())
    }

    /// Same as in real storage systems: we reject duplicate IDs to prevent any potential issues caused by unconditional upserts during testing. This helps identify defects at the application layer.
    async fn create(&self, definition: PortForwardDefinition) -> AppResult<()> {
        let mut definitions = self.0.lock().unwrap();
        if definitions.iter().any(|item| item.id == definition.id) {
            return Err(AppError::conflict("duplicate definition"));
        }
        definitions.push(definition);
        if self.1.swap(false, Ordering::SeqCst) {
            return Err(AppError::outcome_unknown("fixture commit receipt lost"));
        }
        Ok(())
    }

    /// Updates only allow for the configuration of baselines that are identical to each other. Copies that have expired cannot be used for updates.
    async fn update(
        &self,
        expected: PortForwardDefinition,
        definition: PortForwardDefinition,
    ) -> AppResult<()> {
        let mut definitions = self.0.lock().unwrap();
        let item = definitions
            .iter_mut()
            .find(|item| item.id == expected.id)
            .ok_or_else(|| AppError::conflict("missing definition"))?;
        if *item != expected {
            return Err(AppError::conflict("stale definition"));
        }
        *item = definition;
        Ok(())
    }

    /// Deleting a baseline precisely means removing it completely. However, “missing” and “conflicting” terms refer to different scenarios where a baseline may still be needed or should be handled differently.
    async fn delete(&self, expected: PortForwardDefinition) -> AppResult<bool> {
        let mut definitions = self.0.lock().unwrap();
        let Some(index) = definitions.iter().position(|item| item.id == expected.id) else {
            return Ok(false);
        };
        if definitions[index] != expected {
            return Err(AppError::conflict("stale definition"));
        }
        definitions.remove(index);
        Ok(true)
    }
}

/// The save operation itself does not initiate any actions. Only after a stop command is issued can the state be preserved. Reassembling the same storage system will only restore the stopped state, but not the listeners associated with it.
#[tokio::test]
async fn saved_forward_lifecycle_keeps_stable_identity_without_auto_start() {
    let definitions = Arc::new(DefinitionsFixture::default());
    let (failure, _receiver) = watch::channel(None);
    let handle = Arc::new(HandleFixture {
        bind: endpoint(127, 0, 0, 1, 55001),
        failure,
        close_count: AtomicUsize::new(0),
        fail_first_close: AtomicBool::new(false),
        fail_all_closes: AtomicBool::new(false),
        received_deadline: Mutex::new(None),
    });
    let runtime = Arc::new(RuntimeFixture {
        handle: handle.clone(),
    });
    let service =
        PortForwardService::new(runtime.clone()).with_definition_repository(definitions.clone());
    let saved = service.create_definition(config()).await.unwrap();
    let rows = service.list_managed().await.unwrap();
    assert_eq!(rows[0].forward.id, saved.id);
    assert_eq!(rows[0].forward.state, ForwardState::Stopped);
    assert!(rows[0].actual_bind.is_none());
    assert!(service.list().await.is_empty());
    let active = service
        .start_definition(&saved.id, CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(active.forward.id, saved.id);
    assert_eq!(
        service
            .update_definition(saved.clone(), saved.config.clone())
            .await
            .unwrap_err()
            .public_code(),
        PublicErrorCode::Conflict
    );
    assert_eq!(
        service
            .delete_definition(saved.clone())
            .await
            .unwrap_err()
            .public_code(),
        PublicErrorCode::Conflict
    );
    service.stop(&saved.id).await.unwrap();
    assert_eq!(handle.close_count.load(Ordering::SeqCst), 1);
    let restarted = PortForwardService::new(runtime).with_definition_repository(definitions);
    let rows = restarted.list_managed().await.unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].forward.state, ForwardState::Stopped);
    assert!(rows[0].actual_bind.is_none());
    restarted.delete_definition(saved).await.unwrap();
    assert!(restarted.list_managed().await.unwrap().is_empty());
}

/// Stop defining idempotents for missing owners. Strictly bind the ID with configurations for running instances, and allow updates and deletions after stopping.
/// @author kongweiguang
#[tokio::test]
async fn stop_definition_instance_checks_exact_owner_and_allows_stopped_mutations() {
    let definitions = Arc::new(DefinitionsFixture::default());
    let (failure, _receiver) = watch::channel(None);
    let handle = Arc::new(HandleFixture {
        bind: endpoint(127, 0, 0, 1, 55002),
        failure,
        close_count: AtomicUsize::new(0),
        fail_first_close: AtomicBool::new(false),
        fail_all_closes: AtomicBool::new(false),
        received_deadline: Mutex::new(None),
    });
    let service = PortForwardService::new(Arc::new(RuntimeFixture {
        handle: handle.clone(),
    }))
    .with_definition_repository(definitions);
    let saved = service
        .create_definition(config())
        .await
        .expect("fixture definition is saved");

    service
        .stop_definition_instance(&saved)
        .await
        .expect("a stopped definition has no runtime owner to release");
    assert_eq!(handle.close_count.load(Ordering::SeqCst), 0);

    service
        .start_definition(&saved.id, CancellationToken::new())
        .await
        .expect("saved definition starts");
    let unrelated_owner = PortForwardDefinition {
        id: uuid::Uuid::new_v4().to_string(),
        config: saved.config.clone(),
    };
    service
        .stop_definition_instance(&unrelated_owner)
        .await
        .expect("a missing owner must not retarget the active definition");
    assert_eq!(handle.close_count.load(Ordering::SeqCst), 0);
    assert_eq!(
        service.get(&saved.id).await.unwrap().forward.state,
        ForwardState::Active
    );

    let mut stale_configuration = saved.clone();
    stale_configuration.config.name.push_str("-stale");
    let stale_result = service
        .stop_definition_instance(&stale_configuration)
        .await
        .expect_err("a stale config must not release the runtime owner");
    assert_eq!(stale_result.public_code(), PublicErrorCode::Conflict);
    assert_eq!(handle.close_count.load(Ordering::SeqCst), 0);
    assert_eq!(
        service.get(&saved.id).await.unwrap().forward.state,
        ForwardState::Active
    );

    service
        .stop_definition_instance(&saved)
        .await
        .expect("the matching runtime owner stops");
    assert_eq!(handle.close_count.load(Ordering::SeqCst), 1);
    assert!(service.get(&saved.id).await.is_none());
    let stopped = service.list_managed().await.unwrap();
    assert_eq!(stopped.len(), 1);
    assert_eq!(stopped[0].forward.state, ForwardState::Stopped);
    assert!(stopped[0].actual_bind.is_none());

    let mut updated_config = saved.config.clone();
    updated_config.name = "updated-forward".to_owned();
    let updated = service
        .update_definition(saved, updated_config.clone())
        .await
        .expect("a stopped definition can be updated against its CAS baseline");
    assert_eq!(updated.config, updated_config);
    service
        .delete_definition(updated)
        .await
        .expect("the stopped updated definition can be deleted");
    assert!(service.list_managed().await.unwrap().is_empty());
}

/// Failed to close the instance. It is necessary to keep the running instance blocked from being deleted. Only after an explicit retry success can the deletion process be completed.
/// @author kongweiguang
#[tokio::test]
async fn stop_definition_instance_retains_owner_after_close_failure_for_retry() {
    let definitions = Arc::new(DefinitionsFixture::default());
    let (failure, _receiver) = watch::channel(None);
    let handle = Arc::new(HandleFixture {
        bind: endpoint(127, 0, 0, 1, 55003),
        failure,
        close_count: AtomicUsize::new(0),
        fail_first_close: AtomicBool::new(true),
        fail_all_closes: AtomicBool::new(false),
        received_deadline: Mutex::new(None),
    });
    let service = PortForwardService::new(Arc::new(RuntimeFixture {
        handle: handle.clone(),
    }))
    .with_definition_repository(definitions);
    let saved = service
        .create_definition(config())
        .await
        .expect("fixture definition is saved");
    service
        .start_definition(&saved.id, CancellationToken::new())
        .await
        .expect("saved definition starts");

    let close_error = service
        .stop_definition_instance(&saved)
        .await
        .expect_err("failed runtime cleanup must be visible");
    assert_eq!(close_error.public_code(), PublicErrorCode::Infrastructure);
    assert_eq!(handle.close_count.load(Ordering::SeqCst), 1);
    assert_eq!(
        service.get(&saved.id).await.unwrap().forward.state,
        ForwardState::Failed
    );
    assert_eq!(
        service
            .delete_definition(saved.clone())
            .await
            .expect_err("an owner with uncertain cleanup must block definition deletion")
            .public_code(),
        PublicErrorCode::Conflict
    );

    service
        .stop_definition_instance(&saved)
        .await
        .expect("explicit retry releases the retained runtime owner");
    assert_eq!(handle.close_count.load(Ordering::SeqCst), 2);
    let stopped = service.list_managed().await.unwrap();
    assert_eq!(stopped.len(), 1);
    assert_eq!(stopped[0].forward.state, ForwardState::Stopped);
    assert!(stopped[0].actual_bind.is_none());
    service
        .delete_definition(saved)
        .await
        .expect("deletion succeeds only after the runtime owner is gone");
    assert!(service.list_managed().await.unwrap().is_empty());
}

/// When the submitted data has been persisted to disk, but the receipt is lost, the original ID can still be used to locate the original transaction. No new definition will be created, and no tunnel will be initiated.
#[tokio::test]
async fn unknown_definition_save_can_be_reviewed_by_original_id_without_replay() {
    let definitions = Arc::new(DefinitionsFixture::default());
    definitions.1.store(true, Ordering::SeqCst);
    let (failure, _receiver) = watch::channel(None);
    let runtime = Arc::new(RuntimeFixture {
        handle: Arc::new(HandleFixture {
            bind: endpoint(127, 0, 0, 1, 55001),
            failure,
            close_count: AtomicUsize::new(0),
            fail_first_close: AtomicBool::new(false),
            fail_all_closes: AtomicBool::new(false),
            received_deadline: Mutex::new(None),
        }),
    });
    let service = PortForwardService::new(runtime).with_definition_repository(definitions);
    let id = "original-save-transaction".to_owned();
    let config = config();
    let error = service
        .create_definition_with_id(id.clone(), config.clone())
        .await
        .unwrap_err();
    assert_eq!(error.public_code(), PublicErrorCode::OutcomeUnknown);
    let saved = service.get_definition(&id).await.unwrap().unwrap();
    assert_eq!(saved.id, id);
    assert_eq!(saved.config, config);
    assert_eq!(service.list_managed().await.unwrap().len(), 1);
    assert!(service.list().await.is_empty());
}

/// After the cancel, if the first cleanup fails, the operation record and stable ID will be retained. Subsequent explicit stops will still use the same handle.
#[tokio::test]
async fn cancelled_late_start_retains_owner_when_first_close_fails() {
    let (service, handle, entered, observed, release) = late_runtime(false);
    let cancellation = CancellationToken::new();
    let worker = {
        let service = service.clone();
        let cancellation = cancellation.clone();
        tokio::spawn(async move { service.start(config(), cancellation).await })
    };
    entered.notified().await;
    cancellation.cancel();
    observed.notified().await;
    release.notify_one();
    assert!(worker.await.unwrap().is_err());
    let rows = service.list().await;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].forward.state, ForwardState::Failed);
    assert_eq!(handle.close_count.load(Ordering::SeqCst), 1);
    service.stop(&rows[0].forward.id).await.unwrap();
    assert!(service.list().await.is_empty());
    assert_eq!(handle.close_count.load(Ordering::SeqCst), 2);
}

/// Even after the waiting period for startup has ended, the system still continues to scan for late-running owners. If all shutdowns fail, records will be retained for retrying the shutdown process next time.
#[tokio::test]
async fn shutdown_tracks_late_cancelled_owner_and_keeps_failed_cleanup_retryable() {
    let (service, handle, entered, observed, release) = late_runtime(true);
    let start = {
        let service = service.clone();
        tokio::spawn(async move { service.start(config(), CancellationToken::new()).await })
    };
    entered.notified().await;
    let shutdown = {
        let service = service.clone();
        tokio::spawn(async move {
            service
                .shutdown_until(tokio::time::Instant::now() + std::time::Duration::from_secs(2))
                .await
        })
    };
    observed.notified().await;
    release.notify_one();
    assert!(start.await.unwrap().is_err());
    assert!(shutdown.await.unwrap().is_err());
    let rows = service.list().await;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].forward.state, ForwardState::Failed);
    assert_eq!(handle.close_count.load(Ordering::SeqCst), 2);
    handle.fail_all_closes.store(false, Ordering::SeqCst);
    service
        .shutdown_until(tokio::time::Instant::now() + std::time::Duration::from_secs(2))
        .await
        .unwrap();
    assert!(service.list().await.is_empty());
    assert_eq!(handle.close_count.load(Ordering::SeqCst), 3);
}

type LateRuntime = (
    PortForwardService,
    Arc<HandleFixture>,
    Arc<tokio::sync::Notify>,
    Arc<tokio::sync::Notify>,
    Arc<tokio::sync::Notify>,
);

/// For the gating fixture without external processes, cancel, handle delays, and clean up failures should be processed in the order specified in the use case.
fn late_runtime(fail_all_closes: bool) -> LateRuntime {
    let (failure, _receiver) = watch::channel(None);
    let handle = Arc::new(HandleFixture {
        bind: endpoint(127, 0, 0, 1, 55002),
        failure,
        close_count: AtomicUsize::new(0),
        fail_first_close: AtomicBool::new(true),
        fail_all_closes: AtomicBool::new(fail_all_closes),
        received_deadline: Mutex::new(None),
    });
    let entered = Arc::new(tokio::sync::Notify::new());
    let observed = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let service = PortForwardService::new(Arc::new(LateRuntimeFixture {
        handle: handle.clone(),
        entered: entered.clone(),
        cancellation_observed: observed.clone(),
        release: release.clone(),
    }));
    (service, handle, entered, observed, release)
}
