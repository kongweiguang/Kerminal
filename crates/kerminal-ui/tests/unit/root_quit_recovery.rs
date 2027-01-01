//! The host fails to exit successfully, resulting in a persistent prompt. Additionally, the isolation during the preparation phase and the security shutdown strategy also resume.
//!
//! @author kongweiguang

use gpui_kit::SharedString;
use kerminal_application::{platform::window_state::ClosePolicy, updates::DownloadedUpdateId};

use super::{
    HostShutdownPresentation, QuitIntent, RootHostLifecycle, UpdateInstallRequest, can_retry_exit,
    host_shutdown_presentation_for_role, quit_preparation_is_running, retryable_update_request,
    window_close_policy, workspace_quit_preparation_failure, workspace_quit_preparation_in_flight,
};

fn host_shutdown_presentation(
    requested: bool,
    lifecycle: RootHostLifecycle,
    intent: Option<&QuitIntent>,
    failure: Option<&SharedString>,
) -> Option<HostShutdownPresentation> {
    host_shutdown_presentation_for_role(requested, lifecycle, intent, failure, false)
}

/// The cleanup process also includes the CAS preparation phase. No popovers should be hidden or the workstations restored after cancellation before the cleanup is completed.
///
/// @author kongweiguang
#[test]
fn preparing_or_cancelled_quit_keeps_the_normal_workbench() {
    for lifecycle in [RootHostLifecycle::Running, RootHostLifecycle::Stopping] {
        assert!(host_shutdown_presentation(false, lifecycle, None, None).is_none());
    }
    assert_eq!(
        window_close_policy(false, true, false),
        ClosePolicy::HideToTray
    );
    assert_eq!(
        window_close_policy(false, false, false),
        ClosePolicy::RequestQuit
    );
}

/// After the extended restart fails, the original operations will be retained. No more error messages will be displayed, and duplicate submissions will not be accepted.
///
/// @author kongweiguang
#[test]
fn extension_restart_failure_offers_the_original_operation_until_retry_starts() {
    let failure = SharedString::from("固定宿主收尾失败样本");
    let intent = Some(&QuitIntent::RestartForExtensions);
    let failed =
        host_shutdown_presentation(true, RootHostLifecycle::StopFailed, intent, Some(&failure))
            .expect("committed failure must stay visible");
    assert_eq!(failed.detail.as_ref(), Some(&failure));
    assert!(failed.retry_restart);
    assert!(failed.retry_exit);

    let retrying =
        host_shutdown_presentation(true, RootHostLifecycle::Stopping, intent, Some(&failure))
            .expect("an accepted retry must keep the stopping projection");
    assert_ne!(retrying.title, failed.title);
    assert!(retrying.detail.is_none());
    assert!(!retrying.retry_restart);
    assert!(!retrying.retry_exit);

    let quit_failed = host_shutdown_presentation(
        true,
        RootHostLifecycle::StopFailed,
        Some(&QuitIntent::Exit),
        Some(&failure),
    )
    .expect("failed quit still has recovery actions");
    assert!(!quit_failed.retry_restart);
    assert!(quit_failed.retry_exit);
}

/// For the real recovery screen, it is necessary to reconnect the restart button back to the original host event, to prevent the exit process from still being executed even if only the button text is changed.
///
/// @author kongweiguang
#[gpui_kit::test]
fn restart_recovery_button_emits_the_original_host_intent(app: &mut gpui_kit::TestAppContext) {
    use std::{cell::RefCell, rc::Rc};

    use gpui_kit::base::test_support::find;

    let (_runtime, root, visual) =
        crate::root::external_auth::tests::host_file_workspace_fixture(app, |services| services);
    let events = Rc::new(RefCell::new(Vec::new()));
    let _subscription = visual.update(|_, app| {
        let events = events.clone();
        app.subscribe(&root, move |_, event: &super::RootViewEvent, _| {
            events.borrow_mut().push(event.clone());
        })
    });
    let center = visual.update(|window, app| {
        root.update(app, |root, cx| {
            root.fail_content_shutdown(QuitIntent::RestartForExtensions, "测试收尾失败".into(), cx);
        });
        window.refresh();
        window.draw(app).clear(app);
        find(window, &[], &"host-shutdown-retry-restart".into())
            .expect("重启失败应显示真实重试按钮")
            .bounds()
            .center()
    });
    visual.simulate_click(center, Default::default());
    visual.run_until_parked();

    assert!(matches!(
        events.borrow().as_slice(),
        [super::RootViewEvent::QuitReady {
            intent: QuitIntent::RestartForExtensions,
            ..
        }]
    ));
}

