//! The agent restores the pure projection of the regression, without creating any windows, CLI, or actual workspace.
//!
//! @author kongweiguang

use kerminal_application::agents::AgentResumeCapability;
use kerminal_application::{PublicErrorCode, agents::AgentResumeRecovery};
use kerminal_domain::{
    agents::{
        AgentProvider, AgentSession, AgentSessionLaunch, AgentSessionScope, AgentTargetBinding,
    },
    identity::{SessionId, TabId},
    sessions::{
        LocalSessionTarget, SessionExitStatus, SessionInfo, SessionOwner, SessionTarget,
        TerminalSize,
    },
};

use super::*;

/// The dropdown list only shortens the visual labels, without modifying the persistent title. The historical projection regression semantics are retained.
///
/// @author kongweiguang
fn compact_title(title: &str) -> String {
    const MAX_CHARS: usize = 18;
    let mut chars = title.chars();
    let compact = chars.by_ref().take(MAX_CHARS).collect::<String>();
    if chars.next().is_some() {
        format!("{compact}…")
    } else if compact.is_empty() {
        crate::locale::text("未命名会话", "Untitled chat").to_string()
    } else {
        compact
    }
}

/// When the status is displayed on a single line, it is necessary to retain the fully readable session name to prevent the title and exit receipt from occupying the same narrow line.
///
/// @author kongweiguang
fn session_picker_label(view: &AgentSessionView, status_is_separate: bool) -> String {
    let title = compact_title(session_picker_title(view));
    if status_is_separate {
        title
    } else {
        format!("{title} · {}", lifecycle_label(view))
    }
}

/// The same Agent and terminal identity are used for switching between different lifecycles, to avoid replacing the ID during testing and thus bypassing the gate control mechanism.
///
/// @author kongweiguang
fn recovery_view(lifecycle: SessionLifecycle) -> AgentSessionView {
    let id = AgentSessionId::new();
    let session = AgentSession::new(
        id.clone(),
        AgentProvider::Codex,
        None,
        "Recovery fixture".to_owned(),
        "2026-10-19T00:00:00Z".to_owned(),
        "workspace".to_owned(),
        "workspace/agents/session".to_owned(),
        AgentSessionLaunch {
            command_label: "Codex".to_owned(),
            shell: "codex".to_owned(),
            args: Vec::new(),
            cwd: "workspace/agents/session".to_owned(),
        },
        None,
        None,
    )
    .expect("valid isolated Agent fixture");
    AgentSessionView {
        session,
        resume_capability: AgentResumeCapability::MetadataUnavailable,
        terminal: Some(SessionInfo {
            session_id: SessionId::new(),
            target: SessionTarget::Local(LocalSessionTarget {
                program: "codex".into(),
                args: Vec::new(),
                working_directory: None,
                environment: Default::default(),
            }),
            owner: SessionOwner::Agent {
                agent_session_id: id,
            },
            size: TerminalSize::default(),
            lifecycle,
            exit_status: None,
        }),
        resume_recovery: None,
    }
}

/// It is clearly decided that the target will only be refreshed based on the session to which it belongs. Additionally, a new generation will be assigned to the candidate entries, one higher than the existing ones that have been saved.
///
/// @author kongweiguang
#[test]
fn explicit_running_continue_refreshes_only_an_eligible_scope_target() {
    let current_tab = TabId::new();
    let other_tab = TabId::new();
    let current_scope = AgentSessionScope::Tab {
        tab_id: current_tab.clone(),
    };
    let mut candidate = AgentTargetBinding::unbound(0);
    candidate.tab_id = Some(current_tab.clone());

    let mut global = recovery_view(SessionLifecycle::Running);
    global.session.scope = Some(AgentSessionScope::Global);
    global.session.target = Some(AgentTargetBinding::unbound(7));
    let refreshed = super::super::actions::preferred_target_binding_for_explicit_continue(
        &global,
        &current_scope,
        Some(&candidate),
    )
    .expect("global sessions may refresh from an explicit continue");
    assert_eq!(refreshed.generation, 8);
    assert_eq!(refreshed.tab_id, Some(current_tab.clone()));

    let mut same_tab = recovery_view(SessionLifecycle::Running);
    same_tab.session.scope = Some(current_scope.clone());
    assert!(
        super::super::actions::preferred_target_binding_for_explicit_continue(
            &same_tab,
            &current_scope,
            Some(&candidate),
        )
        .is_some()
    );

    let mut other_scope = recovery_view(SessionLifecycle::Running);
    other_scope.session.scope = Some(AgentSessionScope::Tab { tab_id: other_tab });
    assert!(
        super::super::actions::preferred_target_binding_for_explicit_continue(
            &other_scope,
            &current_scope,
            Some(&candidate),
        )
        .is_none()
    );

    let mut foreign_candidate = candidate;
    foreign_candidate.tab_id = Some(TabId::new());
    assert!(
        super::super::actions::preferred_target_binding_for_explicit_continue(
            &same_tab,
            &current_scope,
            Some(&foreign_candidate),
        )
        .is_none()
    );
}

