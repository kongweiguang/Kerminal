//! The historical range of logs and the late response during regression testing.
//!
//! @author kongweiguang

// The real view wiring regression reuse isolation command service is used to avoid testing user
// configurations or historical databases. The shared fixture is declared only once at the root of
// the crate; it is introduced using `use` to prevent repeated loading of the same file.
use crate::root_commands_service;

use std::{
    cell::RefCell,
    collections::{BTreeMap, HashMap},
    ffi::OsString,
    path::PathBuf,
    rc::Rc,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

use async_trait::async_trait;
use gpui_kit::{AppContext as _, ElementId, Entity, TestAppContext, VisualTestContext};
use kerminal_application::{
    AppError, AppResult, ApplicationTaskExecutor,
    commands::{
        CommandHistoryAvailability, CommandHistoryClearRequest, CommandHistoryDraft,
        CommandHistoryRepository, CommandsService,
    },
    sessions::{
        CreateSessionRequest, PlainTextSnapshot, PlainTextSnapshotRequest, RenderSnapshot,
        RenderSnapshotRequest, ScrollRequest, SessionFilter, SessionRuntimeMetadata,
        SessionService, SessionSubscription, ShellCommandOutcome, ShellCommandRequest,
        TerminalCommandContext, TerminalInputEvent, TerminalPalette, TerminalSearchRequest,
        TerminalSearchResult, TerminalSelection, UiCommandLineRequest, UiSessionBinding,
    },
};
use kerminal_domain::{
    commands::{
        CommandHistoryEntry, CommandHistoryListRequest, CommandHistorySource, CommandHistoryTarget,
    },
    identity::{AgentSessionId, HostId, PaneId, SessionId, TabId},
    sessions::{
        ContainerRuntime, ContainerSessionTarget, LocalSessionTarget, SerialSessionTarget,
        SessionInfo, SessionLifecycle, SessionOwner, SessionTarget, SshSessionTarget,
        TelnetSessionTarget, TerminalSize,
    },
};
use tokio::{
    runtime::{Builder, Runtime},
    sync::Semaphore,
};
use tokio_util::sync::CancellationToken;

use super::super::history_query::{
    HistoryScope, PAGE_SIZE, history_timestamp, history_workspace_metadata, page_window,
    source_label, target_label,
};
use super::{
    HistoryFillFeedback, HistoryFillStatus, HistoryReadKey, LogsPanelTab, LogsRecordingEvent,
    LogsTarget, LogsTerminalFillCompleted, LogsView, format_history_metadata, history_count_label,
    history_fill_command_is_valid, history_fill_completion_matches, operation_matches_target,
    recordings::recording_open_tooltip, response_matches_request,
};

impl LogsView {
    /// For regression testing in LogsView, it is necessary to ensure that the system allows dynamic
    /// effects to occur. This avoids relying on current desktop settings during testing. The
    /// injection method is placed in an external test module, and the src file only retains the
    /// persistent fields and the `cfg!(test)` read branch.
    ///
    /// @author kongweiguang
    pub(crate) fn set_motion_allowed_for_test(&mut self, allowed: bool) {
        self.motion_override = Some(allowed);
    }
}

/// Construct a session with consistent UI behavior, ensuring that the test uses the same stable identity fields as the Root.
///
/// @author kongweiguang
fn ui_session(target: SessionTarget) -> (UiSessionBinding, SessionInfo, PaneId) {
    ui_session_identity(target, "session-logs-test", "pane-logs-test")
}

/// It allows for the creation of different sessions/panes under the same tab, covering the real right rail targets without changing the shared default samples.
///
/// @author kongweiguang
fn ui_session_identity(
    target: SessionTarget,
    session: &str,
    pane: &str,
) -> (UiSessionBinding, SessionInfo, PaneId) {
    let session_id = SessionId::parse(session).expect("valid session identity");
    let pane_id = PaneId::parse(pane).expect("valid pane identity");
    let tab_id = TabId::parse("tab-logs-test").expect("valid tab identity");
    let owner = SessionOwner::Ui {
        tab_id,
        pane_id: pane_id.clone(),
    };
    let binding = UiSessionBinding {
        session_id: session_id.clone(),
        owner: owner.clone(),
        session_generation: 7,
    };
    let info = SessionInfo {
        session_id,
        target,
        owner,
        size: TerminalSize::default(),
        lifecycle: SessionLifecycle::Running,
        exit_status: None,
    };
    (binding, info, pane_id)
}

/// Construct the minimal possible history record. The UI only controls the command context during testing, without relying on repositories, databases, or terminal processes.
///
/// @author kongweiguang
fn history_entry() -> CommandHistoryEntry {
    CommandHistoryEntry {
        id: "history-entry-logs-test".to_owned(),
        command: "pwd".to_owned(),
        source: CommandHistorySource::User,
        target: CommandHistoryTarget::Local,
        session_id: None,
        pane_id: None,
        tab_id: None,
        profile_id: None,
        remote_host_id: None,
        cwd: None,
        shell: None,
        created_at: "2026-10-19T12:00:00Z".to_owned(),
    }
}

/// Old logs are filtered based on source, destination, and trusted hosts. Sessions with short lifespans are not recorded in the historical data.
///
/// @author kongweiguang
#[test]
fn telnet_scope_keeps_pane_target_and_host_without_session_filter() {
    let host_id = HostId::parse("host-logs-test").expect("valid host identity");
    let (binding, info, pane_id) = ui_session(SessionTarget::Telnet(TelnetSessionTarget {
        host: "terminal.example.test".to_owned(),
        port: 23,
    }));
    let target = LogsTarget::from_ui_session(binding, &info, Some(host_id.clone()))
        .expect("matching UI binding creates a Logs target");

    let request = target.scope().list_request(
        "  deploy ".to_owned(),
        Some(CommandHistorySource::User),
        100,
    );
    let clear = target.scope().clear_request();

    assert_eq!(request.target, Some(CommandHistoryTarget::Telnet));
    assert_eq!(request.pane_id, Some(pane_id.clone()));
    assert_eq!(request.remote_host_id, Some(host_id.clone()));
    assert_eq!(request.session_id, None);
    assert_eq!(request.query.as_deref(), Some("  deploy "));
    assert_eq!(request.source, Some(CommandHistorySource::User));
    assert_eq!(request.limit, Some(100));
    assert_eq!(clear.target, Some(CommandHistoryTarget::Telnet));
    assert_eq!(clear.pane_id, Some(pane_id));
    assert_eq!(clear.remote_host_id, Some(host_id));
    assert_eq!(clear.session_id, None);
}

/// SSH can obtain the HostId from a resolved, strongly typed session target, without having to read or parse the endpoint text.
///
/// @author kongweiguang
#[test]
fn ssh_scope_uses_typed_host_id_fallback() {
    let host_id = HostId::parse("ssh-host-logs-test").expect("valid host identity");
    let (binding, info, pane_id) = ui_session(SessionTarget::Ssh(SshSessionTarget {
        host_id: host_id.clone(),
        working_directory: None,
        command: None,
    }));
    let target = LogsTarget::from_ui_session(binding, &info, None)
        .expect("matching UI binding creates a Logs target");

    assert_eq!(target.scope().target, Some(CommandHistoryTarget::Ssh));
    assert_eq!(target.scope().pane_id, Some(pane_id));
    assert_eq!(target.scope().remote_host_id, Some(host_id));
    assert_eq!(target.scope().session_id, None);
}

/// The historical copies stored in the segment manager are tracked through this panel. They cannot be overlooked due to filtering based on host/protocol, thereby preventing the omission of older commands.
///
/// @author kongweiguang
#[test]
fn snippet_history_scope_keeps_only_pane_and_limit() {
    let host_id = HostId::parse("ssh-host-snippet-history").expect("valid host identity");
    let (binding, info, pane_id) = ui_session(SessionTarget::Ssh(SshSessionTarget {
        host_id,
        working_directory: None,
        command: None,
    }));
    let target = LogsTarget::from_ui_session(binding, &info, None)
        .expect("matching binding creates a history target");
    let request = target.snippet_history_request(20);
    assert_eq!(request.pane_id, Some(pane_id));
    assert_eq!(request.limit, Some(20));
    assert_eq!(request.target, None);
    assert_eq!(request.remote_host_id, None);
    assert_eq!(request.session_id, None);
    assert_eq!(request.query, None);
    assert_eq!(request.source, None);
}

/// The “typedPaneTarget” component is used to generate an SSH HostId that can resolve conflicts. It also requires that the Telnet/Serial host be mapped to the same pane as the other components.
///
/// @author kongweiguang
#[test]
fn ui_target_constructor_validates_ssh_host_and_never_guesses_telnet_serial_host() {
    let ssh_host = HostId::parse("ssh-host-from-target").expect("valid host identity");
    let other_host = HostId::parse("different-selected-host").expect("valid host identity");
    let (ssh_binding, ssh_info, _) = ui_session(SessionTarget::Ssh(SshSessionTarget {
        host_id: ssh_host.clone(),
        working_directory: None,
        command: None,
    }));
    assert!(
        LogsTarget::from_ui_target(
            ssh_binding.clone(),
            &ssh_info.target,
            Some(other_host.clone()),
        )
        .is_none()
    );
    let ssh = LogsTarget::from_ui_target(ssh_binding, &ssh_info.target, Some(ssh_host.clone()))
        .expect("matching trusted SSH host is accepted");
    assert_eq!(ssh.scope().remote_host_id, Some(ssh_host));

    let (telnet_binding, telnet_info, pane_id) =
        ui_session(SessionTarget::Telnet(TelnetSessionTarget {
            host: "telnet.example.test".to_owned(),
            port: 23,
        }));
    let telnet = LogsTarget::from_ui_target(telnet_binding.clone(), &telnet_info.target, None)
        .expect("pane and protocol are sufficient when no saved host mapping exists");
    assert_eq!(telnet.scope().target, Some(CommandHistoryTarget::Telnet));
    assert_eq!(telnet.scope().pane_id, Some(pane_id.clone()));
    assert_eq!(telnet.scope().remote_host_id, None);
    assert_eq!(telnet.scope().session_id, None);

    let trusted_telnet_host = HostId::parse("telnet-saved-host").expect("valid host identity");
    let telnet = LogsTarget::from_ui_target(
        telnet_binding,
        &telnet_info.target,
        Some(trusted_telnet_host.clone()),
    )
    .expect("explicit same-pane saved host is accepted");
    assert_eq!(telnet.scope().remote_host_id, Some(trusted_telnet_host));

    let (local_binding, local_info, _) = ui_session(SessionTarget::Local(LocalSessionTarget {
        program: OsString::from("sh"),
        args: Vec::new(),
        working_directory: None,
        environment: BTreeMap::new(),
    }));
    let local = LogsTarget::from_ui_target(local_binding, &local_info.target, Some(other_host))
        .expect("local pane is accepted without carrying unrelated host state");
    assert_eq!(local.scope().target, Some(CommandHistoryTarget::Local));
    assert_eq!(local.scope().remote_host_id, None);

    let (serial_binding, serial_info, serial_pane) = ui_session(SessionTarget::Serial(
        SerialSessionTarget::new(PathBuf::from("COM3")),
    ));
    let serial = LogsTarget::from_ui_target(serial_binding.clone(), &serial_info.target, None)
        .expect("serial can be scoped without inventing a host");
    assert_eq!(serial.scope().target, Some(CommandHistoryTarget::Serial));
    assert_eq!(serial.scope().pane_id, Some(serial_pane));
    assert_eq!(serial.scope().remote_host_id, None);
    assert_eq!(serial.scope().session_id, None);
    let trusted_serial_host = HostId::parse("serial-saved-host").expect("valid host identity");
    let serial = LogsTarget::from_ui_target(
        serial_binding,
        &serial_info.target,
        Some(trusted_serial_host.clone()),
    )
    .expect("explicit saved host is accepted for the same serial pane target");
    assert_eq!(serial.scope().remote_host_id, Some(trusted_serial_host));

    let agent_binding = UiSessionBinding {
        session_id: SessionId::parse("agent-session-target").expect("valid session identity"),
        owner: SessionOwner::Agent {
            agent_session_id: AgentSessionId::new(),
        },
        session_generation: 1,
    };
    assert!(LogsTarget::from_ui_target(agent_binding, &ssh_info.target, None,).is_none());
}

/// When there is no host mapping available for the serial port, the device identity is not determined. Additionally, local and container-related histories do not inherit any filtering rules from remote hosts.
///
/// @author kongweiguang
#[test]
fn missing_or_inapplicable_host_mapping_does_not_guess_scope() {
    let (serial_binding, serial_info, serial_pane) = ui_session(SessionTarget::Serial(
        SerialSessionTarget::new(PathBuf::from("COM3")),
    ));
    let serial = LogsTarget::from_ui_session(serial_binding, &serial_info, None)
        .expect("matching serial binding creates a Logs target");
    assert_eq!(serial.scope().target, Some(CommandHistoryTarget::Serial));
    assert_eq!(serial.scope().pane_id, Some(serial_pane));
    assert_eq!(serial.scope().remote_host_id, None);

    let host_id = HostId::parse("unrelated-host").expect("valid host identity");
    let (local_binding, local_info, _) = ui_session(SessionTarget::Local(LocalSessionTarget {
        program: OsString::from("sh"),
        args: Vec::new(),
        working_directory: None,
        environment: BTreeMap::new(),
    }));
    let local = LogsTarget::from_ui_session(local_binding, &local_info, Some(host_id.clone()))
        .expect("matching local binding creates a Logs target");
    assert_eq!(local.scope().target, Some(CommandHistoryTarget::Local));
    assert_eq!(local.scope().remote_host_id, None);

    let (container_binding, container_info, _) =
        ui_session(SessionTarget::Container(ContainerSessionTarget {
            host_id: Some(host_id.clone()),
            runtime: ContainerRuntime::Docker,
            container_id: "container-id".to_owned(),
            command: Vec::new(),
        }));
    let container = LogsTarget::from_ui_session(container_binding, &container_info, Some(host_id))
        .expect("matching container binding creates a Logs target");
    assert_eq!(
        container.scope().target,
        Some(CommandHistoryTarget::Container)
    );
    assert_eq!(container.scope().remote_host_id, None);
}

/// Background Agents, MCP, and Service sessions are not displayed in the user’s Logs pane. Additionally, the binding must exactly match the snapshot.
///
/// @author kongweiguang
#[test]
fn logs_target_rejects_mismatched_or_non_ui_binding() {
    let (binding, info, _) = ui_session(SessionTarget::Local(LocalSessionTarget {
        program: OsString::from("sh"),
        args: Vec::new(),
        working_directory: None,
        environment: BTreeMap::new(),
    }));
    let mut mismatched = binding.clone();
    mismatched.session_generation += 1;
    assert!(LogsTarget::from_ui_session(mismatched, &info, None).is_some());

    let agent_session_id = AgentSessionId::new();
    let owner = SessionOwner::Agent { agent_session_id };
    let agent_binding = UiSessionBinding {
        session_id: info.session_id.clone(),
        owner: owner.clone(),
        session_generation: 7,
    };
    let mut agent_info = info.clone();
    agent_info.owner = owner;
    assert!(LogsTarget::from_ui_session(agent_binding, &agent_info, None).is_none());

    let wrong_session = UiSessionBinding {
        session_id: SessionId::parse("another-session").expect("valid session identity"),
        owner: binding.owner,
        session_generation: binding.session_generation,
    };
    assert!(LogsTarget::from_ui_session(wrong_session, &info, None).is_none());
}

/// The history of command workpaces is still filtered based on explicit sessions; the scope of the Logs pane remains empty for sessions.
///
/// @author kongweiguang
#[test]
fn history_scopes_preserve_distinct_workspace_and_logs_contracts() {
    let session_id = SessionId::parse("workspace-session").expect("valid session identity");
    let workspace = HistoryScope::session(Some(session_id.clone()));
    let request = workspace.list_request(String::new(), None, 100);
    let clear = workspace.clear_request();
    assert_eq!(request.session_id, Some(session_id.clone()));
    assert_eq!(request.target, None);
    assert_eq!(clear.session_id, Some(session_id));
    assert_eq!(clear.target, None);

    let pane = PaneId::parse("logs-pane").expect("valid pane identity");
    let logs = HistoryScope::pane(CommandHistoryTarget::Local, pane, None);
    assert_eq!(logs.list_request(String::new(), None, 100).session_id, None);
    assert_eq!(logs.clear_request().session_id, None);
}

/// The initial eight items can still be paginated before the first layout; empty lists and pages beyond the limit will always be fixed in place.
///
/// @author kongweiguang
#[test]
fn page_window_clamps_empty_partial_and_out_of_range_pages() {
    assert_eq!(page_window(0, 0, PAGE_SIZE), (1, 0, 0));
    assert_eq!(page_window(9, 9, PAGE_SIZE), (2, 8, 9));
    assert_eq!(page_window(usize::MAX, 100, PAGE_SIZE), (13, 96, 100));
}

/// When the list is empty or consists of only one page, the pagination buttons will not be displayed. Pagination functionality becomes necessary only when the number of pages exceeds the maximum allowed limit.
///
/// @author kongweiguang
#[test]
fn pagination_is_hidden_until_more_than_one_page_exists() {
    assert!(!super::pagination_visible(0, PAGE_SIZE));
    assert!(!super::pagination_visible(PAGE_SIZE, PAGE_SIZE));
    assert!(super::pagination_visible(PAGE_SIZE + 1, PAGE_SIZE));
}

/// The pagination capacity always remains consistent with the actual density of elements displayed, and the critical height must be sufficient to accommodate the entire last row of elements.
///
/// @author kongweiguang
#[test]
fn logs_capacity_uses_card_height_and_reserves_pagination_only_when_needed() {
    use crate::theme::UiMetrics;
    use gpui_kit::px;
    use kerminal_application::preferences::InterfaceDensity;

    for (density, rem) in [
        (InterfaceDensity::Compact, 16.),
        (InterfaceDensity::Compact, 24.),
        (InterfaceDensity::Comfortable, 16.),
        (InterfaceDensity::Spacious, 20.),
    ] {
        let geometry = super::HistoryGeometry::from_metrics(UiMetrics::resolve(density, px(rem)));
        let row = geometry.row_height.as_f32();
        let header = geometry.header_height.as_f32();
        let pagination = geometry.pagination_height.as_f32();
        let eight_rows = 2. + header + row * 8.;
        assert_eq!(super::history_page_size(eight_rows, 8, geometry), 8);
        let paged_eight_rows = eight_rows + pagination;
        assert_eq!(super::history_page_size(paged_eight_rows, 24, geometry), 8);
        assert_eq!(
            super::history_page_size(paged_eight_rows - 0.5, 24, geometry),
            7
        );
        assert_eq!(
            super::history_page_size(paged_eight_rows + row * 8., 24, geometry),
            16
        );
        assert_eq!(super::history_page_size(0., 24, geometry), 1);
        assert_eq!(super::history_page_size(100_000., 100, geometry), 100);
    }
}

/// Dynamic pagination ensures that even when the window is resized, deleted, or results are empty, the actual last page remains intact. This prevents any loss of records or duplicate entries.
///
/// @author kongweiguang
#[test]
fn logs_dynamic_pages_clamp_and_partition_all_entries() {
    for size in [1, 7, 8, 16, 24, 100] {
        let mut covered = Vec::new();
        for page in 1..=24_usize.div_ceil(size) {
            let (_, start, end) = super::logs_page_window(page, 24, size);
            covered.extend(start..end);
        }
        assert_eq!(covered, (0..24).collect::<Vec<_>>());
    }
    assert_eq!(super::logs_page_window(3, 24, 16), (2, 16, 24));
    assert_eq!(super::logs_page_window(2, 16, 16), (1, 0, 16));
    assert_eq!(super::logs_page_window(0, 0, 16), (1, 0, 0));
}

/// The range within each page is indicated based on the starting position defined by the UI. Both empty lists and areas that exceed the boundaries are represented as zero counts, making it easy to read.
///
/// @author kongweiguang
#[test]
fn history_range_label_matches_recent_commands_header() {
    assert_eq!(super::history_range_label(0, 0, 0), "0 / 0");
    assert_eq!(super::history_range_label(0, 1, 1), "1-1 / 1");
    assert_eq!(super::history_range_label(8, 11, 11), "9-11 / 11");
    assert_eq!(super::history_range_label(8, 20, 11), "9-11 / 11");
}

/// Dates that are damaged or in incorrect format cannot be converted to the year 1970. Legal Unix timestamps are calculated based on the current system time zone.
///
/// @author kongweiguang
#[test]
fn history_timestamp_preserves_unknown_values_and_uses_local_time() {
    for value in ["", "0", "-1", "invalid", "2026-10-28T01:00:00Z"] {
        assert_eq!(super::history_timestamp(value), value);
    }
    let seconds = 1_800_000_000;
    let expected = chrono::DateTime::from_timestamp(seconds, 0)
        .expect("valid fixture timestamp")
        .with_timezone(&chrono::Local)
        .format("%m/%d %H:%M")
        .to_string();
    assert_eq!(super::history_timestamp(&seconds.to_string()), expected);
}

/// The source filtering menu remains set to “All + One Item per Source”. This ensures that no historical types are missed when using the “Combine” button.
///
/// @author kongweiguang
#[test]
fn source_filter_options_cover_every_history_source_once() {
    let sources = super::source_options().map(|(source, _)| source);

    assert_eq!(
        sources,
        [
            None,
            Some(CommandHistorySource::User),
            Some(CommandHistorySource::Broadcast),
            Some(CommandHistorySource::Snippet),
            Some(CommandHistorySource::Workflow),
            Some(CommandHistorySource::Tool),
        ]
    );
}

/// When not available, the system will explicitly display the actual host/session or terminal target context.
///
/// @author kongweiguang
#[test]
fn history_entry_context_prefers_cwd_then_labeled_fallbacks() {
    let host_id = HostId::parse("host-logs-context-test").expect("valid host identity");
    let session_id = SessionId::parse("session-logs-context-test").expect("valid session id");
    let host_display_names = HashMap::new();
    let mut entry = history_entry();
    entry.cwd = Some("C:\\projects\\kerminal".to_owned());
    entry.remote_host_id = Some(host_id.clone());
    entry.session_id = Some(session_id.clone());

    assert_eq!(
        super::history_entry_context(&entry, None, &host_display_names),
        "C:\\projects\\kerminal"
    );

    entry.cwd = Some("  ".to_owned());
    let host_context = super::history_entry_context(&entry, None, &host_display_names);
    assert!(host_context.contains("host-logs-context-test"));

    entry.cwd = None;
    entry.remote_host_id = None;
    let session_context = super::history_entry_context(&entry, None, &host_display_names);
    assert!(session_context.contains("session-logs-context-test"));

    entry.session_id = None;
    let (binding, session, _) = ui_session(SessionTarget::Local(LocalSessionTarget {
        program: OsString::from("sh"),
        args: Vec::new(),
        working_directory: None,
        environment: BTreeMap::new(),
    }));
    let target = LogsTarget::from_ui_session(binding, &session, None)
        .expect("matching UI binding creates a Logs target");
    assert_eq!(
        super::history_entry_context(&entry, Some(&target), &host_display_names),
        target.label().to_string()
    );
}

/// It can be seen that the system prefers to use the already loaded host names for display purposes. However, accessible text still carries a stable ID, which facilitates accurate identification of targets.
///
/// @author kongweiguang
#[test]
fn history_context_uses_host_display_name_and_preserves_host_id_in_details() {
    let host_id = HostId::parse("ui-live-ssh-r24").expect("valid host identity");
    let mut entry = history_entry();
    entry.remote_host_id = Some(host_id.clone());
    let host_display_names = HashMap::from([(host_id.clone(), "Release host".into())]);

    let context = super::history_entry_context(&entry, None, &host_display_names);
    let detail = super::history_entry_context_detail(&entry, None, &host_display_names);

    assert!(context.contains("Release host"));
    assert!(!context.contains(host_id.as_str()));
    assert!(detail.contains("Release host"));
    assert!(detail.contains(host_id.as_str()));
}

/// During the hiding period, the same request results are still accepted. However, if there are any changes in filtering, generation, or targets, old receipts will be prevented from being recorded in the current Logs Entity.
///
/// @author kongweiguang
#[test]
fn late_responses_follow_request_identity_after_deactivation() {
    let (binding, info, _) = ui_session(SessionTarget::Local(LocalSessionTarget {
        program: OsString::from("sh"),
        args: Vec::new(),
        working_directory: None,
        environment: BTreeMap::new(),
    }));
    let target = LogsTarget::from_ui_session(binding.clone(), &info, None)
        .expect("matching UI binding creates a Logs target");
    let request = HistoryReadKey {
        target: target.clone(),
        query: "git status".to_owned(),
        source: Some(CommandHistorySource::User),
    };

    // Deactivation preserves the current request identity, so its bounded read may still settle.
    assert!(response_matches_request(5, 5, Some(&request), &request));
    assert!(!response_matches_request(6, 5, Some(&request), &request));
    assert!(!response_matches_request(5, 5, None, &request));

    let changed_query = HistoryReadKey {
        query: "git log".to_owned(),
        ..request.clone()
    };
    assert!(!response_matches_request(
        5,
        5,
        Some(&changed_query),
        &request
    ));
    let changed_source = HistoryReadKey {
        source: None,
        ..request.clone()
    };
    assert!(!response_matches_request(
        5,
        5,
        Some(&changed_source),
        &request
    ));

    let mut new_binding = binding;
    new_binding.session_generation += 1;
    let new_target = LogsTarget::from_ui_session(new_binding, &info, None)
        .expect("session generation does not invalidate the matching snapshot itself");
    let new_request = HistoryReadKey {
        target: new_target.clone(),
        ..request.clone()
    };
    assert!(!response_matches_request(
        5,
        5,
        Some(&new_request),
        &request
    ));
    assert!(operation_matches_target(true, Some(&target), &target));
    assert!(!operation_matches_target(false, Some(&target), &target));
    assert!(!operation_matches_target(true, Some(&new_target), &target));
}

/// Inbound messages must comply with the same constraints as those in the application layer. It is not allowed for the implicit handling of line breaks to trigger any terminal commands.
///
/// @author kongweiguang
#[test]
fn history_fill_allows_single_line_and_rejects_internal_newlines() {
    assert!(history_fill_command_is_valid(" git status "));
    assert!(history_fill_command_is_valid("\n\tgit\tstatus\r\n"));
    assert!(!history_fill_command_is_valid(" \r\n\t "));
    assert!(!history_fill_command_is_valid("echo first\necho second"));
    assert!(!history_fill_command_is_valid("echo first\recho second"));
}

/// After the history is filled in, only the original pane, the original generation, and those with confirmed receipts can trigger the focus return.
///
/// @author kongweiguang
#[test]
fn history_fill_focus_ticket_rejects_stale_or_unconfirmed_target() {
    let (binding, info, _) = ui_session(SessionTarget::Local(LocalSessionTarget {
        program: OsString::from("sh"),
        args: Vec::new(),
        working_directory: None,
        environment: BTreeMap::new(),
    }));
    let target = LogsTarget::from_ui_session(binding.clone(), &info, None)
        .expect("matching UI binding creates a Logs target");
    let event = LogsTerminalFillCompleted {
        binding: binding.clone(),
        expected_focus: None,
        generation: 11,
    };

    assert!(history_fill_completion_matches(
        true,
        11,
        Some(&target),
        false,
        false,
        &event
    ));
    assert!(!history_fill_completion_matches(
        false,
        11,
        Some(&target),
        false,
        false,
        &event
    ));
    assert!(!history_fill_completion_matches(
        true,
        12,
        Some(&target),
        false,
        false,
        &event
    ));
    assert!(!history_fill_completion_matches(
        true,
        11,
        Some(&target),
        true,
        false,
        &event
    ));
    assert!(!history_fill_completion_matches(
        true,
        11,
        Some(&target),
        false,
        true,
        &event
    ));
    assert!(!history_fill_completion_matches(
        true, 11, None, false, false, &event
    ));

    let mut replacement_binding = binding;
    replacement_binding.session_generation += 1;
    let replacement_target = LogsTarget::from_ui_session(replacement_binding, &info, None)
        .expect("changed generation remains a valid new target");
    assert!(!history_fill_completion_matches(
        true,
        11,
        Some(&replacement_target),
        false,
        false,
        &event
    ));
}

/// In the new list interface, only those feedbacks that have been confirmed will be removed. Errors and unknown results that require user verification cannot be filtered out or ignored.
///
/// @author kongweiguang
#[test]
fn history_list_interaction_keeps_unresolved_fill_feedback() {
    let (binding, info, _) = ui_session(SessionTarget::Local(LocalSessionTarget {
        program: OsString::from("sh"),
        args: Vec::new(),
        working_directory: None,
        environment: BTreeMap::new(),
    }));
    let target = LogsTarget::from_ui_session(binding, &info, None)
        .expect("matching UI binding creates a Logs target");
    let mut feedback = HistoryFillFeedback::default();
    let generation = feedback.begin_interaction();
    assert!(feedback.confirm(generation, "filled".to_owned()));

    feedback.begin_interaction();
    assert_eq!(feedback.status, None);

    feedback.fail("write failed".to_owned());
    feedback.begin_interaction();
    assert_eq!(
        feedback.status,
        Some(HistoryFillStatus::Problem("write failed".to_owned()))
    );

    feedback.outcome_unknown(target.clone());
    feedback.begin_interaction();
    assert_eq!(feedback.unknown_target, Some(target));
    assert_eq!(feedback.status, None);
}

/// When users access the list of actions before the receipt arrives, previous successful operations cannot be re-observed or prioritized. However, delayed failed operations and those with unknown status still need to be visible.
///
/// @author kongweiguang
#[test]
fn history_list_interaction_rejects_stale_success_and_keeps_late_failures() {
    let (binding, info, _) = ui_session(SessionTarget::Local(LocalSessionTarget {
        program: OsString::from("sh"),
        args: Vec::new(),
        working_directory: None,
        environment: BTreeMap::new(),
    }));
    let target = LogsTarget::from_ui_session(binding.clone(), &info, None)
        .expect("matching UI binding creates a Logs target");
    let mut feedback = HistoryFillFeedback::default();
    let pending = feedback.begin_interaction();
    let event = LogsTerminalFillCompleted {
        binding,
        expected_focus: None,
        generation: pending,
    };
    feedback.begin_interaction();

    assert!(!feedback.confirm(pending, "filled".to_owned()));
    assert_eq!(feedback.status, None);
    assert!(!history_fill_completion_matches(
        true,
        feedback.generation,
        Some(&target),
        false,
        false,
        &event
    ));
    feedback.fail("late failure".to_owned());
    assert_eq!(
        feedback.status,
        Some(HistoryFillStatus::Problem("late failure".to_owned()))
    );
    feedback.outcome_unknown(target.clone());
    assert_eq!(feedback.unknown_target, Some(target));
}

/// Only the empty session ports required by the LogsView combination are satisfied; any actual terminal operations fail explicitly, preventing fixtures from pretending to have capabilities.
///
/// @author kongweiguang
struct EmptySessionService;

#[async_trait]
impl SessionService for EmptySessionService {
    /// The test does not create real sessions; explicit rejection is used to avoid hiding the fake capabilities.
    async fn create(&self, _request: CreateSessionRequest) -> AppResult<SessionInfo> {
        Err(AppError::unsupported("test session create"))
    }

    /// Canceling the path will also result in rejection, keeping the boundaries of the fake object visible.
    async fn create_cancellable(
        &self,
        _request: CreateSessionRequest,
        cancellation: CancellationToken,
    ) -> AppResult<SessionInfo> {
        if cancellation.is_cancelled() {
            return Err(AppError::cancelled("test session create cancelled"));
        }
        Err(AppError::unsupported("test session create"))
    }

    /// The snapshot only reads an empty list, ensuring that the data in the running state comes from the actual application service.
    async fn list(&self, _filter: SessionFilter) -> AppResult<Vec<SessionInfo>> {
        Ok(Vec::new())
    }

    /// The test indicates that the fake system does not have real transport metadata.
    async fn runtime_metadata(&self, _session_id: SessionId) -> AppResult<SessionRuntimeMetadata> {
        Err(AppError::unsupported("test runtime metadata"))
    }

    /// The test for "fake" does not simulate input byte streams.
    async fn write(&self, _session_id: SessionId, _bytes: Vec<u8>) -> AppResult<()> {
        Err(AppError::unsupported("test terminal write"))
    }

    /// The fake testing mechanism does not simulate the GPUI keyboard encoding.
    async fn write_input(
        &self,
        _session_id: SessionId,
        _event: TerminalInputEvent,
    ) -> AppResult<()> {
        Err(AppError::unsupported("test terminal input event"))
    }

    /// Test the ability to submit commands without displaying any visible UI.
    async fn submit_ui_command_line(
        &self,
        _request: UiCommandLineRequest,
    ) -> AppResult<TerminalCommandContext> {
        Err(AppError::unsupported("test UI command line"))
    }

    /// The test uses a fake configuration; the actual grid is not adjusted at all.
    async fn resize(&self, _session_id: SessionId, _size: TerminalSize) -> AppResult<()> {
        Err(AppError::unsupported("test terminal resize"))
    }

    /// The test indicates that the fake theme palette is not maintained properly.
    async fn set_palette(
        &self,
        _session_id: SessionId,
        _palette: TerminalPalette,
    ) -> AppResult<()> {
        Err(AppError::unsupported("test palette"))
    }

    /// Test: The fake does not clip the scrollback.
    async fn set_scrollback_limit(
        &self,
        _session_id: SessionId,
        _lines: usize,
    ) -> AppResult<usize> {
        Err(AppError::unsupported("test scrollback limit"))
    }

    /// The test fake does not generate a GPUI render snapshot.
    async fn render_snapshot(
        &self,
        _session_id: SessionId,
        _request: RenderSnapshotRequest,
    ) -> AppResult<RenderSnapshot> {
        Err(AppError::unsupported("test render snapshot"))
    }

    /// The test shows that fake instances do not generate pure text snapshots.
    async fn plaintext_snapshot(
        &self,
        _session_id: SessionId,
        _request: PlainTextSnapshotRequest,
    ) -> AppResult<PlainTextSnapshot> {
        Err(AppError::unsupported("test plaintext snapshot"))
    }

    /// The test involves using a fake environment; no real scrolling viewport is used.
    async fn scroll(&self, _session_id: SessionId, _request: ScrollRequest) -> AppResult<()> {
        Err(AppError::unsupported("test scroll"))
    }

    /// The test involves using a fake interface without maintaining any UI elements or scrolling mechanisms.
    async fn scroll_ui(
        &self,
        _binding: UiSessionBinding,
        _request: ScrollRequest,
    ) -> AppResult<()> {
        Err(AppError::unsupported("test UI scroll"))
    }

    /// The test involves using a fake configuration; no actual grid is maintained during the process.
    async fn set_selection(
        &self,
        _session_id: SessionId,
        _selection: Option<TerminalSelection>,
    ) -> AppResult<()> {
        Err(AppError::unsupported("test selection"))
    }

    /// The test failed; no selected text was found.
    async fn selected_text(&self, _session_id: SessionId) -> AppResult<Option<String>> {
        Ok(None)
    }

    /// The test involves checking whether the fake implementation actually does not support scrollback searching.
    async fn search(
        &self,
        _session_id: SessionId,
        _request: TerminalSearchRequest,
    ) -> AppResult<TerminalSearchResult> {
        Err(AppError::unsupported("test search"))
    }

    /// The test showed that there are no targets available for reconnection.
    async fn reconnect_cancellable(
        &self,
        _session_id: SessionId,
        cancellation: CancellationToken,
    ) -> AppResult<SessionInfo> {
        if cancellation.is_cancelled() {
            return Err(AppError::cancelled("test reconnect cancelled"));
        }
        Err(AppError::unsupported("test reconnect"))
    }

    /// The test for fake scenarios shows that no sessions can be closed.
    async fn close(&self, _session_id: SessionId) -> AppResult<()> {
        Err(AppError::not_found("session not found"))
    }

    /// The testing of the fake version will be completed immediately. There is no need to maintain any separate deadlines.
    async fn close_until(
        &self,
        session_id: SessionId,
        _deadline: tokio::time::Instant,
    ) -> AppResult<()> {
        self.close(session_id).await
    }

    /// The test shows that there are no sessions that need to be cleaned in the fake scenario.
    async fn close_all(&self) -> AppResult<()> {
        Ok(())
    }

    /// Test whether the fake system does not broadcast UI updates.
    async fn subscribe(&self, _session_id: SessionId) -> AppResult<SessionSubscription> {
        Err(AppError::unsupported("test subscribe"))
    }

    /// The test for "fake" scenario does not involve executing any interactive shell commands.
    async fn execute_shell_command(
        &self,
        _request: ShellCommandRequest,
        cancellation: CancellationToken,
    ) -> AppResult<ShellCommandOutcome> {
        if cancellation.is_cancelled() {
            return Err(AppError::cancelled("test shell command cancelled"));
        }
        Err(AppError::unsupported("test shell command"))
    }
}

/// The script results are returned based on the call order. It’s also possible to pause at specific
/// call positions, which helps in checking the actual waiting window after any changes occur. Calls
/// that aren’t listed will return an empty list by default, preventing unnecessary testing that
/// involves accessing the real database or causing infinite waiting.
///
/// @author kongweiguang
#[derive(Clone, Copy)]
enum ScriptedReply {
    Empty,
    EntryA,
    EntriesA,
    EntriesB,
    Error,
}

struct ScriptedHistory {
    calls: Arc<AtomicUsize>,
    gates: BTreeMap<usize, Arc<Semaphore>>,
    replies: Vec<ScriptedReply>,
}

#[async_trait]
impl CommandHistoryRepository for ScriptedHistory {
    /// The historical data service is available. The test only involves controlling the list of items, without actually modifying the actual storage data.
    fn availability(&self) -> CommandHistoryAvailability {
        CommandHistoryAvailability::Available
    }

    /// First, count the results, then wait for the gating process to complete. This ensures that
    /// the test can distinguish between “request initiated” and “result accepted”. Both failed
    /// attempts and empty results will follow the real-time response path, without the need for any
    /// simulation using boolean functions.
    async fn list(
        &self,
        _request: CommandHistoryListRequest,
    ) -> AppResult<Vec<CommandHistoryEntry>> {
        let call = self.calls.fetch_add(1, Ordering::AcqRel);
        if let Some(gate) = self.gates.get(&call) {
            let _permit = gate.acquire().await.expect("scripted history gate");
        }
        match self
            .replies
            .get(call)
            .copied()
            .unwrap_or(ScriptedReply::Empty)
        {
            ScriptedReply::EntryA => {
                let mut entry = history_entry();
                entry.id = "history-entry-a".to_owned();
                entry.command = "a-command".to_owned();
                Ok(vec![entry])
            }
            ScriptedReply::EntriesA => {
                let mut first = history_entry();
                first.id = "history-entry-a1".to_owned();
                first.command = "a-command-1".to_owned();
                let mut second = history_entry();
                second.id = "history-entry-a2".to_owned();
                second.command = "a-command-2".to_owned();
                Ok(vec![first, second])
            }
            ScriptedReply::EntriesB => {
                let mut first = history_entry();
                first.id = "history-entry-b1".to_owned();
                first.command = "b-command-1".to_owned();
                let mut second = history_entry();
                second.id = "history-entry-b2".to_owned();
                second.command = "b-command-2".to_owned();
                Ok(vec![first, second])
            }
            ScriptedReply::Empty => Ok(Vec::new()),
            ScriptedReply::Error => Err(AppError::unsupported("scripted history failure")),
        }
    }

    /// The script only covers the portion where data is read; any historical writes must be explicitly failed.
    async fn append(&self, _draft: CommandHistoryDraft) -> AppResult<CommandHistoryEntry> {
        Err(AppError::unsupported("scripted history append"))
    }

    /// The script only covers the portion related to reading data; any attempts to delete files must fail explicitly.
    async fn delete(&self, _entry_id: String) -> AppResult<bool> {
        Err(AppError::unsupported("scripted history delete"))
    }

    /// The script only covers the part related to reading data; any attempts to clean up resources must fail explicitly.
    async fn clear(&self, _request: CommandHistoryClearRequest) -> AppResult<u64> {
        Err(AppError::unsupported("scripted history clear"))
    }
}

/// At the same time, script-based read-back of results is performed to verify whether authoritative
/// read-back retains confirmation prompts after write operations are successful. The counts for
/// deletion/cleanup are recorded separately, allowing verification that write operations actually
/// occur rather than just seeing a refresh. Read-back can be controlled by call sequence or based
/// on failures, enabling observation of read-back wait times, successful outcomes, and failed
/// scenarios.
///
/// @author kongweiguang
struct ScriptedMutationHistory {
    list_calls: Arc<AtomicUsize>,
    delete_calls: Arc<AtomicUsize>,
    clear_calls: Arc<AtomicUsize>,
    gate_list_call: Option<usize>,
    gate: Option<Arc<Semaphore>>,
    fail_list_call: Option<usize>,
    /// Deletes the receipt gate control, creating a scenario where users first change their filters, and then delete the receipts after that. This helps simulate situations where users are late.
    delete_gate: Option<Arc<Semaphore>>,
    entries: Vec<CommandHistoryEntry>,
    delete_result: AppResult<bool>,
    clear_result: AppResult<u64>,
}

#[async_trait]
impl CommandHistoryRepository for ScriptedMutationHistory {
    /// The test history is always available, ensuring that failed installations are not mistakenly attributed to actual business failures.
    fn availability(&self) -> CommandHistoryAvailability {
        CommandHistoryAvailability::Available
    }

    /// Read-back the script entries for the first time; specify the call sequence to stop at the
    /// gate control or return an error. Ensure that write operations are truly observed under
    /// "Read-back Pending," "Read-back Successful," and "Read-back Failed."
    async fn list(
        &self,
        _request: CommandHistoryListRequest,
    ) -> AppResult<Vec<CommandHistoryEntry>> {
        let call = self.list_calls.fetch_add(1, Ordering::AcqRel);
        if self.gate_list_call == Some(call)
            && let Some(gate) = self.gate.as_ref()
        {
            let _permit = gate.acquire().await.expect("mutation history gate");
        }
        if self.fail_list_call == Some(call) {
            return Err(AppError::unsupported("scripted mutation history failure"));
        }
        Ok(self.entries.clone())
    }

    /// The test does not add any historical data; failures are indicated explicitly to prevent false successes.
    async fn append(&self, _draft: CommandHistoryDraft) -> AppResult<CommandHistoryEntry> {
        Err(AppError::unsupported("scripted mutation append"))
    }

    /// Return the preset deletion results; the call count ensures that the write operation actually
    /// occurred. Optionally, gatekeeping can be used to delay the response until after the user’s
    /// new filters have been applied, thereby preventing old confirmations from being written back
    /// into the new interaction.
    async fn delete(&self, _entry_id: String) -> AppResult<bool> {
        self.delete_calls.fetch_add(1, Ordering::AcqRel);
        if let Some(gate) = self.delete_gate.as_ref() {
            let _permit = gate.acquire().await.expect("mutation delete gate");
        }
        match &self.delete_result {
            Ok(value) => Ok(*value),
            Err(error) => Err(error.clone()),
        }
    }

    /// Return the preset cleanup results; the call count serves as evidence that the write operations actually occurred.
    async fn clear(&self, _request: CommandHistoryClearRequest) -> AppResult<u64> {
        self.clear_calls.fetch_add(1, Ordering::AcqRel);
        match &self.clear_result {
            Ok(value) => Ok(*value),
            Err(error) => Err(error.clone()),
        }
    }
}

/// The bounded progression of GPUI and Tokio continues until the real, observable conditions are met; a timeout indicates a clear failure, without relying on a fixed number of scheduled iterations.
///
/// @author kongweiguang
fn wait_until(
    runtime: &Runtime,
    visual: &mut VisualTestContext,
    description: &str,
    mut condition: impl FnMut(&mut VisualTestContext) -> bool,
) {
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        visual.run_until_parked();
        runtime.block_on(tokio::task::yield_now());
        if condition(visual) {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for {description}"
        );
        std::thread::yield_now();
    }
}