/// All existing failed states can be explicitly terminated. The outcome remains unknown, and the system continues to operate in a stopped state, rather than attempting to resume normal service.
///
/// @author kongweiguang
#[test]
fn every_failed_host_terminal_state_can_retry_exit_without_becoming_usable() {
    for lifecycle in [
        RootHostLifecycle::StopFailed,
        RootHostLifecycle::StoppedUpdateFailed,
        RootHostLifecycle::OutcomeUnknown,
        RootHostLifecycle::RestartFailed,
        RootHostLifecycle::ListenerRecoveryFailed,
    ] {
        assert!(can_retry_exit(lifecycle));
        let projection = host_shutdown_presentation(true, lifecycle, None, None)
            .expect("failure cannot restore the ordinary workbench");
        assert!(projection.retry_exit);
        assert!(!projection.title.is_empty());
        assert_eq!(
            window_close_policy(true, true, false),
            ClosePolicy::RequestQuit
        );
        assert_eq!(
            window_close_policy(true, false, false),
            ClosePolicy::RequestQuit
        );
    }
    for lifecycle in [
        RootHostLifecycle::Running,
        RootHostLifecycle::Stopping,
        RootHostLifecycle::Stopped,
    ] {
        assert!(!can_retry_exit(lifecycle));
    }
}

/// The distributed tasks cannot be accidentally cleared during the lifecycle process. This ensures that some services are not interrupted, allowing them to continue operating as normal.
///
/// @author kongweiguang
#[test]
fn a_committed_shutdown_never_projects_a_usable_workbench() {
    let projection = host_shutdown_presentation(true, RootHostLifecycle::Running, None, None)
        .expect("the submitted shutdown is the authoritative irreversible boundary");
    assert!(!projection.retry_exit);
    assert_eq!(
        window_close_policy(true, true, false),
        ClosePolicy::RequestQuit
    );
}

/// When the cleanup is still in progress, it will display the progress of the operation. When the update results are unknown, it cannot be presented as if it is still waiting or allowed for replay.
///
/// @author kongweiguang
#[test]
fn update_shutdown_progress_is_distinct_from_an_unknown_installation_result() {
    let intent = QuitIntent::RestartForUpdate {
        version: "1.2.3".into(),
    };
    let pending =
        host_shutdown_presentation(true, RootHostLifecycle::Stopping, Some(&intent), None)
            .expect("an accepted update must immediately replace the live workbench");
    let unknown =
        host_shutdown_presentation(true, RootHostLifecycle::OutcomeUnknown, Some(&intent), None)
            .expect("an unknown result must retain the recovery surface");
    assert_ne!(pending.title, unknown.title);
    assert!(!pending.retry_exit);
    assert!(unknown.retry_exit);
    assert!(!unknown.retry_restart);
}

/// Update retries only retain the handles that failed to be determined. Results that are unknown, startup failures, and listening recovery failures cannot be replayed during installation.
///
/// @author kongweiguang
#[test]
fn retry_update_retains_exact_identity_and_rejects_unknown_terminal_states() {
    let request = UpdateInstallRequest {
        update_id: DownloadedUpdateId::new(),
        version: "fixture-version".to_owned(),
    };
    for lifecycle in [
        RootHostLifecycle::StopFailed,
        RootHostLifecycle::StoppedUpdateFailed,
    ] {
        assert_eq!(
            retryable_update_request(lifecycle, Some(&request)),
            Some(&request)
        );
        assert!(retryable_update_request(lifecycle, None).is_none());
    }
    for lifecycle in [
        RootHostLifecycle::Running,
        RootHostLifecycle::Stopping,
        RootHostLifecycle::OutcomeUnknown,
        RootHostLifecycle::RestartFailed,
        RootHostLifecycle::ListenerRecoveryFailed,
        RootHostLifecycle::Stopped,
    ] {
        assert!(retryable_update_request(lifecycle, Some(&request)).is_none());
    }
}

