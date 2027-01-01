//! Regressions for judging Agent continuity reclaim results.
//!
//! Tests construct only result values without touching session services: prove close failures are not overwritten by later lifecycle read-back,
//! and only after close succeeds is completion judged from the registry.
//!
//! @author kongweiguang

use std::{collections::BTreeSet, error::Error, io};

use kerminal_application::{AppError, AppResult, PublicErrorCode};
use kerminal_domain::{identity::SessionId, sessions::SessionLifecycle};

use super::{
    ContinuityConvergenceStep, ContinuityResources, ContinuitySessionIdentity, b_reuses_closed_a2,
    combine_continuity_failure, continuity_agent_not_ready, continuity_convergence_step,
    continuity_reclaim_result, continuity_running_identity_continues,
    continuity_session_observation, merge_continuity_outcomes,
};

/// A missing registry entry means converged after close: no metadata result here, identity recorded as Closed with empty PID.
///
/// @author kongweiguang
#[test]
fn missing_registry_entry_is_closed_without_process_identity() {
    let session_id = SessionId::new();
    let identity =
        continuity_session_observation(session_id.clone(), None, None).expect("converged entry");

    assert_eq!(identity.session_id, session_id);
    assert_eq!(identity.lifecycle, SessionLifecycle::Closed);
    assert_eq!(identity.process_id, None);
}

/// When the entry still exists, the real metadata result must be used; read failures propagate as-is and cannot degrade to `process_id=None`
/// making later Running/PID assertions fail with ambiguous differences. Metadata lacking a process ID (`Ok(None)`) and read failure
/// are two forms: the former is valid identity (missing PID), the latter must fail.
///
/// @author kongweiguang
#[test]
fn present_registry_entry_requires_metadata_and_preserves_its_error() {
    let session_id = SessionId::new();
    let running = continuity_session_observation(
        session_id.clone(),
        Some(SessionLifecycle::Running),
        Some(Ok(Some(4100))),
    )
    .expect("running identity");
    assert_eq!(running.lifecycle, SessionLifecycle::Running);
    assert_eq!(running.process_id, Some(4100));

    let without_pid = continuity_session_observation(
        session_id.clone(),
        Some(SessionLifecycle::Running),
        Some(Ok(None)),
    )
    .expect("metadata without a process id is a legal identity shape");
    assert_eq!(without_pid.process_id, None);
    assert_eq!(without_pid.lifecycle, SessionLifecycle::Running);

    let failure = continuity_session_observation(
        session_id,
        Some(SessionLifecycle::Running),
        Some(Err(AppError::infrastructure("metadata-unavailable"))),
    )
    .expect_err("metadata failure must not become a missing process id");
    assert_eq!(failure.to_string(), "metadata-unavailable");
}

/// Lifecycle and metadata result must appear in pairs; only one side existing means inconsistent read flow and fails closed.
///
/// @author kongweiguang
#[test]
fn lifecycle_and_metadata_presence_must_agree() {
    let session_id = SessionId::new();
    // Explicitly annotate element types, avoiding relying on whole-body inference propagating Result's error type through array literals;
    // the inner Option corresponds to SessionRuntimeMetadata.process_id itself possibly missing.
    let cases: [(Option<SessionLifecycle>, Option<AppResult<Option<u32>>>); 2] = [
        (Some(SessionLifecycle::Running), None),
        (None, Some(Ok(Some(4100)))),
    ];
    for (lifecycle, metadata) in cases {
        let error = continuity_session_observation(session_id.clone(), lifecycle, metadata)
            .expect_err("inconsistent observation must fail");
        assert_eq!(
            error.public_code(),
            kerminal_application::PublicErrorCode::Conflict
        );
    }
}

