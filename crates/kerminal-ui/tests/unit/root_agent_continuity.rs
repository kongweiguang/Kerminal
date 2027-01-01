//! Regression for command construction and pane-recycling existence in the Agent continuity acceptance fixture.
//!
//! @author kongweiguang

use std::{collections::BTreeMap, ffi::OsString, path::PathBuf};

use kerminal_application::{
    PublicErrorCode,
    workspace::{
        WorkspaceLocalMachineScope, WorkspaceMachineStatus, WorkspacePaneMode,
        WorkspaceSessionPane, WorkspaceSessionSnapshot, WorkspaceSessionTab, WorkspaceTargetRef,
    },
};
use kerminal_domain::{
    identity::{PaneId, SessionId, TabId},
    sessions::{LocalSessionTarget, SessionTarget, TerminalSize},
    workspace::TerminalLayoutNode,
};

use crate::root::workspace_runtime::WorkspaceRuntime;

use super::*;

/// Builds a local shell description shaped like the real profile resolver, avoiding test dependency on host PATH.
///
/// @author kongweiguang
fn local_shell(program: &str, args: &[&str]) -> LocalSessionTarget {
    LocalSessionTarget {
        program: OsString::from(program),
        args: args.iter().map(OsString::from).collect(),
        working_directory: None,
        environment: BTreeMap::new(),
    }
}

/// Isolated default profile: pwsh 7 with the profile explicitly disabled; the outer layer only appends `-Command` in launch.rs.
///
/// @author kongweiguang
fn isolated_pwsh() -> LocalSessionTarget {
    local_shell("pwsh.exe", &["-NoLogo", "-NoProfile"])
}

/// The continuity command must be auditable inline script text: no script files, no execution-policy switches, no encoding conversion.
///
/// @author kongweiguang
#[test]
fn staged_fixture_command_is_an_inline_pwsh7_script_without_policy_bypass() {
    let stage = PathBuf::from(r"C:\artifacts\agent continuity\trigger.stage");
    let fixture = AgentAcceptanceStagedFixture::new(stage);
    let marker = "rr-agent-123456789abc";

    let command = acceptance_staged_agent_command(&isolated_pwsh(), marker, &fixture)
        .expect("isolated pwsh profile should build a staged command");

    assert!(command.contains("$PSVersionTable.PSVersion.Major"));
    assert!(command.contains(&format!("{marker}-psversion:")));
    assert!(command.contains(&format!("{marker}-ready")));
    assert!(command.contains("$StageFile = 'C:\\artifacts\\agent continuity\\trigger.stage'"));
    assert!(command.contains("Start-Sleep -Milliseconds 50"));
    assert!(!command.contains("__MARKER__"));
    assert!(!command.contains("__STAGE__"));
    assert!(!command.contains("-ExecutionPolicy"));
    assert!(!command.contains("-EncodedCommand"));
    assert!(!command.contains("-File"));
    assert!(!command.contains("powershell.exe"));
    assert!(!command.contains("Start-Sleep -Seconds 180"));
}

/// The stage path is placed by the accepter in an exclusive run directory; PowerShell single-quoted literals preserve spaces, `$`, `%` verbatim,
/// and single quotes must be doubled per existing rules to prevent double expansion of the path.
///
/// @author kongweiguang
#[test]
fn staged_fixture_command_quotes_spaces_dollar_percent_and_single_quotes() {
    let stage = PathBuf::from(r"C:\artifacts\a b\$env%PATH%\'quoted'\trigger.stage");
    let fixture = AgentAcceptanceStagedFixture::new(stage);

    let command =
        acceptance_staged_agent_command(&isolated_pwsh(), "rr-agent-123456789abc", &fixture)
            .expect("PowerShell literal quoting should accept the isolated stage path");

    assert!(
        command
            .contains("$StageFile = 'C:\\artifacts\\a b\\$env%PATH%\\''quoted''\\trigger.stage'")
    );
}

/// Control characters or non-round markers must not enter the script text; invalid input must fail as Invalid before saving the launcher.
///
/// @author kongweiguang
#[test]
fn staged_fixture_command_rejects_unsafe_paths_and_markers() {
    let shell = isolated_pwsh();
    let unsafe_path = AgentAcceptanceStagedFixture::new(PathBuf::from(
        "C:\\artifacts\\line\nbreak\\trigger.stage",
    ));
    let error = acceptance_staged_agent_command(&shell, "rr-agent-123456789abc", &unsafe_path)
        .expect_err("control characters in the stage path must be rejected");
    assert_eq!(error.public_code(), PublicErrorCode::Invalid);

    let safe_path = AgentAcceptanceStagedFixture::new(PathBuf::from(r"C:\safe\trigger.stage"));
    for marker in [
        "rr-agent-safe",
        "rr-agent-123456789ABC",
        "rr-agent-line\nbreak",
        "rr-agent-123456789abc-extra",
    ] {
        let error = acceptance_staged_agent_command(&shell, marker, &safe_path)
            .expect_err("non-canonical marker must be rejected");
        assert_eq!(error.public_code(), PublicErrorCode::Invalid);
    }
}

