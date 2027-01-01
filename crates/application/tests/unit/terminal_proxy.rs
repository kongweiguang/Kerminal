//! Independent tests for the current/next terminal proxy use cases.
//!
//! @author kongweiguang

use kerminal_domain::{
    connections::RemoteShellDialect,
    identity::{HostId, PaneId, SessionId, TabId},
    operations::ForwardKind,
    sessions::SessionOwner,
};

use crate::operations::terminal_proxy::{
    FutureAttemptClaim, FutureAttemptKey, FutureAttemptRetryClaim, FutureProxyApplyRequest,
    FutureProxyPolicyStore, ProxyScriptExecutionContext, TerminalCommandAvailability,
    TerminalCommandContext, TerminalProxyApplyOutcome, TerminalProxyApplyResult,
    TerminalProxyUnavailableReason, scripts,
};
use crate::sessions::ShellCommandUnknownReason;

/// Tests use stable non-empty identifiers, avoiding mixing random ID generation behavior into policy assertions.
fn host_id(value: &str) -> HostId {
    HostId::parse(value).expect("测试主机标识有效")
}

/// Tests use stable non-empty identifiers, avoiding mixing random ID generation behavior into policy assertions.
fn session_id(value: &str) -> SessionId {
    SessionId::parse(value).expect("测试会话标识有效")
}

/// Create the unique attempt whose policy is enabled and not yet started, for retry-state tests.
fn retryable_attempt(
    store: &FutureProxyPolicyStore,
    host: &HostId,
    session: &str,
) -> FutureAttemptKey {
    store
        .set(FutureProxyApplyRequest {
            host_id: host.clone(),
            expected_revision: 0,
            forward_id: Some("forward-a".to_owned()),
        })
        .expect("测试策略有效");
    let key = FutureAttemptKey {
        session_id: session_id(session),
        session_generation: 7,
        policy_revision: 1,
        forward_id: "forward-a".to_owned(),
    };
    store
        .claim_attempt(host, "forward-a", key.clone())
        .expect("测试尝试可被领取");
    key
}

/// Wrap typed proxy conclusions into the minimal result needed by classification tests.
fn apply_result(outcome: TerminalProxyApplyOutcome) -> TerminalProxyApplyResult {
    TerminalProxyApplyResult {
        forward_id: "forward-a".to_owned(),
        session_id: session_id("session-a"),
        session_generation: 7,
        outcome,
        history_recorded: None,
        history_skip_reason: None,
        history_error_code: None,
    }
}

/// Create prompt snapshots with stable owner and generation; tests only cover domain boundary mapping.
fn clean_context() -> TerminalCommandContext {
    TerminalCommandContext {
        session_id: session_id("session-a"),
        owner: SessionOwner::Ui {
            tab_id: TabId::parse("tab-a").expect("测试 Tab 标识有效"),
            pane_id: PaneId::parse("pane-a").expect("测试 Pane 标识有效"),
        },
        session_generation: 7,
        prompt_epoch: 11,
        input_generation: 19,
        shell_dialect: RemoteShellDialect::Posix,
        prompt_ready: true,
        prompt_line_empty: true,
        alternate_screen: false,
        screen_epoch: 0,
        availability: TerminalCommandAvailability::Available,
    }
}

#[test]
/// Policy updates use revision CAS so stale UI panels never overwrite the latest selection.
fn future_policy_uses_revision_compare_and_swap() {
    let store = FutureProxyPolicyStore::new();
    let host = host_id("host-a");
    let initial = store.state(&host);
    assert_eq!(initial.revision, 0);
    assert_eq!(initial.forward_id, None);

    let selected = store
        .set(FutureProxyApplyRequest {
            host_id: host.clone(),
            expected_revision: initial.revision,
            forward_id: Some("forward-a".to_owned()),
        })
        .expect("初次选择转发成功");
    assert_eq!(selected.revision, 1);
    assert_eq!(selected.forward_id.as_deref(), Some("forward-a"));

    assert!(
        store
            .set(FutureProxyApplyRequest {
                host_id: host.clone(),
                expected_revision: initial.revision,
                forward_id: None,
            })
            .is_err()
    );

    let disabled = store
        .set(FutureProxyApplyRequest {
            host_id: host,
            expected_revision: selected.revision,
            forward_id: None,
        })
        .expect("显式关闭策略成功");
    assert_eq!(disabled.revision, 2);
    assert_eq!(disabled.forward_id, None);
}

