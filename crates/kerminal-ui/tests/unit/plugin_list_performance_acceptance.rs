//! The pagination of the host list must be consistent with the identity and boundary settings of the actual renderer.
//! @author kongweiguang

use super::*;
use std::time::Duration;

/// The acceptance adapter does not borrow external plugin processes; its identity only represents the current host instance.
fn fixture() -> HostListRuntime {
    HostListRuntime {
        identity: PluginViewIdentity {
            plugin: ExternalPluginId::parse("fixture.host-list").unwrap(),
            view: "records".into(),
            instance: "fixture-instance".into(),
            generation: 1,
        },
        epoch: 1,
        telemetry: Arc::new(Mutex::new(
            json!({"phase":"created","instance":"fixture-instance","instanceEpoch":1,"fetches":[]}),
        )),
    }
}

/// Each request explicitly specifies the identity, duration, and generation. Tests cannot rely on default success.
fn request(
    runtime: &HostListRuntime,
    method: &str,
    generation: Option<u64>,
    params: Value,
) -> RuntimeRequest {
    RuntimeRequest {
        identity: runtime.identity.clone(),
        process_generation: generation,
        method: method.into(),
        params,
        deadline: Instant::now() + Duration::from_secs(5),
        cancellation: CancellationToken::new(),
    }
}