/// When submitting a name change request, the browser uses the same UTF-16 encoding standard. Blank characters are not allowed; the only valid input method is using the Enter key.
///
/// @author kongweiguang
#[test]
fn rename_input_matches_main_submission_and_length_rules() {
    assert!(!super::super::can_save_agent_session_title(" \t "));
    assert!(super::super::can_save_agent_session_title(&"a".repeat(120)));
    assert!(!super::super::can_save_agent_session_title(
        &"a".repeat(121)
    ));

    let emoji_title = "😀".repeat(61);
    let bounded = super::super::truncate_agent_session_title(&emoji_title);
    assert_eq!(bounded, "😀".repeat(60));
    assert!(super::super::can_save_agent_session_title(&bounded));

    use gpui_kit::component::input::InputEvent;
    assert!(super::super::should_submit_agent_rename(
        &InputEvent::PressEnter {
            secondary: false,
            shift: false,
        }
    ));
    assert!(!super::super::should_submit_agent_rename(
        &InputEvent::Change
    ));
    assert!(!super::super::should_submit_agent_rename(
        &InputEvent::Focus
    ));
    assert!(!super::super::should_submit_agent_rename(&InputEvent::Blur));
}

/// Create a Custom snapshot using the actual saved startup label. Verify that the display only relies on existing projections without querying the current settings.
///
/// @author kongweiguang
fn custom_session_view(title: &str, launcher_label: &str) -> AgentSessionView {
    let session = AgentSession::new(
        AgentSessionId::new(),
        AgentProvider::Custom,
        None,
        title.to_owned(),
        "2026-10-19T00:00:00Z".to_owned(),
        "workspace".to_owned(),
        "workspace/agents/session".to_owned(),
        AgentSessionLaunch {
            command_label: launcher_label.to_owned(),
            shell: "echo".to_owned(),
            args: Vec::new(),
            cwd: "workspace/agents/session".to_owned(),
        },
        None,
        None,
    )
    .expect("valid isolated Custom Agent fixture");
    AgentSessionView {
        session,
        resume_capability: AgentResumeCapability::Unsupported,
        terminal: None,
        resume_recovery: None,
    }
}

/// The default title for Custom has been changed to the launcher name in the snapshot. The explicit session title and built-in provider title remain unchanged.
///
/// @author kongweiguang
#[test]
fn picker_uses_saved_custom_launcher_name_without_overriding_explicit_title() {
    let launcher_name = "本地 Echo 验收（无外部调用）";
    let mut custom = custom_session_view("Custom Agent", launcher_name);
    assert_eq!(session_picker_label(&custom, true), launcher_name);

    custom.session.title = "手动会话标题".to_owned();
    assert_eq!(session_picker_label(&custom, true), "手动会话标题");

    let mut builtin = recovery_view(SessionLifecycle::Exited);
    builtin.session.title = "Custom Agent".to_owned();
    assert_eq!(session_picker_label(&builtin, true), "Custom Agent");
}