/// Draw two frames to ensure that the debug selector can read the latest loaded/empty state information as well as the actual row contents.
///
/// @author kongweiguang
fn draw_logs(visual: &mut VisualTestContext) {
    visual.run_until_parked();
    for _ in 0..2 {
        visual.update(|window, app| window.draw(app).clear(app));
    }
}

/// Read the name of the non-obstacle count after actual rendering; unknown states must be separated from visual placeholders.
///
/// @author kongweiguang
fn rendered_count_label(visual: &mut VisualTestContext) -> Option<String> {
    let id: ElementId = "logs-history-count".into();
    visual.update(|window, _| {
        gpui_kit::base::test_support::find(window, &[], &id)
            .and_then(|snapshot| snapshot.label().map(str::to_owned))
    })
}

/// It is necessary to manually verify that the actual role and value exposed by the counting node,
/// namely `test_support`, are still recorded when the role is `None`. Only by checking the
/// assertion based on the label cannot we detect the false green status where there is a name but
/// no AccessKit node exists. The Label role of AccessKit places text content within the value, and
/// Windows can access the read-only value. Therefore, both the role and the value must exist
/// simultaneously. This only proves that the element declares static text semantics that allow
/// access to the tree without any obstacles. In reality, the AccessKit tree requires system-based
/// client activation to function properly. Since the headless testing platform lacks an adapter, it
/// cannot be claimed to have passed the accessibility testing.
///
/// @author kongweiguang
fn rendered_count_a11y(visual: &mut VisualTestContext) -> (Option<gpui_kit::Role>, Option<String>) {
    let id: ElementId = "logs-history-count".into();
    visual.update(|window, _| {
        gpui_kit::base::test_support::find(window, &[], &id)
            .map(|snapshot| (snapshot.role(), snapshot.value().map(str::to_owned)))
            .unwrap_or_default()
    })
}

