//! Semantic definitions for fixed automatic reconnection qualifications, limited backoff mechanisms, and invalidated queued plans.
//!
//! @author kongweiguang

#[path = "../src/sessions/auto_reconnect.rs"]
mod auto_reconnect;

use std::time::Duration;

use auto_reconnect::{
    AutoReconnectContext, AutoReconnectDecision, AutoReconnectPlan, AutoReconnectPolicy,
    AutoReconnectSuppression, HostReconnectCoordinator,
};
use kerminal_application::AppError;
use kerminal_domain::{
    identity::{AgentSessionId, HostId, PaneId, TabId},
    sessions::{
        SessionExitStatus, SessionOwner, SessionTarget, SshInitialCommand, SshSessionTarget,
        TelnetSessionTarget,
    },
};

/// Use the actual UI owner structure to define strategy inputs, ensuring that no arbitrary boolean values are used to replace the “owner” field during testing.
///
/// @author kongweiguang
fn ui_owner() -> SessionOwner {
    SessionOwner::Ui {
        tab_id: TabId::new(),
        pane_id: PaneId::new(),
    }
}

/// Use structured SSH targets to create interactive shells or scenarios with explicit initial commands.
///
/// @author kongweiguang
fn ssh_target(command: Option<SshInitialCommand>) -> SessionTarget {
    SessionTarget::Ssh(SshSessionTarget {
        host_id: HostId::new(),
        working_directory: None,
        command,
    })
}

/// Whenever the same retryable fault scenario is generated, ensure that the qualification test only involves changes to the input parameters that need to be covered.
///
/// @author kongweiguang
fn retryable_disconnect() -> AppError {
    AppError::retryable_remote_disconnect(std::io::Error::other("remote closed unexpectedly"))
}

/// Create a normal UI SSH session context that is not closed or has an exit status.
///
/// @author kongweiguang
fn context<'a>(
    owner: &'a SessionOwner,
    target: &'a SessionTarget,
    failure: &'a AppError,
    attempts_started: u8,
) -> AutoReconnectContext<'a> {
    AutoReconnectContext {
        owner,
        target,
        failure,
        manually_closed: false,
        exit_status: None,
        attempts_started,
        session_generation: 23,
    }
}

/// For the only scenario where retries are allowed, it’s necessary to consider the retry threshold, maximum attempts, and overall budget.
///
/// @author kongweiguang
#[test]
fn retries_only_ui_owned_interactive_ssh_with_bounded_backoff() {
    let policy = AutoReconnectPolicy::default();
    assert_eq!(policy.max_attempts(), 8);
    let owner = ui_owner();
    let target = ssh_target(None);
    let failure = retryable_disconnect();
    let expected_delays = [
        Duration::from_secs(1),
        Duration::from_secs(2),
        Duration::from_secs(4),
        Duration::from_secs(8),
        Duration::from_secs(16),
        Duration::from_secs(30),
        Duration::from_secs(30),
        Duration::from_secs(30),
    ];

    for (attempts_started, expected_delay) in expected_delays.into_iter().enumerate() {
        let decision = policy.decide(
            true,
            context(&owner, &target, &failure, attempts_started as u8),
        );
        assert_eq!(
            decision,
            AutoReconnectDecision::Retry(AutoReconnectPlan {
                attempt: attempts_started as u8 + 1,
                delay: expected_delay,
                session_generation: 23,
            })
        );
    }

    assert_eq!(
        policy.decide(true, context(&owner, &target, &failure, 8)),
        AutoReconnectDecision::Suppressed(AutoReconnectSuppression::AttemptsExhausted)
    );

    // The cleanup after entering the retry cycle and the failure to establish a connection are still considered as one instance of disconnection. Therefore, the retry process should not be permanently stopped due to this issue.
    let cleanup_timeout = AppError::timeout("SSH PTY close state lock");
    assert!(matches!(
        policy.decide(true, context(&owner, &target, &cleanup_timeout, 1)),
        AutoReconnectDecision::Retry(_)
    ));
    assert_eq!(
        policy.decide(true, context(&owner, &target, &cleanup_timeout, 0)),
        AutoReconnectDecision::Suppressed(AutoReconnectSuppression::NotRetryableDisconnect)
    );
    let connect_refused = AppError::infrastructure("SSH TCP connection failed");
    assert!(matches!(
        policy.decide(true, context(&owner, &target, &connect_refused, 1)),
        AutoReconnectDecision::Retry(_)
    ));
    assert_eq!(
        policy.decide(true, context(&owner, &target, &connect_refused, 0)),
        AutoReconnectDecision::Suppressed(AutoReconnectSuppression::NotRetryableDisconnect)
    );
    assert_eq!(
        policy.decide(
            true,
            context(&owner, &target, &AppError::AuthenticationFailed, 1)
        ),
        AutoReconnectDecision::Suppressed(AutoReconnectSuppression::NotRetryableDisconnect)
    );
    assert_eq!(
        policy.decide(
            true,
            context(&owner, &target, &AppError::cancelled("closed"), 1)
        ),
        AutoReconnectDecision::Suppressed(AutoReconnectSuppression::NotRetryableDisconnect)
    );
}