/// When entering the new state from a running or exited session, only empty selection events are generated; the original list snapshot and terminal owner remain intact.
///
/// @author kongweiguang
#[test]
fn opening_new_chat_returns_to_launcher_without_closing_running_or_exited_owner() {
    for lifecycle in [SessionLifecycle::Running, SessionLifecycle::Exited] {
        let view = recovery_view(lifecycle);
        let original_session_id = view
            .terminal
            .as_ref()
            .expect("fixture keeps its terminal owner")
            .session_id
            .clone();

        assert!(has_selected_agent_terminal_surface(Some(&view)));
        assert!(!has_selected_agent_terminal_surface(None));
        assert_eq!(
            super::super::actions::new_chat_selection_event(),
            crate::features::agents::AgentPanelEvent::Selected {
                agent_session_id: None,
                terminal_session_id: None,
            }
        );

        let terminal = view.terminal.as_ref().expect("owner remains in the view");
        assert_eq!(terminal.session_id, original_session_id);
        assert_eq!(terminal.lifecycle, lifecycle);
    }
}

/// Regardless of whether the owner is running or has stopped, the Pending and Unknown states indicate that another CLI cannot be initiated immediately.
///
/// @author kongweiguang
#[test]
fn unresolved_recovery_exposes_reconciliation_instead_of_resume() {
    for lifecycle in [SessionLifecycle::Running, SessionLifecycle::Exited] {
        for status in [
            AgentResumeRecoveryStatus::Pending,
            AgentResumeRecoveryStatus::Unknown,
        ] {
            let mut view = recovery_view(lifecycle);
            view.resume_recovery = Some(AgentResumeRecovery {
                terminal_session_id: view
                    .terminal
                    .as_ref()
                    .expect("fixture owner")
                    .session_id
                    .clone(),
                status,
            });
            assert!(agent_can_reconcile(&view));
            assert!(!agent_can_resume(&view));
            assert!(!has_agent_terminal_surface(&view));
        }
    }
}
/// Pending recovery cases are no longer allowed to be archived, but the verification interface remains accessible. Normal unarchived records can still be archived.
///
/// @author kongweiguang
#[test]
fn unresolved_recovery_disables_archive_and_keeps_reconciliation_available() {
    for status in [
        AgentResumeRecoveryStatus::Pending,
        AgentResumeRecoveryStatus::Unknown,
    ] {
        let mut view = recovery_view(SessionLifecycle::Exited);
        view.resume_recovery = Some(AgentResumeRecovery {
            terminal_session_id: view
                .terminal
                .as_ref()
                .expect("fixture owner")
                .session_id
                .clone(),
            status,
        });
        assert!(!agent_can_archive(&view));
        assert!(agent_can_reconcile(&view));
    }

    let active = recovery_view(SessionLifecycle::Running);
    assert!(agent_can_archive(&active));
    let mut archived = recovery_view(SessionLifecycle::Exited);
    archived.session.status = AgentSessionStatus::Archived;
    assert!(!agent_can_archive(&archived));
}

/// Only when the verification is completed, and either the terminal state is valid or there are no missing values, can the process continue. During shutdown and startup phases, the “owner” information remains intact.
///
/// @author kongweiguang
#[test]
fn confirmed_projection_resumes_only_after_terminal_owner_has_stopped() {
    for lifecycle in [
        SessionLifecycle::Starting,
        SessionLifecycle::Running,
        SessionLifecycle::Closing,
    ] {
        let mut view = recovery_view(lifecycle);
        view.resume_capability = AgentResumeCapability::Supported;
        assert!(!agent_can_resume(&view));
        assert!(!agent_can_reconcile(&view));
    }
    for lifecycle in [
        SessionLifecycle::Exited,
        SessionLifecycle::Closed,
        SessionLifecycle::Failed,
    ] {
        let mut view = recovery_view(lifecycle);
        view.resume_capability = AgentResumeCapability::Supported;
        assert!(agent_can_resume(&view));
    }
    let mut missing = recovery_view(SessionLifecycle::Exited);
    missing.resume_capability = AgentResumeCapability::Supported;
    missing.terminal = None;
    assert!(agent_can_resume(&missing));
    let mut archived = recovery_view(SessionLifecycle::Exited);
    archived.session.status = AgentSessionStatus::Archived;
    archived.resume_recovery = Some(AgentResumeRecovery {
        terminal_session_id: SessionId::new(),
        status: AgentResumeRecoveryStatus::Unknown,
    });
    assert!(!agent_can_resume(&archived));
    assert!(!agent_can_reconcile(&archived));
}