/// Please create the desired copy for the localized entry point of the reuse product. Avoid hardcoding the current interface language as Chinese or English during testing.
///
/// @author kongweiguang
fn unknown_count_aria_label() -> String {
    crate::locale::text(
        "命令历史数量尚未确认",
        "Command history count not yet confirmed",
    )
    .to_string()
}

/// The target is constructed from different panes/sessions under the same tab. This ensures that A and B can be clearly distinguished as separate historical entities.
///
/// @author kongweiguang
fn logs_target(target: SessionTarget, session: &str, pane: &str) -> LogsTarget {
    let (binding, info, _) = ui_session_identity(target, session, pane);
    LogsTarget::from_ui_session(binding, &info, None).expect("matching UI binding creates a target")
}

/// Mount the actual LogsView and return the entity handle along with the window context, thereby
/// avoiding the need for repeated window templates during each write operation. The lifecycle of
/// the borrowed resource follows `app`, and the caller still retains a unique visual context.
///
/// @author kongweiguang
fn mount_logs_view(
    app: &mut TestAppContext,
    commands: Arc<CommandsService>,
    executor: ApplicationTaskExecutor,
) -> (Entity<LogsView>, &mut VisualTestContext) {
    let mounted = Rc::new(RefCell::new(None));
    let mounted_view = mounted.clone();
    let (_, visual) = app.add_window_view(move |window, cx| {
        let view = cx.new(|cx| LogsView::new(commands, executor, window, cx));
        *mounted_view.borrow_mut() = Some(view.clone());
        gpui_kit::base::Root::new(view, window, cx)
    });
    let view = mounted
        .borrow_mut()
        .take()
        .expect("LogsView window fixture mounted");
    (view, visual)
}

/// Construct two historical records that belong to the specified pane. Before deletion, the scope
/// requirement for the pane must match the target. Therefore, it is not possible to reuse the
/// default samples without a pane.
///
/// @author kongweiguang
fn mutation_entries(pane: &PaneId) -> Vec<CommandHistoryEntry> {
    ["a1", "a2"]
        .into_iter()
        .map(|suffix| {
            let mut entry = history_entry();
            entry.id = format!("history-entry-{suffix}");
            entry.command = format!("mutation-command-{suffix}");
            entry.pane_id = Some(pane.clone());
            entry
        })
        .collect()
}

/// Local target samples: For write operations, only one truly distinguishable pane scope is required.
///
/// @author kongweiguang
fn local_logs_target(session: &str, pane: &str) -> LogsTarget {
    logs_target(
        SessionTarget::Local(LocalSessionTarget {
            program: OsString::from("sh"),
            args: Vec::new(),
            working_directory: None,
            environment: BTreeMap::new(),
        }),
        session,
        pane,
    )
}

/// The results of the first goal that are achieved during the hiding period must also be consumed
/// before they can become active again. Otherwise, when the same goal is redisplayed, the visible
/// data will once again be hidden. Instead of using the direct invocation of the state machine,
/// this approach relies on both synchronous set_target/set_active operations and asynchronous
/// historical data retrieval mechanisms.
///
/// @author kongweiguang
#[gpui_kit::test]
fn hidden_first_result_consumes_entrance_before_same_target_refresh(app: &mut TestAppContext) {
    app.update(gpui_kit::init);
    let runtime = Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("test runtime");
    let executor = ApplicationTaskExecutor::new(runtime.handle().clone());
    let (commands, calls) =
        root_commands_service::empty_commands_service_with_calls(Arc::new(EmptySessionService));
    let commands = Arc::new(commands);

    let mounted = Rc::new(RefCell::new(None));
    let mounted_view = mounted.clone();
    let commands_for_view = commands.clone();
    let executor_for_view = executor.clone();
    let (_, visual) = app.add_window_view(move |window, cx| {
        let view = cx.new(|cx| LogsView::new(commands_for_view, executor_for_view, window, cx));
        *mounted_view.borrow_mut() = Some(view.clone());
        gpui_kit::base::Root::new(view, window, cx)
    });
    let view = mounted
        .borrow_mut()
        .take()
        .expect("LogsView window fixture mounted");

    let target_a = logs_target(
        SessionTarget::Local(LocalSessionTarget {
            program: OsString::from("sh"),
            args: Vec::new(),
            working_directory: None,
            environment: BTreeMap::new(),
        }),
        "session-logs-a",
        "pane-logs-a",
    );
    let target_b = logs_target(
        SessionTarget::Telnet(TelnetSessionTarget {
            host: "logs-b.example.test".to_owned(),
            port: 23,
        }),
        "session-logs-b",
        "pane-logs-b",
    );

    // First, ensure that A is successfully mounted and a “initial mount” baseline is established. The first result of this process is not broadcast.
    visual.update(|_, app| {
        view.update(app, |view, cx| {
            view.set_motion_allowed_for_test(true);
            view.set_active(true, cx);
            view.set_target(Some(target_a), cx);
        });
    });
    wait_until(&runtime, visual, "initial A successful read", |visual| {
        visual.update(|_, app| {
            let logs = view.read(app);
            !logs.loading && calls.history_lists.load(Ordering::Acquire) >= 1
        })
    });
    let a_calls = calls.history_lists.load(Ordering::Acquire);
    visual.update(|_, app| {
        let logs = view.read(app);
        assert!(!logs.loading, "initial A read should complete");
        assert!(
            logs.error.is_none(),
            "initial A read should succeed: {:?}",
            logs.error
        );
        assert!(
            !logs.data_entrance.awaiting_result(),
            "initial mount must not arm a target entrance"
        );
    });

    // The changes in B's objectives must be registered first, followed by initiating queries. Only after that can the changes be successfully applied during the hidden period.
    visual.update(|_, app| {
        view.update(app, |view, cx| view.set_target(Some(target_b), cx));
    });
    visual.update(|_, app| {
        assert!(
            view.read(app).data_entrance.awaiting_result(),
            "B target change must arm the entrance before data is ready"
        );
    });
    visual.update(|_, app| {
        view.update(app, |view, cx| view.set_active(false, cx));
    });
    wait_until(&runtime, visual, "hidden B successful read", |visual| {
        visual.update(|_, app| {
            let logs = view.read(app);
            !logs.loading && calls.history_lists.load(Ordering::Acquire) > a_calls
        })
    });
    let hidden_calls = calls.history_lists.load(Ordering::Acquire);
    visual.update(|_, app| {
        let logs = view.read(app);
        assert!(!logs.loading, "hidden B read should complete");
        assert!(
            logs.error.is_none(),
            "hidden B read should succeed: {:?}",
            logs.error
        );
        assert!(
            !logs.data_entrance.awaiting_result(),
            "a current hidden success must consume the target entrance"
        );
        assert_eq!(
            logs.telemetry().started_entrances,
            0,
            "a hidden success must consume without starting a frame-driven entrance"
        );
        assert!(!logs.data_entrance.is_running(Instant::now()));
    });

    // The redisplayed events must successfully complete the target refresh process. Additionally, it is not allowed to replay any actions that have already been consumed during the hidden period.
    visual.update(|_, app| {
        view.update(app, |view, cx| view.set_active(true, cx));
    });
    wait_until(
        &runtime,
        visual,
        "re-show same-target successful refresh",
        |visual| {
            visual.update(|_, app| {
                let logs = view.read(app);
                !logs.loading && calls.history_lists.load(Ordering::Acquire) > hidden_calls
            })
        },
    );
    visual.update(|_, app| {
        let logs = view.read(app);
        let now = Instant::now();
        assert!(!logs.loading, "re-show refresh should complete");
        assert!(
            logs.error.is_none(),
            "re-show refresh should succeed: {:?}",
            logs.error
        );
        assert!(!logs.data_entrance.awaiting_result());
        assert!(
            !logs.data_entrance.is_running(now),
            "same-target refresh after a hidden success must not replay the entrance"
        );
        assert_eq!(logs.data_entrance.opacity(now), 1.0);
        assert_eq!(
            logs.telemetry().started_entrances,
            0,
            "a re-show refresh must not start a suppressed hidden entrance"
        );
    });
}

