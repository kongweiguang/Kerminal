//! Shared internal state types, command payloads, creation ownership and pure terminal-title/modal decision helpers for RootView.
//!
//! @author kongweiguang

use super::*;

/// When a modal editor owns keystrokes, late plain/IME terminal events must not be routed to a pane.
/// Settings has migrated to a workspace tab, so switching to it naturally isolates terminal input because the center is no longer a terminal — no need for a full-screen modal block.
///
/// @author kongweiguang
pub(super) fn logical_input_modal_blocked(
    connections_modal_open: bool,
    snippet_editor_modal_open: bool,
    root_confirmation_open: bool,
    quit_pending: bool,
) -> bool {
    connections_modal_open || snippet_editor_modal_open || root_confirmation_open || quit_pending
}

/// Extracts display metadata for external plugin tools registered in the current window, so the settings toolbar config page can render names, descriptions and icons.
///
/// @author kongweiguang
pub(super) fn registered_plugin_tool_presentations(
    plugin_tools: &crate::plugins::tools::PluginTools,
) -> Vec<(ToolRailToolId, crate::plugins::tools::ToolPresentation)> {
    plugin_tools
        .registered_tools()
        .into_iter()
        .filter(|tool| matches!(tool, ToolRailToolId::Plugin(_)))
        .filter_map(|tool| {
            plugin_tools
                .presentation(tool)
                .map(|presentation| (tool, presentation))
        })
        .collect()
}

/// Root merges existing logical modals with a mirrored state for the persistent Quick Open, avoiding re-entrant reads of panel entities for input gating.
/// While Quick Open is open, every underlying terminal input path must be rejected; an explicit selection event clears the mirror before running the action.
///
/// @author kongweiguang
pub(super) fn terminal_input_modal_blocked(
    existing_modal_blocked: bool,
    quick_open_modal_open: bool,
) -> bool {
    existing_modal_blocked || quick_open_modal_open
}

/// The underlying business entities for dangerous operations stay in their features; Root only coordinates one scrim and input-focus boundary.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum RootConfirmationOwner {
    Operations,
    FileDelete,
    Editor,
}

pub(super) struct PendingKeyCommit {
    pub(super) session_id: SessionId,
    pub(super) text: String,
    pub(super) generation: u64,
}

/// Container exec refresh ownership is pinned to the target at creation time; completion must not borrow the container currently selected in the panel.
pub(super) struct ContainerExecRefreshTarget {
    pub(super) operations: Entity<crate::features::operations::OperationsView>,
    pub(super) host_id: Option<HostId>,
    pub(super) runtime: ContainerRuntime,
}

/// Sole ownership of new-tab terminal creation; only a receipt with the same tab, pane and restore generation can clear the busy state.
///
/// @author kongweiguang
#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct PendingTerminalCreationOwner {
    pub(super) tab_id: TabId,
    pub(super) pane_id: PaneId,
    pub(super) generation: u64,
}

impl PendingTerminalCreationOwner {
    /// Full identity matching prevents a stale request's receipt from clearing the busy state of a newer request.
    ///
    /// @author kongweiguang
    pub(super) fn matches(&self, tab_id: &TabId, pane_id: &PaneId, generation: u64) -> bool {
        self.tab_id == *tab_id && self.pane_id == *pane_id && self.generation == generation
    }
}