/// For active terminals, only duplicate success notifications should be omitted. Failure, cancelations, and unknown results must still be reflected in the panel feedback.
///
/// @author kongweiguang
#[test]
fn terminal_projection_does_not_hide_failure_or_cancellation_feedback() {
    assert!(is_terminal_success_notice("Agent CLI 已启动。"));
    assert!(is_terminal_success_notice("已切回运行中的 Agent 会话。"));
    assert!(is_terminal_success_notice(
        "Returned to the running Agent chat."
    ));
    assert!(!is_terminal_success_notice("已请求取消，正在等待实际结果…"));
    assert!(!is_terminal_success_notice("Agent 操作失败"));
    assert!(!is_terminal_success_notice("恢复结果未知"));
}

/// If the cancel operation is successful, proceed with the next step of configuration. If the cancel operation fails, prevent users from changing settings and replaying the process.
///
/// @author kongweiguang
#[test]
fn launcher_setup_help_preserves_cancel_and_unknown_outcome_boundaries() {
    use kerminal_application::PublicErrorCode;

    assert!(super::super::actions::should_offer_launcher_setup_help(
        PublicErrorCode::Infrastructure
    ));
    assert!(!super::super::actions::should_offer_launcher_setup_help(
        PublicErrorCode::Cancelled
    ));
    assert!(!super::super::actions::should_offer_launcher_setup_help(
        PublicErrorCode::OutcomeUnknown
    ));
    assert!(!super::super::actions::should_offer_launcher_setup_help(
        PublicErrorCode::AuthenticationFailed
    ));
}

/// The sessions for the restored historical rows still retain the verification entry and will not be considered as valid sessions.
///
/// @author kongweiguang
#[test]
fn history_actions_keep_unresolved_recovery_accessible() {
    for status in [
        AgentResumeRecoveryStatus::Pending,
        AgentResumeRecoveryStatus::Unknown,
    ] {
        let mut view = recovery_view(SessionLifecycle::Exited);
        view.resume_recovery = Some(AgentResumeRecovery {
            terminal_session_id: view
                .terminal
                .as_ref()
                .expect("fixture keeps its original terminal owner")
                .session_id
                .clone(),
            status,
        });
        assert!(agent_can_reconcile(&view));
        assert!(!agent_can_resume(&view));
    }
}