/// The outer shell only accepts pwsh 7; 5.1 and cmd quoting/environment semantics are unverified and acceptance must reject them.
/// The profile must explicitly write `-NoProfile` rather than relying on the production launcher to patch arguments later, otherwise the saved config
/// may still load user profiles on other launch paths.
///
/// @author kongweiguang
#[test]
fn staged_fixture_command_requires_pwsh7_outer_shell() {
    let fixture = AgentAcceptanceStagedFixture::new(PathBuf::from(r"C:\safe\trigger.stage"));

    for shell in [
        local_shell("powershell.exe", &["-NoLogo", "-NoProfile"]),
        local_shell("cmd.exe", &["/d"]),
        local_shell("pwsh.exe", &["-NoLogo"]),
        local_shell("pwsh.exe", &["-NoProfileLoadTime"]),
    ] {
        let error = acceptance_staged_agent_command(&shell, "rr-agent-123456789abc", &fixture)
            .expect_err("unsupported outer shell or missing -NoProfile must be rejected");
        assert_eq!(error.public_code(), PublicErrorCode::Unsupported);
    }

    let accepted = acceptance_staged_agent_command(
        &local_shell("pwsh.exe", &["-NoLogo", "-NoProfile"]),
        "rr-agent-123456789abc",
        &fixture,
    );
    assert!(
        accepted.is_ok(),
        "pwsh 7 profile with explicit -NoProfile should remain supported"
    );
}

/// When the profile already presets a command mode, the `-Command` appended by launch.rs breaks script semantics and should fail at acceptance-config time.
///
/// @author kongweiguang
#[test]
fn staged_fixture_command_rejects_existing_profile_command_modes() {
    let fixture = AgentAcceptanceStagedFixture::new(PathBuf::from(r"C:\safe\trigger.stage"));

    for argument in ["-Command", "-File", "-EncodedCommand", "-C", "-E"] {
        let shell = local_shell("pwsh.exe", &["-NoProfile", argument]);
        let error = acceptance_staged_agent_command(&shell, "rr-agent-123456789abc", &fixture)
            .expect_err("PowerShell command mode must be rejected");
        assert_eq!(error.public_code(), PublicErrorCode::Invalid);
    }

    for argument in ["/c", "/k"] {
        let shell = local_shell("cmd.exe", &[argument]);
        let error = acceptance_staged_agent_command(&shell, "rr-agent-123456789abc", &fixture)
            .expect_err("cmd command mode must be rejected");
        assert_eq!(error.public_code(), PublicErrorCode::Invalid);
    }
}

/// Execution policy, window/working-directory, and unknown launch-script parameters are not on the pure-interactive allowlist and must be rejected;
/// this prevents the fixture from using the acceptance default profile to bypass user security policy or run extra scripts.
///
/// @author kongweiguang
#[test]
fn staged_fixture_command_rejects_policy_bypasses_and_unknown_profile_arguments() {
    let fixture = AgentAcceptanceStagedFixture::new(PathBuf::from(r"C:\safe\trigger.stage"));

    for args in [
        vec!["-NoProfile", "-ExecutionPolicy"],
        vec!["-NoProfile", "-ExecutionPolicy", "Bypass"],
        vec!["-NoProfile", "-WindowStyle", "Hidden"],
        vec!["-NoProfile", "-WorkingDirectory", r"C:\artifacts"],
        vec!["-NoProfile", "-NoExit:false"],
    ] {
        let shell = local_shell("pwsh.exe", &args);
        let error = acceptance_staged_agent_command(&shell, "rr-agent-123456789abc", &fixture)
            .expect_err("unsafe outer profile arguments must be rejected");
        assert_eq!(error.public_code(), PublicErrorCode::Unsupported);
    }
}

/// PowerShell 7 treats U+2018–U+201B as single-quote terminators while the existing helper only escapes ASCII single quotes;
/// acceptance commands must reject these paths before saving the launcher, avoiding the path tail being interpreted as script code.
///
/// @author kongweiguang
#[test]
fn staged_fixture_command_rejects_powershell_smart_single_quotes() {
    let shell = isolated_pwsh();
    for quote in ['\u{2018}', '\u{2019}', '\u{201A}', '\u{201B}'] {
        let fixture = AgentAcceptanceStagedFixture::new(PathBuf::from(format!(
            "C:\\artifacts\\a{quote}b\\trigger.stage"
        )));
        let error = acceptance_staged_agent_command(&shell, "rr-agent-123456789abc", &fixture)
            .expect_err("PowerShell smart single quote must be rejected");
        assert_eq!(error.public_code(), PublicErrorCode::Invalid);
    }
}