/// Only rolls back an unpublished single-pane reservation still held by the same creation owner; deleting the ticket and generation invalidates late receipts.
/// Published tabs, split operations, real sessions and owners pending cleanup continue to be handled by the original workspace lifecycle.
/// Explicitly borrows each state slot to reuse production cleanup logic for windowless regression tests, introducing no new state owner for a one-off rollback.
///
/// @author kongweiguang
#[allow(clippy::too_many_arguments)]
pub(super) fn rollback_unpublished_terminal_creation_state(
    runtime: &mut WorkspaceRuntime,
    controller: Option<&WorkspaceController>,
    has_workspace_resource_operation: bool,
    restore_generations: &mut HashMap<PaneId, u64>,
    restore_cancellations: &mut HashMap<PaneId, CancellationToken>,
    pending_owner: &mut Option<PendingTerminalCreationOwner>,
    is_creating_session: &mut bool,
    pending_focus_intent: &mut Option<PendingPaneFocusIntent>,
    #[cfg(feature = "acceptance-metrics")] pending_fresh_terminal_probes: &mut HashMap<PaneId, u64>,
    tab_id: &TabId,
    pane_id: &PaneId,
    generation: u64,
) -> bool {
    let Some(controller) = controller else {
        return false;
    };
    if has_workspace_resource_operation
        || controller
            .snapshot()
            .terminal_tabs
            .iter()
            .any(|tab| tab.id() == tab_id)
        || !restore_generations
            .get(pane_id)
            .is_some_and(|current| *current == generation)
        || !restore_cancellations
            .get(pane_id)
            .is_some_and(|cancellation| !cancellation.is_cancelled())
        || !pending_owner
            .as_ref()
            .is_some_and(|owner| owner.matches(tab_id, pane_id, generation))
    {
        return false;
    }

    let Some(runtime_pane) = runtime.pane(pane_id) else {
        return false;
    };
    if runtime_pane.tab_id != *tab_id
        || runtime_pane.session_id.is_some()
        || !matches!(
            runtime_pane.phase,
            RuntimePanePhase::RestorePending | RuntimePanePhase::RestoreFailed
        )
        || runtime.orphan_cleanup_for_pane(pane_id).next().is_some()
        || runtime.orphan_cleanup_for_tab(tab_id).next().is_some()
    {
        return false;
    }
    let Some(layout) = runtime.tab_layout(tab_id) else {
        return false;
    };
    let layout_panes = layout.pane_ids();
    if layout_panes.len() != 1 || layout_panes.first() != Some(pane_id) {
        return false;
    }
    if !matches!(runtime.remove_empty_pane(pane_id), Ok(true)) {
        return false;
    }
    runtime.remove_tab_layout(tab_id);

    if let Some(cancellation) = restore_cancellations.remove(pane_id) {
        cancellation.cancel();
    }
    restore_generations.remove(pane_id);
    *pending_owner = None;
    *is_creating_session = false;
    if pending_focus_intent.as_ref().is_some_and(|intent| {
        intent.tab_id == *tab_id
            && intent.pane_id == *pane_id
            && intent.restore_generation == Some(generation)
    }) {
        *pending_focus_intent = None;
    }
    #[cfg(feature = "acceptance-metrics")]
    if pending_fresh_terminal_probes.get(pane_id) == Some(&generation) {
        pending_fresh_terminal_probes.remove(pane_id);
    }
    true
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum CenterPanel {
    Terminal,
    Files,
    Editor,
    Preferences,
    Commands,
    Connections,
    Agents,
    /// All registered content shares one navigation entry; concrete identity stays in the instance host instead of expanding the core enum.
    Contributed,
}

/// Projects a session target into a v3 recoverable intent; Telnet/Serial runtime targets carry no HostId and must have it supplied by the connection request,
/// otherwise no recoverable reference can be written and an already-created session cannot be disguised as a persistable pane.
///
/// @author kongweiguang
pub(super) fn workspace_pane_for_terminal_target(
    target: Option<&SessionTarget>,
    title: &str,
    host_id: Option<&HostId>,
) -> (WorkspaceSessionPane, bool) {
    let mut transient = false;
    let mut pane = WorkspaceSessionPane {
        id: PaneId::new(),
        title: title.to_owned(),
        machine_id: "machine-local".to_owned(),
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
        status: WorkspaceMachineStatus::Offline,
        latency_ms: None,
        local_machine_scope: Some(WorkspaceLocalMachineScope::Workspace),
        output_history: None,
    };

    match target {
        None => {}
        Some(SessionTarget::Local(local)) => {
            let shell = local.program.to_str().map(str::to_owned);
            let args = local
                .args
                .iter()
                .map(|argument| argument.to_str().map(str::to_owned))
                .collect::<Option<Vec<_>>>();
            let cwd = local
                .working_directory
                .as_ref()
                .map(|path| path.to_str().map(str::to_owned));
            let env = local
                .environment
                .iter()
                .map(|(key, value)| Some((key.to_str()?.to_owned(), value.to_str()?.to_owned())))
                .collect::<Option<std::collections::BTreeMap<_, _>>>();
            transient = shell.is_none()
                || args.is_none()
                || cwd.as_ref().is_some_and(Option::is_none)
                || env.is_none();
            pane.shell = shell;
            pane.args = args;
            pane.cwd = cwd.flatten();
            pane.env = env;
        }
        Some(SessionTarget::Ssh(ssh)) => {
            pane.machine_id = ssh.host_id.as_str().to_owned();
            pane.mode = WorkspacePaneMode::Ssh;
            pane.target = Some(WorkspaceTargetRef::Ssh {
                host_id: ssh.host_id.clone(),
            });
            pane.remote_host_id = Some(ssh.host_id.clone());
            let cwd = ssh
                .working_directory
                .as_ref()
                .map(|path| path.to_str().map(str::to_owned));
            pane.cwd = cwd.clone().flatten();
            transient = cwd.as_ref().is_some_and(Option::is_none);
            pane.remote_command = match ssh.command.as_ref() {
                None => None,
                Some(kerminal_core::model::sessions::SshInitialCommand::Shell(command)) => {
                    Some(command.clone())
                }
                Some(kerminal_core::model::sessions::SshInitialCommand::Process { .. }) => {
                    transient = true;
                    None
                }
            };
        }
        Some(SessionTarget::Telnet(_)) if let Some(host_id) = host_id => {
            pane.mode = WorkspacePaneMode::Telnet;
            pane.machine_id = host_id.as_str().to_owned();
            pane.remote_host_id = Some(host_id.clone());
            pane.target = Some(WorkspaceTargetRef::Telnet {
                host_id: host_id.clone(),
            });
        }
        Some(SessionTarget::Telnet(_)) => {
            pane.mode = WorkspacePaneMode::Telnet;
            pane.target = None;
            transient = true;
        }
        Some(SessionTarget::Serial(_)) if let Some(host_id) = host_id => {
            pane.mode = WorkspacePaneMode::Serial;
            pane.machine_id = host_id.as_str().to_owned();
            pane.remote_host_id = Some(host_id.clone());
            pane.target = Some(WorkspaceTargetRef::Serial {
                host_id: host_id.clone(),
            });
        }
        Some(SessionTarget::Serial(_)) => {
            pane.mode = WorkspacePaneMode::Serial;
            pane.target = None;
            transient = true;
        }
        Some(SessionTarget::Container(container)) => {
            pane.mode = WorkspacePaneMode::Container;
            pane.container_id = Some(container.container_id.clone());
            pane.remote_host_id = container.host_id.clone();
            pane.machine_id = container.host_id.as_ref().map_or_else(
                || "machine-local-container".to_owned(),
                |host| host.as_str().to_owned(),
            );
            pane.target =
                container
                    .host_id
                    .as_ref()
                    .map(|host_id| WorkspaceTargetRef::DockerContainer {
                        host_id: host_id.clone(),
                        container_id: container.container_id.clone(),
                        runtime: match container.runtime {
                            kerminal_core::model::files::ContainerRuntime::Docker => {
                                WorkspaceContainerRuntime::Docker
                            }
                            kerminal_core::model::files::ContainerRuntime::Podman => {
                                WorkspaceContainerRuntime::Podman
                            }
                        },
                        container_name: None,
                        user: None,
                        workdir: None,
                    });
            // ContainerSessionTarget.command is a one-shot execution intent; replaying it on restore would duplicate side effects.
            transient = true;
        }
    }

    (pane, transient)
}

pub(super) enum SessionCommand {
    Input {
        session_id: SessionId,
        event: TerminalInputEvent,
    },
    UiInput(Box<session_queue::UiInputWork>),
    Scroll {
        binding: UiSessionBinding,
        lines: i32,
    },
    ScrollTo {
        binding: UiSessionBinding,
        offset: usize,
    },
    SelectionScroll {
        binding: UiSessionBinding,
        offset: usize,
        gesture_id: u64,
        request_id: u64,
    },
    Resize {
        session_id: SessionId,
        size: TerminalSize,
    },
}

/// Binds the input entity and its subscription to a single complete owner/generation, preventing late IME results from modifying a new session.
pub(super) struct PaneInputRegistration {
    pub(super) binding: UiSessionBinding,
    pub(super) entity: Entity<PaneTerminalInputHandler>,
    pub(super) _subscription: gpui_kit::Subscription,
    pub(super) _viewport_subscription: gpui_kit::Subscription,
    pub(super) _focus_out_subscription: gpui_kit::Subscription,
    pub(super) _focus_in_subscription: gpui_kit::Subscription,
    pub(super) _observer_subscription: gpui_kit::Subscription,
}

/// Restores asynchronously installed terminal focus only while the same pane is still active and the user has not changed focus.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct PendingPaneFocusIntent {
    pub(super) generation: u64,
    pub(super) tab_id: TabId,
    pub(super) pane_id: PaneId,
    pub(super) session_id: Option<SessionId>,
    pub(super) restore_generation: Option<u64>,
    pub(super) expected_focus: Option<FocusHandle>,
}