#[test]
/// Forward stop should clear the same-forward policy and cancel running wait tasks.
fn stopping_forward_cancels_only_its_policy_attempts() {
    let store = FutureProxyPolicyStore::new();
    let host_a = host_id("host-a");
    let host_b = host_id("host-b");
    store
        .set(FutureProxyApplyRequest {
            host_id: host_a.clone(),
            expected_revision: 0,
            forward_id: Some("forward-a".to_owned()),
        })
        .expect("host A 策略有效");
    store
        .set(FutureProxyApplyRequest {
            host_id: host_b.clone(),
            expected_revision: 0,
            forward_id: Some("forward-b".to_owned()),
        })
        .expect("host B 策略有效");
    let attempt = FutureAttemptKey {
        session_id: session_id("session-a"),
        session_generation: 3,
        policy_revision: 1,
        forward_id: "forward-a".to_owned(),
    };
    let cancellation = store
        .claim_attempt(&host_a, "forward-a", attempt.clone())
        .expect("唯一尝试可被领取");
    assert!(store.policy_is_current(&host_a, 1, &attempt));

    assert_eq!(store.cancel_by_forward("forward-a"), 2);
    assert!(cancellation.is_cancelled());
    assert_eq!(store.state(&host_a).forward_id, None);
    assert_eq!(store.state(&host_a).revision, 2);
    assert_eq!(
        store.state(&host_b).forward_id.as_deref(),
        Some("forward-b")
    );
    assert!(!store.policy_is_current(&host_a, 1, &attempt));
}

#[test]
/// Replays of the same session generation and policy version stay rejected; only a new revision can claim a new attempt.
fn repeated_ready_event_cannot_claim_the_same_attempt_twice() {
    let store = FutureProxyPolicyStore::new();
    let host = host_id("host-a");
    store
        .set(FutureProxyApplyRequest {
            host_id: host.clone(),
            expected_revision: 0,
            forward_id: Some("forward-a".to_owned()),
        })
        .expect("策略创建成功");
    let attempt = FutureAttemptKey {
        session_id: session_id("session-a"),
        session_generation: 1,
        policy_revision: 1,
        forward_id: "forward-a".to_owned(),
    };
    let _cancellation = store
        .claim_attempt(&host, "forward-a", attempt.clone())
        .expect("首次事件领取成功");

    assert!(matches!(
        store.claim_attempt(&host, "forward-a", attempt),
        Err(FutureAttemptClaim::AlreadyProcessed)
    ));
}

#[test]
/// Only typed prompt transient outcomes gain retry authorization; unknown, failure, and other unapplied reasons never open replay.
fn future_retry_is_limited_to_typed_prompt_transient_results() {
    for reason in [
        TerminalProxyUnavailableReason::PromptNotReady,
        TerminalProxyUnavailableReason::PromptNotEmpty,
        TerminalProxyUnavailableReason::AlternateScreen,
    ] {
        let result = apply_result(TerminalProxyApplyOutcome::NotApplied { reason });
        assert_eq!(super::retryable_prompt_reason(&result), Some(reason));
    }

    for reason in [
        TerminalProxyUnavailableReason::InitialCommandPresent,
        TerminalProxyUnavailableReason::ShellIntegrationUnavailable,
        TerminalProxyUnavailableReason::PolicyChanged,
        TerminalProxyUnavailableReason::AlreadyApplied,
    ] {
        let result = apply_result(TerminalProxyApplyOutcome::NotApplied { reason });
        assert_eq!(super::retryable_prompt_reason(&result), None);
    }
    assert_eq!(
        super::retryable_prompt_reason(&apply_result(TerminalProxyApplyOutcome::Applied)),
        None
    );
    assert_eq!(
        super::retryable_prompt_reason(&apply_result(TerminalProxyApplyOutcome::Failed {
            exit_code: 1,
        })),
        None
    );
    assert_eq!(
        super::retryable_prompt_reason(&apply_result(TerminalProxyApplyOutcome::Unknown {
            reason: ShellCommandUnknownReason::MissingCompletion,
        })),
        None
    );
}