/// When close already timed out but the registry later shows Exited/Closed or no session, still return the original close
/// error and its source chain; script self-exit or registry removal cannot count as explicit reclaim completion.
///
/// @author kongweiguang
#[test]
fn close_failure_wins_over_later_terminal_registry_state() {
    let terminal = SessionId::new();
    for remaining in [
        Some(SessionLifecycle::Exited),
        Some(SessionLifecycle::Closed),
        None,
    ] {
        let close = Err(AppError::infrastructure_with_source(
            "close-proof",
            io::Error::other("close-source"),
        ));

        let error = continuity_reclaim_result(&terminal, close, Ok(remaining))
            .expect_err("close failure must remain a failure");

        assert_eq!(error.to_string(), "close-proof");
        assert_eq!(
            error.source().map(|source| source.to_string()).as_deref(),
            Some("close-source")
        );
    }
}

/// Cover the registry-missing branch separately, avoiding only Exited/Closed assertions masking `None` misjudged as success.
///
/// @author kongweiguang
#[test]
fn close_failure_wins_over_missing_registry_entry() {
    let terminal = SessionId::new();
    let close = Err(AppError::infrastructure("close-timeout"));

    let error = continuity_reclaim_result(&terminal, close, Ok(None))
        .expect_err("close failure must remain a failure");

    assert_eq!(error.to_string(), "close-timeout");
}

/// Report this round's PTY reclaimed only when close succeeded and the registry entry was removed or reached Closed. `Exited` only means the child
/// ended, while ManagedSession still holds writer, engine, and pending cleanup ownership, so reclaim IDs cannot be dropped on that basis.
///
/// @author kongweiguang
#[test]
fn close_success_requires_registry_convergence() {
    let terminal = SessionId::new();
    for remaining in [None, Some(SessionLifecycle::Closed)] {
        let detail = continuity_reclaim_result(&terminal, Ok(()), Ok(remaining))
            .expect("converged lifecycle after successful close");
        assert!(detail.contains(&terminal.to_string()));
    }

    for remaining in [
        Some(SessionLifecycle::Exited),
        Some(SessionLifecycle::Closing),
        Some(SessionLifecycle::Starting),
    ] {
        let error = continuity_reclaim_result(&terminal, Ok(()), Ok(remaining))
            .expect_err("unremoved registry entry must remain a failure");
        assert_eq!(error.to_string(), "Agent PTY 在显式关闭期限后仍未回收");
    }
}

/// close success with the registry still Running counts as unreclaimed; the script exiting later cannot justify early success.
///
/// @author kongweiguang
#[test]
fn close_success_with_running_lifecycle_is_still_a_failure() {
    let terminal = SessionId::new();
    let error = continuity_reclaim_result(&terminal, Ok(()), Ok(Some(SessionLifecycle::Running)))
        .expect_err("running lifecycle must remain a failure");

    assert_eq!(error.to_string(), "Agent PTY 在显式关闭期限后仍未回收");
}

/// After `list` finds the entry, `runtime_metadata` returning NotFound due to concurrent close removal must be treated by the reclaim poll as
/// a retryable race, not converged evidence, and fail after deadline; other errors must keep type and source and return immediately,
/// never narrowed into retries or inferred as closed.
///
/// @author kongweiguang
#[test]
fn metadata_not_found_race_retries_only_before_the_deadline() {
    let session_id = SessionId::new();
    let identity = ContinuitySessionIdentity {
        session_id: session_id.clone(),
        process_id: Some(4100),
        lifecycle: SessionLifecycle::Closed,
    };

    match continuity_convergence_step(Ok(identity.clone()), false)
        .expect("observed identity is not an error")
    {
        ContinuityConvergenceStep::Observed(observed) => {
            assert_eq!(observed.lifecycle, identity.lifecycle)
        }
        ContinuityConvergenceStep::Retry => panic!("a real observation must not be retried"),
    }

    match continuity_convergence_step(Err(AppError::not_found("终端会话不存在")), false)
        .expect("a pre-deadline NotFound is retryable")
    {
        ContinuityConvergenceStep::Retry => {}
        ContinuityConvergenceStep::Observed(_) => panic!("NotFound must not become an observation"),
    }

    let expired = continuity_convergence_step(Err(AppError::not_found("终端会话不存在")), true)
        .expect_err("NotFound after the absolute deadline must fail");
    assert_eq!(expired.public_code(), PublicErrorCode::NotFound);

    for error in [
        AppError::infrastructure("metadata-unavailable"),
        AppError::cancelled("回收轮询已取消"),
        AppError::timeout("终端会话查找"),
        AppError::conflict("回收状态不一致"),
    ] {
        let expected = error.to_string();
        let expected_code = error.public_code();
        let returned = continuity_convergence_step(Err(error), false)
            .expect_err("non-NotFound errors must not be retried");
        assert_eq!(returned.to_string(), expected);
        assert_eq!(returned.public_code(), expected_code);
    }

    let with_source = continuity_convergence_step(
        Err(AppError::infrastructure_with_source(
            "metadata-unavailable",
            io::Error::other("metadata-source"),
        )),
        false,
    )
    .expect_err("infrastructure error must fail immediately");
    assert_eq!(
        with_source
            .source()
            .map(|source| source.to_string())
            .as_deref(),
        Some("metadata-source")
    );
}