/// The existing lifecycle fixture keeps the single-line marker plus sleep command; continuity changes must not alter the original exit loop.
///
/// @author kongweiguang
#[test]
fn exiting_fixture_command_keeps_the_single_stage_marker() {
    let marker = "rr-agent-abcdef123456";
    let powershell = acceptance_agent_command(&local_shell("pwsh.exe", &[]), marker)
        .expect("PowerShell lifecycle fixture");
    assert!(powershell.contains(marker));
    assert!(powershell.contains("Start-Sleep"));
    assert!(!powershell.contains("powershell.exe"));

    let cmd = acceptance_agent_command(&local_shell("cmd.exe", &[]), marker)
        .expect("cmd lifecycle fixture");
    assert!(cmd.contains(marker));
    assert!(cmd.contains("timeout /t 8"));
}

/// Builds a single-Tab single-pane workspace shaped like the real v3 snapshot so the existence criterion reads the committed layout directly.
///
/// @author kongweiguang
fn workspace_snapshot(tab_id: TabId, pane_id: PaneId) -> WorkspaceSessionSnapshot {
    WorkspaceSessionSnapshot {
        pinned_containers: Vec::new(),
        active_tab_id: Some(tab_id.clone()),
        focused_pane_id: Some(pane_id.clone()),
        selected_machine_id: None,
        terminal_tabs: vec![WorkspaceSessionTab::Terminal {
            id: tab_id,
            tab_group_id: None,
            title: "Local".to_owned(),
            machine_id: "local".to_owned(),
            layout: TerminalLayoutNode::pane(pane_id.clone()),
        }],
        terminal_panes: vec![WorkspaceSessionPane {
            id: pane_id,
            title: "shell".to_owned(),
            machine_id: "local".to_owned(),
            mode: WorkspacePaneMode::Local,
            target: Some(WorkspaceTargetRef::Local { profile_id: None }),
            remote_host_id: None,
            container_id: None,
            profile_id: None,
            shell: None,
            args: None,
            cwd: None,
            current_cwd: None,
            env: None,
            remote_command: None,
            tmux_binding: None,
            prompt: String::new(),
            status: WorkspaceMachineStatus::Online,
            latency_ms: None,
            local_machine_scope: Some(WorkspaceLocalMachineScope::Workspace),
            output_history: None,
        }],
        tab_groups: BTreeMap::new(),
    }
}

/// Builds a local runtime genuinely bound to the pane; used only to verify the existence criterion, creating no session or window.
///
/// @author kongweiguang
fn runtime_with_ready_pane(
    tab_id: &TabId,
    pane_id: &PaneId,
    session_id: &SessionId,
) -> WorkspaceRuntime {
    let mut runtime =
        WorkspaceRuntime::from_snapshot(&workspace_snapshot(tab_id.clone(), pane_id.clone()))
            .expect("valid workspace snapshot");
    runtime
        .install_session(
            pane_id,
            session_id.clone(),
            SessionTarget::Local(LocalSessionTarget {
                program: OsString::from("pwsh.exe"),
                args: Vec::new(),
                working_directory: None,
                environment: BTreeMap::new(),
            }),
            TerminalSize::default(),
        )
        .expect("bind session to pane");
    runtime
}

/// The production close path commits the layout candidate first and completes the close receipt later: when the layout no longer references A2, the runtime pane and
/// session mapping may still hold it. The criterion must distinguish this "layout removal" from "resource recycling", otherwise it treats a Closing pane
/// as removed before close completes.
///
/// @author kongweiguang
#[test]
fn layout_removal_without_runtime_release_is_not_a_removed_pane() {
    let tab_id = TabId::new();
    let pane_id = PaneId::new();
    let session_id = SessionId::new();
    let runtime = runtime_with_ready_pane(&tab_id, &pane_id, &session_id);
    let layout_removed = workspace_snapshot(tab_id.clone(), PaneId::new());

    let presence = continuity_pane_presence(
        Some(&layout_removed),
        &runtime,
        &tab_id,
        &pane_id,
        &session_id,
    );
    assert!(presence.pane_present);
    assert!(presence.session_bound);
    assert!(!presence.layout_present);
    assert!(!presence.fully_removed());
}

