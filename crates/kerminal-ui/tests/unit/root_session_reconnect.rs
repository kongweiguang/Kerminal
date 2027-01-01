//! Explicitly reconnects the controller’s identity, generation, and cancels the cleanup process.
//!
//! @author kongweiguang

use kerminal_domain::{
    identity::{HostId, PaneId, SessionId, TabId},
    sessions::{
        SessionInfo, SessionLifecycle, SessionOwner, SessionTarget, SshSessionTarget, TerminalSize,
    },
};

use super::{
    ReconnectObservation, ReconnectResultState, SessionOperationKind, SessionReconnectController,
    matching_closed_target,
};
use crate::root::workspace_runtime::RuntimePanePhase;

/// Configure the binding between the "Fixed Pane/Owner" components, ensuring that the domain identity used in unit tests matches the one used in production.
fn identity() -> (TabId, PaneId, SessionId) {
    (TabId::new(), PaneId::new(), SessionId::new())
}

/// Create a structured SSH target to test that reconnection does not result in a new session or local shell.
fn ssh_target() -> SessionTarget {
    SessionTarget::Ssh(SshSessionTarget {
        host_id: HostId::new(),
        working_directory: None,
        command: None,
    })
}

/// It maintains a list of objects with actual lifecycle and generation information. Session state is not derived from UI text.
fn observation(
    tab_id: &TabId,
    pane_id: &PaneId,
    session_id: &SessionId,
    target: SessionTarget,
    lifecycle: SessionLifecycle,
    generation: u64,
) -> ReconnectObservation {
    ReconnectObservation {
        info: SessionInfo {
            session_id: session_id.clone(),
            target,
            owner: SessionOwner::Ui {
                tab_id: tab_id.clone(),
                pane_id: pane_id.clone(),
            },
            size: TerminalSize::default(),
            lifecycle,
            exit_status: None,
        },
        session_generation: generation,
        reconnect_status: kerminal_application::sessions::SessionReconnectStatus::default(),
    }
}

/// Inject the service observation into the controller, simulating the lifecycle watcher process and performing a real query.
fn observe(
    controller: &mut SessionReconnectController,
    tab_id: &TabId,
    pane_id: &PaneId,
    session_id: &SessionId,
    target: SessionTarget,
    lifecycle: SessionLifecycle,
    generation: u64,
) {
    let owner = SessionOwner::Ui {
        tab_id: tab_id.clone(),
        pane_id: pane_id.clone(),
    };
    let ticket = controller.begin_refresh(pane_id, session_id.clone(), owner, target.clone());
    controller.finish_refresh(
        pane_id,
        ticket,
        Ok(observation(
            tab_id, pane_id, session_id, target, lifecycle, generation,
        )),
    );
}

/// Actions in the title bar are only applicable to precise UI owners, targets, and supported lifecycle scenarios.
#[test]
fn action_projection_requires_matching_identity_and_supported_lifecycle() {
    let (tab_id, pane_id, session_id) = identity();
    let target = ssh_target();
    let mut controller = SessionReconnectController::default();
    observe(
        &mut controller,
        &tab_id,
        &pane_id,
        &session_id,
        target.clone(),
        SessionLifecycle::Exited,
        9,
    );

    let projection = controller.action_projection(
        &pane_id,
        &tab_id,
        &session_id,
        &target,
        RuntimePanePhase::Ready,
    );
    assert!(matches!(
        projection,
        Some(projection)
            if projection.binding.session_id == session_id
                && projection.binding.session_generation == 9
                && projection.attempt_id.is_none()
                && !projection.busy
    ));
    assert!(
        controller
            .action_projection(
                &pane_id,
                &tab_id,
                &session_id,
                &target,
                RuntimePanePhase::Closing,
            )
            .is_none()
    );

    let other_tab = TabId::new();
    assert!(
        controller
            .action_projection(
                &pane_id,
                &other_tab,
                &session_id,
                &target,
                RuntimePanePhase::Ready,
            )
            .is_none()
    );

    observe(
        &mut controller,
        &tab_id,
        &pane_id,
        &session_id,
        target.clone(),
        SessionLifecycle::Running,
        10,
    );
    assert!(matches!(
        controller.action_projection(
            &pane_id,
            &tab_id,
            &session_id,
            &target,
            RuntimePanePhase::Ready,
        ),
        Some(projection)
            if projection.binding.session_generation == 10
                && projection.attempt_id.is_none()
    ));
}