/// Cleanup traverses only this round's recorded A1/A2/B and Agent PTYs, not scanning by Tab owner; Agent PTYs enter only the
/// success-path full set, and ordinary local cleanup does not close them twice. When Agent ID is missing local IDs remain for later catalog cleanup.
///
/// @author kongweiguang
#[test]
fn cleanup_scope_contains_only_flow_owned_session_identities() {
    let agent = SessionId::new();
    let a1 = SessionId::new();
    let a2 = SessionId::new();
    let b = SessionId::new();
    let resources = ContinuityResources {
        agent_session_id: None,
        agent_terminal_session_id: Some(agent.clone()),
        a1_session_id: Some(a1.clone()),
        a2_session_id: Some(a2.clone()),
        b_session_id: Some(b.clone()),
        ..ContinuityResources::default()
    };

    assert_eq!(
        resources
            .local_terminal_session_ids()
            .into_iter()
            .collect::<BTreeSet<_>>(),
        [a1.clone(), a2.clone(), b.clone()].into_iter().collect()
    );
    assert_eq!(
        resources
            .all_terminal_session_ids()
            .into_iter()
            .collect::<BTreeSet<_>>(),
        [agent, a1.clone(), a2, b].into_iter().collect()
    );

    let deduplicated = ContinuityResources {
        a1_session_id: Some(a1.clone()),
        b_session_id: Some(a1.clone()),
        ..ContinuityResources::default()
    };
    assert_eq!(deduplicated.local_terminal_session_ids(), vec![a1]);
}

/// Retry only UI-explicit "pane/candidate/panel not yet established"; real target mismatch, tool errors, and
/// renderer identity errors must return immediately and not be masked by bounded retries.
///
/// @author kongweiguang
#[test]
fn only_explicit_not_ready_states_are_retried() {
    for message in [
        "Agent 验收没有活动的 fixture SSH pane",
        "Agent 验收没有活动的本地终端 pane",
        "Agent 验收没有完整的活动终端候选",
        "Agent panel 不可用",
    ] {
        assert!(continuity_agent_not_ready(message), "{message}");
    }
    for message in [
        "Agent 工具不是当前验收面板",
        "Agent 候选与活动 fixture SSH pane 不匹配",
        "Agent 候选与活动本地终端 pane 不匹配",
        "Agent renderer snapshot belongs to a different terminal",
    ] {
        assert!(!continuity_agent_not_ready(message), "{message}");
    }
}