/// Only those messages that are partially opened can be generated. Once it is closed, the old instance will no longer be able to read or forge acknowledgments.
#[tokio::test]
async fn pages_and_close_enforce_instance_lifecycle() {
    let runtime = fixture();
    assert!(runtime.cached_data(&runtime.identity).unwrap().is_none());
    runtime
        .request(request(&runtime, "view.open", None, json!({})))
        .await
        .unwrap();
    assert_eq!(
        runtime.cached_data(&runtime.identity).unwrap(),
        Some(json!({}))
    );
    let reply = runtime
        .request(request(
            &runtime,
            "view.fetch",
            Some(HOST_LIST_GENERATION),
            json!({"node":"records","range":[99998,100003],"parent_key":null,"sort":null}),
        ))
        .await
        .unwrap();
    assert_eq!(
        reply.value,
        json!({"total":100000,"rows":[{"id":"record-99998","name":"Record 99998"},{"id":"record-99999","name":"Record 99999"}]})
    );
    assert_eq!(
        runtime.telemetry.lock().unwrap()["fetches"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    assert!(
        runtime
            .request(request(
                &runtime,
                "view.fetch",
                Some(HOST_LIST_GENERATION),
                json!({"node":"records","range":[0,501],"parent_key":null,"sort":null})
            ))
            .await
            .is_err()
    );
    runtime
        .request(request(
            &runtime,
            "view.close",
            Some(HOST_LIST_GENERATION),
            json!({}),
        ))
        .await
        .unwrap();
    assert_eq!(runtime.telemetry.lock().unwrap()["phase"], "closed");
    assert!(
        runtime
            .request(request(
                &runtime,
                "view.fetch",
                Some(HOST_LIST_GENERATION),
                json!({"node":"records","range":[0,1],"parent_key":null,"sort":null})
            ))
            .await
            .is_err()
    );
}

/// Canceling, expiration, and faulty instances should not result in any successful telemetry data.
#[tokio::test]
async fn cancelled_expired_and_stale_requests_are_rejected() {
    let runtime = fixture();
    let cancelled = request(&runtime, "view.open", None, json!({}));
    cancelled.cancellation.cancel();
    assert!(runtime.request(cancelled).await.is_err());
    let mut expired = request(&runtime, "view.open", None, json!({}));
    expired.deadline = Instant::now();
    assert!(runtime.request(expired).await.is_err());
    let mut stale = request(&runtime, "view.open", None, json!({}));
    stale.identity.instance = "another-instance".into();
    assert!(runtime.request(stale).await.is_err());
    assert_eq!(runtime.telemetry.lock().unwrap()["phase"], "created");
}

/// Place the placeholder before mounting; if it fails, you can roll back and try again. Concurrent or repeated creations that are rejected before mounting will be opened before confirmation.
#[tokio::test]
async fn creation_reservation_rolls_back_and_rejects_duplicates() {
    let telemetry = Arc::new(Mutex::new(
        json!({"phase":"new","instance":null,"instanceEpoch":0}),
    ));
    let creation = HostListCreation {
        telemetry: Arc::clone(&telemetry),
    };
    let epoch_a = creation.reserve("instance-a").unwrap();
    assert_eq!(telemetry.lock().unwrap()["phase"], "creating");
    assert_eq!(telemetry.lock().unwrap()["instanceEpoch"], epoch_a);
    assert!(creation.reserve("instance-b").is_err());
    // The old generation cannot confirm or roll back the current placeholder; both must remain no-op or fail.
    assert!(creation.confirm("instance-b", epoch_a).is_err());
    creation.rollback("instance-b", epoch_a).unwrap();
    assert_eq!(telemetry.lock().unwrap()["instance"], "instance-a");
    creation.rollback("instance-a", epoch_a).unwrap();
    assert_eq!(telemetry.lock().unwrap()["phase"], "new");
    assert!(telemetry.lock().unwrap()["instance"].is_null());

    let epoch_b = creation.reserve("instance-b").unwrap();
    assert!(epoch_b > epoch_a);
    let runtime = HostListRuntime {
        identity: PluginViewIdentity {
            plugin: ExternalPluginId::parse("fixture.host-list").unwrap(),
            view: "records".into(),
            instance: "instance-b".into(),
            generation: 1,
        },
        epoch: epoch_b,
        telemetry: Arc::clone(&telemetry),
    };
    // The request may arrive before the mount response is returned; it is necessary to accept the opened state instead of discarding the instance.
    runtime
        .request(request(&runtime, "view.open", None, json!({})))
        .await
        .unwrap();
    creation.confirm("instance-b", epoch_b).unwrap();
    assert_eq!(telemetry.lock().unwrap()["phase"], "open");
    assert!(creation.reserve("instance-c").is_err());
    creation.rollback("instance-b", epoch_b).unwrap();
    assert_eq!(telemetry.lock().unwrap()["phase"], "open");
}

/// After normal shutdown, the same factory must be able to reopen under a new identity. The old instance receipts and errors still cannot reach the new state.
///
/// This use case specifically covers scenarios where the old runtime sends open/close/notify
/// requests to the "new instance is occupied but not yet opened" window. Checking only the
/// implementation of one's own identity will cause these receipts to contaminate the new instance.
/// Therefore, it is necessary to rely on instances that share telemetry data across generations.
#[tokio::test]
async fn closed_creation_reopens_without_accepting_stale_instance_replies() {
    let telemetry = Arc::new(Mutex::new(
        json!({"phase":"new","instance":null,"instanceEpoch":0,"visibility":null,"fetches":[]}),
    ));
    let creation = HostListCreation {
        telemetry: Arc::clone(&telemetry),
    };
    let epoch_a = creation.reserve("instance-a").unwrap();
    let runtime_a = HostListRuntime {
        identity: PluginViewIdentity {
            plugin: ExternalPluginId::parse("fixture.host-list").unwrap(),
            view: "records".into(),
            instance: "instance-a".into(),
            generation: 1,
        },
        epoch: epoch_a,
        telemetry: Arc::clone(&telemetry),
    };
    runtime_a
        .request(request(&runtime_a, "view.open", None, json!({})))
        .await
        .unwrap();
    runtime_a
        .request(request(
            &runtime_a,
            "view.fetch",
            Some(HOST_LIST_GENERATION),
            json!({"node":"records","range":[0,40],"parent_key":null,"sort":null}),
        ))
        .await
        .unwrap();
    creation.confirm("instance-a", epoch_a).unwrap();
    runtime_a
        .request(request(
            &runtime_a,
            "view.close",
            Some(HOST_LIST_GENERATION),
            json!({}),
        ))
        .await
        .unwrap();
    assert_eq!(telemetry.lock().unwrap()["phase"], "closed");
    assert!(runtime_a.subscribe(&runtime_a.identity).is_err());

    // The rollback of the failed mount operations must also return to a retryable state, and no pagination evidence from the previous instance will be retained.
    let epoch_b = creation.reserve("instance-b").unwrap();
    assert!(epoch_b > epoch_a);
    creation.rollback("instance-b", epoch_b).unwrap();
    let reset = telemetry.lock().unwrap().clone();
    assert_eq!(reset["phase"], "new");
    assert!(reset["instance"].is_null());
    assert_eq!(reset["fetches"].as_array().unwrap().len(), 0);

    let epoch_c = creation.reserve("instance-b").unwrap();
    assert!(epoch_c > epoch_b);
    creation.confirm("instance-b", epoch_c).unwrap();
    assert_eq!(telemetry.lock().unwrap()["instance"], "instance-b");
    assert_eq!(telemetry.lock().unwrap()["phase"], "created");
    assert_eq!(telemetry.lock().unwrap()["instanceEpoch"], epoch_c);
    assert_eq!(
        telemetry.lock().unwrap()["fetches"]
            .as_array()
            .unwrap()
            .len(),
        0
    );
    assert!(telemetry.lock().unwrap()["visibility"].is_null());
    let runtime_b = HostListRuntime {
        identity: PluginViewIdentity {
            plugin: ExternalPluginId::parse("fixture.host-list").unwrap(),
            view: "records".into(),
            instance: "instance-b".into(),
            generation: 1,
        },
        epoch: epoch_c,
        telemetry: Arc::clone(&telemetry),
    };

    // The most dangerous situation occurs when the “creating/created” state is reached. In this
    // case, if the old instance only compares its own identity with the new instance, it will
    // directly promote the new instance to the “open” state. However, this process must fail due to
    // a mismatch in generations, and the new instance cannot be changed in any way.
    assert!(
        runtime_a
            .request(request(&runtime_a, "view.open", None, json!({})))
            .await
            .is_err()
    );
    assert_eq!(telemetry.lock().unwrap()["phase"], "created");
    assert!(runtime_a.cached_data(&runtime_a.identity).is_err());
    assert!(runtime_a.cached_state(&runtime_a.identity).is_err());
    assert!(runtime_a.subscribe(&runtime_a.identity).is_err());

    runtime_b
        .request(request(&runtime_b, "view.open", None, json!({})))
        .await
        .unwrap();
    assert_eq!(telemetry.lock().unwrap()["phase"], "open");

    // Opening, paginating, closing, and enabling/disableding delivery receipts for old instances will still use the old identity and generation information. This has no impact on new instances.
    for (method, generation, params) in [
        ("view.open", None, json!({})),
        (
            "view.fetch",
            Some(HOST_LIST_GENERATION),
            json!({"node":"records","range":[0,1],"parent_key":null,"sort":null}),
        ),
        ("view.close", Some(HOST_LIST_GENERATION), json!({})),
    ] {
        assert!(
            runtime_a
                .request(request(&runtime_a, method, generation, params))
                .await
                .is_err()
        );
    }
    assert!(
        runtime_a
            .notify(request(
                &runtime_a,
                "view.visibility",
                Some(HOST_LIST_GENERATION),
                json!({"visible":true,"focused":true}),
            ))
            .await
            .is_err()
    );
    // The old instance cannot be closed, and the data from the old display cannot be written into the new instance.
    let after_stale = telemetry.lock().unwrap().clone();
    assert_eq!(after_stale["phase"], "open");
    assert_eq!(after_stale["instance"], "instance-b");
    assert!(after_stale["visibility"].is_null());
    assert_eq!(after_stale["fetches"].as_array().unwrap().len(), 0);
    // The new instance still refuses to process the error-generated generations. The old generations cannot be disguised as new instance responses.
    assert!(
        runtime_b
            .request(request(
                &runtime_b,
                "view.fetch",
                Some(HOST_LIST_GENERATION + 1),
                json!({"node":"records","range":[0,1],"parent_key":null,"sort":null}),
            ))
            .await
            .is_err()
    );
    // After the old instance is rejected, the new instance can still function properly, and evidence of the new instance will be retained.
    assert!(
        runtime_b
            .request(request(
                &runtime_b,
                "view.fetch",
                Some(HOST_LIST_GENERATION),
                json!({"node":"records","range":[0,1],"parent_key":null,"sort":null}),
            ))
            .await
            .is_ok()
    );
    assert!(runtime_b.subscribe(&runtime_b.identity).is_ok());
    assert_eq!(
        telemetry.lock().unwrap()["fetches"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    assert!(creation.reserve("instance-c").is_err());
}

/// Activity tags, content scope, registry provider, and content identity must all point to the
/// external list for this round. Neither tag switching, host fixtures, nor other providers can
/// return available sources.
#[test]
fn list_source_binding_requires_active_scope_and_external_provider() {
    let expected = TabId::parse("tab-list").expect("tab id");
    let scope = ContentScope::Tab(expected.clone());
    assert_eq!(
        list_source_binding(
            &expected,
            Some(&expected),
            Some(&scope),
            Some(LIST_PERFORMANCE_PLUGIN_ID),
            LIST_PERFORMANCE_CONTENT_ID,
        ),
        (true, true, None)
    );
    assert!(
        !list_source_binding(
            &expected,
            Some(&expected),
            Some(&scope),
            Some("fixture.host-list"),
            HOST_LIST_ID,
        )
        .1
    );
    assert!(
        list_source_binding(
            &expected,
            Some(&expected),
            Some(&scope),
            Some("fixture.host-list"),
            HOST_LIST_ID,
        )
        .2
        .is_some()
    );
    assert!(
        list_source_binding(
            &expected,
            None,
            Some(&scope),
            Some(LIST_PERFORMANCE_PLUGIN_ID),
            LIST_PERFORMANCE_CONTENT_ID,
        )
        .2
        .is_some()
    );
    let other = TabId::parse("tab-other").expect("tab id");
    assert!(
        !list_source_binding(
            &expected,
            Some(&other),
            Some(&scope),
            Some(LIST_PERFORMANCE_PLUGIN_ID),
            LIST_PERFORMANCE_CONTENT_ID,
        )
        .0
    );
}