/// Automatic reconnection is only allowed for busy projectors. Other supported projectors can be reconnectioned under specific conditions.
///
/// @author kongweiguang
#[test]
fn session_action_projection_requires_a_supported_lifecycle() {
    let (tab_id, pane_id, session_id) = identity();
    let target = ssh_target();
    for lifecycle in [
        SessionLifecycle::Running,
        SessionLifecycle::Exited,
        SessionLifecycle::Failed,
    ] {
        let mut controller = SessionReconnectController::default();
        observe(
            &mut controller,
            &tab_id,
            &pane_id,
            &session_id,
            target.clone(),
            lifecycle,
            11,
        );
        let projection = controller.action_projection(
            &pane_id,
            &tab_id,
            &session_id,
            &target,
            RuntimePanePhase::Ready,
        );
        assert!(matches!(
            &projection,
            Some(projection)
                if projection.binding.session_id == session_id
                    && projection.binding.session_generation == 11
                    && !projection.busy
                    && projection.attempt_id.is_none()
        ));
        let binding = projection.expect("supported lifecycle action").binding;
        let (_, _, operation) = controller
            .begin_attempt(&pane_id, &tab_id, binding, target.clone())
            .expect("supported lifecycle should start reconnect");
        assert_eq!(
            operation,
            if lifecycle == SessionLifecycle::Running {
                SessionOperationKind::Restart
            } else {
                SessionOperationKind::Reconnect
            }
        );
    }

    let mut controller = SessionReconnectController::default();
    observe(
        &mut controller,
        &tab_id,
        &pane_id,
        &session_id,
        target.clone(),
        SessionLifecycle::Starting,
        11,
    );
    let starting = controller
        .action_projection(
            &pane_id,
            &tab_id,
            &session_id,
            &target,
            RuntimePanePhase::Ready,
        )
        .expect("starting lifecycle is visible");
    assert!(starting.busy);
    assert_eq!(starting.attempt_id, None);
    assert_eq!(starting.binding.session_generation, 11);
    assert!(
        controller
            .begin_attempt(&pane_id, &tab_id, starting.binding, target.clone())
            .is_none()
    );

    for lifecycle in [SessionLifecycle::Closing, SessionLifecycle::Closed] {
        let mut controller = SessionReconnectController::default();
        observe(
            &mut controller,
            &tab_id,
            &pane_id,
            &session_id,
            target.clone(),
            lifecycle,
            11,
        );
        assert!(
            controller
                .action_projection(
                    &pane_id,
                    &tab_id,
                    &session_id,
                    &target,
                    RuntimePanePhase::Ready,
                )
                .is_none()
        );
    }
}

