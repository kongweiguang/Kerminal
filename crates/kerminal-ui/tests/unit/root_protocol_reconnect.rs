//! The local and remote terminal transports share the same manual recovery contract.
//!
//! @author kongweiguang

use std::{collections::BTreeMap, ffi::OsString, path::PathBuf};

use kerminal_domain::{
    files::ContainerRuntime,
    identity::{HostId, PaneId, SessionId, TabId},
    sessions::{
        ContainerSessionTarget, LocalSessionTarget, SerialSessionTarget, SessionInfo,
        SessionLifecycle, SessionOwner, SessionTarget, SshSessionTarget, TelnetSessionTarget,
        TerminalSize,
    },
};

use super::{ReconnectObservation, ReconnectResultState, SessionReconnectController};
use crate::root::workspace_runtime::RuntimePanePhase;

/// Reconnect all the terminal targets registered in the composition, to prevent manual reconnection from only affecting SSH.
///
/// @author kongweiguang
fn manual_reconnect_targets() -> Vec<SessionTarget> {
    vec![
        SessionTarget::Local(LocalSessionTarget {
            program: OsString::from("cmd.exe"),
            args: Vec::new(),
            working_directory: None,
            environment: BTreeMap::new(),
        }),
        SessionTarget::Ssh(SshSessionTarget {
            host_id: HostId::new(),
            working_directory: None,
            command: None,
        }),
        SessionTarget::Telnet(TelnetSessionTarget {
            host: "localhost".into(),
            port: 23,
        }),
        SessionTarget::Serial(SerialSessionTarget::new(PathBuf::from("COM1"))),
        SessionTarget::Container(ContainerSessionTarget {
            host_id: None,
            runtime: ContainerRuntime::Docker,
            container_id: "container-id".into(),
            command: Vec::new(),
        }),
    ]
}

/// Create non-reusable panes, tabs, and session identities for controller testing purposes.
///
/// @author kongweiguang
fn identity() -> (TabId, PaneId, SessionId) {
    (TabId::new(), PaneId::new(), SessionId::new())
}

/// Construct services with real `owner`, `target`, `lifecycle`, and `runtime-generation` attributes.
///
/// @author kongweiguang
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

/// The test indicates that by sending the same refresh tokens as those used in production to the controller, it is possible to avoid directly manipulating the internal cache.
///
/// @author kongweiguang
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

/// All registered transports will still display the same reconnection entry, based on their
/// original identities. Sessions that have not been confirmed or closed will not show any entries.
/// The "Starting" tab remains active, but there are no manual attempts available for cancellation
/// or submission.
///
/// @author kongweiguang
#[test]
fn supported_runtime_targets_offer_one_reconnect_action() {
    for target in manual_reconnect_targets() {
        for lifecycle in [
            SessionLifecycle::Running,
            SessionLifecycle::Exited,
            SessionLifecycle::Failed,
            SessionLifecycle::Starting,
        ] {
            let (tab_id, pane_id, session_id) = identity();
            let mut controller = SessionReconnectController::default();
            observe(
                &mut controller,
                &tab_id,
                &pane_id,
                &session_id,
                target.clone(),
                lifecycle,
                4,
            );

            let projection = controller.action_projection(
                &pane_id,
                &tab_id,
                &session_id,
                &target,
                RuntimePanePhase::Ready,
            );
            let Some(projection) = projection else {
                panic!("受支持的终端目标应生成重新连接入口：{target:?}");
            };
            assert_eq!(projection.binding.session_id, session_id);
            assert_eq!(projection.binding.session_generation, 4);
            assert!(projection.attempt_id.is_none());
            let starting = lifecycle == SessionLifecycle::Starting;
            assert_eq!(projection.is_automatic_connecting(), starting);
            assert_eq!(
                controller
                    .begin_attempt(&pane_id, &tab_id, projection.binding, target.clone())
                    .is_none(),
                starting
            );
        }

        for lifecycle in [SessionLifecycle::Closing, SessionLifecycle::Closed] {
            let (tab_id, pane_id, session_id) = identity();
            let mut controller = SessionReconnectController::default();
            observe(
                &mut controller,
                &tab_id,
                &pane_id,
                &session_id,
                target.clone(),
                lifecycle,
                5,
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
}

/// Even if the cancelation or failure of all real transports occurs, attempts can still be made to reattempt the original session after receiving a service confirmation.
///
/// @author kongweiguang
#[test]
fn terminal_reconnect_remains_retryable_after_cancel_and_failure() {
    for target in manual_reconnect_targets() {
        let (tab_id, pane_id, session_id) = identity();
        let mut controller = SessionReconnectController::default();
        observe(
            &mut controller,
            &tab_id,
            &pane_id,
            &session_id,
            target.clone(),
            SessionLifecycle::Exited,
            7,
        );
        let binding = controller
            .action_projection(
                &pane_id,
                &tab_id,
                &session_id,
                &target,
                RuntimePanePhase::Ready,
            )
            .map(|projection| projection.binding)
            .expect("断开的终端 pane 应显示重连入口");

        let Some((cancelled_attempt, cancellation, _)) =
            controller.begin_attempt(&pane_id, &tab_id, binding.clone(), target.clone())
        else {
            panic!("首次终端重连应能发起");
        };
        assert!(controller.cancel_attempt(&pane_id, &binding, cancelled_attempt));
        assert!(
            cancellation
                .requested
                .load(std::sync::atomic::Ordering::Acquire)
        );
        let late_installed_token = tokio_util::sync::CancellationToken::new();
        cancellation.install(late_installed_token.clone());
        assert!(late_installed_token.is_cancelled());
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
                    && projection.attempt_id == Some(cancelled_attempt)
        ));
        assert!(
            controller
                .begin_attempt(&pane_id, &tab_id, binding.clone(), target.clone())
                .is_none(),
            "取消回执到达前必须保留唯一 attempt owner"
        );
        assert!(
            controller
                .finish_attempt(
                    cancelled_attempt,
                    Err(kerminal_application::AppError::cancelled("测试取消")),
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
                    && projection.attempt_id.is_none()
                    && controller
                        .panes
                        .get(&pane_id)
                        .is_some_and(|state| state.result == ReconnectResultState::Cancelled)
        ));

        let Some((failed_attempt, _, _)) =
            controller.begin_attempt(&pane_id, &tab_id, binding.clone(), target.clone())
        else {
            panic!("取消 ACK 后应允许再次重连");
        };
        assert!(
            controller
                .finish_attempt(
                    failed_attempt,
                    Err(kerminal_application::AppError::infrastructure(
                        "测试连接失败"
                    )),
                )
                .is_some()
        );
        let failed_projection = controller.action_projection(
            &pane_id,
            &tab_id,
            &session_id,
            &target,
            RuntimePanePhase::Ready,
        );
        assert!(matches!(
            failed_projection,
            Some(projection)
                if projection.attempt_id.is_none()
                    && controller
                        .panes
                        .get(&pane_id)
                        .is_some_and(|state| {
                            matches!(state.result, ReconnectResultState::Failed(_))
                        })
        ));
        assert!(
            controller
                .begin_attempt(&pane_id, &tab_id, binding, target)
                .is_some()
        );
    }
}

#[path = "root_protocol_reconnect_identity.rs"]
mod identity_tests;
