//! Regression testing for the owner, deadline, and retry notifications that are related to session cleanup in the layout.
//!
//! @author kongweiguang

use crate::root::{
    workspace_orphan_cleanup::{
        OrphanCleanupCompletion, OrphanCleanupTicket, apply_orphan_cleanup_result,
        close_orphan_cleanup_batch, orphan_cleanup_items,
    },
    workspace_runtime::{OrphanCleanupInput, WorkspaceRuntime, WorkspaceRuntimeError},
};
use gpui_kit::SharedString;
use kerminal_application::{
    error::AppResult,
    platform::external_launch::{ExternalTargetLease, ExternalTargetLeaseOwner},
    sessions::SessionDeadline,
};
use kerminal_domain::{
    files::ContainerRuntime,
    identity::{HostId, PaneId, SessionId, TabId},
    sessions::{ContainerSessionTarget, LocalSessionTarget, SessionTarget, TerminalSize},
};
use std::{
    collections::BTreeMap,
    ffi::OsString,
    future::Future,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    task::{Context as TaskContext, Poll, Waker},
    time::Duration,
};

/// Use the real RAII lease mechanism to track the number of times resources are retired. Instead of relying on the disappearance of list entries to indicate that the owner has released the resources, a more reliable method is used for verification.
#[derive(Default)]
struct LeaseReleaseProbe {
    releases: AtomicUsize,
}

impl ExternalTargetLeaseOwner for LeaseReleaseProbe {
    /// The test only registers the independent initial scope; the complete contract of the port is retained to avoid introducing connection storage or configuration roots.
    ///
    /// @author kongweiguang
    fn retain_scope(&self, _host_id: &HostId) -> AppResult<()> {
        Ok(())
    }

    /// The release of the last available genuine lease clone occurs gradually. Repeated ACK requests should not trigger this port again.
    ///
    /// @author kongweiguang
    fn release_scope(&self, _host_id: &HostId) {
        self.releases.fetch_add(1, Ordering::SeqCst);
    }
}

/// Fixed the original container pane and the target, ensuring that sufficient data is returned during the ACK process, thereby allowing the original target to be updated through the unified interface.
///
/// @author kongweiguang
fn retain_container_orphan(
    runtime: &mut WorkspaceRuntime,
    tab_id: TabId,
    pane_id: PaneId,
    session_id: SessionId,
    lease_owner: &Arc<LeaseReleaseProbe>,
) -> SessionTarget {
    let host_id = HostId::parse("external:orphan-cleanup-test")
        .expect("test uses a valid opaque external target identity");
    let target = SessionTarget::Container(ContainerSessionTarget {
        host_id: Some(host_id.clone()),
        runtime: ContainerRuntime::Docker,
        container_id: "orphan-container".to_owned(),
        command: vec![OsString::from("sh")],
    });
    let lease = ExternalTargetLease::new_registered(host_id, lease_owner.clone())
        .expect("test registers an isolated in-memory lease");
    runtime
        .retain_orphan_cleanup(OrphanCleanupInput {
            tab_id,
            pane_id,
            session_id,
            target: target.clone(),
            size: TerminalSize::default(),
            snapshot: None,
            status: SharedString::from("close acknowledgement is pending"),
            external_lease: Some(lease),
            transient: true,
        })
        .expect("container owner remains uniquely held by Runtime");
    target
}

/// Use a stable session ID to establish the minimum required Local Owner. Do not use the interface display string as the resource identifier.
fn retain_orphan(runtime: &mut WorkspaceRuntime, session_id: SessionId) {
    runtime
        .retain_orphan_cleanup(OrphanCleanupInput {
            tab_id: TabId::new(),
            pane_id: PaneId::new(),
            session_id,
            target: SessionTarget::Local(LocalSessionTarget {
                program: OsString::from("configured-shell"),
                args: Vec::new(),
                working_directory: None,
                environment: BTreeMap::new(),
            }),
            size: TerminalSize::default(),
            snapshot: None,
            status: SharedString::from("close acknowledgement is pending"),
            external_lease: None,
            transient: false,
        })
        .expect("orphan resource owner is unique");
}