/// In normal circumstances, it is required that zero codes be successfully processed. If non-zero codes are retained, or if there are any errors or contradictions in the feedback messages, such cases cannot be considered as successful outcomes.
///
/// @author kongweiguang
#[test]
fn exited_agent_projection_distinguishes_success_failure_and_unconfirmed_result() {
    let mut normal = recovery_view(SessionLifecycle::Exited);
    normal
        .terminal
        .as_mut()
        .expect("fixture terminal")
        .exit_status = Some(SessionExitStatus {
        code: Some(0),
        signal: None,
        success: true,
    });
    assert_eq!(
        terminal_exit_projection(&normal),
        Some(TerminalExitProjection::Normal)
    );
    assert_eq!(
        lifecycle_label(&normal),
        crate::locale::text("已正常退出", "Exited normally").to_string()
    );
    assert_eq!(
        terminal_header_status(Some(&normal), None)
            .expect("zero exit has a neutral header state")
            .tone,
        TerminalStatusTone::Neutral
    );

    let mut nonzero = recovery_view(SessionLifecycle::Exited);
    nonzero
        .terminal
        .as_mut()
        .expect("fixture terminal")
        .exit_status = Some(SessionExitStatus {
        code: Some(7),
        signal: None,
        success: false,
    });
    assert_eq!(
        terminal_exit_projection(&nonzero),
        Some(TerminalExitProjection::Failure)
    );
    assert!(
        terminal_exit_message(&nonzero)
            .expect("failed exit has a visible summary")
            .0
            .contains("7")
    );
    assert_eq!(
        terminal_header_status(Some(&nonzero), None)
            .expect("nonzero exit remains visible")
            .tone,
        TerminalStatusTone::Error
    );

    let mut signaled = recovery_view(SessionLifecycle::Exited);
    signaled
        .terminal
        .as_mut()
        .expect("fixture terminal")
        .exit_status = Some(SessionExitStatus {
        code: None,
        signal: Some("SIGTERM".to_owned()),
        success: false,
    });
    assert_eq!(
        terminal_exit_projection(&signaled),
        Some(TerminalExitProjection::Failure)
    );

    let missing = recovery_view(SessionLifecycle::Exited);
    assert_eq!(
        terminal_exit_projection(&missing),
        Some(TerminalExitProjection::Unknown)
    );
    assert_eq!(
        terminal_header_status(Some(&missing), None)
            .expect("missing status is not reported as success")
            .tone,
        TerminalStatusTone::Warning
    );
    let mut contradictory = recovery_view(SessionLifecycle::Exited);
    contradictory
        .terminal
        .as_mut()
        .expect("fixture terminal")
        .exit_status = Some(SessionExitStatus {
        code: Some(0),
        signal: None,
        success: false,
    });
    assert_eq!(
        terminal_exit_projection(&contradictory),
        Some(TerminalExitProjection::Failure)
    );

    let runtime_feedback = AgentTerminalFeedback {
        agent_session_id: normal.session.agent_session_id.clone(),
        message: "snapshot read failed".to_owned(),
        source: AgentTerminalFeedbackSource::RuntimeFailure,
    };
    let header = terminal_header_status(Some(&normal), Some(&runtime_feedback))
        .expect("real runtime failures are not hidden by a successful exit code");
    assert_eq!(header.message, "snapshot read failed");
    assert_eq!(header.tone, TerminalStatusTone::Error);
}

/// Continue: The top bar entry only reflects the currently enabled gate. Pending/Unknown states will not be bypassed by the exit state CTA.
///
/// @author kongweiguang
#[test]
fn visible_continue_uses_existing_resume_gate() {
    assert!(!should_render_continue(None));
    let mut running = recovery_view(SessionLifecycle::Running);
    running.resume_capability = AgentResumeCapability::Supported;
    assert!(!should_render_continue(Some(&running)));
    let mut exited = recovery_view(SessionLifecycle::Exited);
    exited.resume_capability = AgentResumeCapability::Supported;
    assert!(should_render_continue(Some(&exited)));

    let mut unresolved = recovery_view(SessionLifecycle::Exited);
    unresolved.resume_capability = AgentResumeCapability::Supported;
    unresolved.resume_recovery = Some(AgentResumeRecovery {
        terminal_session_id: unresolved
            .terminal
            .as_ref()
            .expect("fixture terminal")
            .session_id
            .clone(),
        status: AgentResumeRecoveryStatus::Unknown,
    });
    assert!(!should_render_continue(Some(&unresolved)));
}

/// The title remains the same as the session name; normal operations do not occupy additional space in the top bar. Abnormal conditions and exit states are still indicated by the status bar.
///
/// @author kongweiguang
#[test]
fn session_picker_keeps_title_without_redundant_running_status() {
    let running = recovery_view(SessionLifecycle::Running);
    assert_eq!(session_picker_label(&running, true), running.session.title);

    let inline = session_picker_label(&running, false);
    assert!(inline.starts_with(&running.session.title));
    assert!(inline.ends_with(&lifecycle_label(&running)));

    assert!(terminal_header_status_row(Some(&running), true, None, false).is_none());
}

/// Only those providers whose recovery capabilities have been verified can be used. Continuing will expose the system to risks; those providers with unknown or undisclosed recovery capabilities should not be used. It is recommended to keep all newly created entries from previous versions intact.
///
/// @author kongweiguang
#[test]
fn resume_requires_verified_provider_capability() {
    let mut view = recovery_view(SessionLifecycle::Exited);
    for capability in [
        AgentResumeCapability::Unsupported,
        AgentResumeCapability::MetadataUnavailable,
    ] {
        view.resume_capability = capability;
        assert!(!agent_can_resume(&view));
        assert!(!should_render_continue(Some(&view)));
        assert!(view.resume_recovery.is_none());
    }
    view.resume_capability = AgentResumeCapability::Supported;
    assert!(agent_can_resume(&view));
    assert!(should_render_continue(Some(&view)));
}