/// Session that are not managed by the backend, not involving SSH, have executed initial commands, and have been explicitly terminated should not be transparently replayed.
///
/// @author kongweiguang
#[test]
fn suppresses_non_ui_targets_initial_commands_manual_close_and_exit_status() {
    let policy = AutoReconnectPolicy::default();
    let target = ssh_target(None);
    let failure = retryable_disconnect();

    for owner in [
        SessionOwner::Mcp,
        SessionOwner::Agent {
            agent_session_id: AgentSessionId::new(),
        },
    ] {
        assert_eq!(
            policy.decide(true, context(&owner, &target, &failure, 0)),
            AutoReconnectDecision::Suppressed(AutoReconnectSuppression::NotUiOwned)
        );
    }

    let owner = ui_owner();
    let telnet = SessionTarget::Telnet(TelnetSessionTarget {
        host: "localhost".to_owned(),
        port: 23,
    });
    assert_eq!(
        policy.decide(true, context(&owner, &telnet, &failure, 0)),
        AutoReconnectDecision::Suppressed(AutoReconnectSuppression::NotSsh)
    );

    for command in [
        SshInitialCommand::Shell("deploy --apply".to_owned()),
        SshInitialCommand::Process {
            program: "git".to_owned(),
            args: vec!["push".to_owned()],
        },
    ] {
        let target = ssh_target(Some(command));
        assert_eq!(
            policy.decide(true, context(&owner, &target, &failure, 0)),
            AutoReconnectDecision::Suppressed(AutoReconnectSuppression::InitialCommand)
        );
    }

    let interactive_target = ssh_target(None);
    assert_eq!(
        policy.decide(
            true,
            AutoReconnectContext {
                manually_closed: true,
                ..context(&owner, &interactive_target, &failure, 0)
            },
        ),
        AutoReconnectDecision::Suppressed(AutoReconnectSuppression::ManualClose)
    );
    let exit_status = SessionExitStatus {
        code: Some(255),
        signal: None,
        success: false,
    };
    assert_eq!(
        policy.decide(
            true,
            AutoReconnectContext {
                exit_status: Some(&exit_status),
                ..context(&owner, &interactive_target, &failure, 0)
            },
        ),
        AutoReconnectDecision::Suppressed(AutoReconnectSuppression::HasExitStatus)
    );
}

/// Only dedicated retryable disconnects can trigger retries; authentication, timeout, and general IO failures still result in closure.
///
/// @author kongweiguang
#[test]
fn suppresses_authentication_timeout_and_generic_failures() {
    let policy = AutoReconnectPolicy::default();
    let owner = ui_owner();
    let target = ssh_target(None);
    let failures = [
        AppError::AuthenticationFailed,
        AppError::timeout("SSH connect"),
        AppError::infrastructure("unclassified SSH IO failure"),
    ];

    for failure in failures {
        assert_eq!(
            policy.decide(true, context(&owner, &target, &failure, 0)),
            AutoReconnectDecision::Suppressed(AutoReconnectSuppression::NotRetryableDisconnect)
        );
    }
}