/// Promote the immediate completion of production processes. No additional asynchronous closure orchestration is required for testing purposes.
fn block_on<F: Future>(future: F) -> F::Output {
    let waker = Waker::noop();
    let mut context = TaskContext::from_waker(waker);
    let mut future = Box::pin(future);
    loop {
        match future.as_mut().poll(&mut context) {
            Poll::Ready(output) => return output,
            Poll::Pending => std::thread::yield_now(),
        }
    }
}

/// RetryAll sends each session close out sequentially, using the same absolute deadline. If one attempt fails, the subsequent attempts will not be skipped.
#[test]
fn retry_all_keeps_shared_deadline_and_retains_only_unconfirmed_session() {
    let mut runtime = WorkspaceRuntime::default();
    let session_ids = (0..3).map(|_| SessionId::new()).collect::<Vec<_>>();
    for session_id in &session_ids {
        retain_orphan(&mut runtime, session_id.clone());
    }
    let tickets = session_ids
        .iter()
        .map(|session_id| OrphanCleanupTicket {
            session_id: session_id.clone(),
            generation: runtime
                .begin_orphan_cleanup(session_id, SharedString::from("closing"))
                .expect("owner can be claimed once"),
        })
        .collect::<Vec<_>>();
    let failed_session = session_ids[1].clone();
    let failed_session_for_close = failed_session.clone();
    let calls = Arc::new(Mutex::new(Vec::new()));
    let first_deadline = SessionDeadline::now() + Duration::from_secs(5);
    let observed_calls = Arc::clone(&calls);
    let results = block_on(close_orphan_cleanup_batch(
        tickets,
        first_deadline,
        move |session_id, deadline| {
            let calls = Arc::clone(&observed_calls);
            let failed_session = failed_session_for_close.clone();
            async move {
                calls
                    .lock()
                    .expect("call log lock")
                    .push((session_id.clone(), deadline));
                if session_id == failed_session {
                    Err("simulated close failure".to_owned())
                } else {
                    Ok(())
                }
            }
        },
    ));

    let observed = calls.lock().expect("call log lock");
    assert_eq!(
        observed
            .iter()
            .map(|(id, _)| id.clone())
            .collect::<Vec<_>>(),
        session_ids,
        "a failed session cannot skip later close requests"
    );
    assert!(
        observed
            .iter()
            .all(|(_, deadline)| *deadline == first_deadline)
    );
    drop(observed);

    for (ticket, result) in results {
        let message = result
            .as_ref()
            .err()
            .map(|error| format!("retryable: {error}"))
            .unwrap_or_else(|| "cleanup complete".to_owned());
        let (completion, _) =
            apply_orphan_cleanup_result(&mut runtime, &ticket, result, SharedString::from(message));
        if ticket.session_id == failed_session {
            assert_eq!(completion, OrphanCleanupCompletion::Retryable);
        } else {
            assert_eq!(completion, OrphanCleanupCompletion::Removed);
        }
    }

    let rows = orphan_cleanup_items(&runtime);
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].session_id, failed_session);
    assert!(!rows[0].cleanup_in_flight);
}