/// Both of these reconnection paths share the same operation lock mechanism. The “Busy” status indicates that the binding used at the time of initiation remains in use, thereby preventing double clicks and conflicting requests.
///
/// @author kongweiguang
#[test]
fn reconnect_paths_share_a_busy_pane_lock() {
    let (tab_id, pane_id, session_id) = identity();
    let target = ssh_target();
    let mut controller = SessionReconnectController::default();
    observe(
        &mut controller,
        &tab_id,
        &pane_id,
        &session_id,
        target.clone(),
        SessionLifecycle::Running,
        4,
    );
    let binding = controller
        .action_projection(
            &pane_id,
            &tab_id,
            &session_id,
            &target,
            RuntimePanePhase::Ready,
        )
        .expect("running pane 应提供重新连接 binding")
        .binding;
    let Some((attempt_id, _, operation)) =
        controller.begin_attempt(&pane_id, &tab_id, binding.clone(), target.clone())
    else {
        panic!("首个重新连接操作应被接受");
    };
    assert_eq!(operation, SessionOperationKind::Restart);

    assert!(
        controller
            .begin_attempt(&pane_id, &tab_id, binding.clone(), target.clone())
            .is_none()
    );
    assert!(matches!(
        controller.action_projection(
            &pane_id,
            &tab_id,
            &session_id,
            &target,
            RuntimePanePhase::Ready,
        ),
        Some(projection)
            if projection.busy
                && projection.binding == binding
                && projection.attempt_id == Some(attempt_id)
                && !projection.cancelling
    ));

    assert!(
        controller
            .finish_attempt(
                attempt_id,
                Ok(observation(
                    &tab_id,
                    &pane_id,
                    &session_id,
                    target.clone(),
                    SessionLifecycle::Running,
                    5,
                )),
            )
            .is_some()
    );
    assert!(matches!(
        controller.action_projection(
            &pane_id,
            &tab_id,
            &session_id,
            &target,
            RuntimePanePhase::Ready,
        ),
        Some(projection)
            if !projection.busy
                && projection.binding.session_generation == 5
                && projection.attempt_id.is_none()
    ));
}

/// Even if the status of the reconnection attempt remains “Running”, it is still necessary to ensure that the process progresses smoothly. Only when this condition is met can the flag indicating the operation’s failure be removed.
///
/// @author kongweiguang
#[test]
fn reconnect_rejects_running_ack_without_a_new_generation() {
    let (tab_id, pane_id, session_id) = identity();
    let target = ssh_target();
    let mut controller = SessionReconnectController::default();
    observe(
        &mut controller,
        &tab_id,
        &pane_id,
        &session_id,
        target.clone(),
        SessionLifecycle::Exited,
        8,
    );
    let binding = controller
        .action_projection(
            &pane_id,
            &tab_id,
            &session_id,
            &target,
            RuntimePanePhase::Ready,
        )
        .expect("exited pane 也可以重新连接")
        .binding;
    let (attempt_id, _, operation) = controller
        .begin_attempt(&pane_id, &tab_id, binding, target.clone())
        .expect("重新连接应被接受");
    assert_eq!(operation, SessionOperationKind::Reconnect);

    assert!(
        controller
            .finish_attempt(
                attempt_id,
                Ok(observation(
                    &tab_id,
                    &pane_id,
                    &session_id,
                    target,
                    SessionLifecycle::Running,
                    8,
                )),
            )
            .is_some()
    );
    assert!(matches!(
        controller.panes.get(&pane_id).map(|state| &state.result),
        Some(ReconnectResultState::Failed(_))
    ));
}