/// The target switching wait period retains the list of containers, but clears the old entries. The
/// filtered and refreshed lists retain valid entries and counts. New filters and new target waiting
/// periods use neutral counts, and empty entries are not displayed. Only after successful
/// processing will the valid entries be displayed `0 / 0`.
///
/// @author kongweiguang
#[gpui_kit::test]
fn target_change_wait_keeps_list_container_and_trusted_empty_count(app: &mut TestAppContext) {
    app.update(gpui_kit::init);
    let runtime = Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("test runtime");
    let executor = ApplicationTaskExecutor::new(runtime.handle().clone());
    let history_calls = Arc::new(AtomicUsize::new(0));
    let b_gate = Arc::new(Semaphore::new(0));
    let refresh_gate = Arc::new(Semaphore::new(0));
    let filter_gate = Arc::new(Semaphore::new(0));
    let target_gate = Arc::new(Semaphore::new(0));
    let history = Arc::new(ScriptedHistory {
        calls: history_calls.clone(),
        gates: BTreeMap::from([
            (1, b_gate.clone()),
            (2, refresh_gate.clone()),
            (3, filter_gate.clone()),
            (4, target_gate.clone()),
        ]),
        replies: vec![ScriptedReply::EntryA],
    });
    let (commands, _catalog_calls) = root_commands_service::commands_service_with_history(
        history,
        Arc::new(EmptySessionService),
    );
    let commands = Arc::new(commands);

    let mounted = Rc::new(RefCell::new(None));
    let mounted_view = mounted.clone();
    let commands_for_view = commands.clone();
    let executor_for_view = executor.clone();
    let (_, visual) = app.add_window_view(move |window, cx| {
        let view = cx.new(|cx| LogsView::new(commands_for_view, executor_for_view, window, cx));
        *mounted_view.borrow_mut() = Some(view.clone());
        gpui_kit::base::Root::new(view, window, cx)
    });
    let view = mounted
        .borrow_mut()
        .take()
        .expect("LogsView window fixture mounted");

    let target_a = logs_target(
        SessionTarget::Local(LocalSessionTarget {
            program: OsString::from("sh"),
            args: Vec::new(),
            working_directory: None,
            environment: BTreeMap::new(),
        }),
        "session-logs-a",
        "pane-logs-a",
    );
    let target_b = logs_target(
        SessionTarget::Telnet(TelnetSessionTarget {
            host: "logs-b.example.test".to_owned(),
            port: 23,
        }),
        "session-logs-b",
        "pane-logs-b",
    );

    // First, return a recognizable record to prove that the old row indeed appeared in the list, rather than being an error caused by an empty fixture being incorrectly processed.
    visual.update(|_, app| {
        view.update(app, |view, cx| {
            view.set_active(true, cx);
            view.set_target(Some(target_a.clone()), cx);
        });
    });
    wait_until(&runtime, visual, "initial A record read", |visual| {
        visual.update(|_, app| {
            let logs = view.read(app);
            !logs.loading && history_calls.load(Ordering::Acquire) >= 1
        })
    });
    draw_logs(visual);
    visual.update(|_, app| {
        let logs = view.read(app);
        assert!(!logs.loading);
        assert!(logs.error.is_none());
        assert!(logs.history_snapshot_is_current());
        assert_eq!(logs.entries.len(), 1);
    });
    assert!(
        visual.debug_bounds("rr-logs-row-history-entry-a").is_some(),
        "A command row should be rendered"
    );
    assert_eq!(
        rendered_count_label(visual).as_deref(),
        Some("1-1 / 1"),
        "trusted A snapshot should render its range"
    );
    // The name and role must exist simultaneously: If there is only a label but no role, GPUI will
    // not create an AccessKit node. Such nodes will not appear in the accessibility tree, and their
    // counts cannot be retrieved from them. This assertion becomes red immediately after
    // `.role(Role::Label)` is removed.
    assert_eq!(
        rendered_count_a11y(visual),
        (Some(gpui_kit::Role::Label), Some("1-1 / 1".to_owned())),
        "the trusted count must declare a static text role and expose its range as the Label value"
    );
    assert!(visual.debug_bounds("rr-logs-empty").is_none());
    let list_bounds = visual
        .debug_bounds("rr-logs-list")
        .expect("A history list should be rendered");

    // B reads and stays in the placeholder state: The old A row disappears immediately, but the list container remains intact. The button continues to be in a busy state, and the counter is set to a neutral placeholder.
    visual.update(|_, app| {
        view.update(app, |view, cx| view.set_target(Some(target_b), cx));
    });
    wait_until(&runtime, visual, "B read started", |_| {
        history_calls.load(Ordering::Acquire) >= 2
    });
    draw_logs(visual);
    visual.update(|_, app| {
        let logs = view.read(app);
        assert!(logs.loading);
        assert!(!logs.history_snapshot_is_current());
        assert!(logs.entries.is_empty());
        assert!(logs.error.is_none());
        assert!(logs.data_entrance.awaiting_result());
    });
    assert!(
        visual.debug_bounds("rr-logs-list").is_some(),
        "list container should remain during loading"
    );
    assert_eq!(
        visual.debug_bounds("rr-logs-list"),
        Some(list_bounds),
        "loading should not move or resize the list container"
    );
    assert!(
        visual.debug_bounds("rr-logs-row-history-entry-a").is_none(),
        "old A row must not survive the target change"
    );
    assert!(
        visual.debug_bounds("rr-logs-empty").is_none(),
        "loading must not show the empty-history state"
    );
    // The screen reading name is marked as "not confirmed", and the visual subtitles remain in a neutral placeholder state. These two cannot share the same string.
    assert_eq!(history_count_label(false, 0, 0, 0), "— / —");
    assert_eq!(
        rendered_count_label(visual).as_deref(),
        Some(unknown_count_aria_label().as_str()),
        "unknown count should expose a localized accessibility name instead of a dash placeholder"
    );
    // The placeholder also requires a real role and Label value. Otherwise, the reading name
    // “Quantity not confirmed” will neither be displayed in the tree structure nor will it be read
    // as an accessible name by Windows.
    assert_eq!(
        rendered_count_a11y(visual),
        (
            Some(gpui_kit::Role::Label),
            Some(unknown_count_aria_label())
        ),
        "the unknown-count placeholder must expose a static text role and its localized value"
    );
    assert!(
        visual.debug_bounds("rr-logs-refresh-loading").is_some(),
        "refresh button should expose its loading state"
    );
    assert!(visual.debug_bounds("rr-logs-refresh-idle").is_none());

    // After the B function successfully returns an empty list, the unknown quantity becomes credible, denoted as 0 / 0. The system reverts to its initial empty state again.
    b_gate.add_permits(1);
    wait_until(&runtime, visual, "B empty success", |visual| {
        visual.update(|_, app| {
            let logs = view.read(app);
            !logs.loading && history_calls.load(Ordering::Acquire) >= 2
        })
    });
    draw_logs(visual);
    visual.update(|_, app| {
        let logs = view.read(app);
        assert!(!logs.loading);
        assert!(logs.error.is_none());
        assert!(logs.history_snapshot_is_current());
        assert!(logs.entries.is_empty());
        assert!(!logs.data_entrance.awaiting_result());
    });
    assert!(visual.debug_bounds("rr-logs-row-history-entry-a").is_none());
    assert!(
        visual.debug_bounds("rr-logs-empty").is_some(),
        "successful empty result should show the existing empty state"
    );
    assert_eq!(
        rendered_count_label(visual).as_deref(),
        Some("0 / 0"),
        "successful empty result should show a real 0 / 0"
    );
    assert!(visual.debug_bounds("rr-logs-refresh-idle").is_some());

    // When refreshing the same target on an existing trusted empty snapshot, it retains 0/0. It will not revert to an unknown placeholder due to reloading.
    visual.update(|_, app| {
        view.update(app, |view, cx| view.reload_history(cx));
    });
    wait_until(&runtime, visual, "same-target refresh started", |_| {
        history_calls.load(Ordering::Acquire) >= 3
    });
    draw_logs(visual);
    visual.update(|_, app| {
        let logs = view.read(app);
        assert!(logs.loading);
        assert!(logs.history_snapshot_is_current());
        assert!(logs.entries.is_empty());
    });
    assert_eq!(
        rendered_count_label(visual).as_deref(),
        Some("0 / 0"),
        "trusted empty count should survive same-target refresh"
    );
    assert!(
        visual.debug_bounds("rr-logs-empty").is_some(),
        "same-filter refresh keeps the already trusted empty state"
    );
    assert!(visual.debug_bounds("rr-logs-refresh-loading").is_some());

    refresh_gate.add_permits(1);
    wait_until(&runtime, visual, "same-target refresh success", |visual| {
        visual.update(|_, app| {
            let logs = view.read(app);
            !logs.loading && history_calls.load(Ordering::Acquire) >= 3
        })
    });
    draw_logs(visual);
    assert_eq!(rendered_count_label(visual).as_deref(), Some("0 / 0"));
    assert!(visual.debug_bounds("rr-logs-empty").is_some());
    assert!(visual.debug_bounds("rr-logs-refresh-idle").is_some());

    // New filter in transit: The old empty snapshot does not belong to the current query. Neither the count nor the empty state can be used.
    visual.update(|_, app| {
        view.update(app, |view, cx| view.set_query("filtered".to_owned(), cx));
    });
    wait_until(&runtime, visual, "filter change started", |_| {
        history_calls.load(Ordering::Acquire) >= 4
    });
    draw_logs(visual);
    visual.update(|_, app| {
        let logs = view.read(app);
        assert!(logs.loading);
        assert!(logs.error.is_none());
        assert!(!logs.history_snapshot_is_current());
        assert!(logs.entries.is_empty());
    });
    assert_eq!(
        rendered_count_label(visual).as_deref(),
        Some(unknown_count_aria_label().as_str()),
        "a new query must not reuse the previous empty snapshot"
    );
    assert!(
        visual.debug_bounds("rr-logs-empty").is_none(),
        "a new query in flight must not claim a confirmed empty result"
    );
    assert!(visual.debug_bounds("rr-logs-refresh-loading").is_some());

    filter_gate.add_permits(1);
    wait_until(&runtime, visual, "filter change success", |visual| {
        visual.update(|_, app| {
            let logs = view.read(app);
            !logs.loading && history_calls.load(Ordering::Acquire) >= 4
        })
    });
    draw_logs(visual);
    visual.update(|_, app| {
        assert!(view.read(app).history_snapshot_is_current());
    });
    assert_eq!(rendered_count_label(visual).as_deref(), Some("0 / 0"));
    assert!(visual.debug_bounds("rr-logs-empty").is_some());

    // Returning to another target still requires maintaining the query state: The new target must clear the confirmation status of the old filters before proceeding.
    visual.update(|_, app| {
        view.update(app, |view, cx| view.set_target(Some(target_a.clone()), cx));
    });
    wait_until(&runtime, visual, "target switch after filter", |_| {
        history_calls.load(Ordering::Acquire) >= 5
    });
    draw_logs(visual);
    visual.update(|_, app| {
        let logs = view.read(app);
        assert!(logs.loading);
        assert!(!logs.history_snapshot_is_current());
        assert!(logs.entries.is_empty());
    });
    assert_eq!(
        rendered_count_label(visual).as_deref(),
        Some(unknown_count_aria_label().as_str())
    );
    assert!(visual.debug_bounds("rr-logs-empty").is_none());
    assert!(visual.debug_bounds("rr-logs-refresh-loading").is_some());

    target_gate.add_permits(1);
    wait_until(&runtime, visual, "target switch success", |visual| {
        visual.update(|_, app| {
            let logs = view.read(app);
            !logs.loading && history_calls.load(Ordering::Acquire) >= 5
        })
    });
    draw_logs(visual);
    visual.update(|_, app| {
        assert!(view.read(app).history_snapshot_is_current());
    });
    assert_eq!(rendered_count_label(visual).as_deref(), Some("0 / 0"));
    assert!(visual.debug_bounds("rr-logs-empty").is_some());
    assert!(visual.debug_bounds("rr-logs-refresh-idle").is_some());
}

/// If the new filtering fails, it is not allowed to borrow the old empty snapshot. The retry wait
/// remains neutral until success, after which the empty state can be restored. The successfully
/// filtered results during the hidden period still update the trusted keys. When the display is
/// resumed, the waiting time continues to maintain the empty state and count.
///
/// @author kongweiguang
#[gpui_kit::test]
fn filter_failure_retry_and_hidden_result_keep_only_current_trusted_empty_state(
    app: &mut TestAppContext,
) {
    app.update(gpui_kit::init);
    let runtime = Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("test runtime");
    let executor = ApplicationTaskExecutor::new(runtime.handle().clone());
    let history_calls = Arc::new(AtomicUsize::new(0));
    let retry_gate = Arc::new(Semaphore::new(0));
    let hidden_gate = Arc::new(Semaphore::new(0));
    let reshow_gate = Arc::new(Semaphore::new(0));
    let history = Arc::new(ScriptedHistory {
        calls: history_calls.clone(),
        gates: BTreeMap::from([
            (2, retry_gate.clone()),
            (3, hidden_gate.clone()),
            (4, reshow_gate.clone()),
        ]),
        replies: vec![
            ScriptedReply::Empty,
            ScriptedReply::Error,
            ScriptedReply::Empty,
            ScriptedReply::Empty,
            ScriptedReply::Empty,
        ],
    });
    let (commands, _catalog_calls) = root_commands_service::commands_service_with_history(
        history,
        Arc::new(EmptySessionService),
    );
    let commands = Arc::new(commands);

    let mounted = Rc::new(RefCell::new(None));
    let mounted_view = mounted.clone();
    let commands_for_view = commands.clone();
    let executor_for_view = executor.clone();
    let (_, visual) = app.add_window_view(move |window, cx| {
        let view = cx.new(|cx| LogsView::new(commands_for_view, executor_for_view, window, cx));
        *mounted_view.borrow_mut() = Some(view.clone());
        gpui_kit::base::Root::new(view, window, cx)
    });
    let view = mounted
        .borrow_mut()
        .take()
        .expect("LogsView window fixture mounted");

    let target = logs_target(
        SessionTarget::Local(LocalSessionTarget {
            program: OsString::from("sh"),
            args: Vec::new(),
            working_directory: None,
            environment: BTreeMap::new(),
        }),
        "session-logs-failure",
        "pane-logs-failure",
    );

    visual.update(|_, app| {
        view.update(app, |view, cx| {
            view.set_active(true, cx);
            view.set_target(Some(target), cx);
        });
    });
    wait_until(&runtime, visual, "initial empty success", |visual| {
        visual.update(|_, app| {
            let logs = view.read(app);
            !logs.loading && history_calls.load(Ordering::Acquire) >= 1
        })
    });
    draw_logs(visual);
    visual.update(|_, app| {
        assert!(view.read(app).history_snapshot_is_current());
    });
    assert_eq!(rendered_count_label(visual).as_deref(), Some("0 / 0"));
    assert!(visual.debug_bounds("rr-logs-empty").is_some());

    // New filtering failed: The old empty snapshot does not belong to the current query. When the operation fails, it is not possible to retain both the empty state and the old count at the same time.
    visual.update(|_, app| {
        view.update(app, |view, cx| view.set_query("failure".to_owned(), cx));
    });
    wait_until(&runtime, visual, "filter failure", |visual| {
        visual.update(|_, app| {
            let logs = view.read(app);
            !logs.loading && logs.error.is_some() && history_calls.load(Ordering::Acquire) >= 2
        })
    });
    draw_logs(visual);
    visual.update(|_, app| {
        let logs = view.read(app);
        assert!(logs.error.is_some());
        assert!(!logs.history_snapshot_is_current());
    });
    assert_eq!(
        rendered_count_label(visual).as_deref(),
        Some(unknown_count_aria_label().as_str())
    );
    assert!(visual.debug_bounds("rr-logs-empty").is_none());
    assert!(visual.debug_bounds("rr-logs-refresh-idle").is_some());

    // Retry with the same filters: The waiting period remains unknown. Only after success will a current trusted empty snapshot be created.
    visual.update(|_, app| {
        view.update(app, |view, cx| view.reload_history(cx));
    });
    wait_until(&runtime, visual, "filter retry started", |_| {
        history_calls.load(Ordering::Acquire) >= 3
    });
    draw_logs(visual);
    visual.update(|_, app| {
        let logs = view.read(app);
        assert!(logs.loading);
        assert!(logs.error.is_none());
        assert!(!logs.history_snapshot_is_current());
    });
    assert_eq!(
        rendered_count_label(visual).as_deref(),
        Some(unknown_count_aria_label().as_str())
    );
    assert!(visual.debug_bounds("rr-logs-empty").is_none());
    assert!(visual.debug_bounds("rr-logs-refresh-loading").is_some());

    retry_gate.add_permits(1);
    wait_until(&runtime, visual, "filter retry success", |visual| {
        visual.update(|_, app| {
            let logs = view.read(app);
            !logs.loading && history_calls.load(Ordering::Acquire) >= 3
        })
    });
    draw_logs(visual);
    visual.update(|_, app| {
        assert!(view.read(app).history_snapshot_is_current());
    });
    assert_eq!(rendered_count_label(visual).as_deref(), Some("0 / 0"));
    assert!(visual.debug_bounds("rr-logs-empty").is_some());

    // The trusted key must also be updated if the same filter is successful during the hiding period. Otherwise, the refresh after redisplay will result in unknown placeholders.
    visual.update(|_, app| {
        view.update(app, |view, cx| view.set_query("hidden".to_owned(), cx));
    });
    wait_until(&runtime, visual, "hidden filter read started", |_| {
        history_calls.load(Ordering::Acquire) >= 4
    });
    visual.update(|_, app| {
        view.update(app, |view, cx| view.set_active(false, cx));
    });
    hidden_gate.add_permits(1);
    wait_until(&runtime, visual, "hidden result accepted", |visual| {
        visual.update(|_, app| {
            let logs = view.read(app);
            !logs.loading && history_calls.load(Ordering::Acquire) >= 4
        })
    });
    visual.update(|_, app| {
        let logs = view.read(app);
        assert!(!logs.active);
        assert!(logs.error.is_none());
        assert!(logs.history_snapshot_is_current());
        assert!(!logs.data_entrance.awaiting_result());
    });

    visual.update(|_, app| {
        view.update(app, |view, cx| view.set_active(true, cx));
    });
    wait_until(&runtime, visual, "reshow refresh started", |_| {
        history_calls.load(Ordering::Acquire) >= 5
    });
    draw_logs(visual);
    visual.update(|_, app| {
        let logs = view.read(app);
        assert!(logs.active);
        assert!(logs.loading);
        assert!(logs.history_snapshot_is_current());
    });
    assert_eq!(rendered_count_label(visual).as_deref(), Some("0 / 0"));
    assert!(
        visual.debug_bounds("rr-logs-empty").is_some(),
        "reshow refresh with the same trusted filter keeps the empty state"
    );
    assert!(visual.debug_bounds("rr-logs-refresh-loading").is_some());

    reshow_gate.add_permits(1);
    wait_until(&runtime, visual, "reshow refresh success", |visual| {
        visual.update(|_, app| {
            let logs = view.read(app);
            !logs.loading && history_calls.load(Ordering::Acquire) >= 5
        })
    });
    draw_logs(visual);
    visual.update(|_, app| {
        assert!(view.read(app).history_snapshot_is_current());
    });
    assert_eq!(rendered_count_label(visual).as_deref(), Some("0 / 0"));
    assert!(visual.debug_bounds("rr-logs-empty").is_some());
    assert!(visual.debug_bounds("rr-logs-refresh-idle").is_some());
}

/// The snapshot has not been loaded/requested, which means the result is empty and indicates
/// failure. When switching to a new target or filtering data, both the empty state and the count
/// must remain unknown. Only successfully filtered snapshots can prove the existence of an empty
/// history. This test does not involve any loading process, and the reachable branch is locked.
///
/// @author kongweiguang
#[gpui_kit::test]
fn inactive_unknown_target_or_filter_never_shows_confirmed_empty_state(app: &mut TestAppContext) {
    app.update(gpui_kit::init);
    let runtime = Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("test runtime");
    let executor = ApplicationTaskExecutor::new(runtime.handle().clone());
    let history_calls = Arc::new(AtomicUsize::new(0));
    let history = Arc::new(ScriptedHistory {
        calls: history_calls.clone(),
        gates: BTreeMap::new(),
        replies: vec![ScriptedReply::Empty],
    });
    let (commands, _catalog_calls) = root_commands_service::commands_service_with_history(
        history,
        Arc::new(EmptySessionService),
    );
    let commands = Arc::new(commands);

    let mounted = Rc::new(RefCell::new(None));
    let mounted_view = mounted.clone();
    let commands_for_view = commands.clone();
    let executor_for_view = executor.clone();
    let (_, visual) = app.add_window_view(move |window, cx| {
        let view = cx.new(|cx| LogsView::new(commands_for_view, executor_for_view, window, cx));
        *mounted_view.borrow_mut() = Some(view.clone());
        gpui_kit::base::Root::new(view, window, cx)
    });
    let view = mounted
        .borrow_mut()
        .take()
        .expect("LogsView window fixture mounted");

    let target = logs_target(
        SessionTarget::Local(LocalSessionTarget {
            program: OsString::from("sh"),
            args: Vec::new(),
            working_directory: None,
            environment: BTreeMap::new(),
        }),
        "session-logs-inactive",
        "pane-logs-inactive",
    );

    // When the target is inactive, no requests will be initiated. This status is “unknown and not yet loaded”; therefore, it cannot be displayed as empty.
    visual.update(|_, app| {
        view.update(app, |view, cx| view.set_target(Some(target.clone()), cx));
    });
    draw_logs(visual);
    visual.update(|_, app| {
        let logs = view.read(app);
        assert!(!logs.active);
        assert!(!logs.loading);
        assert!(logs.error.is_none());
        assert!(logs.entries.is_empty());
        assert!(!logs.history_snapshot_is_current());
    });
    assert_eq!(history_calls.load(Ordering::Acquire), 0);
    assert_eq!(
        rendered_count_label(visual).as_deref(),
        Some(unknown_count_aria_label().as_str())
    );
    assert!(visual.debug_bounds("rr-logs-empty").is_none());

    // After a successful snapshot is created, no requests are sent for the inactive snapshots. The old snapshots must become invalid immediately.
    visual.update(|_, app| {
        view.update(app, |view, cx| view.set_active(true, cx));
    });
    wait_until(&runtime, visual, "active empty success", |visual| {
        visual.update(|_, app| {
            let logs = view.read(app);
            !logs.loading && history_calls.load(Ordering::Acquire) >= 1
        })
    });
    draw_logs(visual);
    assert_eq!(rendered_count_label(visual).as_deref(), Some("0 / 0"));
    assert!(visual.debug_bounds("rr-logs-empty").is_some());

    visual.update(|_, app| {
        view.update(app, |view, cx| {
            view.set_active(false, cx);
            view.set_query("other".to_owned(), cx);
        });
    });
    draw_logs(visual);
    visual.update(|_, app| {
        let logs = view.read(app);
        assert!(!logs.active);
        assert!(!logs.loading);
        assert!(logs.error.is_none());
        assert!(!logs.history_snapshot_is_current());
    });
    assert_eq!(history_calls.load(Ordering::Acquire), 1);
    assert_eq!(
        rendered_count_label(visual).as_deref(),
        Some(unknown_count_aria_label().as_str())
    );
    assert!(
        visual.debug_bounds("rr-logs-empty").is_none(),
        "an inactive filter change must not reuse the previous confirmed empty snapshot"
    );
}