#[test]
/// A one-shot capability can only be consumed once; after retry only a new typed transient conclusion may issue the next capability.
fn future_retry_capability_is_one_shot_and_renewed_after_safe_result() {
    let store = FutureProxyPolicyStore::new();
    let host = host_id("host-a");
    let key = retryable_attempt(&store, &host, "session-a");
    let first_capability = store
        .finish_attempt(
            &host,
            &key,
            Some(TerminalProxyUnavailableReason::PromptNotReady),
            false,
        )
        .expect("可信提示符瞬态状态签发首次能力");

    let retry_cancellation = store
        .begin_retry(&host, &key, first_capability)
        .expect("首次显式重试领取成功");
    assert!(!retry_cancellation.is_cancelled());
    assert!(store.policy_is_current(&host, 1, &key));
    assert!(matches!(
        store.begin_retry(&host, &key, first_capability),
        Err(FutureAttemptRetryClaim::InFlight)
    ));

    let second_capability = store
        .finish_attempt(
            &host,
            &key,
            Some(TerminalProxyUnavailableReason::AlternateScreen),
            false,
        )
        .expect("新的提示符瞬态状态签发下一枚能力");
    assert_ne!(first_capability, second_capability);
    assert!(matches!(
        store.begin_retry(&host, &key, first_capability),
        Err(FutureAttemptRetryClaim::CapabilityChanged)
    ));
    store
        .begin_retry(&host, &key, second_capability)
        .expect("新能力领取成功");
}

#[test]
/// After the policy revision changes, the old pane intent must be invalidated and never rebound to the new policy.
fn future_retry_capability_is_rejected_after_policy_change() {
    let store = FutureProxyPolicyStore::new();
    let host = host_id("host-a");
    let key = retryable_attempt(&store, &host, "session-a");
    let capability = store
        .finish_attempt(
            &host,
            &key,
            Some(TerminalProxyUnavailableReason::PromptNotEmpty),
            false,
        )
        .expect("可信提示符瞬态状态签发能力");
    store
        .set(FutureProxyApplyRequest {
            host_id: host.clone(),
            expected_revision: 1,
            forward_id: None,
        })
        .expect("关闭策略并提高 revision");

    assert!(matches!(
        store.begin_retry(&host, &key, capability),
        Err(FutureAttemptRetryClaim::PolicyChanged)
    ));
}

#[test]
/// Disallowed terminal states or caller cancellation must never issue retryable capabilities.
fn future_retry_capability_requires_uncancelled_safe_not_applied_result() {
    let store = FutureProxyPolicyStore::new();
    let host = host_id("host-a");
    let key = retryable_attempt(&store, &host, "session-a");
    assert_eq!(
        store.finish_attempt(
            &host,
            &key,
            Some(TerminalProxyUnavailableReason::InitialCommandPresent),
            false,
        ),
        None
    );

    let second_key = FutureAttemptKey {
        session_id: session_id("session-b"),
        ..key
    };
    store
        .claim_attempt(&host, "forward-a", second_key.clone())
        .expect("第二个测试尝试可被领取");
    assert_eq!(
        store.finish_attempt(
            &host,
            &second_key,
            Some(TerminalProxyUnavailableReason::PromptNotReady),
            true,
        ),
        None
    );
}

#[test]
/// Only trusted shell prompts that are observed, on an empty line, and not in the alternate screen may receive scripts.
fn proxy_injection_requires_an_available_empty_prompt() {
    let mut context = clean_context();
    assert_eq!(super::clean_prompt_reason(&context), None);

    context.prompt_line_empty = false;
    assert_eq!(
        super::clean_prompt_reason(&context),
        Some(TerminalProxyUnavailableReason::PromptNotEmpty)
    );

    context.prompt_line_empty = true;
    context.alternate_screen = true;
    assert_eq!(
        super::clean_prompt_reason(&context),
        Some(TerminalProxyUnavailableReason::AlternateScreen)
    );

    context.alternate_screen = false;
    context.availability = TerminalCommandAvailability::Unavailable(
        crate::sessions::TerminalCommandUnavailableReason::ShellIntegrationNotObserved,
    );
    assert_eq!(
        super::clean_prompt_reason(&context),
        Some(TerminalProxyUnavailableReason::ShellIntegrationUnavailable)
    );
}