/// Canceling the replacement with pane only sends tokens; the attempt owner remains in the in-flight table until the ACK is completed.
///
/// @author kongweiguang
#[test]
fn cancellation_keeps_owner_until_ack_and_stale_finish_cannot_touch_replacement() {
    let (tab_id, pane_id, session_id) = identity();
    let target = ssh_target();
    let mut controller = SessionReconnectController::default();
    observe(
        &mut controller,
        &tab_id,
        &pane_id,
        &session_id,
        target.clone(),
        SessionLifecycle::Failed,
        2,
    );
    let binding = controller
        .action_projection(
            &pane_id,
            &tab_id,
            &session_id,
            &target,
            RuntimePanePhase::Ready,
        )
        .map(|projection| projection.binding);
    let Some(binding) = binding else {
        panic!("断开的 UI SSH pane 应可重连");
    };
    let Some((attempt_id, cancellation, operation)) =
        controller.begin_attempt(&pane_id, &tab_id, binding.clone(), target.clone())
    else {
        panic!("第一个重连 attempt 应被接受");
    };
    assert_eq!(operation, SessionOperationKind::Reconnect);

    assert!(
        controller
            .begin_attempt(&pane_id, &tab_id, binding.clone(), target.clone())
            .is_none()
    );
    assert!(controller.cancel_attempt(&pane_id, &binding, attempt_id));
    assert!(
        cancellation
            .requested
            .load(std::sync::atomic::Ordering::Acquire)
    );
    assert_eq!(controller.in_flight.len(), 1);
    assert!(matches!(
        controller.action_projection(
            &pane_id,
            &tab_id,
            &session_id,
            &target,
            RuntimePanePhase::Ready,
        ),
        Some(projection)
            if projection.busy
                && projection.cancelling
                && projection.attempt_id == Some(attempt_id)
    ));

    controller.cancel_for_pane(&pane_id);
    assert!(!controller.panes.contains_key(&pane_id));
    assert_eq!(controller.in_flight.len(), 1);

    let replacement_session = SessionId::new();
    observe(
        &mut controller,
        &tab_id,
        &pane_id,
        &replacement_session,
        target.clone(),
        SessionLifecycle::Exited,
        1,
    );
    assert!(
        controller
            .action_projection(
                &pane_id,
                &tab_id,
                &replacement_session,
                &target,
                RuntimePanePhase::Ready,
            )
            .is_none()
    );

    assert!(
        controller
            .finish_attempt(
                attempt_id,
                Err(kerminal_application::AppError::cancelled("测试取消")),
            )
            .is_none()
    );
    assert_eq!(controller.in_flight.len(), 0);
    assert!(matches!(
        controller.action_projection(
            &pane_id,
            &tab_id,
            &replacement_session,
            &target,
            RuntimePanePhase::Ready,
        ),
        Some(projection)
            if !projection.busy
                && !projection.cancelling
                && projection.attempt_id.is_none()
                && projection.binding.session_generation == 1
    ));
}

/// When the session query or generation has expired, any outdated refresh operations cannot overwrite the new revisions.
#[test]
fn stale_refresh_does_not_replace_newer_observation() {
    let (tab_id, pane_id, session_id) = identity();
    let target = ssh_target();
    let owner = SessionOwner::Ui {
        tab_id: tab_id.clone(),
        pane_id: pane_id.clone(),
    };
    let mut controller = SessionReconnectController::default();
    let old_ticket =
        controller.begin_refresh(&pane_id, session_id.clone(), owner.clone(), target.clone());
    let new_ticket = controller.begin_refresh(&pane_id, session_id.clone(), owner, target.clone());
    controller.finish_refresh(
        &pane_id,
        new_ticket,
        Ok(observation(
            &tab_id,
            &pane_id,
            &session_id,
            target.clone(),
            SessionLifecycle::Exited,
            5,
        )),
    );
    controller.finish_refresh(
        &pane_id,
        old_ticket,
        Ok(observation(
            &tab_id,
            &pane_id,
            &session_id,
            target.clone(),
            SessionLifecycle::Running,
            4,
        )),
    );

    let projection = controller.action_projection(
        &pane_id,
        &tab_id,
        &session_id,
        &target,
        RuntimePanePhase::Ready,
    );
    assert!(matches!(
        projection,
        Some(projection)
            if projection.binding.session_generation == 5
                && projection.attempt_id.is_none()
    ));
}