/// Non-empty old snapshots cannot continue to be rendered during the waiting, failure, or retry
/// periods of filtering. They also cannot be used for actions, cleanup, or pagination. After a new
/// filter is successfully applied, new rows are restored; however, the trusted old rows remain
/// intact during the refresh of the same filter. Only the button busy state and gate access can be
/// adjusted accordingly.
///
/// @author kongweiguang
#[gpui_kit::test]
fn stale_filter_snapshot_hides_rows_and_actions_until_current_result(app: &mut TestAppContext) {
    app.update(gpui_kit::init);
    let runtime = Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("test runtime");
    let executor = ApplicationTaskExecutor::new(runtime.handle().clone());
    let history_calls = Arc::new(AtomicUsize::new(0));
    let filter_gate = Arc::new(Semaphore::new(0));
    let retry_gate = Arc::new(Semaphore::new(0));
    let refresh_gate = Arc::new(Semaphore::new(0));
    let history = Arc::new(ScriptedHistory {
        calls: history_calls.clone(),
        gates: BTreeMap::from([
            (1, filter_gate.clone()),
            (3, retry_gate.clone()),
            (4, refresh_gate.clone()),
        ]),
        replies: vec![
            ScriptedReply::EntriesA,
            ScriptedReply::EntriesB,
            ScriptedReply::Error,
            ScriptedReply::EntriesB,
            ScriptedReply::EntriesB,
        ],
    });
    let (commands, _catalog_calls) = root_commands_service::commands_service_with_history(
        history,
        Arc::new(EmptySessionService),
    );
    let commands = Arc::new(commands);

    let mounted = Rc::new(RefCell::new(None));
    let mounted_view = mounted.clone();
    let commands_for_view = commands.clone();
    let executor_for_view = executor.clone();
    let (_, visual) = app.add_window_view(move |window, cx| {
        let view = cx.new(|cx| LogsView::new(commands_for_view, executor_for_view, window, cx));
        *mounted_view.borrow_mut() = Some(view.clone());
        gpui_kit::base::Root::new(view, window, cx)
    });
    let view = mounted
        .borrow_mut()
        .take()
        .expect("LogsView window fixture mounted");

    let target = logs_target(
        SessionTarget::Local(LocalSessionTarget {
            program: OsString::from("sh"),
            args: Vec::new(),
            working_directory: None,
            environment: BTreeMap::new(),
        }),
        "session-logs-stale",
        "pane-logs-stale",
    );

    // First, create two identifiable old lines. This ensures that the subsequent “invisible” status isn’t caused by false passes due to empty fixtures.
    visual.update(|_, app| {
        view.update(app, |view, cx| {
            view.set_active(true, cx);
            view.set_target(Some(target), cx);
        });
    });
    wait_until(&runtime, visual, "initial A rows", |visual| {
        visual.update(|_, app| {
            let logs = view.read(app);
            !logs.loading && history_calls.load(Ordering::Acquire) >= 1
        })
    });
    draw_logs(visual);
    visual.update(|_, app| {
        let logs = view.read(app);
        assert_eq!(logs.displayed_entries().len(), 2);
        assert!(logs.history_snapshot_is_current());
    });
    assert!(
        visual
            .debug_bounds("rr-logs-row-history-entry-a1")
            .is_some(),
        "initial first row should be rendered"
    );
    assert!(
        visual
            .debug_bounds("rr-logs-copy-history-entry-a1")
            .is_some()
    );
    assert!(
        visual
            .debug_bounds("rr-logs-fill-history-entry-a1")
            .is_some()
    );
    assert!(visual.debug_bounds("rr-logs-clear-enabled").is_some());

    // New filtering in progress: The old rows are still in memory, but all features such as display, actions, cleanup, and pagination must be disabled.
    visual.update(|_, app| {
        view.update(app, |view, cx| view.set_query("b".to_owned(), cx));
    });
    wait_until(&runtime, visual, "filter waiting", |_| {
        history_calls.load(Ordering::Acquire) >= 2
    });
    draw_logs(visual);
    visual.update(|_, app| {
        let logs = view.read(app);
        assert!(logs.loading);
        assert_eq!(logs.entries.len(), 2);
        assert_eq!(logs.displayed_entries().len(), 0);
        assert!(!logs.history_snapshot_is_current());
        assert_eq!(logs.page, 1);
    });
    // The old snapshot cannot be copied/paged; the gate is verified using state side effects, without touching the actual clipboard.
    visual.update(|_, app| {
        view.update(app, |view, cx| {
            assert!(view.status.is_none());
            view.copy_entry("history-entry-a1", cx);
            assert!(view.status.is_none());
            view.set_page(2, cx);
            assert_eq!(view.page, 1);
        });
    });
    for (row, copy) in [
        (
            "rr-logs-row-history-entry-a1",
            "rr-logs-copy-history-entry-a1",
        ),
        (
            "rr-logs-row-history-entry-a2",
            "rr-logs-copy-history-entry-a2",
        ),
        (
            "rr-logs-row-history-entry-b1",
            "rr-logs-copy-history-entry-b1",
        ),
        (
            "rr-logs-row-history-entry-b2",
            "rr-logs-copy-history-entry-b2",
        ),
    ] {
        assert!(visual.debug_bounds(row).is_none());
        assert!(visual.debug_bounds(copy).is_none());
    }
    assert_eq!(
        rendered_count_label(visual).as_deref(),
        Some(unknown_count_aria_label().as_str())
    );
    assert!(visual.debug_bounds("rr-logs-pagination").is_none());
    assert!(visual.debug_bounds("rr-logs-clear-disabled").is_some());
    assert!(visual.debug_bounds("rr-logs-empty").is_none());

    // Only after the new filter is successfully applied will the data be replaced with row B, and the corresponding actions/cleanup processes will be resumed.
    filter_gate.add_permits(1);
    wait_until(&runtime, visual, "filter B success", |visual| {
        visual.update(|_, app| {
            let logs = view.read(app);
            !logs.loading && history_calls.load(Ordering::Acquire) >= 2
        })
    });
    draw_logs(visual);
    visual.update(|_, app| {
        let logs = view.read(app);
        assert_eq!(logs.displayed_entries().len(), 2);
        assert!(logs.history_snapshot_is_current());
    });
    assert!(
        visual
            .debug_bounds("rr-logs-row-history-entry-b1")
            .is_some()
    );
    assert!(
        visual
            .debug_bounds("rr-logs-row-history-entry-a1")
            .is_none()
    );
    assert!(
        visual
            .debug_bounds("rr-logs-copy-history-entry-b1")
            .is_some()
    );
    assert!(visual.debug_bounds("rr-logs-clear-enabled").is_some());
    assert_ne!(
        rendered_count_label(visual).as_deref(),
        Some(unknown_count_aria_label().as_str())
    );

    // New filter selection failed: The old B-row entries are still in memory, but the current key does not match them. As a result, they cannot be displayed or any actions can’t be performed on them.
    visual.update(|_, app| {
        view.update(app, |view, cx| view.set_query("fail".to_owned(), cx));
    });
    wait_until(&runtime, visual, "filter failure", |visual| {
        visual.update(|_, app| {
            let logs = view.read(app);
            !logs.loading && logs.error.is_some() && history_calls.load(Ordering::Acquire) >= 3
        })
    });
    draw_logs(visual);
    visual.update(|_, app| {
        let logs = view.read(app);
        assert_eq!(logs.entries.len(), 2);
        assert_eq!(logs.displayed_entries().len(), 0);
        assert!(!logs.history_snapshot_is_current());
    });
    visual.update(|_, app| {
        view.update(app, |view, cx| {
            assert!(view.status.is_none());
            view.copy_entry("history-entry-b1", cx);
            assert!(view.status.is_none());
        });
    });
    assert!(
        visual
            .debug_bounds("rr-logs-row-history-entry-b1")
            .is_none()
    );
    assert!(
        visual
            .debug_bounds("rr-logs-copy-history-entry-b1")
            .is_none()
    );
    assert_eq!(
        rendered_count_label(visual).as_deref(),
        Some(unknown_count_aria_label().as_str())
    );
    assert!(visual.debug_bounds("rr-logs-pagination").is_none());
    assert!(visual.debug_bounds("rr-logs-clear-disabled").is_some());

    // The retry wait still does not display the previous results. The current filtering results will only be displayed after a successful attempt.
    visual.update(|_, app| {
        view.update(app, |view, cx| view.reload_history(cx));
    });
    wait_until(&runtime, visual, "retry waiting", |_| {
        history_calls.load(Ordering::Acquire) >= 4
    });
    draw_logs(visual);
    visual.update(|_, app| {
        let logs = view.read(app);
        assert!(logs.loading);
        assert_eq!(logs.displayed_entries().len(), 0);
        assert!(!logs.history_snapshot_is_current());
    });
    assert!(
        visual
            .debug_bounds("rr-logs-row-history-entry-b1")
            .is_none()
    );
    assert!(visual.debug_bounds("rr-logs-clear-disabled").is_some());

    retry_gate.add_permits(1);
    wait_until(&runtime, visual, "retry success", |visual| {
        visual.update(|_, app| {
            let logs = view.read(app);
            !logs.loading && history_calls.load(Ordering::Acquire) >= 4
        })
    });
    draw_logs(visual);
    visual.update(|_, app| {
        let logs = view.read(app);
        assert_eq!(logs.displayed_entries().len(), 2);
        assert!(logs.history_snapshot_is_current());
    });
    assert!(
        visual
            .debug_bounds("rr-logs-row-history-entry-b1")
            .is_some()
    );
    assert!(
        visual
            .debug_bounds("rr-logs-copy-history-entry-b1")
            .is_some()
    );
    assert!(visual.debug_bounds("rr-logs-clear-enabled").is_some());

    // Same filtering and refreshing mechanism: Trusted rows remain visible, with the only indication of activity being the busy state of the refresh button.
    visual.update(|_, app| {
        view.update(app, |view, cx| view.reload_history(cx));
    });
    wait_until(&runtime, visual, "same-filter refresh waiting", |_| {
        history_calls.load(Ordering::Acquire) >= 5
    });
    draw_logs(visual);
    visual.update(|_, app| {
        let logs = view.read(app);
        assert!(logs.loading);
        assert!(logs.history_snapshot_is_current());
        assert_eq!(logs.displayed_entries().len(), 2);
    });
    assert!(
        visual
            .debug_bounds("rr-logs-row-history-entry-b1")
            .is_some(),
        "same-filter refresh keeps the trusted rows"
    );
    assert!(
        visual
            .debug_bounds("rr-logs-copy-history-entry-b1")
            .is_some()
    );
    assert_ne!(
        rendered_count_label(visual).as_deref(),
        Some(unknown_count_aria_label().as_str())
    );

    refresh_gate.add_permits(1);
    wait_until(&runtime, visual, "same-filter refresh success", |visual| {
        visual.update(|_, app| {
            let logs = view.read(app);
            !logs.loading && history_calls.load(Ordering::Acquire) >= 5
        })
    });
    draw_logs(visual);
    assert!(
        visual
            .debug_bounds("rr-logs-row-history-entry-b1")
            .is_some()
    );
    assert!(visual.debug_bounds("rr-logs-clear-enabled").is_some());
}

/// After establishing the baseline and selecting the target, only when the first successful result
/// is achieved will the actual process begin. All updates related to the target only involve
/// modifying reliable data, without reverting the list back to its previous state. The system’s
/// animation effects are designed to be tested in a controlled environment, avoiding any reliance
/// on current Windows desktop settings.
///
/// @author kongweiguang
#[gpui_kit::test]
fn visible_target_change_starts_one_entrance_and_refresh_does_not_replay(app: &mut TestAppContext) {
    app.update(gpui_kit::init);
    app.update(|app| app.set_reduce_motion(false));
    let runtime = Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("test runtime");
    let executor = ApplicationTaskExecutor::new(runtime.handle().clone());
    let history_calls = Arc::new(AtomicUsize::new(0));
    let b_gate = Arc::new(Semaphore::new(0));
    let history = Arc::new(ScriptedHistory {
        calls: history_calls.clone(),
        gates: BTreeMap::from([(1, b_gate.clone())]),
        replies: vec![
            ScriptedReply::EntryA,
            ScriptedReply::EntriesB,
            ScriptedReply::EntriesB,
        ],
    });
    let (commands, _catalog_calls) = root_commands_service::commands_service_with_history(
        history,
        Arc::new(EmptySessionService),
    );
    let commands = Arc::new(commands);

    let mounted = Rc::new(RefCell::new(None));
    let mounted_view = mounted.clone();
    let commands_for_view = commands.clone();
    let executor_for_view = executor.clone();
    let (_, visual) = app.add_window_view(move |window, cx| {
        let view = cx.new(|cx| LogsView::new(commands_for_view, executor_for_view, window, cx));
        *mounted_view.borrow_mut() = Some(view.clone());
        gpui_kit::base::Root::new(view, window, cx)
    });
    let view = mounted
        .borrow_mut()
        .take()
        .expect("LogsView window fixture mounted");

    let target_a = logs_target(
        SessionTarget::Local(LocalSessionTarget {
            program: OsString::from("sh"),
            args: Vec::new(),
            working_directory: None,
            environment: BTreeMap::new(),
        }),
        "session-logs-visible-a",
        "pane-logs-visible-a",
    );
    let target_b = logs_target(
        SessionTarget::Telnet(TelnetSessionTarget {
            host: "logs-visible-b.example.test".to_owned(),
            port: 23,
        }),
        "session-logs-visible-b",
        "pane-logs-visible-b",
    );

    // The first screen only establishes the baseline structure, without any actual content being displayed.
    visual.update(|_, app| {
        view.update(app, |view, cx| {
            view.set_motion_allowed_for_test(true);
            view.set_active(true, cx);
            view.set_target(Some(target_a), cx);
        });
    });
    wait_until(&runtime, visual, "visible baseline", |visual| {
        visual.update(|_, app| {
            let logs = view.read(app);
            !logs.loading && history_calls.load(Ordering::Acquire) >= 1
        })
    });
    visual.update(|_, app| {
        let logs = view.read(app);
        assert_eq!(logs.telemetry().started_entrances, 0);
        assert!(!logs.data_entrance.awaiting_result());
        assert!(logs.history_snapshot_is_current());
    });

    // Choose a truly different goal: Wait for real results before taking action, only initiating the process when success is visible.
    visual.update(|_, app| {
        view.update(app, |view, cx| view.set_target(Some(target_b), cx));
    });
    visual.update(|_, app| {
        assert!(
            view.read(app).data_entrance.awaiting_result(),
            "a real target change must arm exactly one entrance"
        );
    });
    wait_until(&runtime, visual, "target B read started", |_| {
        history_calls.load(Ordering::Acquire) >= 2
    });
    b_gate.add_permits(1);
    wait_until(&runtime, visual, "visible B success", |visual| {
        visual.update(|_, app| {
            let logs = view.read(app);
            !logs.loading && history_calls.load(Ordering::Acquire) >= 2
        })
    });
    visual.update(|_, app| {
        let logs = view.read(app);
        assert!(logs.error.is_none());
        assert_eq!(logs.displayed_entries().len(), 2);
        assert!(logs.history_snapshot_is_current());
        assert_eq!(
            logs.telemetry().started_entrances,
            1,
            "the first visible result of the new target must start one entrance"
        );
        assert!(!logs.data_entrance.awaiting_result());
    });

    // Even though the target is updated with reliable information, it still cannot be used to restart the entry process.
    visual.update(|_, app| {
        view.update(app, |view, cx| view.reload_history(cx));
    });
    wait_until(&runtime, visual, "same-target refresh", |visual| {
        visual.update(|_, app| {
            let logs = view.read(app);
            !logs.loading && history_calls.load(Ordering::Acquire) >= 3
        })
    });
    visual.update(|_, app| {
        let logs = view.read(app);
        assert!(logs.error.is_none());
        assert!(logs.history_snapshot_is_current());
        assert_eq!(
            logs.telemetry().started_entrances,
            1,
            "an ordinary same-target refresh must not replay the entrance"
        );
        assert!(!logs.data_entrance.awaiting_result());
    });
}

/// Only the changes in details are shown; the actual historical identity remains unchanged: no rereading, unreliable snapshots, and the count and rows remain the same.
///
/// @author kongweiguang
#[gpui_kit::test]
fn detail_only_target_update_keeps_trusted_snapshot_without_reading(app: &mut TestAppContext) {
    app.update(gpui_kit::init);
    let runtime = Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("test runtime");
    let executor = ApplicationTaskExecutor::new(runtime.handle().clone());
    let history_calls = Arc::new(AtomicUsize::new(0));
    let history = Arc::new(ScriptedHistory {
        calls: history_calls.clone(),
        gates: BTreeMap::new(),
        replies: vec![ScriptedReply::EntryA],
    });
    let (commands, _catalog_calls) = root_commands_service::commands_service_with_history(
        history,
        Arc::new(EmptySessionService),
    );
    let commands = Arc::new(commands);

    let mounted = Rc::new(RefCell::new(None));
    let mounted_view = mounted.clone();
    let commands_for_view = commands.clone();
    let executor_for_view = executor.clone();
    let (_, visual) = app.add_window_view(move |window, cx| {
        let view = cx.new(|cx| LogsView::new(commands_for_view, executor_for_view, window, cx));
        *mounted_view.borrow_mut() = Some(view.clone());
        gpui_kit::base::Root::new(view, window, cx)
    });
    let view = mounted
        .borrow_mut()
        .take()
        .expect("LogsView window fixture mounted");

    let pane_id = PaneId::parse("pane-logs-detail").expect("valid pane identity");
    let target = logs_target(
        SessionTarget::Local(LocalSessionTarget {
            program: OsString::from("sh"),
            args: Vec::new(),
            working_directory: None,
            environment: BTreeMap::new(),
        }),
        "session-logs-detail",
        "pane-logs-detail",
    );
    let renamed = target
        .clone()
        .with_pane_detail(&pane_id, "Renamed pane title".to_owned());
    assert_eq!(
        renamed, target,
        "detail must not change the history identity"
    );
    assert_eq!(renamed.detail(), "Renamed pane title");

    visual.update(|_, app| {
        view.update(app, |view, cx| {
            view.set_active(true, cx);
            view.set_target(Some(target), cx);
        });
    });
    wait_until(&runtime, visual, "detail baseline", |visual| {
        visual.update(|_, app| {
            let logs = view.read(app);
            !logs.loading && history_calls.load(Ordering::Acquire) >= 1
        })
    });
    draw_logs(visual);
    assert_eq!(rendered_count_label(visual).as_deref(), Some("1-1 / 1"));
    let reads_before_detail = history_calls.load(Ordering::Acquire);

    visual.update(|_, app| {
        view.update(app, |view, cx| view.set_target(Some(renamed), cx));
    });
    // Only detailed information should be used to initiate new requests. Give the controlled runtime a chance to make real progress, rather than relying solely on GPUI to avoid false conclusions like “no data read”.
    visual.run_until_parked();
    runtime.block_on(tokio::task::yield_now());
    visual.run_until_parked();
    visual.update(|_, app| {
        let logs = view.read(app);
        assert_eq!(
            history_calls.load(Ordering::Acquire),
            reads_before_detail,
            "a detail-only update must not issue another history read"
        );
        assert!(!logs.loading);
        assert!(logs.error.is_none());
        assert!(logs.history_snapshot_is_current());
        assert_eq!(logs.displayed_entries().len(), 1);
        assert_eq!(
            logs.target.as_ref().map(LogsTarget::detail),
            Some("Renamed pane title")
        );
    });
    draw_logs(visual);
    assert_eq!(
        rendered_count_label(visual).as_deref(),
        Some("1-1 / 1"),
        "the trusted range must survive a detail-only target update"
    );
    assert!(
        visual.debug_bounds("rr-logs-row-history-entry-a").is_some(),
        "the trusted row must stay visible after a detail-only update"
    );
}