/// On single-side archive/catalog cleanup failure keep the original error and its source; on double-side failure the primary error is still source,
/// with cleanup reasons as supplementary info, never overwritten by later cleanup results.
///
/// @author kongweiguang
#[test]
fn cleanup_merge_preserves_primary_failure_and_reports_both_sides() {
    let primary: Box<dyn Error> = Box::new(AppError::infrastructure_with_source(
        "primary-failure",
        io::Error::other("primary-source"),
    ));
    let single = merge_continuity_outcomes(Err(primary), Ok(()), "会话回收")
        .expect_err("primary failure must survive");
    assert_eq!(single.to_string(), "primary-failure");
    assert_eq!(
        single.source().map(|source| source.to_string()).as_deref(),
        Some("primary-source")
    );

    let single_cleanup = merge_continuity_outcomes(
        Ok(()),
        Err(Box::new(AppError::infrastructure("cleanup-only"))),
        "会话回收",
    )
    .expect_err("cleanup failure must survive");
    assert_eq!(single_cleanup.to_string(), "cleanup-only");

    let both = merge_continuity_outcomes(
        Err(Box::new(AppError::infrastructure_with_source(
            "archive-failed",
            io::Error::other("archive-source"),
        ))),
        Err(Box::new(AppError::infrastructure(
            "directory-cleanup-failed",
        ))),
        "运行目录清理",
    )
    .expect_err("both failures must be reported");
    let text = both.to_string();
    assert!(text.contains("archive-failed"), "{text}");
    assert!(text.contains("directory-cleanup-failed"), "{text}");
    assert_eq!(
        both.source().map(|source| source.to_string()).as_deref(),
        Some("archive-failed")
    );
    assert_eq!(
        both.source()
            .and_then(|source| source.source())
            .map(|source| source.to_string())
            .as_deref(),
        Some("archive-source")
    );
}

/// Failure paths reuse the same merger directly; non-empty cleanup keeps the primary chain, empty cleanup wraps nothing extra.
///
/// @author kongweiguang
#[test]
fn failure_cleanup_details_do_not_replace_original_error() {
    let primary: Box<dyn Error> = Box::new(AppError::infrastructure_with_source(
        "flow-timeout",
        io::Error::other("deadline"),
    ));
    let combined =
        combine_continuity_failure(primary, vec!["Agent 回收失败：close timeout".to_owned()]);
    let text = combined.to_string();
    assert!(text.contains("flow-timeout"), "{text}");
    assert!(text.contains("close timeout"), "{text}");
    assert_eq!(
        combined
            .source()
            .and_then(|source| source.source())
            .map(|source| source.to_string())
            .as_deref(),
        Some("deadline")
    );
}

/// Independence of B from closed A2 must compare both SessionId and PID; comparing one mistakes PID reuse or
/// residual sessions for the new Tab's independent resource. Missing A2 evidence cannot fake a "different" conclusion.
///
/// @author kongweiguang
#[test]
fn b_identity_must_exclude_both_closed_a2_session_and_process_id() {
    let a2 = ContinuitySessionIdentity {
        session_id: SessionId::new(),
        process_id: Some(4100),
        lifecycle: SessionLifecycle::Closed,
    };
    let same_session = ContinuitySessionIdentity {
        session_id: a2.session_id.clone(),
        process_id: Some(4200),
        lifecycle: SessionLifecycle::Running,
    };
    let same_process = ContinuitySessionIdentity {
        session_id: SessionId::new(),
        process_id: a2.process_id,
        lifecycle: SessionLifecycle::Running,
    };
    let independent = ContinuitySessionIdentity {
        session_id: SessionId::new(),
        process_id: Some(4300),
        lifecycle: SessionLifecycle::Running,
    };

    assert!(b_reuses_closed_a2(&same_session, Some(&a2)));
    assert!(b_reuses_closed_a2(&same_process, Some(&a2)));
    assert!(!b_reuses_closed_a2(&independent, Some(&a2)));
    assert!(!b_reuses_closed_a2(&same_session, None));
}