/// After the reconnect is successful, it is necessary to change the generation and keep the original target. If the reconnection fails, the same entry should still be retained for retrying.
#[test]
fn completed_attempt_requires_same_session_and_new_running_generation() {
    let (tab_id, pane_id, session_id) = identity();
    let target = ssh_target();
    let mut controller = SessionReconnectController::default();
    observe(
        &mut controller,
        &tab_id,
        &pane_id,
        &session_id,
        target.clone(),
        SessionLifecycle::Exited,
        11,
    );
    let Some(binding) = controller
        .action_projection(
            &pane_id,
            &tab_id,
            &session_id,
            &target,
            RuntimePanePhase::Ready,
        )
        .map(|projection| projection.binding)
    else {
        panic!("测试前应存在可重连投影");
    };
    let Some((attempt_id, _, _)) =
        controller.begin_attempt(&pane_id, &tab_id, binding, target.clone())
    else {
        panic!("测试重连应能启动");
    };
    let result = observation(
        &tab_id,
        &pane_id,
        &session_id,
        target.clone(),
        SessionLifecycle::Running,
        12,
    );
    assert!(controller.finish_attempt(attempt_id, Ok(result)).is_some());
    assert!(matches!(
        controller.action_projection(
            &pane_id,
            &tab_id,
            &session_id,
            &target,
            RuntimePanePhase::Ready,
        ),
        Some(projection)
            if projection.binding.session_generation == 12
                && projection.attempt_id.is_none()
    ));

    let (tab_id, pane_id, session_id) = identity();
    let mut same_generation_controller = SessionReconnectController::default();
    observe(
        &mut same_generation_controller,
        &tab_id,
        &pane_id,
        &session_id,
        target.clone(),
        SessionLifecycle::Exited,
        12,
    );
    let Some(binding) = same_generation_controller
        .action_projection(
            &pane_id,
            &tab_id,
            &session_id,
            &target,
            RuntimePanePhase::Ready,
        )
        .map(|projection| projection.binding)
    else {
        panic!("测试前应存在可重连投影");
    };
    let Some((attempt_id, _, _)) =
        same_generation_controller.begin_attempt(&pane_id, &tab_id, binding, target.clone())
    else {
        panic!("测试重连应能启动");
    };
    let same_generation_result = observation(
        &tab_id,
        &pane_id,
        &session_id,
        target.clone(),
        SessionLifecycle::Running,
        12,
    );
    assert!(
        same_generation_controller
            .finish_attempt(attempt_id, Ok(same_generation_result))
            .is_some()
    );
    assert!(matches!(
        same_generation_controller.action_projection(
            &pane_id,
            &tab_id,
            &session_id,
            &target,
            RuntimePanePhase::Ready,
        ),
        Some(projection)
            if projection.attempt_id.is_none()
                && same_generation_controller
                    .panes
                    .get(&pane_id)
                    .is_some_and(|state| {
                        matches!(state.result, ReconnectResultState::Failed(_))
                    })
    ));
}

/// After the pane is created, it does not carry any reconnection targets or lifecycle information that has not been confirmed by the service.
#[test]
fn empty_controller_does_not_invent_a_reconnect_observation() {
    let (tab_id, pane_id, session_id) = identity();
    let controller = SessionReconnectController::default();
    assert!(
        controller
            .action_projection(
                &pane_id,
                &tab_id,
                &session_id,
                &ssh_target(),
                RuntimePanePhase::Ready,
            )
            .is_none()
    );
}

/// The panel accessor only retrieves the latest observations related to the exact owner, target, and generation.
///
/// @author kongweiguang
#[test]
fn panel_observation_requires_exact_identity_and_no_in_flight_reconnect() {
    let (tab_id, pane_id, session_id) = identity();
    let target = ssh_target();
    let mut controller = SessionReconnectController::default();
    observe(
        &mut controller,
        &tab_id,
        &pane_id,
        &session_id,
        target.clone(),
        SessionLifecycle::Running,
        17,
    );

    let panel = controller
        .panel_observation(&pane_id, &tab_id, &session_id, &target)
        .expect("当前 pane 的精确观察应可供只读面板使用");
    assert_eq!(panel.binding.session_id, session_id);
    assert_eq!(panel.binding.session_generation, 17);
    assert_eq!(panel.target, target);
    assert_eq!(panel.lifecycle, SessionLifecycle::Running);

    let other_tab = TabId::new();
    assert!(
        controller
            .panel_observation(&pane_id, &other_tab, &session_id, &ssh_target())
            .is_none()
    );
    assert!(
        controller
            .panel_observation(&pane_id, &tab_id, &SessionId::new(), &ssh_target())
            .is_none()
    );
}