/// After generation A is suspended and B is successful, A can be released. The old receipt must be
/// rejected by the generation and target verification. The row, count, target, and trusted snapshot
/// of B cannot be overwritten.
///
/// @author kongweiguang
#[gpui_kit::test]
fn stale_previous_target_response_cannot_replace_current_rows_count_or_target(
    app: &mut TestAppContext,
) {
    app.update(gpui_kit::init);
    let runtime = Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("test runtime");
    let executor = ApplicationTaskExecutor::new(runtime.handle().clone());
    let history_calls = Arc::new(AtomicUsize::new(0));
    let a_gate = Arc::new(Semaphore::new(0));
    let b_gate = Arc::new(Semaphore::new(0));
    let history = Arc::new(ScriptedHistory {
        calls: history_calls.clone(),
        gates: BTreeMap::from([(0, a_gate.clone()), (1, b_gate.clone())]),
        replies: vec![ScriptedReply::EntriesA, ScriptedReply::EntriesB],
    });
    let (commands, _catalog_calls) = root_commands_service::commands_service_with_history(
        history,
        Arc::new(EmptySessionService),
    );
    let commands = Arc::new(commands);

    let mounted = Rc::new(RefCell::new(None));
    let mounted_view = mounted.clone();
    let commands_for_view = commands.clone();
    let executor_for_view = executor.clone();
    let (_, visual) = app.add_window_view(move |window, cx| {
        let view = cx.new(|cx| LogsView::new(commands_for_view, executor_for_view, window, cx));
        *mounted_view.borrow_mut() = Some(view.clone());
        gpui_kit::base::Root::new(view, window, cx)
    });
    let view = mounted
        .borrow_mut()
        .take()
        .expect("LogsView window fixture mounted");

    let target_a = logs_target(
        SessionTarget::Local(LocalSessionTarget {
            program: OsString::from("sh"),
            args: Vec::new(),
            working_directory: None,
            environment: BTreeMap::new(),
        }),
        "session-logs-stale-a",
        "pane-logs-stale-a",
    );
    let target_b = logs_target(
        SessionTarget::Telnet(TelnetSessionTarget {
            host: "logs-stale-b.example.test".to_owned(),
            port: 23,
        }),
        "session-logs-stale-b",
        "pane-logs-stale-b",
    );

    // The A request has successfully entered the repository and is now pending processing.
    visual.update(|_, app| {
        view.update(app, |view, cx| {
            view.set_active(true, cx);
            view.set_target(Some(target_a), cx);
        });
    });
    wait_until(&runtime, visual, "A request gated", |_| {
        history_calls.load(Ordering::Acquire) >= 1
    });
    visual.update(|_, app| assert!(view.read(app).loading));

    // After cutting to point B, B succeeds first. At this point, A is still stuck in the gated state.
    visual.update(|_, app| {
        view.update(app, |view, cx| view.set_target(Some(target_b.clone()), cx));
    });
    wait_until(&runtime, visual, "B request gated", |_| {
        history_calls.load(Ordering::Acquire) >= 2
    });
    b_gate.add_permits(1);
    wait_until(&runtime, visual, "B success", |visual| {
        visual.update(|_, app| {
            let logs = view.read(app);
            !logs.loading && history_calls.load(Ordering::Acquire) >= 2
        })
    });
    draw_logs(visual);
    visual.update(|_, app| {
        let logs = view.read(app);
        assert!(logs.error.is_none());
        assert!(logs.history_snapshot_is_current());
        assert_eq!(logs.target.as_ref(), Some(&target_b));
        assert_eq!(logs.displayed_entries().len(), 2);
        assert_eq!(
            logs.displayed_entries()
                .iter()
                .map(|entry| entry.command.as_str())
                .collect::<Vec<_>>(),
            vec!["b-command-1", "b-command-2"]
        );
    });
    assert!(
        visual
            .debug_bounds("rr-logs-row-history-entry-b1")
            .is_some()
    );
    assert_eq!(rendered_count_label(visual).as_deref(), Some("1-2 / 2"));

    // Release the old receipt of A. It is necessary to wait until the rejection count actually
    // increases, indicating that the old receipt has entered the `!response_is_current` branch,
    // rather than being a false pass under fixed pump counts. If the timeout occurs, it will be
    // considered a failure, and no infinite waiting will be allowed.
    let reads_before_release = history_calls.load(Ordering::Acquire);
    a_gate.add_permits(1);
    wait_until(&runtime, visual, "stale A receipt rejected", |visual| {
        visual.update(|_, app| view.read(app).telemetry().stale_responses_rejected >= 1)
    });
    // After rejecting the branch, try advancing a few more times to ensure that any delayed state updates are not overwritten in the next callback.
    for _ in 0..4 {
        visual.run_until_parked();
        runtime.block_on(tokio::task::yield_now());
    }
    draw_logs(visual);
    visual.update(|_, app| {
        let logs = view.read(app);
        assert!(!logs.loading);
        assert!(logs.error.is_none());
        assert!(logs.history_snapshot_is_current());
        assert_eq!(logs.target.as_ref(), Some(&target_b));
        assert_eq!(logs.displayed_entries().len(), 2);
        assert_eq!(
            logs.displayed_entries()
                .iter()
                .map(|entry| entry.command.as_str())
                .collect::<Vec<_>>(),
            vec!["b-command-1", "b-command-2"]
        );
        assert_eq!(
            history_calls.load(Ordering::Acquire),
            reads_before_release,
            "a stale receipt must not start another read"
        );
        assert_eq!(
            logs.telemetry().stale_responses_rejected,
            1,
            "exactly the released A receipt should be rejected; B stays current"
        );
    });
    assert!(
        visual
            .debug_bounds("rr-logs-row-history-entry-b1")
            .is_some()
    );
    assert!(
        visual
            .debug_bounds("rr-logs-row-history-entry-a1")
            .is_none()
    );
    assert_eq!(rendered_count_label(visual).as_deref(), Some("1-2 / 2"));
}

/// Reducing animation effects within the application means that even if system-related animations are allowed, they will not be triggered. Additionally, no waiting window will be displayed during this process.
///
/// @author kongweiguang
#[gpui_kit::test]
fn reduce_motion_target_success_does_not_start_entrance(app: &mut TestAppContext) {
    app.update(gpui_kit::init);
    app.update(|app| app.set_reduce_motion(true));
    let runtime = Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("test runtime");
    let executor = ApplicationTaskExecutor::new(runtime.handle().clone());
    let history_calls = Arc::new(AtomicUsize::new(0));
    let b_gate = Arc::new(Semaphore::new(0));
    let history = Arc::new(ScriptedHistory {
        calls: history_calls.clone(),
        gates: BTreeMap::from([(1, b_gate.clone())]),
        replies: vec![ScriptedReply::EntryA, ScriptedReply::Empty],
    });
    let (commands, _catalog_calls) = root_commands_service::commands_service_with_history(
        history,
        Arc::new(EmptySessionService),
    );
    let commands = Arc::new(commands);

    let mounted = Rc::new(RefCell::new(None));
    let mounted_view = mounted.clone();
    let commands_for_view = commands.clone();
    let executor_for_view = executor.clone();
    let (_, visual) = app.add_window_view(move |window, cx| {
        let view = cx.new(|cx| LogsView::new(commands_for_view, executor_for_view, window, cx));
        *mounted_view.borrow_mut() = Some(view.clone());
        gpui_kit::base::Root::new(view, window, cx)
    });
    let view = mounted
        .borrow_mut()
        .take()
        .expect("LogsView window fixture mounted");

    let target_a = logs_target(
        SessionTarget::Local(LocalSessionTarget {
            program: OsString::from("sh"),
            args: Vec::new(),
            working_directory: None,
            environment: BTreeMap::new(),
        }),
        "session-logs-reduce-a",
        "pane-logs-reduce-a",
    );
    let target_b = logs_target(
        SessionTarget::Telnet(TelnetSessionTarget {
            host: "logs-reduce-b.example.test".to_owned(),
            port: 23,
        }),
        "session-logs-reduce-b",
        "pane-logs-reduce-b",
    );

    visual.update(|_, app| {
        view.update(app, |view, cx| {
            view.set_motion_allowed_for_test(true);
            view.set_active(true, cx);
            view.set_target(Some(target_a), cx);
        });
    });
    wait_until(&runtime, visual, "reduce baseline", |visual| {
        visual.update(|_, app| {
            let logs = view.read(app);
            !logs.loading && history_calls.load(Ordering::Acquire) >= 1
        })
    });
    visual.update(|_, app| {
        view.update(app, |view, cx| view.set_target(Some(target_b), cx));
    });
    wait_until(&runtime, visual, "reduce target read", |_| {
        history_calls.load(Ordering::Acquire) >= 2
    });
    // B is still waiting for the actual result: At this point, it must be in the armed state, and
    // the cached conclusion during binding should indicate that it is not allowed. Only then can
    // the successful “no startup” indicate that the reduce_motion gate has taken effect, rather
    // than simply not waiting for a window.
    visual.update(|_, app| {
        let logs = view.read(app);
        assert!(
            logs.data_entrance.awaiting_result(),
            "B must be armed while its result is still pending"
        );
        assert!(
            !logs.data_entrance.allows_motion(),
            "reduce motion must be cached as disallowed at target-change time"
        );
    });
    b_gate.add_permits(1);
    wait_until(&runtime, visual, "reduce target success", |visual| {
        visual.update(|_, app| {
            let logs = view.read(app);
            !logs.loading && history_calls.load(Ordering::Acquire) >= 2
        })
    });
    visual.update(|_, app| {
        let logs = view.read(app);
        let now = Instant::now();
        assert!(logs.error.is_none());
        assert!(!logs.data_entrance.awaiting_result());
        assert_eq!(
            logs.telemetry().started_entrances, 0,
            "reduce motion must suppress the entrance even when the injected system preference allows it"
        );
        assert!(!logs.data_entrance.is_running(now));
        assert_eq!(logs.data_entrance.opacity(now), 1.0);
    });
}

/// After deletion, the subsequent authoritative read-back cannot clear the confirmation status.
/// Both success and cleared success statuses must be retained until the user initiates a new
/// interaction or switches to a different target. The successful background read-back only updates
/// the list.
///
/// @author kongweiguang
#[gpui_kit::test]
fn mutation_success_confirmation_survives_authoritative_reload(app: &mut TestAppContext) {
    app.update(gpui_kit::init);
    let runtime = Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("test runtime");
    let executor = ApplicationTaskExecutor::new(runtime.handle().clone());
    let list_calls = Arc::new(AtomicUsize::new(0));
    let delete_calls = Arc::new(AtomicUsize::new(0));
    let clear_calls = Arc::new(AtomicUsize::new(0));
    let reload_gate = Arc::new(Semaphore::new(0));
    let pane = PaneId::parse("pane-logs-mutation").expect("valid pane identity");
    let history = Arc::new(ScriptedMutationHistory {
        list_calls: list_calls.clone(),
        delete_calls: delete_calls.clone(),
        clear_calls: clear_calls.clone(),
        // The first read-back after a successful write operation stops at the gate control. First,
        // it verifies that the waiting period has not expired; then, once the gate control is
        // released and confirmed to have persisted to disk, it will not be cleared again.
        gate_list_call: Some(1),
        gate: Some(reload_gate.clone()),
        fail_list_call: None,
        delete_gate: None,
        entries: mutation_entries(&pane),
        delete_result: Ok(true),
        clear_result: Ok(2),
    });
    let (commands, _catalog_calls) = root_commands_service::commands_service_with_history(
        history,
        Arc::new(EmptySessionService),
    );
    let (view, visual) = mount_logs_view(app, Arc::new(commands), executor);
    let target = local_logs_target("session-logs-mutation", "pane-logs-mutation");

    visual.update(|_, app| {
        view.update(app, |view, cx| {
            view.set_active(true, cx);
            view.set_target(Some(target), cx);
        });
    });
    wait_until(&runtime, visual, "mutation baseline", |visual| {
        visual.update(|_, app| {
            let logs = view.read(app);
            !logs.loading && list_calls.load(Ordering::Acquire) >= 1
        })
    });
    visual.update(|_, app| {
        let logs = view.read(app);
        assert!(logs.history_snapshot_is_current());
        assert_eq!(logs.displayed_entries().len(), 2);
        assert!(logs.status.is_none());
    });

    // Deletion successful: Confirm to write immediately. If the authoritative read-back is still enabled, a prompt will appear asking whether it must remain visible.
    visual.update(|_, app| {
        view.update(app, |view, cx| view.delete_entry("history-entry-a1", cx));
    });
    wait_until(&runtime, visual, "delete started", |_| {
        delete_calls.load(Ordering::Acquire) >= 1 && list_calls.load(Ordering::Acquire) >= 2
    });
    draw_logs(visual);
    visual.update(|_, app| {
        let logs = view.read(app);
        assert!(logs.loading, "mutation reload should still be pending");
        assert_eq!(
            logs.status.as_deref(),
            Some(crate::locale::text("历史记录已删除", "History entry deleted").as_ref()),
            "the delete confirmation must survive the in-flight authoritative reload"
        );
    });

    // Read-back succeeded and persisted to disk: The list has been replaced by an authoritative version, but it cannot be erased with the same result.
    reload_gate.add_permits(1);
    wait_until(&runtime, visual, "delete reload settled", |visual| {
        visual.update(|_, app| {
            let logs = view.read(app);
            !logs.loading && list_calls.load(Ordering::Acquire) >= 2
        })
    });
    draw_logs(visual);
    visual.update(|_, app| {
        let logs = view.read(app);
        assert!(logs.error.is_none());
        assert_eq!(
            logs.status.as_deref(),
            Some(crate::locale::text("历史记录已删除", "History entry deleted").as_ref()),
            "a successful authoritative reload must not clear the delete confirmation"
        );
    });
    assert!(visual.debug_bounds("rr-logs-action-status").is_some());

    // The persistence to disk process is successful, but a prompt is still displayed. No gatekeeping is required here; the persistence to disk process is completed immediately after verification.
    visual.update(|_, app| {
        view.update(app, |view, cx| view.clear_history(cx));
    });
    wait_until(&runtime, visual, "clear settled", |visual| {
        visual.update(|_, app| {
            let logs = view.read(app);
            !logs.loading && clear_calls.load(Ordering::Acquire) >= 1
        })
    });
    draw_logs(visual);
    visual.update(|_, app| {
        let logs = view.read(app);
        assert!(logs.error.is_none());
        assert_eq!(
            logs.status.as_deref(),
            Some(crate::locale::text("已清理 2 条历史记录", "Cleared 2 history entries").as_ref()),
            "a successful clear confirmation must survive the authoritative reload"
        );
    });
    assert!(visual.debug_bounds("rr-logs-action-status").is_some());
}

/// Deleting and then returning “no longer exist” still results in an authoritative outcome. This confirmation cannot be cleared by a subsequent read-back.
///
/// @author kongweiguang
#[gpui_kit::test]
fn missing_entry_confirmation_survives_authoritative_reload(app: &mut TestAppContext) {
    app.update(gpui_kit::init);
    let runtime = Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("test runtime");
    let executor = ApplicationTaskExecutor::new(runtime.handle().clone());
    let list_calls = Arc::new(AtomicUsize::new(0));
    let delete_calls = Arc::new(AtomicUsize::new(0));
    let pane = PaneId::parse("pane-logs-missing").expect("valid pane identity");
    let history = Arc::new(ScriptedMutationHistory {
        list_calls: list_calls.clone(),
        delete_calls: delete_calls.clone(),
        clear_calls: Arc::new(AtomicUsize::new(0)),
        gate_list_call: None,
        gate: None,
        fail_list_call: None,
        delete_gate: None,
        entries: mutation_entries(&pane),
        delete_result: Ok(false),
        clear_result: Ok(0),
    });
    let (commands, _catalog_calls) = root_commands_service::commands_service_with_history(
        history,
        Arc::new(EmptySessionService),
    );
    let (view, visual) = mount_logs_view(app, Arc::new(commands), executor);
    let target = local_logs_target("session-logs-missing", "pane-logs-missing");

    visual.update(|_, app| {
        view.update(app, |view, cx| {
            view.set_active(true, cx);
            view.set_target(Some(target), cx);
        });
    });
    wait_until(&runtime, visual, "missing baseline", |visual| {
        visual.update(|_, app| {
            let logs = view.read(app);
            !logs.loading && list_calls.load(Ordering::Acquire) >= 1
        })
    });
    visual.update(|_, app| {
        view.update(app, |view, cx| view.delete_entry("history-entry-a1", cx));
    });
    wait_until(&runtime, visual, "missing delete reload", |visual| {
        visual.update(|_, app| {
            let logs = view.read(app);
            !logs.loading
                && delete_calls.load(Ordering::Acquire) >= 1
                && list_calls.load(Ordering::Acquire) >= 2
        })
    });
    draw_logs(visual);
    visual.update(|_, app| {
        let logs = view.read(app);
        assert!(logs.error.is_none());
        assert_eq!(
            logs.status.as_deref(),
            Some(
                crate::locale::text("历史记录已不存在", "History entry no longer exists").as_ref()
            ),
            "the already-missing confirmation must survive the authoritative reload"
        );
    });
    assert!(visual.debug_bounds("rr-logs-action-status").is_some());
}

/// The read-back failed due to lack of authority; this error cannot be masked by old confirmations. When an error occurs, the confirmation must be invalidated to prevent users from mistakenly thinking that the list has been verified.
///
/// @author kongweiguang
#[gpui_kit::test]
fn mutation_confirmation_is_cleared_when_authoritative_reload_fails(app: &mut TestAppContext) {
    app.update(gpui_kit::init);
    let runtime = Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("test runtime");
    let executor = ApplicationTaskExecutor::new(runtime.handle().clone());
    let list_calls = Arc::new(AtomicUsize::new(0));
    let delete_calls = Arc::new(AtomicUsize::new(0));
    let pane = PaneId::parse("pane-logs-reload-fail").expect("valid pane identity");
    let history = Arc::new(ScriptedMutationHistory {
        list_calls: list_calls.clone(),
        delete_calls: delete_calls.clone(),
        clear_calls: Arc::new(AtomicUsize::new(0)),
        gate_list_call: None,
        gate: None,
        // The first read-back after the write operation failed, locking the boundary marked as "failure must be replaced and confirmed".
        fail_list_call: Some(1),
        delete_gate: None,
        entries: mutation_entries(&pane),
        delete_result: Ok(true),
        clear_result: Ok(0),
    });
    let (commands, _catalog_calls) = root_commands_service::commands_service_with_history(
        history,
        Arc::new(EmptySessionService),
    );
    let (view, visual) = mount_logs_view(app, Arc::new(commands), executor);
    let target = local_logs_target("session-logs-reload-fail", "pane-logs-reload-fail");

    visual.update(|_, app| {
        view.update(app, |view, cx| {
            view.set_active(true, cx);
            view.set_target(Some(target), cx);
        });
    });
    wait_until(&runtime, visual, "reload-fail baseline", |visual| {
        visual.update(|_, app| {
            let logs = view.read(app);
            !logs.loading && list_calls.load(Ordering::Acquire) >= 1
        })
    });
    visual.update(|_, app| {
        view.update(app, |view, cx| view.delete_entry("history-entry-a1", cx));
    });
    wait_until(&runtime, visual, "reload-fail settled", |visual| {
        visual.update(|_, app| {
            let logs = view.read(app);
            !logs.loading
                && logs.error.is_some()
                && delete_calls.load(Ordering::Acquire) >= 1
                && list_calls.load(Ordering::Acquire) >= 2
        })
    });
    draw_logs(visual);
    visual.update(|_, app| {
        let logs = view.read(app);
        assert!(logs.error.is_some());
        assert!(
            logs.status.is_none(),
            "a failed authoritative reload must not keep the stale confirmation"
        );
    });
    assert!(visual.debug_bounds("rr-logs-action-status").is_none());
}