/// A1/B cross-Tab recheck requires the same SessionId, same non-empty PID, and Running; any missing or changed value fails,
/// preventing "old screen still visible" or same-ID rebuild from impersonating the original process.
///
/// @author kongweiguang
#[test]
fn running_identity_continuity_requires_same_nonzero_process_and_running_lifecycle() {
    let before = ContinuitySessionIdentity {
        session_id: SessionId::new(),
        process_id: Some(4400),
        lifecycle: SessionLifecycle::Running,
    };
    let same = ContinuitySessionIdentity {
        session_id: before.session_id.clone(),
        process_id: before.process_id,
        lifecycle: SessionLifecycle::Running,
    };
    assert!(continuity_running_identity_continues(&before, &same));

    for current in [
        ContinuitySessionIdentity {
            lifecycle: SessionLifecycle::Exited,
            ..same.clone()
        },
        ContinuitySessionIdentity {
            process_id: None,
            ..same.clone()
        },
        ContinuitySessionIdentity {
            process_id: Some(4401),
            ..same.clone()
        },
        ContinuitySessionIdentity {
            session_id: SessionId::new(),
            ..same.clone()
        },
    ] {
        assert!(
            !continuity_running_identity_continues(&before, &current),
            "identity change must fail: {current:?}"
        );
    }
}

/// After A2 is reclaimed via the production UI close path, the pending set must immediately exclude A2 while A1/B stay until cleanup;
/// A2's pre-close identity evidence must not clear with pending reclaim IDs, since later B verification still uses it to exclude reuse.
/// This pins consistency of both sides of "pane removed != resource registry cleared", preventing dangling reclaim from changing only one side.
///
/// @author kongweiguang
#[test]
fn closed_a2_leaves_reclaim_scope_but_keeps_closed_identity_evidence() {
    let a1 = SessionId::new();
    let a2 = SessionId::new();
    let b = SessionId::new();
    let mut resources = ContinuityResources {
        a1_session_id: Some(a1.clone()),
        a2_session_id: Some(a2.clone()),
        b_session_id: Some(b.clone()),
        a2_closed_identity: Some(ContinuitySessionIdentity {
            session_id: a2.clone(),
            process_id: Some(4500),
            lifecycle: SessionLifecycle::Closed,
        }),
        ..ContinuityResources::default()
    };

    // Before close, A2 is in the local pending reclaim set so abnormal cleanup can still close it by identity.
    let before_close: BTreeSet<_> = resources.local_terminal_session_ids().into_iter().collect();
    assert_eq!(
        before_close,
        [a1.clone(), a2.clone(), b.clone()].into_iter().collect()
    );

    // After the production close path converges: A2 leaves the pending set, A1/B remain; pre-close identity evidence stays.
    resources.a2_session_id = None;
    let after_close: BTreeSet<_> = resources.local_terminal_session_ids().into_iter().collect();
    assert_eq!(after_close, [a1, b].into_iter().collect());
    let closed = resources
        .a2_closed_identity
        .as_ref()
        .expect("closed identity evidence survives the reclaim");
    assert_eq!(closed.session_id, a2);
    assert_eq!(closed.lifecycle, SessionLifecycle::Closed);
}

/// The reclaim loop aggregates each failed session's cause into dynamic details while the primary error is still the first typed `AppError`:
/// `AppError::conflict` only accepts `&'static str` public copy, so per-session dynamic causes can only go through
/// `ContinuityCombinedError`'s detail channel and cannot rewrite the error construction convention.
///
/// @author kongweiguang
#[test]
fn reclaim_loop_keeps_typed_primary_error_and_dynamic_details() {
    // This behavior is guaranteed by folding in reclaim_tracked_sessions_if_present: the executor aggregates
    // (primary, reasons), and the outer layer merges via combine_continuity_failure. Here pin the detail
    // channel merge semantics themselves: typed primary error + dynamic causes must both appear and the primary chain preserved.
    let primary: Box<dyn Error> =
        Box::new(AppError::conflict("Agent PTY 在显式关闭期限后仍未回收"));
    let combined = combine_continuity_failure(
        primary,
        vec!["本轮会话回收失败：session-a：close timeout".to_owned()],
    );
    let text = combined.to_string();
    assert!(
        text.contains("Agent PTY 在显式关闭期限后仍未回收"),
        "{text}"
    );
    assert!(text.contains("session-a：close timeout"), "{text}");
    assert_eq!(
        combined
            .source()
            .map(|source| source.to_string())
            .as_deref(),
        Some("Agent PTY 在显式关闭期限后仍未回收")
    );
}