/// The simulated layout receipt is returned before the original workspace CAS; pure stage gate operations must retain the intention to exit and cannot trigger host events.
///
/// @author kongweiguang
#[test]
fn late_layout_receipt_waits_for_original_workspace_cas() {
    let mut lifecycle = RootHostLifecycle::Stopping;
    let mut pending = Some(super::QuitIntent::Exit);
    let mut resumed = 0;
    let mut emitted = 0;
    if quit_preparation_is_running(lifecycle, false) && pending.is_some() {
        resumed += 1;
    }
    // The late-entry point for the Editor/Preferences menu also uses the same CAS fence as before emitting.
    if !workspace_quit_preparation_in_flight(lifecycle, false) {
        let _ = pending.take();
        emitted += 1;
    }
    assert_eq!(resumed, 0);
    assert_eq!(emitted, 0);
    assert_eq!(pending, Some(super::QuitIntent::Exit));

    // Only the original CAS receipt can be terminated. Only after successful completion is it allowed to re-pass through the regular gate.
    lifecycle = RootHostLifecycle::Running;
    assert!(quit_preparation_is_running(lifecycle, false));
    assert!(!workspace_quit_preparation_in_flight(lifecycle, false));
    assert!(!quit_preparation_is_running(lifecycle, true));
}

/// Normal cleanup only applies to cases that are still in the running state or have not been distributed yet. The CAS fence does not affect any failed retries or cleanup actions that have already been initiated.
///
/// @author kongweiguang
#[test]
fn quit_receipt_phase_policy_covers_every_existing_lifecycle() {
    for lifecycle in [
        RootHostLifecycle::Running,
        RootHostLifecycle::Stopping,
        RootHostLifecycle::StopFailed,
        RootHostLifecycle::StoppedUpdateFailed,
        RootHostLifecycle::OutcomeUnknown,
        RootHostLifecycle::RestartFailed,
        RootHostLifecycle::ListenerRecoveryFailed,
        RootHostLifecycle::Stopped,
    ] {
        for requested in [false, true] {
            assert_eq!(
                quit_preparation_is_running(lifecycle, requested),
                lifecycle == RootHostLifecycle::Running && !requested,
            );
            assert_eq!(
                workspace_quit_preparation_in_flight(lifecycle, requested),
                lifecycle == RootHostLifecycle::Stopping && !requested,
            );
        }
    }
}

/// The task is still active, but the save operation failed. The workbench remains available, and any previous errors can be resumed from there. X must be retried; it cannot be silently hidden or used as a substitute for the submitted host.
///
/// @author kongweiguang
#[test]
fn blocked_workspace_quit_keeps_failure_visible_and_prevents_tray_hide() {
    use super::terminal_open::WorkspaceSnapshotSaveCompletion;
    for result in [
        WorkspaceSnapshotSaveCompletion::Busy,
        WorkspaceSnapshotSaveCompletion::Conflict,
        WorkspaceSnapshotSaveCompletion::ReadbackConfirmedUncommitted,
        WorkspaceSnapshotSaveCompletion::OutcomeUnknown,
        WorkspaceSnapshotSaveCompletion::Failed("保存失败样本".into()),
    ] {
        let failure = workspace_quit_preparation_failure(&result)
            .expect("rejected workspace preparation must remain visible");
        assert!(!failure.is_empty());
        assert!(
            host_shutdown_presentation(false, RootHostLifecycle::Running, None, None).is_none()
        );
        for tray_installed in [false, true] {
            assert_eq!(
                window_close_policy(false, tray_installed, true),
                ClosePolicy::RequestQuit,
            );
        }
    }
    assert_eq!(
        workspace_quit_preparation_failure(&WorkspaceSnapshotSaveCompletion::Failed(
            "保留精确原错".into(),
        )),
        Some(SharedString::from("保留精确原错")),
    );
}

/// Successfully prepared without any cancellation alerts; when the user cancels, the normal tray policy is restored. Submitted exits cannot be hidden after cancellation.
///
/// @author kongweiguang
#[test]
fn successful_or_cancelled_preparation_restores_normal_close_policy() {
    use super::terminal_open::WorkspaceSnapshotSaveCompletion;
    for result in [
        WorkspaceSnapshotSaveCompletion::Saved,
        WorkspaceSnapshotSaveCompletion::NoChanges,
    ] {
        assert!(workspace_quit_preparation_failure(&result).is_none());
    }
    assert_eq!(
        window_close_policy(false, true, false),
        ClosePolicy::HideToTray
    );
    assert_eq!(
        window_close_policy(false, false, false),
        ClosePolicy::RequestQuit
    );
    assert_eq!(
        window_close_policy(true, true, false),
        ClosePolicy::RequestQuit
    );
    assert_eq!(
        window_close_policy(true, true, true),
        ClosePolicy::RequestQuit
    );
}