/// Suggestion state caches only trusted context returned by the service and its full binding, never copying terminal input text.
pub(super) struct CachedTerminalCommandContext {
    pub(super) binding: UiSessionBinding,
    pub(super) context: TerminalCommandContext,
}

/// The Agent's candidate target is only a hint snapshot of the active workspace; switching tabs does not change the bound Agent.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct CachedAgentTargetCandidate(
    pub(super) Option<crate::features::agents::AgentTargetCandidate>,
);

/// Terminal targets are resolved by explicit connection intent or Profile use cases, never by reading config files inside view callbacks.
pub(super) enum TerminalTargetRequest {
    ProfileDefaultLocal,
    ProfileLocal {
        profile_id: String,
    },
    /// When copying a running local terminal, preserves the actual shell, arguments and environment instead of guessing the default profile again.
    DirectLocal {
        target: kerminal_core::model::sessions::LocalSessionTarget,
    },
    ExplicitHost {
        host_id: HostId,
        target: SessionTarget,
    },
    /// A fingerprint-confirmed resume keeps the temporary target lease, so retries do not rebuild the connection from the address alone.
    RetryHost {
        host_id: HostId,
        target: SessionTarget,
        lease: Option<kerminal_core::platform::external_launch::ExternalTargetLease>,
    },
}