/// The new search function, source filtering, and target switching all involve new types of
/// interactions. The confirmation for deleting previously retained items must be immediately
/// invalidated; it cannot continue to be displayed within the window waiting for a new query, nor
/// can it affect other targets.
///
/// @author kongweiguang
#[gpui_kit::test]
fn mutation_confirmation_expires_on_new_interaction_and_target_change(app: &mut TestAppContext) {
    app.update(gpui_kit::init);
    let runtime = Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("test runtime");
    let executor = ApplicationTaskExecutor::new(runtime.handle().clone());
    let list_calls = Arc::new(AtomicUsize::new(0));
    let delete_calls = Arc::new(AtomicUsize::new(0));
    let pane = PaneId::parse("pane-logs-expire").expect("valid pane identity");
    let history = Arc::new(ScriptedMutationHistory {
        list_calls: list_calls.clone(),
        delete_calls: delete_calls.clone(),
        clear_calls: Arc::new(AtomicUsize::new(0)),
        gate_list_call: None,
        gate: None,
        fail_list_call: None,
        delete_gate: None,
        entries: mutation_entries(&pane),
        delete_result: Ok(true),
        clear_result: Ok(0),
    });
    let (commands, _catalog_calls) = root_commands_service::commands_service_with_history(
        history,
        Arc::new(EmptySessionService),
    );
    let (view, visual) = mount_logs_view(app, Arc::new(commands), executor);
    let target = local_logs_target("session-logs-expire", "pane-logs-expire");
    let other_target = logs_target(
        SessionTarget::Telnet(TelnetSessionTarget {
            host: "logs-expire-other.example.test".to_owned(),
            port: 23,
        }),
        "session-logs-expire-other",
        "pane-logs-expire-other",
    );

    visual.update(|_, app| {
        view.update(app, |view, cx| {
            view.set_active(true, cx);
            view.set_target(Some(target), cx);
        });
    });
    wait_until(&runtime, visual, "expire baseline", |visual| {
        visual.update(|_, app| {
            let logs = view.read(app);
            !logs.loading && list_calls.load(Ordering::Acquire) >= 1
        })
    });
    visual.update(|_, app| {
        view.update(app, |view, cx| view.delete_entry("history-entry-a1", cx));
    });
    wait_until(&runtime, visual, "expire delete settled", |visual| {
        visual.update(|_, app| {
            let logs = view.read(app);
            !logs.loading && logs.status.is_some() && delete_calls.load(Ordering::Acquire) >= 1
        })
    });

    // New searches: Old confirmations become invalid immediately. For new queries, the “deleted” status cannot be displayed anymore.
    visual.update(|_, app| {
        view.update(app, |view, cx| view.set_query("other".to_owned(), cx));
    });
    visual.update(|_, app| {
        assert!(
            view.read(app).status.is_none(),
            "a new query must invalidate the previous delete confirmation immediately"
        );
    });
    wait_until(&runtime, visual, "expire new query", |visual| {
        visual.update(|_, app| {
            let logs = view.read(app);
            !logs.loading && list_calls.load(Ordering::Acquire) >= 3
        })
    });
    draw_logs(visual);
    visual.update(|_, app| {
        let logs = view.read(app);
        assert!(logs.error.is_none());
        assert!(
            logs.status.is_none(),
            "the completed new query must not resurrect the old confirmation"
        );
    });
    assert!(visual.debug_bounds("rr-logs-action-status").is_none());

    // The target switching mechanism also eliminates the need for any notifications. Previously identified targets cannot appear as targets in another target list.
    visual.update(|_, app| {
        view.update(app, |view, cx| {
            view.set_target(Some(other_target.clone()), cx)
        });
    });
    wait_until(&runtime, visual, "expire other target", |visual| {
        visual.update(|_, app| {
            let logs = view.read(app);
            !logs.loading && logs.target.as_ref() == Some(&other_target)
        })
    });
    draw_logs(visual);
    visual.update(|_, app| {
        let logs = view.read(app);
        assert!(logs.status.is_none());
    });
    assert!(visual.debug_bounds("rr-logs-action-status").is_none());
}

/// The user changed their search method before the receipt was deleted. Even if the deletion is successful, the list still needs to be refreshed. However, the old confirmation cannot be written back into the new interaction.
///
/// @author kongweiguang
#[gpui_kit::test]
fn late_mutation_receipt_does_not_write_back_into_new_interaction(app: &mut TestAppContext) {
    app.update(gpui_kit::init);
    let runtime = Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("test runtime");
    let executor = ApplicationTaskExecutor::new(runtime.handle().clone());
    let list_calls = Arc::new(AtomicUsize::new(0));
    let delete_calls = Arc::new(AtomicUsize::new(0));
    let delete_gate = Arc::new(Semaphore::new(0));
    let pane = PaneId::parse("pane-logs-late").expect("valid pane identity");
    let history = Arc::new(ScriptedMutationHistory {
        list_calls: list_calls.clone(),
        delete_calls: delete_calls.clone(),
        clear_calls: Arc::new(AtomicUsize::new(0)),
        gate_list_call: None,
        gate: None,
        fail_list_call: None,
        delete_gate: Some(delete_gate.clone()),
        entries: mutation_entries(&pane),
        delete_result: Ok(true),
        clear_result: Ok(0),
    });
    let (commands, _catalog_calls) = root_commands_service::commands_service_with_history(
        history,
        Arc::new(EmptySessionService),
    );
    let (view, visual) = mount_logs_view(app, Arc::new(commands), executor);
    let target = local_logs_target("session-logs-late", "pane-logs-late");

    visual.update(|_, app| {
        view.update(app, |view, cx| {
            view.set_active(true, cx);
            view.set_target(Some(target), cx);
        });
    });
    wait_until(&runtime, visual, "late baseline", |visual| {
        visual.update(|_, app| {
            let logs = view.read(app);
            !logs.loading && list_calls.load(Ordering::Acquire) >= 1
        })
    });

    // The deletion request has been sent to the storage system and is now pending. Users can resume searching at any time.
    visual.update(|_, app| {
        view.update(app, |view, cx| view.delete_entry("history-entry-a1", cx));
    });
    wait_until(&runtime, visual, "late delete gated", |_| {
        delete_calls.load(Ordering::Acquire) >= 1
    });
    visual.update(|_, app| {
        view.update(app, |view, cx| view.set_query("late".to_owned(), cx));
    });
    wait_until(&runtime, visual, "late new query settled", |visual| {
        visual.update(|_, app| {
            let logs = view.read(app);
            !logs.loading && list_calls.load(Ordering::Acquire) >= 2
        })
    });
    visual.update(|_, app| {
        let logs = view.read(app);
        assert!(
            logs.status.is_none(),
            "a new query must clear the in-progress delete status"
        );
    });
    let reads_before_receipt = list_calls.load(Ordering::Acquire);

    // Release of delayed receipts: The receipt still triggers an authoritative refresh, but the old “deleted” status cannot be restored to the new interface.
    delete_gate.add_permits(1);
    wait_until(&runtime, visual, "late delete settled", |visual| {
        visual.update(|_, app| {
            let logs = view.read(app);
            !logs.loading && list_calls.load(Ordering::Acquire) > reads_before_receipt
        })
    });
    draw_logs(visual);
    visual.update(|_, app| {
        let logs = view.read(app);
        assert!(
            logs.status.is_none(),
            "a late delete receipt must not resurrect the confirmation in a new interaction"
        );
    });
    assert!(visual.debug_bounds("rr-logs-action-status").is_none());
}

/// Floating instructions originating from non-User sources should not reuse the working directory or host name. It is also important to maintain a stable HostId for easy verification purposes.
///
/// @author kongweiguang
#[test]
fn non_user_history_metadata_tooltip_never_duplicates_cwd_or_host() {
    let host_id = HostId::parse("prod-web-01").expect("valid host identity");
    let host_display_names = HashMap::from([(host_id.clone(), "Prod Web".into())]);

    for source in [
        CommandHistorySource::User,
        CommandHistorySource::Broadcast,
        CommandHistorySource::Snippet,
        CommandHistorySource::Workflow,
        CommandHistorySource::Tool,
    ] {
        let mut entry = history_entry();
        entry.source = source;
        entry.cwd = Some("/srv/app".to_owned());
        entry.created_at = "1800000000".to_owned();

        let (visible, tooltip) = format_history_metadata(&entry, None, &host_display_names);
        assert_eq!(
            visible.matches("/srv/app").count(),
            1,
            "visible metadata must include cwd once for {source:?}: {visible}"
        );
        assert_eq!(
            tooltip.matches("/srv/app").count(),
            1,
            "tooltip must not duplicate cwd for {source:?}: {tooltip}"
        );

        // When there is no CWD, and the host name is displayed, the floating indicator indicates a stable ID. However, the host names cannot be concatenated together to form duplicate IDs.
        entry.cwd = None;
        entry.remote_host_id = Some(host_id.clone());
        let (host_visible, host_tooltip) =
            format_history_metadata(&entry, None, &host_display_names);
        assert_eq!(
            host_visible.matches("Prod Web").count(),
            1,
            "visible metadata must show host name once for {source:?}: {host_visible}"
        );
        assert_eq!(
            host_tooltip.matches("Prod Web").count(),
            1,
            "tooltip must not duplicate host name for {source:?}: {host_tooltip}"
        );
        assert!(
            host_tooltip.contains(host_id.as_str()),
            "tooltip must preserve stable HostId for {source:?}: {host_tooltip}"
        );
    }
}

/// The command workspace's history rows and the prompts for recording should use a unified localization label and local time format. This ensures that the original enumeration or Unix seconds are not disclosed.
///
/// @author kongweiguang
#[test]
fn workspace_history_metadata_formats_localized_labels_and_local_timestamp() {
    let mut entry = history_entry();
    entry.source = CommandHistorySource::Snippet;
    entry.target = CommandHistoryTarget::Ssh;
    entry.cwd = Some("/opt/release".to_owned());
    entry.created_at = "1800000000".to_owned();

    let formatted = history_workspace_metadata(&entry);
    let expected_time = history_timestamp("1800000000");
    assert!(formatted.contains(source_label(CommandHistorySource::Snippet).as_ref()));
    assert!(formatted.contains(target_label(CommandHistoryTarget::Ssh).as_ref()));
    assert!(formatted.contains("/opt/release"));
    assert!(formatted.contains(&expected_time));
    assert!(
        !formatted.contains("1800000000"),
        "raw Unix seconds must not leak into workspace history metadata: {formatted}"
    );

    entry.cwd = Some("   ".to_owned());
    let fallback = history_workspace_metadata(&entry);
    assert!(
        fallback
            .contains(crate::locale::text("工作目录未知", "Working directory unknown").as_ref()),
        "blank cwd should fall back to localized unknown label: {fallback}"
    );

    let cast_tooltip = recording_open_tooltip(
        kerminal_application::sessions::logging::SessionLogFormat::AsciicastV2,
    );
    let log_tooltip = recording_open_tooltip(
        kerminal_application::sessions::logging::SessionLogFormat::PlainText,
    );
    assert!(
        cast_tooltip.contains(".cast"),
        "asciicast tooltip should explain opening raw .cast file: {cast_tooltip}"
    );
    assert_ne!(cast_tooltip, log_tooltip);
}

/// The command to clear the right rail must be confirmed twice. Additionally, the confirmation for the old target becomes invalid immediately after the target is switched. Therefore, it is important not to clear the current terminal accidentally.
///
/// @author kongweiguang
#[gpui_kit::test]
fn clear_history_requires_confirmation_and_rejects_stale_target(app: &mut TestAppContext) {
    app.update(gpui_kit::init);
    let runtime = Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("test runtime");
    let executor = ApplicationTaskExecutor::new(runtime.handle().clone());
    let list_calls = Arc::new(AtomicUsize::new(0));
    let clear_calls = Arc::new(AtomicUsize::new(0));
    let pane = PaneId::parse("pane-logs-clear-confirm").expect("valid pane identity");
    let history = Arc::new(ScriptedMutationHistory {
        list_calls: list_calls.clone(),
        delete_calls: Arc::new(AtomicUsize::new(0)),
        clear_calls: clear_calls.clone(),
        gate_list_call: None,
        gate: None,
        fail_list_call: None,
        delete_gate: None,
        entries: mutation_entries(&pane),
        delete_result: Ok(true),
        clear_result: Ok(2),
    });
    let (commands, _catalog_calls) = root_commands_service::commands_service_with_history(
        history,
        Arc::new(EmptySessionService),
    );
    let (view, visual) = mount_logs_view(app, Arc::new(commands), executor);
    let target_a = local_logs_target("session-logs-clear-a", "pane-logs-clear-confirm");
    let target_b = local_logs_target("session-logs-clear-b", "pane-logs-clear-other");

    visual.update(|_, app| {
        view.update(app, |view, cx| {
            view.set_active(true, cx);
            view.set_target(Some(target_a.clone()), cx);
        });
    });
    wait_until(&runtime, visual, "clear confirm baseline", |visual| {
        visual.update(|_, app| {
            let logs = view.read(app);
            !logs.loading && list_calls.load(Ordering::Acquire) >= 1
        })
    });

    // The confirmation only freezes the target, without immediately triggering a cleanup; after cancellation, it retains 0 cleanup calls.
    let armed = visual
        .update(|_, app| view.update(app, |view, cx| view.arm_clear_history_confirmation(cx)));
    assert_eq!(armed, Some(target_a.clone()));
    assert_eq!(clear_calls.load(Ordering::Acquire), 0);
    visual.update(|_, app| {
        view.update(app, |view, cx| view.cancel_clear_history_confirmation(cx));
    });
    assert_eq!(
        visual.update(|_, app| view.read(app).pending_clear_confirmation.clone()),
        None
    );
    assert_eq!(clear_calls.load(Ordering::Acquire), 0);

    // After confirming again, switch to the new target. The previous target must be automatically invalidated; no new targets should be cleared due to late confirmations.
    let armed = visual
        .update(|_, app| view.update(app, |view, cx| view.arm_clear_history_confirmation(cx)));
    assert_eq!(armed, Some(target_a.clone()));
    visual.update(|_, app| {
        view.update(app, |view, cx| view.set_target(Some(target_b), cx));
    });
    wait_until(&runtime, visual, "target_b loaded", |visual| {
        visual.update(|_, app| {
            let logs = view.read(app);
            !logs.loading && list_calls.load(Ordering::Acquire) >= 2
        })
    });
    let stale_confirmed = visual
        .update(|_, app| view.update(app, |view, cx| view.confirm_clear_history(&target_a, cx)));
    assert!(!stale_confirmed);
    assert_eq!(clear_calls.load(Ordering::Acquire), 0);

    // Only after returning to the original target and confirming that all data has been cleared, will the storage cleanup be executed once.
    visual.update(|_, app| {
        view.update(app, |view, cx| view.set_target(Some(target_a.clone()), cx));
    });
    wait_until(&runtime, visual, "target_a reloaded", |visual| {
        visual.update(|_, app| {
            let logs = view.read(app);
            !logs.loading && list_calls.load(Ordering::Acquire) >= 3
        })
    });
    assert_eq!(
        visual
            .update(|_, app| view.update(app, |view, cx| view.arm_clear_history_confirmation(cx))),
        Some(target_a.clone())
    );
    let confirmed = visual
        .update(|_, app| view.update(app, |view, cx| view.confirm_clear_history(&target_a, cx)));
    assert!(confirmed);
    wait_until(&runtime, visual, "clear confirmed settled", |visual| {
        visual.update(|_, app| {
            let logs = view.read(app);
            !logs.loading && clear_calls.load(Ordering::Acquire) >= 1
        })
    });
    assert_eq!(clear_calls.load(Ordering::Acquire), 1);
}

/// For regular copy/deletion operations, the feedback is stored in a fixed header slot. This ensures that the height of the historical cards or lists remains unchanged, thereby avoiding any issues with pagination calculations.
///
/// @author kongweiguang
#[gpui_kit::test]
fn action_status_keeps_history_card_and_list_bounds_stable(app: &mut TestAppContext) {
    app.update(gpui_kit::init);
    let runtime = Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("test runtime");
    let executor = ApplicationTaskExecutor::new(runtime.handle().clone());
    let list_calls = Arc::new(AtomicUsize::new(0));
    let pane = PaneId::parse("pane-logs-stable").expect("valid pane identity");
    let history = Arc::new(ScriptedMutationHistory {
        list_calls: list_calls.clone(),
        delete_calls: Arc::new(AtomicUsize::new(0)),
        clear_calls: Arc::new(AtomicUsize::new(0)),
        gate_list_call: None,
        gate: None,
        fail_list_call: None,
        delete_gate: None,
        entries: mutation_entries(&pane),
        delete_result: Ok(true),
        clear_result: Ok(2),
    });
    let (commands, _catalog_calls) = root_commands_service::commands_service_with_history(
        history,
        Arc::new(EmptySessionService),
    );
    let (view, visual) = mount_logs_view(app, Arc::new(commands), executor);
    let target = local_logs_target("session-logs-stable", "pane-logs-stable");

    visual.update(|_, app| {
        view.update(app, |view, cx| {
            view.set_active(true, cx);
            view.set_target(Some(target), cx);
        });
    });
    wait_until(&runtime, visual, "stable bounds baseline", |visual| {
        visual.update(|_, app| {
            let logs = view.read(app);
            !logs.loading && list_calls.load(Ordering::Acquire) >= 1
        })
    });
    draw_logs(visual);
    let baseline_card = visual
        .debug_bounds("rr-logs-card")
        .expect("history card should render");
    let baseline_list = visual
        .debug_bounds("rr-logs-list")
        .expect("history list should render");
    assert!(visual.debug_bounds("rr-logs-action-status").is_none());

    // Copying succeeded. Local icon markers have been set up, and head-level feedback is also displayed. The boundaries between cards and lists remain completely unchanged.
    visual.update(|_, app| {
        view.update(app, |view, cx| view.copy_entry("history-entry-a1", cx));
    });
    draw_logs(visual);
    assert!(visual.debug_bounds("rr-logs-action-status").is_some());
    assert_eq!(
        visual.update(|_, app| view.read(app).copied_entry_id.clone()),
        Some("history-entry-a1".to_owned())
    );
    assert_eq!(
        visual.debug_bounds("rr-logs-card"),
        Some(baseline_card),
        "copy feedback must not shrink or shift logs-history-card"
    );
    assert_eq!(
        visual.debug_bounds("rr-logs-list"),
        Some(baseline_list),
        "copy feedback must not shift logs-history-list"
    );
}