/// Canceling and late acknowledgments do not release the owner; only successful acknowledgments from the current generation can clear the same SessionId.
#[test]
fn cancelled_or_stale_receipt_keeps_exact_owner_until_retry_ack() {
    let mut runtime = WorkspaceRuntime::default();
    let session_id = SessionId::new();
    retain_orphan(&mut runtime, session_id.clone());
    let first = OrphanCleanupTicket {
        session_id: session_id.clone(),
        generation: runtime
            .begin_orphan_cleanup(&session_id, SharedString::from("closing"))
            .expect("first retry starts"),
    };
    assert!(matches!(
        runtime.begin_orphan_cleanup(&session_id, SharedString::from("duplicate")),
        Err(WorkspaceRuntimeError::OrphanCleanupInProgress)
    ));

    let (cancelled, _) = apply_orphan_cleanup_result(
        &mut runtime,
        &first,
        Err("executor cancelled before acknowledgement".to_owned()),
        SharedString::from("close not confirmed; owner retained"),
    );
    assert_eq!(cancelled, OrphanCleanupCompletion::Retryable);
    assert_eq!(
        runtime.orphan_cleanup(&session_id).unwrap().session_id,
        session_id
    );

    let second = OrphanCleanupTicket {
        session_id: session_id.clone(),
        generation: runtime
            .begin_orphan_cleanup(&session_id, SharedString::from("retrying"))
            .expect("retained owner can retry"),
    };
    let (stale, _) =
        apply_orphan_cleanup_result(&mut runtime, &first, Ok(()), SharedString::from("unused"));
    assert_eq!(stale, OrphanCleanupCompletion::Stale);
    assert!(runtime.orphan_cleanup(&session_id).is_some());

    let (closed, removed) =
        apply_orphan_cleanup_result(&mut runtime, &second, Ok(()), SharedString::from("unused"));
    assert_eq!(closed, OrphanCleanupCompletion::Removed);
    assert_eq!(removed.unwrap().session_id, session_id);
    assert!(runtime.orphan_cleanup(&session_id).is_none());
}

/// Both failures and old generations do not release credentials for cleanup; successful cases return the original container owner. Repeated ACKs will not re-release the lease.
///
/// @author kongweiguang
#[test]
fn container_ack_preserves_original_owner_until_current_success_and_retires_once() {
    let mut runtime = WorkspaceRuntime::default();
    let lease_owner = Arc::new(LeaseReleaseProbe::default());
    let tab_id = TabId::new();
    let pane_id = PaneId::new();
    let session_id = SessionId::new();
    let target = retain_container_orphan(
        &mut runtime,
        tab_id.clone(),
        pane_id.clone(),
        session_id.clone(),
        &lease_owner,
    );
    let first = OrphanCleanupTicket {
        session_id: session_id.clone(),
        generation: runtime
            .begin_orphan_cleanup(&session_id, SharedString::from("closing"))
            .expect("first close owns its generation"),
    };
    let (failed, removed) = apply_orphan_cleanup_result(
        &mut runtime,
        &first,
        Err("close not confirmed".to_owned()),
        SharedString::from("retry required"),
    );
    assert_eq!(failed, OrphanCleanupCompletion::Retryable);
    assert!(removed.is_none(), "failure cannot release UI resources");
    let retained = runtime
        .orphan_cleanup(&session_id)
        .expect("failure keeps the original container owner");
    assert_eq!(retained.tab_id, tab_id);
    assert_eq!(retained.pane_id, pane_id);
    assert_eq!(retained.target, target);
    assert!(retained.external_lease.is_some());
    assert!(!retained.cleanup_in_flight);
    assert_eq!(lease_owner.releases.load(Ordering::SeqCst), 0);

    let retry = OrphanCleanupTicket {
        session_id: session_id.clone(),
        generation: runtime
            .begin_orphan_cleanup(&session_id, SharedString::from("retrying"))
            .expect("retry acquires a new generation of the same owner"),
    };
    for result in [Ok(()), Err("late failure".to_owned())] {
        let (stale, removed) = apply_orphan_cleanup_result(
            &mut runtime,
            &first,
            result,
            SharedString::from("old result must not replace retry status"),
        );
        assert_eq!(stale, OrphanCleanupCompletion::Stale);
        assert!(
            removed.is_none(),
            "old ACK cannot clear tools or dirty a pane"
        );
        let retained = runtime.orphan_cleanup(&session_id).unwrap();
        assert_eq!(retained.cleanup_generation, retry.generation);
        assert!(retained.cleanup_in_flight);
        assert_eq!(retained.status.as_ref(), "retrying");
        assert_eq!(lease_owner.releases.load(Ordering::SeqCst), 0);
    }

    let (closed, removed) =
        apply_orphan_cleanup_result(&mut runtime, &retry, Ok(()), SharedString::from("unused"));
    assert_eq!(closed, OrphanCleanupCompletion::Removed);
    let owner = removed.expect("successful ACK returns the exact owner to the shared finalizer");
    assert_eq!(owner.tab_id, tab_id);
    assert_eq!(
        owner.pane_id, pane_id,
        "dirty targets the original container pane"
    );
    assert_eq!(owner.session_id, session_id);
    assert_eq!(owner.target, target);
    assert!(owner.transient);
    assert!(owner.external_lease.is_some());
    assert!(runtime.orphan_cleanup(&session_id).is_none());
    assert_eq!(lease_owner.releases.load(Ordering::SeqCst), 0);
    drop(owner);
    assert_eq!(lease_owner.releases.load(Ordering::SeqCst), 1);

    let (duplicate, removed) =
        apply_orphan_cleanup_result(&mut runtime, &retry, Ok(()), SharedString::from("unused"));
    assert_eq!(duplicate, OrphanCleanupCompletion::Stale);
    assert!(
        removed.is_none(),
        "duplicate ACK has no second cleanup owner"
    );
    assert_eq!(lease_owner.releases.load(Ordering::SeqCst), 1);
}