/// The initial tab only projects loaded local hosts or a default template name; copying a local session likewise presents only the name and never infers a target from terminal content.
///
/// @author kongweiguang
pub(super) fn terminal_tab_title(
    target_request: &TerminalTargetRequest,
    cached_host_display_name: Option<SharedString>,
) -> SharedString {
    let cached_host_display_name = cached_host_display_name.filter(|name| !name.trim().is_empty());
    match target_request {
        TerminalTargetRequest::ProfileLocal { .. }
        | TerminalTargetRequest::ProfileDefaultLocal
        | TerminalTargetRequest::DirectLocal { .. } => cached_host_display_name
            .unwrap_or_else(|| crate::locale::text("本地终端", "Local terminal")),
        TerminalTargetRequest::ExplicitHost { target, .. }
        | TerminalTargetRequest::RetryHost { target, .. } => match target {
            SessionTarget::Local(_) => crate::locale::text("本地终端", "Local terminal"),
            SessionTarget::Ssh(_) => cached_host_display_name
                .unwrap_or_else(|| crate::locale::text("SSH 终端", "SSH terminal")),
            SessionTarget::Container(_) => cached_host_display_name
                .unwrap_or_else(|| crate::locale::text("容器终端", "Container terminal")),
            SessionTarget::Telnet(_) => crate::locale::text("Telnet 终端", "Telnet terminal"),
            SessionTarget::Serial(_) => crate::locale::text("串口终端", "Serial terminal"),
        },
    }
}

/// Only treats the localized placeholder name corresponding to the current protocol as an automatic title, so user-defined pane names are never overwritten.
///
/// @author kongweiguang
pub(super) fn is_generated_terminal_pane_title(
    title: &str,
    target: Option<&SessionTarget>,
) -> bool {
    match target {
        Some(SessionTarget::Local(_)) | None => {
            matches!(title, "Terminal" | "本地终端" | "Local terminal")
        }
        Some(SessionTarget::Ssh(_)) => {
            matches!(title, "Terminal" | "SSH 终端" | "SSH terminal")
        }
        Some(SessionTarget::Telnet(_)) => {
            matches!(title, "Terminal" | "Telnet 终端" | "Telnet terminal")
        }
        Some(SessionTarget::Serial(_)) => {
            matches!(title, "Terminal" | "串口终端" | "Serial terminal")
        }
        Some(SessionTarget::Container(_)) => {
            matches!(title, "Terminal" | "容器终端" | "Container terminal")
        }
    }
}

/// All three operations/recovery terminal kinds reuse the same UI owner and lifecycle installation flow, rather than posing as plain SSH.
pub(super) enum WorkspaceTerminalOpenKind {
    Direct(SessionTarget),
    ContainerExec {
        target: ContainerTarget,
        command: Vec<String>,
    },
    ContainerLogs {
        target: ContainerTarget,
    },
    TmuxAttach {
        target: TmuxTarget,
        session_id: String,
    },
}