/// When no results are found, an option to “No matches found” will be displayed, along with a button to reset the filters instantly. Clicking this button will reset the search criteria and source information, and restore the list to its original state.
///
/// @author kongweiguang
#[gpui_kit::test]
fn no_match_shows_clear_filters_and_resets_query_and_source(app: &mut TestAppContext) {
    app.update(gpui_kit::init);
    let runtime = Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("test runtime");
    let executor = ApplicationTaskExecutor::new(runtime.handle().clone());
    let history_calls = Arc::new(AtomicUsize::new(0));
    let history = Arc::new(ScriptedHistory {
        calls: history_calls.clone(),
        gates: BTreeMap::new(),
        replies: vec![
            ScriptedReply::EntriesA,
            ScriptedReply::Empty,
            ScriptedReply::Empty,
            ScriptedReply::EntriesA,
        ],
    });
    let (commands, _catalog_calls) = root_commands_service::commands_service_with_history(
        history,
        Arc::new(EmptySessionService),
    );
    let (view, visual) = mount_logs_view(app, Arc::new(commands), executor);
    let target = local_logs_target("session-logs-nomatch", "pane-logs-nomatch");

    visual.update(|_, app| {
        view.update(app, |view, cx| {
            view.set_active(true, cx);
            view.set_target(Some(target), cx);
        });
    });
    wait_until(&runtime, visual, "nomatch baseline", |visual| {
        visual.update(|_, app| {
            let logs = view.read(app);
            !logs.loading && history_calls.load(Ordering::Acquire) >= 1
        })
    });
    draw_logs(visual);
    assert!(visual.debug_bounds("rr-logs-clear-filters").is_none());

    visual.update(|window, app| {
        view.update(app, |view, cx| {
            view.query.update(cx, |input, cx| {
                input.set_value("nomatch".to_owned(), window, cx)
            });
            view.set_query("nomatch".to_owned(), cx);
        });
    });
    wait_until(&runtime, visual, "nomatch query empty reply", |visual| {
        visual.update(|_, app| {
            let logs = view.read(app);
            !logs.loading && history_calls.load(Ordering::Acquire) >= 2
        })
    });
    visual.update(|_, app| {
        view.update(app, |view, cx| {
            view.set_source(Some(CommandHistorySource::Tool), cx);
        });
    });
    wait_until(&runtime, visual, "nomatch source empty reply", |visual| {
        visual.update(|_, app| {
            let logs = view.read(app);
            !logs.loading
                && history_calls.load(Ordering::Acquire) >= 3
                && logs.history_snapshot_is_current()
                && logs.entries.is_empty()
        })
    });
    draw_logs(visual);
    assert!(visual.debug_bounds("rr-logs-empty").is_some());
    assert!(
        visual.debug_bounds("rr-logs-clear-filters").is_some(),
        "filtered empty result must show the one-click clear filters button"
    );

    let calls_before_clear = history_calls.load(Ordering::Acquire);
    visual.update(|window, app| {
        view.update(app, |view, cx| view.clear_filters(window, cx));
    });
    wait_until(&runtime, visual, "cleared filters reload", |visual| {
        visual.update(|_, app| {
            let logs = view.read(app);
            !logs.loading && history_calls.load(Ordering::Acquire) > calls_before_clear
        })
    });
    draw_logs(visual);
    visual.update(|_, app| {
        let logs = view.read(app);
        assert!(logs.query_value.is_empty());
        assert!(logs.query.read(app).value().is_empty());
        assert_eq!(logs.source, None);
        assert!(!logs.has_active_filters());
        assert_eq!(logs.displayed_entries().len(), 2);
    });
    assert!(visual.debug_bounds("rr-logs-clear-filters").is_none());
}

/// Records the memory logs used for testing purposes. Supports reading from lists, deleting logs, and injecting errors without affecting the actual disk storage.
///
/// @author kongweiguang
struct ScriptedSessionLogRepository {
    records: std::sync::Mutex<Vec<kerminal_application::sessions::logging::SessionLogRecord>>,
    list_calls: Arc<AtomicUsize>,
    delete_calls: Arc<AtomicUsize>,
}

#[async_trait]
impl kerminal_application::sessions::logging::SessionLogRepository
    for ScriptedSessionLogRepository
{
    async fn start(
        &self,
        _cancellation: CancellationToken,
        _request: kerminal_application::sessions::logging::SessionLogStartRequest,
    ) -> AppResult<kerminal_application::sessions::logging::SessionLogState> {
        Err(AppError::unsupported("scripted session log start"))
    }

    async fn stop(
        &self,
        _cancellation: CancellationToken,
        _session_id: SessionId,
    ) -> AppResult<kerminal_application::sessions::logging::SessionLogState> {
        Err(AppError::unsupported("scripted session log stop"))
    }

    async fn state(
        &self,
        _cancellation: CancellationToken,
        _session_id: SessionId,
    ) -> AppResult<kerminal_application::sessions::logging::SessionLogState> {
        Ok(kerminal_application::sessions::logging::SessionLogState::inactive())
    }

    async fn list_records(
        &self,
        _cancellation: CancellationToken,
    ) -> AppResult<Vec<kerminal_application::sessions::logging::SessionLogRecord>> {
        self.list_calls.fetch_add(1, Ordering::AcqRel);
        Ok(self.records.lock().expect("scripted records lock").clone())
    }

    async fn delete_record(
        &self,
        _cancellation: CancellationToken,
        file_name: String,
    ) -> AppResult<()> {
        self.delete_calls.fetch_add(1, Ordering::AcqRel);
        let mut records = self.records.lock().expect("scripted records lock");
        records.retain(|record| record.file_name != file_name);
        Ok(())
    }
}

/// Stop recording the reentrancy guard, end-to-end convergence, second confirmation for deleting recordings, clearing transient states and saving fragment events.
///
/// @author kongweiguang
#[gpui_kit::test]
fn recordings_stop_busy_guard_delete_confirm_and_save_snippet_event(app: &mut TestAppContext) {
    use kerminal_application::sessions::logging::{
        SessionLogFormat, SessionLogRecord, SessionLogService,
    };

    app.update(gpui_kit::init);
    let runtime = Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("test runtime");
    let executor = ApplicationTaskExecutor::new(runtime.handle().clone());
    let pane = PaneId::parse("pane-logs-rec").expect("valid pane identity");
    let history = Arc::new(ScriptedMutationHistory {
        list_calls: Arc::new(AtomicUsize::new(0)),
        delete_calls: Arc::new(AtomicUsize::new(0)),
        clear_calls: Arc::new(AtomicUsize::new(0)),
        gate_list_call: None,
        gate: None,
        fail_list_call: None,
        delete_gate: None,
        entries: mutation_entries(&pane),
        delete_result: Ok(true),
        clear_result: Ok(0),
    });
    let (commands, _catalog_calls) = root_commands_service::commands_service_with_history(
        history,
        Arc::new(EmptySessionService),
    );
    let (view, visual) = mount_logs_view(app, Arc::new(commands), executor);

    let active_session_id = SessionId::parse("session-rec-active").expect("valid session id");
    let list_calls = Arc::new(AtomicUsize::new(0));
    let delete_calls = Arc::new(AtomicUsize::new(0));
    let repo = Arc::new(ScriptedSessionLogRepository {
        records: std::sync::Mutex::new(vec![
            SessionLogRecord {
                file_name: "active.cast".to_owned(),
                path: "/tmp/active.cast".to_owned(),
                format: SessionLogFormat::AsciicastV2,
                bytes: 512,
                modified_unix_secs: 1_800_000_000,
                active: true,
                active_session_id: Some(active_session_id.clone()),
                exported: false,
                title: Some("Active Shell".to_owned()),
            },
            SessionLogRecord {
                file_name: "done.log".to_owned(),
                path: "/tmp/done.log".to_owned(),
                format: SessionLogFormat::PlainText,
                bytes: 2048,
                modified_unix_secs: 1_800_000_000,
                active: false,
                active_session_id: None,
                exported: true,
                title: Some("Done Shell".to_owned()),
            },
        ]),
        list_calls: list_calls.clone(),
        delete_calls: delete_calls.clone(),
    });
    let emitted = Rc::new(RefCell::new(Vec::<LogsRecordingEvent>::new()));
    let emitted_listener = emitted.clone();
    let _subscription = visual.update(|_, app| {
        app.subscribe(&view, move |_, event: &LogsRecordingEvent, _| {
            emitted_listener.borrow_mut().push(event.clone());
        })
    });

    let target = local_logs_target("session-logs-rec", "pane-logs-rec");
    visual.update(|_, app| {
        view.update(app, |view, cx| {
            view.set_session_logs_service(Some(SessionLogService::new(repo.clone())), cx);
            view.set_active(true, cx);
            view.set_target(Some(target), cx);
        });
    });
    wait_until(
        &runtime,
        visual,
        "history and recordings baseline",
        |visual| {
            visual.update(|_, app| {
                let logs = view.read(app);
                !logs.loading && logs.history_snapshot_is_current() && logs.recordings.loaded
            })
        },
    );

    // The historical action "Save as Fragment..." has triggered a type-related event.
    let saved = visual.update(|_, app| {
        view.update(app, |view, cx| {
            view.save_entry_as_snippet("history-entry-a1", cx)
        })
    });
    assert!(saved);
    assert_eq!(
        emitted.borrow().last(),
        Some(&LogsRecordingEvent::SaveCommandAsSnippet {
            command: "mutation-command-a1".to_owned(),
        })
    );

    // Stop reentrancy guard: The second click during the process is ignored; the failed acknowledgment is removed from the busy state, and an error is displayed; the successful acknowledgment is removed from the busy state, and the status is refreshed.
    visual.update(|_, app| {
        view.update(app, |view, cx| {
            view.select_tab(LogsPanelTab::Recordings, cx)
        });
    });
    wait_until(&runtime, visual, "recordings tab loaded", |visual| {
        visual.update(|_, app| !view.read(app).recordings.loading)
    });
    assert!(visual.update(|_, app| {
        view.update(app, |view, cx| {
            view.request_stop_recording(active_session_id.clone(), cx)
        })
    }));
    assert!(!visual.update(|_, app| {
        view.update(app, |view, cx| {
            view.request_stop_recording(active_session_id.clone(), cx)
        })
    }));
    assert!(visual.update(|_, app| {
        view.read(app)
            .recordings
            .stopping_sessions
            .contains(&active_session_id)
    }));

    visual.update(|_, app| {
        view.update(app, |view, cx| {
            view.finish_stop_recording(&active_session_id, Some("stop failed".to_owned()), cx);
        });
    });
    visual.update(|_, app| {
        let logs = view.read(app);
        assert!(
            !logs
                .recordings
                .stopping_sessions
                .contains(&active_session_id)
        );
        assert_eq!(logs.recordings.error.as_deref(), Some("stop failed"));
    });

    let lists_before_stop_ok = list_calls.load(Ordering::Acquire);
    assert!(visual.update(|_, app| {
        view.update(app, |view, cx| {
            view.request_stop_recording(active_session_id.clone(), cx)
        })
    }));
    visual.update(|_, app| {
        view.update(app, |view, cx| {
            view.finish_stop_recording(&active_session_id, None, cx);
        });
    });
    wait_until(
        &runtime,
        visual,
        "recordings refreshed after stop",
        |visual| {
            visual.update(|_, app| {
                !view.read(app).recordings.loading
                    && list_calls.load(Ordering::Acquire) > lists_before_stop_ok
            })
        },
    );
    assert!(visual.update(|_, app| view.read(app).recordings.stopping_sessions.is_empty()));

    // Confirm deletion of the recorded content twice: Deny recording of ongoing activities; accept recordings that have already been completed. Also, hide those temporary states that require confirmation from the user.
    assert!(!visual.update(|_, app| {
        view.update(app, |view, cx| {
            view.arm_delete_recording_confirmation("active.cast".to_owned(), cx)
        })
    }));
    assert!(visual.update(|_, app| {
        view.update(app, |view, cx| {
            view.recordings.status = Some("transient".to_owned());
            view.recordings.copied_file = Some("done.log".to_owned());
            view.arm_delete_recording_confirmation("done.log".to_owned(), cx)
        })
    }));
    visual.update(|_, app| {
        view.update(app, |view, cx| view.select_tab(LogsPanelTab::History, cx));
    });
    visual.update(|_, app| {
        let logs = view.read(app);
        assert!(logs.recordings.status.is_none());
        assert!(logs.recordings.copied_file.is_none());
        assert!(logs.recordings.pending_delete_recording.is_none());
    });
    assert!(!visual.update(|_, app| {
        view.update(app, |view, cx| {
            view.confirm_delete_recording("done.log", cx)
        })
    }));
    assert_eq!(delete_calls.load(Ordering::Acquire), 0);

    // The file will be actually deleted only after returning to the recording page and completing the second confirmation step.
    visual.update(|_, app| {
        view.update(app, |view, cx| {
            view.select_tab(LogsPanelTab::Recordings, cx)
        });
    });
    wait_until(
        &runtime,
        visual,
        "recordings reloaded before delete",
        |visual| visual.update(|_, app| !view.read(app).recordings.loading),
    );
    assert!(visual.update(|_, app| {
        view.update(app, |view, cx| {
            view.arm_delete_recording_confirmation("done.log".to_owned(), cx)
        })
    }));
    assert!(visual.update(|_, app| {
        view.update(app, |view, cx| {
            view.confirm_delete_recording("done.log", cx)
        })
    }));
    wait_until(
        &runtime,
        visual,
        "recording deleted and reloaded",
        |visual| {
            visual.update(|_, app| {
                let logs = view.read(app);
                logs.recordings.deleting_file.is_none()
                    && !logs.recordings.loading
                    && delete_calls.load(Ordering::Acquire) >= 1
            })
        },
    );
    assert_eq!(delete_calls.load(Ordering::Acquire), 1);
    visual.update(|_, app| {
        assert!(
            view.read(app)
                .recordings
                .records
                .iter()
                .all(|record| record.file_name != "done.log")
        );
    });
}

/// The format of the recording list/exported logos is arranged horizontally, with the buttons on the right side positioned at the same height as the logos. The logos that are displayed across multiple lines remain fixed in their vertical position.
///
/// @author kongweiguang
#[gpui_kit::test]
fn recordings_rows_vertically_align_badges_with_actions_and_keep_column_lane(
    app: &mut TestAppContext,
) {
    use kerminal_application::sessions::logging::{
        SessionLogFormat, SessionLogRecord, SessionLogService,
    };

    app.update(gpui_kit::init);
    let runtime = Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("test runtime");
    let executor = ApplicationTaskExecutor::new(runtime.handle().clone());
    let pane = PaneId::parse("pane-logs-rec-layout").expect("valid pane identity");
    let history = Arc::new(ScriptedMutationHistory {
        list_calls: Arc::new(AtomicUsize::new(0)),
        delete_calls: Arc::new(AtomicUsize::new(0)),
        clear_calls: Arc::new(AtomicUsize::new(0)),
        gate_list_call: None,
        gate: None,
        fail_list_call: None,
        delete_gate: None,
        entries: mutation_entries(&pane),
        delete_result: Ok(true),
        clear_result: Ok(0),
    });
    let (commands, _catalog_calls) = root_commands_service::commands_service_with_history(
        history,
        Arc::new(EmptySessionService),
    );
    let (view, visual) = mount_logs_view(app, Arc::new(commands), executor);

    let active_session_id = SessionId::parse("session-rec-layout").expect("valid session id");
    let repo = Arc::new(ScriptedSessionLogRepository {
        records: std::sync::Mutex::new(vec![
            SessionLogRecord {
                file_name: "active-cast.cast".to_owned(),
                path: "/tmp/active-cast.cast".to_owned(),
                format: SessionLogFormat::AsciicastV2,
                bytes: 5900,
                modified_unix_secs: 1_800_000_000,
                active: true,
                active_session_id: Some(active_session_id),
                exported: false,
                title: Some("8237e7a11b19".to_owned()),
            },
            SessionLogRecord {
                file_name: "exported-log.log".to_owned(),
                path: "/tmp/exported-log.log".to_owned(),
                format: SessionLogFormat::PlainText,
                bytes: 38200,
                modified_unix_secs: 1_800_000_000,
                active: false,
                active_session_id: None,
                exported: true,
                title: Some("PowerShell 7".to_owned()),
            },
            SessionLogRecord {
                file_name: "long-title.log".to_owned(),
                path: "/tmp/long-title.log".to_owned(),
                format: SessionLogFormat::PlainText,
                bytes: 188,
                modified_unix_secs: 1_800_000_000,
                active: false,
                active_session_id: None,
                exported: false,
                title: Some(
                    "very-long-production-host-name-that-must-truncate-cleanly-without-pushing-badges"
                        .to_owned(),
                ),
            },
        ]),
        list_calls: Arc::new(AtomicUsize::new(0)),
        delete_calls: Arc::new(AtomicUsize::new(0)),
    });

    let target = local_logs_target("session-logs-rec-layout", "pane-logs-rec-layout");
    visual.update(|_, app| {
        view.update(app, |view, cx| {
            view.set_session_logs_service(Some(SessionLogService::new(repo.clone())), cx);
            view.set_active(true, cx);
            view.set_target(Some(target), cx);
            view.select_tab(LogsPanelTab::Recordings, cx);
        });
    });
    wait_until(&runtime, visual, "recordings layout loaded", |visual| {
        visual.update(|_, app| {
            let logs = view.read(app);
            !logs.recordings.loading && logs.recordings.records.len() == 3
        })
    });
    draw_logs(visual);

    let center_y = |bounds: gpui_kit::Bounds<gpui_kit::Pixels>| -> f32 {
        f32::from(bounds.origin.y) + f32::from(bounds.size.height) / 2.0
    };
    let right_x = |bounds: gpui_kit::Bounds<gpui_kit::Pixels>| -> f32 {
        f32::from(bounds.origin.x) + f32::from(bounds.size.width)
    };

    let mut format_lanes = Vec::new();
    let mut primary_lanes = Vec::new();
    let mut more_lanes = Vec::new();
    for (file_name, row_sel, format_sel, export_sel, primary_sel, more_sel, expect_export) in [
        (
            "active-cast.cast",
            "rr-logs-recording-row-active-cast.cast",
            "rr-logs-recording-format-active-cast.cast",
            "rr-logs-recording-export-active-cast.cast",
            "rr-logs-recording-primary-active-cast.cast",
            "rr-logs-recording-more-active-cast.cast",
            false,
        ),
        (
            "exported-log.log",
            "rr-logs-recording-row-exported-log.log",
            "rr-logs-recording-format-exported-log.log",
            "rr-logs-recording-export-exported-log.log",
            "rr-logs-recording-primary-exported-log.log",
            "rr-logs-recording-more-exported-log.log",
            true,
        ),
        (
            "long-title.log",
            "rr-logs-recording-row-long-title.log",
            "rr-logs-recording-format-long-title.log",
            "rr-logs-recording-export-long-title.log",
            "rr-logs-recording-primary-long-title.log",
            "rr-logs-recording-more-long-title.log",
            false,
        ),
    ] {
        let row = visual.debug_bounds(row_sel).expect("recording row bounds");
        let format_badge = visual
            .debug_bounds(format_sel)
            .expect("format badge bounds");
        let primary = visual
            .debug_bounds(primary_sel)
            .expect("primary action bounds");
        let more = visual.debug_bounds(more_sel).expect("more menu bounds");

        assert!(
            (center_y(format_badge) - center_y(primary)).abs() <= 1.0,
            "{file_name}: format badge center_y ({}) must align with primary button center_y ({})",
            center_y(format_badge),
            center_y(primary),
        );
        assert!(
            (center_y(primary) - center_y(more)).abs() <= 1.0,
            "{file_name}: primary and more buttons must share vertical center"
        );
        assert!(
            right_x(format_badge) <= f32::from(primary.origin.x),
            "{file_name}: format badge must sit cleanly left of primary button"
        );
        assert!(
            right_x(primary) <= f32::from(more.origin.x),
            "{file_name}: primary button must sit cleanly left of more button"
        );
        assert!(
            right_x(more) <= right_x(row),
            "{file_name}: trailing controls must stay within row bounds"
        );

        let export_bounds = visual.debug_bounds(export_sel);
        if expect_export {
            let export_badge = export_bounds.expect("export badge bounds");
            assert!(
                (center_y(export_badge) - center_y(format_badge)).abs() <= 1.0,
                "{file_name}: export badge must align vertically with format badge"
            );
            assert!(
                right_x(export_badge) <= f32::from(format_badge.origin.x),
                "{file_name}: export badge must stay left of the fixed format badge column"
            );
        } else {
            assert!(export_bounds.is_none());
        }

        format_lanes.push((f32::from(format_badge.origin.x), right_x(format_badge)));
        primary_lanes.push(f32::from(primary.origin.x));
        more_lanes.push(f32::from(more.origin.x));
    }

    for (index, &(left, right)) in format_lanes.iter().enumerate().skip(1) {
        assert!(
            (left - format_lanes[0].0).abs() <= 1.0 && (right - format_lanes[0].1).abs() <= 1.0,
            "row {index} format badge lane ({left}..{right}) must match row 0 ({:?})",
            format_lanes[0],
        );
        assert!(
            (primary_lanes[index] - primary_lanes[0]).abs() <= 1.0,
            "row {index} primary action x must align with row 0"
        );
        assert!(
            (more_lanes[index] - more_lanes[0]).abs() <= 1.0,
            "row {index} more menu x must align with row 0"
        );
    }
}