/// When there is a new session in the same pane, the old SessionId cannot be released, regardless of whether the attempt was successful or failed. This means that the new owner and lease cannot be freed up.
///
/// @author kongweiguang
#[test]
fn retired_session_ack_cannot_release_new_container_owner_on_same_pane() {
    let mut runtime = WorkspaceRuntime::default();
    let lease_owner = Arc::new(LeaseReleaseProbe::default());
    let tab_id = TabId::new();
    let pane_id = PaneId::new();
    let old_session_id = SessionId::new();
    retain_container_orphan(
        &mut runtime,
        tab_id.clone(),
        pane_id.clone(),
        old_session_id.clone(),
        &lease_owner,
    );
    let old_ticket = OrphanCleanupTicket {
        session_id: old_session_id.clone(),
        generation: runtime
            .begin_orphan_cleanup(&old_session_id, SharedString::from("closing old"))
            .unwrap(),
    };
    let (completion, owner) = apply_orphan_cleanup_result(
        &mut runtime,
        &old_ticket,
        Ok(()),
        SharedString::from("unused"),
    );
    assert_eq!(completion, OrphanCleanupCompletion::Removed);
    drop(owner);
    assert_eq!(lease_owner.releases.load(Ordering::SeqCst), 1);

    let new_session_id = SessionId::new();
    retain_container_orphan(
        &mut runtime,
        tab_id.clone(),
        pane_id.clone(),
        new_session_id.clone(),
        &lease_owner,
    );
    let new_ticket = OrphanCleanupTicket {
        session_id: new_session_id.clone(),
        generation: runtime
            .begin_orphan_cleanup(&new_session_id, SharedString::from("closing new"))
            .unwrap(),
    };
    assert_eq!(old_ticket.generation, new_ticket.generation);
    for result in [Ok(()), Err("old close failed".to_owned())] {
        let (stale, owner) = apply_orphan_cleanup_result(
            &mut runtime,
            &old_ticket,
            result,
            SharedString::from("unused"),
        );
        assert_eq!(stale, OrphanCleanupCompletion::Stale);
        assert!(owner.is_none());
        let retained = runtime.orphan_cleanup(&new_session_id).unwrap();
        assert_eq!(retained.tab_id, tab_id);
        assert_eq!(retained.pane_id, pane_id);
        assert_eq!(retained.session_id, new_session_id);
        assert!(retained.cleanup_in_flight);
        assert!(retained.external_lease.is_some());
        assert_eq!(lease_owner.releases.load(Ordering::SeqCst), 1);
    }
    let (completion, owner) = apply_orphan_cleanup_result(
        &mut runtime,
        &new_ticket,
        Ok(()),
        SharedString::from("unused"),
    );
    assert_eq!(completion, OrphanCleanupCompletion::Removed);
    drop(owner);
    assert_eq!(lease_owner.releases.load(Ordering::SeqCst), 2);
}