/// Configuring cancellation, explicit cancellation, or a new generation will invalidate the queued retry plans.
///
/// @author kongweiguang
#[test]
fn invalidates_queued_plan_after_setting_change_cancel_or_generation_change() {
    let policy = AutoReconnectPolicy::default();
    let owner = ui_owner();
    let target = ssh_target(None);
    let failure = retryable_disconnect();
    let AutoReconnectDecision::Retry(plan) =
        policy.decide(true, context(&owner, &target, &failure, 0))
    else {
        panic!("eligible interactive SSH failure creates a retry plan");
    };

    assert_eq!(policy.validate_plan(plan, true, false, 23), Ok(()));
    assert_eq!(
        policy.validate_plan(plan, false, false, 23),
        Err(AutoReconnectSuppression::Disabled)
    );
    assert_eq!(
        policy.validate_plan(plan, true, true, 23),
        Err(AutoReconnectSuppression::Cancelled)
    );
    assert_eq!(
        policy.validate_plan(plan, true, false, 24),
        Err(AutoReconnectSuppression::GenerationChanged)
    );
}

/// The host-automatic reconnection coordinator ensures peak-free intervals, failed shared cooling, manual successful clearing, and immediate cancellation.
///
/// @author kongweiguang
#[tokio::test]
async fn host_reconnect_coordinator_paces_same_host_and_shares_failure_cooldown() {
    use tokio::time::Instant;
    use tokio_util::sync::CancellationToken;

    let coordinator = HostReconnectCoordinator::new(
        Duration::from_millis(80),
        Duration::from_millis(160),
        Duration::from_millis(400),
    );
    let host = HostId::new();
    let cancel = CancellationToken::new();

    let first = coordinator
        .acquire(&host, &cancel)
        .await
        .expect("首次自动重连立即放行");
    coordinator.record_auto_success(&host);
    drop(first);

    let after_success = Instant::now();
    let second = coordinator
        .acquire(&host, &cancel)
        .await
        .expect("成功后同主机第二次自动重连应错峰放行");
    assert!(
        after_success.elapsed() >= Duration::from_millis(60),
        "同主机自动重连必须遵守最小错峰间隔"
    );
    coordinator.record_auto_failure(&host);
    drop(second);

    let cancelled_wait = CancellationToken::new();
    let cancel_trigger = cancelled_wait.clone();
    let waiter = {
        let coordinator = coordinator.clone();
        let host = host.clone();
        tokio::spawn(async move { coordinator.acquire(&host, &cancelled_wait).await })
    };
    tokio::time::sleep(Duration::from_millis(20)).await;
    cancel_trigger.cancel();
    assert!(
        waiter.await.expect("waiter join").is_none(),
        "冷却等待期必须响应取消立即退出"
    );

    // After the manual reconnection is successful and the cooling period is over, the automatic reconnection tasks that are currently in the cooling sleep state will be immediately awakened, without the need to wait for the old window to fully close.
    coordinator.record_auto_failure(&host);
    let sleeping_waiter = {
        let coordinator = coordinator.clone();
        let host = host.clone();
        let cancel = cancel.clone();
        tokio::spawn(async move {
            let started = Instant::now();
            let permit = coordinator.acquire(&host, &cancel).await;
            (permit.is_some(), started.elapsed())
        })
    };
    tokio::time::sleep(Duration::from_millis(20)).await;
    coordinator.clear_cooldown(&host);
    let (acquired, elapsed) = sleeping_waiter.await.expect("sleeping waiter join");
    assert!(acquired, "清零冷却后睡眠任务应立即获得许可");
    assert!(
        elapsed < Duration::from_millis(120),
        "清零冷却必须立即唤醒睡眠中的任务，而不是等待完整 320ms 冷却，实际耗时 {elapsed:?}"
    );
}