/// Only conflicts/unknown operations rejected by the same agent can be read and reclaimed after being exited; real errors and unknown responses are retained.
///
/// @author kongweiguang
#[test]
fn terminal_operation_feedback_clears_only_after_same_agent_exited_readback() {
    let exited = recovery_view(SessionLifecycle::Exited);
    let id = exited.session.agent_session_id.clone();
    for code in [PublicErrorCode::Conflict, PublicErrorCode::NotFound] {
        let feedback = AgentTerminalFeedback {
            agent_session_id: id.clone(),
            message: "typed terminal operation rejection".to_owned(),
            source: AgentTerminalFeedbackSource::OperationFailure(code),
        };
        assert!(
            super::super::actions::should_clear_terminal_feedback_after_reload(
                &feedback,
                Some(&id),
                std::slice::from_ref(&exited),
            )
        );
        assert!(
            !super::super::actions::should_clear_terminal_feedback_after_reload(
                &feedback,
                Some(&AgentSessionId::new()),
                std::slice::from_ref(&exited),
            )
        );
        assert!(
            !super::super::actions::should_clear_terminal_feedback_after_reload(
                &feedback,
                Some(&id),
                &[],
            )
        );
    }

    for source in [
        AgentTerminalFeedbackSource::RuntimeFailure,
        AgentTerminalFeedbackSource::OperationFailure(PublicErrorCode::OutcomeUnknown),
        AgentTerminalFeedbackSource::OperationFailure(PublicErrorCode::Infrastructure),
    ] {
        let feedback = AgentTerminalFeedback {
            agent_session_id: id.clone(),
            message: "persistent terminal failure".to_owned(),
            source,
        };
        assert!(
            !super::super::actions::should_clear_terminal_feedback_after_reload(
                &feedback,
                Some(&id),
                std::slice::from_ref(&exited),
            )
        );
    }

    let feedback = AgentTerminalFeedback {
        agent_session_id: id.clone(),
        message: "wait for exit".to_owned(),
        source: AgentTerminalFeedbackSource::OperationFailure(PublicErrorCode::Conflict),
    };
    let running = recovery_view(SessionLifecycle::Running);
    assert!(
        !super::super::actions::should_clear_terminal_feedback_after_reload(
            &feedback,
            Some(&id),
            std::slice::from_ref(&running),
        )
    );
}

/// The narrow definition of “exit refusal” does not include true runtime failures or results that have not been verified yet.
///
/// @author kongweiguang
#[test]
fn terminal_feedback_precedence_preserves_runtime_and_unknown_results() {
    let id = AgentSessionId::new();
    let feedback = |source| AgentTerminalFeedback {
        agent_session_id: id.clone(),
        message: "fixture".to_owned(),
        source,
    };
    for source in [
        AgentTerminalFeedbackSource::RuntimeFailure,
        AgentTerminalFeedbackSource::OperationFailure(PublicErrorCode::OutcomeUnknown),
        AgentTerminalFeedbackSource::OperationFailure(PublicErrorCode::Infrastructure),
    ] {
        let persistent = feedback(source);
        let narrow = feedback(AgentTerminalFeedbackSource::OperationFailure(
            PublicErrorCode::Conflict,
        ));
        assert!(!super::super::terminal_feedback_should_replace(
            &persistent,
            &narrow
        ));
    }
    let narrow = feedback(AgentTerminalFeedbackSource::OperationFailure(
        PublicErrorCode::Conflict,
    ));
    let unknown = feedback(AgentTerminalFeedbackSource::OperationFailure(
        PublicErrorCode::OutcomeUnknown,
    ));
    assert!(super::super::terminal_feedback_should_replace(
        &narrow, &unknown
    ));
}