/// While reconnecting is in progress, the panel must not consider the old lifecycle/generation that has not yet been resolved as the current state.
///
/// @author kongweiguang
#[test]
fn panel_observation_is_unavailable_while_reconnect_owns_the_pane() {
    let (tab_id, pane_id, session_id) = identity();
    let target = ssh_target();
    let mut controller = SessionReconnectController::default();
    observe(
        &mut controller,
        &tab_id,
        &pane_id,
        &session_id,
        target.clone(),
        SessionLifecycle::Exited,
        17,
    );
    let binding = controller
        .action_projection(
            &pane_id,
            &tab_id,
            &session_id,
            &target,
            RuntimePanePhase::Ready,
        )
        .expect("退出的同一终端应存在重连投影")
        .binding;
    controller
        .begin_attempt(&pane_id, &tab_id, binding, target.clone())
        .expect("首次重连应占有 pane");

    assert!(
        controller
            .panel_observation(&pane_id, &tab_id, &session_id, &target)
            .is_none()
    );
}

/// To disable receipt of acknowledgments, it is necessary to match the current runtime session. Events from other sessions will not be canceled, as existing observations remain intact.
///
/// @author kongweiguang
#[test]
fn closed_receipt_for_another_session_leaves_panel_observation_unchanged() {
    let (tab_id, pane_id, session_id) = identity();
    let target = ssh_target();
    let mut controller = SessionReconnectController::default();
    observe(
        &mut controller,
        &tab_id,
        &pane_id,
        &session_id,
        target.clone(),
        SessionLifecycle::Running,
        17,
    );

    let before = controller
        .panel_observation(&pane_id, &tab_id, &session_id, &target)
        .expect("当前 pane 应保留可信观察");
    assert!(
        matching_closed_target(
            &tab_id,
            Some(&session_id),
            Some(&target),
            RuntimePanePhase::Ready,
            &tab_id,
            &SessionId::new(),
        )
        .is_none()
    );
    let after = controller
        .panel_observation(&pane_id, &tab_id, &session_id, &target)
        .expect("不匹配的关闭回执不能清除当前观察");
    assert_eq!(after, before);
}

/// A precise cancellation will render the old refresh incarnation ineffective, cancel the reconnection of the owner, and keep the original binding as a permanent state.
///
/// @author kongweiguang
#[test]
fn exact_closed_receipt_cancels_stale_work_and_preserves_readonly_identity() {
    let (tab_id, pane_id, session_id) = identity();
    let target = ssh_target();
    let mut controller = SessionReconnectController::default();
    observe(
        &mut controller,
        &tab_id,
        &pane_id,
        &session_id,
        target.clone(),
        SessionLifecycle::Exited,
        17,
    );
    let binding = controller
        .action_projection(
            &pane_id,
            &tab_id,
            &session_id,
            &target,
            RuntimePanePhase::Ready,
        )
        .expect("退出 pane 应有原会话 binding")
        .binding;
    let (attempt_id, cancellation, _) = controller
        .begin_attempt(&pane_id, &tab_id, binding.clone(), target.clone())
        .expect("重连 attempt 应持有原 pane");
    let stale_refresh = controller.begin_refresh(
        &pane_id,
        session_id.clone(),
        binding.owner.clone(),
        target.clone(),
    );

    assert!(
        matching_closed_target(
            &tab_id,
            Some(&session_id),
            Some(&target),
            RuntimePanePhase::Ready,
            &tab_id,
            &session_id,
        )
        .is_some()
    );
    controller.record_closed_observation(&tab_id, &pane_id, &session_id, &target);
    assert!(
        cancellation
            .requested
            .load(std::sync::atomic::Ordering::Acquire)
    );

    controller.finish_refresh(
        &pane_id,
        stale_refresh,
        Ok(observation(
            &tab_id,
            &pane_id,
            &session_id,
            target.clone(),
            SessionLifecycle::Running,
            18,
        )),
    );
    let panel = controller
        .panel_observation(&pane_id, &tab_id, &session_id, &target)
        .expect("Closed receipt 应可在取消 ACK 前驱动终态只读提示");
    assert_eq!(panel.binding, binding);
    assert_eq!(panel.lifecycle, SessionLifecycle::Closed);

    assert!(
        controller
            .finish_attempt(
                attempt_id,
                Ok(observation(
                    &tab_id,
                    &pane_id,
                    &session_id,
                    target.clone(),
                    SessionLifecycle::Running,
                    18,
                )),
            )
            .is_none(),
        "旧 attempt ACK 不能改写新的 Closed incarnation"
    );
    assert_eq!(
        controller
            .panel_observation(&pane_id, &tab_id, &session_id, &target)
            .expect("旧 ACK 后 Closed observation 仍应保留")
            .lifecycle,
        SessionLifecycle::Closed
    );
}