/// When the runtime pane is removed but the session mapping or layout still references it, that is not recycling either; the criterion must check all three sides,
/// not just whether `pane()` is empty.
///
/// @author kongweiguang
#[test]
fn any_remaining_runtime_or_layout_reference_blocks_removal() {
    let tab_id = TabId::new();
    let pane_id = PaneId::new();
    let session_id = SessionId::new();
    let runtime = runtime_with_ready_pane(&tab_id, &pane_id, &session_id);
    let committed = workspace_snapshot(tab_id.clone(), pane_id.clone());

    let presence =
        continuity_pane_presence(Some(&committed), &runtime, &tab_id, &pane_id, &session_id);
    assert!(!presence.fully_removed());
    assert!(presence.layout_present);

    let empty_runtime = WorkspaceRuntime::default();
    let stale_layout = continuity_pane_presence(
        Some(&committed),
        &empty_runtime,
        &tab_id,
        &pane_id,
        &session_id,
    );
    assert!(!stale_layout.pane_present);
    assert!(!stale_layout.session_bound);
    assert!(stale_layout.layout_present);
    assert!(!stale_layout.fully_removed());
}

/// Only release on all three sides counts as real removal; when the controller snapshot is missing the runtime still reports independently, avoiding treating a missing snapshot
/// as a cleared layout.
///
/// @author kongweiguang
#[test]
fn fully_removed_requires_runtime_mapping_and_layout_to_release() {
    let tab_id = TabId::new();
    let pane_id = PaneId::new();
    let session_id = SessionId::new();
    let empty_runtime = WorkspaceRuntime::default();
    let released_layout = workspace_snapshot(tab_id.clone(), PaneId::new());

    let presence = continuity_pane_presence(
        Some(&released_layout),
        &empty_runtime,
        &tab_id,
        &pane_id,
        &session_id,
    );
    assert!(presence.fully_removed());

    let runtime = runtime_with_ready_pane(&tab_id, &pane_id, &session_id);
    let without_snapshot = continuity_pane_presence(None, &runtime, &tab_id, &pane_id, &session_id);
    assert!(without_snapshot.pane_present);
    assert!(!without_snapshot.layout_present);
    assert!(!without_snapshot.fully_removed());
}

/// The criterion reads only by exact Tab/Pane/Session: another pane in the same Tab or a same-named layout in another Tab must not count
/// as target residue, preventing acceptance failures from unrelated resources.
///
/// @author kongweiguang
#[test]
fn presence_only_reports_the_exact_tab_pane_and_session() {
    let tab_id = TabId::new();
    let pane_id = PaneId::new();
    let session_id = SessionId::new();
    let other_tab = TabId::new();
    let other_pane = PaneId::new();
    let other_session = SessionId::new();
    let runtime = runtime_with_ready_pane(&other_tab, &other_pane, &other_session);
    let layout = workspace_snapshot(other_tab, other_pane);

    let presence =
        continuity_pane_presence(Some(&layout), &runtime, &tab_id, &pane_id, &session_id);
    assert_eq!(
        presence,
        ContinuityPanePresence {
            pane_present: false,
            session_bound: false,
            layout_present: false,
        }
    );
    assert!(presence.fully_removed());
}

/// `Closing` and `CloseFailed` are not evidence of recycling: a close request or failure receipt cannot equal released resources.
///
/// @author kongweiguang
#[test]
fn closing_and_close_failed_panes_are_still_present() {
    let tab_id = TabId::new();
    let pane_id = PaneId::new();
    let session_id = SessionId::new();
    let mut runtime = runtime_with_ready_pane(&tab_id, &pane_id, &session_id);
    runtime.begin_close(&pane_id).expect("begin close");
    let layout = workspace_snapshot(tab_id.clone(), PaneId::new());

    let closing = continuity_pane_presence(Some(&layout), &runtime, &tab_id, &pane_id, &session_id);
    assert!(closing.pane_present);
    assert!(closing.session_bound);
    assert!(!closing.fully_removed());

    runtime
        .mark_close_failed(&pane_id, &session_id)
        .expect("mark close failed");
    let failed = continuity_pane_presence(Some(&layout), &runtime, &tab_id, &pane_id, &session_id);
    assert!(failed.pane_present);
    assert!(failed.session_bound);
    assert!(!failed.fully_removed());

    //Only the production remove_closed_session after close ACK releases the runtime and session mapping.
    //The CloseFailed state does not allow direct removal; it must first return to a closable state via the production keep/retry path.
    assert!(
        !runtime
            .remove_closed_session(&pane_id, &session_id)
            .expect("close failed pane still maps the session")
    );
    assert!(runtime.keep_close_failed_pane(&pane_id));
    runtime.begin_close(&pane_id).expect("retry close");
    assert!(
        runtime
            .remove_closed_session(&pane_id, &session_id)
            .expect("remove closed session")
    );
    let removed = continuity_pane_presence(Some(&layout), &runtime, &tab_id, &pane_id, &session_id);
    assert!(removed.fully_removed());
    assert!(runtime.pane(&pane_id).is_none());
}