/// The issue with the old PTY only resolved after an explicit Resume operation was successful, and the agent was assigned a new running owner.
///
/// @author kongweiguang
#[test]
fn old_terminal_feedback_clears_only_for_a_new_running_resume_owner() {
    let exited = recovery_view(SessionLifecycle::Exited);
    let agent_id = exited.session.agent_session_id.clone();
    let previous_terminal_id = exited
        .terminal
        .as_ref()
        .expect("fixture includes the old terminal")
        .session_id
        .clone();
    let reset = super::super::AgentTerminalFeedbackReset::OnNewRunningTerminal {
        previous_terminal_session_id: Some(previous_terminal_id.clone()),
    };

    let mut resumed = recovery_view(SessionLifecycle::Running);
    resumed.session.agent_session_id = agent_id.clone();
    resumed.terminal.as_mut().expect("new terminal").owner = SessionOwner::Agent {
        agent_session_id: agent_id.clone(),
    };
    assert_ne!(
        resumed.terminal.as_ref().expect("new terminal").session_id,
        previous_terminal_id
    );
    assert!(
        super::super::actions::should_clear_terminal_feedback_after_lifecycle_success(
            &reset, &agent_id, &resumed
        )
    );

    let mut same_terminal = recovery_view(SessionLifecycle::Running);
    same_terminal.session.agent_session_id = agent_id.clone();
    same_terminal
        .terminal
        .as_mut()
        .expect("same terminal fixture")
        .session_id = previous_terminal_id;
    same_terminal
        .terminal
        .as_mut()
        .expect("same terminal owner")
        .owner = SessionOwner::Agent {
        agent_session_id: agent_id.clone(),
    };
    assert!(
        !super::super::actions::should_clear_terminal_feedback_after_lifecycle_success(
            &reset,
            &agent_id,
            &same_terminal
        )
    );

    assert!(
        !super::super::actions::should_clear_terminal_feedback_after_lifecycle_success(
            &super::super::AgentTerminalFeedbackReset::Never,
            &agent_id,
            &resumed
        )
    );
    assert!(
        !super::super::actions::should_clear_terminal_feedback_after_lifecycle_success(
            &reset,
            &AgentSessionId::new(),
            &resumed
        )
    );

    let mut wrong_owner = resumed.clone();
    wrong_owner
        .terminal
        .as_mut()
        .expect("terminal fixture")
        .owner = SessionOwner::Agent {
        agent_session_id: AgentSessionId::new(),
    };
    assert!(
        !super::super::actions::should_clear_terminal_feedback_after_lifecycle_success(
            &reset,
            &agent_id,
            &wrong_owner
        )
    );

    assert!(
        !super::super::actions::should_clear_terminal_feedback_after_lifecycle_success(
            &reset, &agent_id, &exited
        )
    );
    let mut no_terminal = resumed.clone();
    no_terminal.terminal = None;
    assert!(
        !super::super::actions::should_clear_terminal_feedback_after_lifecycle_success(
            &reset,
            &agent_id,
            &no_terminal
        )
    );

    let reset_without_previous = super::super::AgentTerminalFeedbackReset::OnNewRunningTerminal {
        previous_terminal_session_id: None,
    };
    for status in [
        AgentResumeRecoveryStatus::Pending,
        AgentResumeRecoveryStatus::Unknown,
    ] {
        let mut unconfirmed = resumed.clone();
        unconfirmed.resume_recovery = Some(AgentResumeRecovery {
            terminal_session_id: unconfirmed
                .terminal
                .as_ref()
                .expect("new terminal")
                .session_id
                .clone(),
            status,
        });
        assert!(
            !super::super::actions::should_clear_terminal_feedback_after_lifecycle_success(
                &reset,
                &agent_id,
                &unconfirmed
            )
        );
    }
    let mut stale = resumed.clone();
    stale.session.status = AgentSessionStatus::Stale;
    assert!(
        !super::super::actions::should_clear_terminal_feedback_after_lifecycle_success(
            &reset, &agent_id, &stale
        )
    );
    assert!(
        super::super::actions::should_clear_terminal_feedback_after_lifecycle_success(
            &reset_without_previous,
            &agent_id,
            &resumed
        )
    );
}