/// When the automatic reconnection in the background is in the failed pause period, the title bar remains busy, showing the progress and cancel button. It does not blink back to the disconnected state.
///
/// @author kongweiguang
#[test]
fn auto_reconnect_backoff_keeps_busy_projection_and_allows_cancel() {
    let (tab_id, pane_id, session_id) = identity();
    let target = ssh_target();
    let owner = SessionOwner::Ui {
        tab_id: tab_id.clone(),
        pane_id: pane_id.clone(),
    };
    let mut controller = SessionReconnectController::default();

    let ticket =
        controller.begin_refresh(&pane_id, session_id.clone(), owner.clone(), target.clone());
    let mut backoff_obs = observation(
        &tab_id,
        &pane_id,
        &session_id,
        target.clone(),
        SessionLifecycle::Failed,
        11,
    );
    backoff_obs.reconnect_status = kerminal_application::sessions::SessionReconnectStatus {
        active: true,
        attempt: 2,
        max_attempts: 8,
        last_error: Some("远端连接中断".to_owned()),
    };
    controller.finish_refresh(&pane_id, ticket, Ok(backoff_obs));

    let projection = controller
        .action_projection(
            &pane_id,
            &tab_id,
            &session_id,
            &target,
            RuntimePanePhase::Ready,
        )
        .expect("自动重连退避期间必须保留动作投影");
    assert!(projection.busy);
    assert!(projection.auto_reconnecting);
    assert!(!projection.cancelling);
    assert!(projection.is_automatic_connecting());
    assert_eq!(projection.attempt, 2);
    assert_eq!(projection.max_attempts, 8);
    assert_eq!(projection.last_error.as_deref(), Some("远端连接中断"));

    // Automatic reconnection cannot be combined with manual attempts when it is active.
    assert!(
        controller
            .begin_attempt(
                &pane_id,
                &tab_id,
                projection.binding.clone(),
                target.clone()
            )
            .is_none()
    );

    // Cancel the automatic reconnection immediately after it is initiated, with cancelling=true, to prevent double-clicking.
    let (incarnation, cancelled_session) = controller
        .begin_auto_cancel(&pane_id, &projection.binding)
        .expect("活跃自动重连必须可取消");
    assert_eq!(cancelled_session, session_id);
    let cancelling = controller
        .action_projection(
            &pane_id,
            &tab_id,
            &session_id,
            &target,
            RuntimePanePhase::Ready,
        )
        .expect("取消收尾期仍应保留动作投影");
    assert!(cancelling.cancelling);
    assert!(
        controller
            .begin_auto_cancel(&pane_id, &projection.binding)
            .is_none(),
        "取消收尾期间不得重复提交取消"
    );

    controller.finish_auto_cancel(&pane_id, incarnation);
    let settled_ticket =
        controller.begin_refresh(&pane_id, session_id.clone(), owner, target.clone());
    let mut settled_obs = observation(
        &tab_id,
        &pane_id,
        &session_id,
        target.clone(),
        SessionLifecycle::Failed,
        11,
    );
    settled_obs.reconnect_status = kerminal_application::sessions::SessionReconnectStatus {
        active: false,
        attempt: 0,
        max_attempts: 8,
        last_error: Some("远端连接中断".to_owned()),
    };
    controller.finish_refresh(&pane_id, settled_ticket, Ok(settled_obs));

    let idle = controller
        .action_projection(
            &pane_id,
            &tab_id,
            &session_id,
            &target,
            RuntimePanePhase::Ready,
        )
        .expect("取消后回落为可手动重连的稳定断开投影");
    assert!(!idle.busy);
    assert!(!idle.auto_reconnecting);
    assert!(!idle.cancelling);
    assert_eq!(idle.last_error.as_deref(), Some("远端连接中断"));
}