#[test]
/// All supported shells preserve the original environment into shell-private variables, using value comparison to guard later user modifications.
fn scripts_are_reversible_without_embedding_previous_environment_values() {
    let proxy_url = "socks5h://127.0.0.1:1080";
    let sentinel = "DO_NOT_EMBED_OLD_ENV_VALUE";
    let cases = [
        (RemoteShellDialect::Posix, "ALL_PROXY", "if [ "),
        (
            RemoteShellDialect::Fish,
            "set -gx ALL_PROXY",
            "if test \"$ALL_PROXY\"",
        ),
        (RemoteShellDialect::PowerShell, "$env:ALL_PROXY", "-ceq"),
    ];

    for (dialect, set_marker, restore_guard) in cases {
        let scripts =
            scripts::build_scripts(proxy_url, dialect, "token123").expect("受支持 shell 生成脚本");
        assert!(scripts.apply_script.contains(set_marker));
        assert!(scripts.apply_script.contains(proxy_url));
        assert!(scripts.restore_script.contains(restore_guard));
        assert!(scripts.restore_script.contains(proxy_url));
        assert!(!scripts.apply_script.contains(sentinel));
        assert!(!scripts.restore_script.contains(sentinel));
        assert!(scripts.restore_script.contains("NO_PROXY"));
        assert!(scripts.apply_script.contains("ALL_PROXY_UPPER"));
        assert!(scripts.apply_script.contains("ALL_PROXY_LOWER"));
        assert!(scripts.apply_script.contains("NO_PROXY_UPPER"));
        assert!(scripts.apply_script.contains("NO_PROXY_LOWER"));
        assert!(scripts.apply_script.contains("_APPLIED"));
        assert!(scripts.restore_script.contains("_RESTORE_RESULT"));
    }
}

/// The readback script only compares private tokens and boolean state, never writing saved old environment values into probe commands.
#[test]
fn reconciliation_probes_hide_environment_values_and_clear_all_private_markers() {
    let sentinel = "DO_NOT_EMBED_OLD_ENV_VALUE";
    for dialect in [
        RemoteShellDialect::Posix,
        RemoteShellDialect::Fish,
        RemoteShellDialect::PowerShell,
    ] {
        let probes = super::reconciliation::build_probe_scripts(
            "socks5h://127.0.0.1:1080",
            dialect,
            "token123",
        )
        .expect("受支持方言生成只读探针");
        for script in [
            &probes.restore_full,
            &probes.restore_partial,
            &probes.active,
            &probes.applied,
            &probes.backups_complete,
            &probes.values_match,
            &probes.clear_restore_marker,
        ] {
            assert!(!script.contains(sentinel));
        }
        for marker in [
            "_RESTORE_RESULT",
            "_ACTIVE",
            "_APPLIED",
            "_ALL_PROXY_UPPER_VALUE",
            "_ALL_PROXY_LOWER_VALUE",
            "_NO_PROXY_UPPER_VALUE",
            "_NO_PROXY_LOWER_VALUE",
        ] {
            assert!(probes.clear_restore_marker.contains(marker));
        }
    }
}

/// Dynamic loopback endpoints only serve local script review; remote SSH auto-injection requires remote listening.
#[test]
fn proxy_script_context_distinguishes_local_and_remote_dynamic_forwards() {
    assert_eq!(
        super::proxy_script_execution_context(&ForwardKind::Dynamic),
        Ok(ProxyScriptExecutionContext::LocalShell)
    );
    assert_eq!(
        super::proxy_script_execution_context(&ForwardKind::RemoteDynamic),
        Ok(ProxyScriptExecutionContext::RemoteShell)
    );
    assert_eq!(
        super::proxy_script_execution_context(&ForwardKind::Local),
        Err(TerminalProxyUnavailableReason::WrongForwardKind)
    );
}

#[test]
/// No script is generated while the dialect is unconfirmed, and over-length output is neither truncated nor partially constructed.
fn unsupported_or_oversized_script_input_is_rejected() {
    assert!(matches!(
        scripts::build_scripts(
            "socks5h://127.0.0.1:1080",
            RemoteShellDialect::Unknown,
            "token123"
        ),
        Err(crate::AppError::CapabilityNotSupported { .. })
    ));

    let oversized_proxy = format!("socks5h://{}", "a".repeat(2_048));
    assert!(matches!(
        scripts::build_scripts(&oversized_proxy, RemoteShellDialect::Posix, "token123"),
        Err(crate::AppError::Invalid { .. })
    ));
}
