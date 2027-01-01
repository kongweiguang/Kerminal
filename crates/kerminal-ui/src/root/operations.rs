//! The narrow seam between the Operations panel and the Root workspace/filesurface.
//!
//! @author kongweiguang

use std::{collections::HashMap, ffi::OsStr, time::Duration};

use gpui_kit::{Context, Entity, Window};
use kerminal_application::sessions::UiSessionBinding;
use kerminal_application::workspace::{
    WorkspaceContainerRuntime, WorkspaceLocalMachineScope, WorkspaceMachineStatus,
    WorkspacePaneMode, WorkspaceSessionPane, WorkspaceTargetRef, WorkspaceTmuxBinding,
};
use kerminal_domain::{
    connections::{RemoteProtocol, RemoteShellDialect},
    files::{ContainerRuntime, FileEndpoint, FilePathError, RemotePath},
    identity::{PaneId, SessionId},
    operations::{ContainerTarget, TmuxSession, TmuxTarget},
    sessions::{SessionOwner, SessionTarget, TerminalSize},
};
use kerminal_terminal::input::{KeyPhase, TerminalKey, TerminalKeyEvent};

use super::{
    CenterPanel, InputModifiers, RootConfirmationOwner, RootView, SessionCommand,
    TerminalInputEvent, UiInputProjection, UiTerminalInputRequest, WorkspaceTerminalOpenKind,
    workspace_runtime::RuntimePanePhase,
};
use crate::features::operations::{
    ContainerPanelContext, OperationsEvent, OperationsView, TmuxAttachTarget,
    TmuxAttachTerminalBinding, TmuxQuickrefKind, TmuxQuickrefTerminalBinding,
};

/// The delay between when the terminal performs attach/detach operations and when the tmux list is automatically updated, allows time for the remote shell to process the window switching request.
const TMUX_POST_ACTION_REFRESH_DELAY: Duration = Duration::from_millis(500);

/// During operation, the session records are attached to the regular terminal pane via the tmux panel; no persistent workspace snapshots are written.
///
/// Binding the precise `(session_id, session_generation)` with the generation for list refresh upon
/// attachment: This setting will automatically become ineffective after the terminal reconnects or
/// the session is changed. Subsequently, when the authoritative `list_sessions` indicates that
/// there are no clients available for this session or the session has been terminated, this setting
/// will be automatically cleared.
///
/// @author kongweiguang
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct RuntimeTmuxAttachment {
    pub(super) session_id: SessionId,
    pub(super) session_generation: u64,
    pub(super) observed_tmux_snapshot_generation: u64,
    pub(super) binding: WorkspaceTmuxBinding,
}

/// When clicking on the “Operations” option, it captures the entire tmux target being operated on. This prevents the need to re-enter the current selection before proceeding with the action.
///
/// @author kongweiguang
struct TmuxQuickrefRequest<'a> {
    pane_id: &'a kerminal_domain::identity::PaneId,
    binding: &'a UiSessionBinding,
    target: &'a TmuxTarget,
    session_id: &'a str,
    text: &'a str,
    kind: TmuxQuickrefKind,
}

/// The intentions of the workspace terminals have been verified; it is ensured that the pane metadata and the actual target are constructed at the same location.
struct WorkspaceTerminalIntent {
    pane: WorkspaceSessionPane,
    title: String,
    kind: WorkspaceTerminalOpenKind,
    transient: bool,
}

/// The ownership of the original view should be retained for operational requests. Any errors in
/// opening a draft tunnel must still be handled within the current modal state to prevent late
/// feedback from being integrated into the new form. The toast for failed list reuse in the
/// workspace should be updated, and container requests should be rechecked before submission.
/// @author kongweiguang
pub(super) fn handle_operations_event(
    root: &mut RootView,
    event: &OperationsEvent,
    operations_view: &Entity<crate::features::operations::OperationsView>,
    window: &mut Window,
    cx: &mut Context<RootView>,
) {
    match event {
        OperationsEvent::RootConfirmationChanged => {}
        OperationsEvent::ForwardError { message } => {
            if operations_view.read(cx).is_forward_form_open()
                && (root.root_confirmation_owner != Some(RootConfirmationOwner::Operations)
                    || !root
                        .root_confirmation_operations_view
                        .as_ref()
                        .is_some_and(|owner| owner.entity_id() == operations_view.entity_id()))
            {
                return;
            }
            root.status = Some(message.clone().into());
            cx.notify();
        }
        OperationsEvent::ContainerRefreshRequested { context, runtime } => {
            if container_context_is_current(root, operations_view, Some(context), true, cx) {
                operations_view.update(cx, |view, cx| {
                    view.submit_container_refresh_for_context(context, *runtime, cx);
                });
            }
        }
        OperationsEvent::ContainerMutationRequested { context, request } => {
            if container_context_is_current(root, operations_view, Some(context), true, cx) {
                operations_view.update(cx, |view, cx| {
                    view.submit_container_mutation_for_context(context, request.clone(), cx);
                });
            }
        }
        OperationsEvent::ComposeMutationRequested {
            context,
            target,
            action,
        } => {
            if container_context_is_current(root, operations_view, Some(context), true, cx) {
                operations_view.update(cx, |view, cx| {
                    view.submit_compose_mutation_for_context(context, target.clone(), *action, cx);
                });
            }
        }
        OperationsEvent::ContainerReadRequested {
            context,
            target,
            kind,
        } => {
            if container_context_is_current(root, operations_view, Some(context), false, cx) {
                operations_view.update(cx, |view, cx| {
                    view.submit_container_read_for_context(context, target.clone(), *kind, cx);
                });
            }
        }
        OperationsEvent::OpenContainerFilesRequested {
            target,
            path,
            container_panel_context,
        } => {
            if container_context_is_current(
                root,
                operations_view,
                container_panel_context.as_ref(),
                true,
                cx,
            ) {
                open_container_files(root, target, path, window, cx);
            }
        }
        OperationsEvent::OpenComposeConfigRequested {
            endpoint,
            selection_name,
            root_path,
            container_panel_context,
        } => {
            if container_context_is_current(
                root,
                operations_view,
                container_panel_context.as_ref(),
                true,
                cx,
            ) {
                open_compose_config(
                    root,
                    endpoint.clone(),
                    selection_name,
                    root_path.as_deref(),
                    window,
                    cx,
                );
            }
        }
        OperationsEvent::ComposeYamlPreviewRequested {
            context,
            request_id,
            endpoint,
        } => {
            if container_context_is_current(root, operations_view, context.as_ref(), true, cx) {
                read_compose_yaml_preview(
                    root,
                    operations_view,
                    *request_id,
                    endpoint.clone(),
                    window,
                    cx,
                );
            }
        }
        OperationsEvent::SendTmuxQuickrefRequested {
            pane_id,
            binding,
            target,
            session_id,
            text,
            kind,
        } => send_tmux_quickref(
            root,
            TmuxQuickrefRequest {
                pane_id,
                binding,
                target,
                session_id,
                text,
                kind: *kind,
            },
            operations_view,
            cx,
        ),
        OperationsEvent::ContainerExecRequested {
            target,
            command,
            container_panel_context,
        } => {
            if container_context_is_current(
                root,
                operations_view,
                container_panel_context.as_ref(),
                true,
                cx,
            ) {
                open_operation_terminal(root, container_exec_intent(target, command), window, cx);
            }
        }
        OperationsEvent::ContainerLogsRequested {
            container_panel_context,
            target,
            name,
        } => {
            if container_context_is_current(
                root,
                operations_view,
                container_panel_context.as_ref(),
                true,
                cx,
            ) {
                open_operation_terminal(root, container_logs_intent(target, name), window, cx);
            }
        }
        OperationsEvent::ContainerPinRequested {
            context,
            target,
            container,
        } => {
            if container_context_is_current(root, operations_view, context.as_ref(), true, cx) {
                super::connections::pin_container_from_operations(
                    root,
                    context.as_ref(),
                    target,
                    container,
                    cx,
                );
            }
        }
        OperationsEvent::TmuxAttachRequested {
            target,
            session_id,
            session_name,
            terminal,
        } => {
            if let Some(binding) = attach_tmux_in_current_terminal(
                root,
                target,
                session_id,
                session_name,
                terminal.as_ref(),
                operations_view,
                cx,
            ) && let SessionOwner::Ui { tab_id, pane_id } = &binding.owner
            {
                // Only after the submission is successful, the original text focus of the panel can be restored. If the submission fails, the form that the user is currently editing will not be lost.
                root.focused_agent_terminal = false;
                root.request_workspace_pane_focus(tab_id.clone(), pane_id.clone(), window, cx);
            }
        }
        OperationsEvent::TmuxDetachCurrentRequested { target, terminal } => {
            detach_tmux_in_current_terminal(root, target, terminal, operations_view, window, cx);
        }
        OperationsEvent::TmuxSnapshotUpdated {
            target,
            snapshot_generation,
            sessions,
        } => {
            reconcile_runtime_tmux_attachments(root, target, *snapshot_generation, sessions, cx);
        }
    }
}

/// It is also necessary to verify the purpose of freezing, the source of the data, and the status
/// of the target. This helps prevent situations where old buttons remain visible after the
/// interface is refreshed. If the verification fails, only the view will be updated; the original
/// requests will not be re-submitted to the current host. Traditional operational events cannot
/// bypass the new panel using an empty context.
///
/// @author kongweiguang
fn container_context_is_current(
    root: &mut RootView,
    operations_view: &Entity<OperationsView>,
    expected: Option<&ContainerPanelContext>,
    require_host: bool,
    cx: &mut Context<RootView>,
) -> bool {
    let source_view = operations_view.read(cx);
    let source = source_view.container_panel_context().cloned();
    let active = source_view.container_panel_is_active();
    if source.is_none() && expected.is_none() {
        return true;
    }
    let fresh = root.current_container_panel_context();
    let allowed =
        active && container_context_allows_request(source.as_ref(), expected, &fresh, require_host);
    operations_view.update(cx, |view, cx| {
        view.set_container_panel_context(fresh, cx);
    });
    if !allowed {
        root.status = Some(crate::locale::text(
            "当前终端目标已变化或不支持此操作，请在当前目标重试。",
            "The current terminal target changed or cannot perform this action. Retry on the current target.",
        ));
        cx.notify();
    }
    allowed
}

/// The write request takes into consideration the source of the data, freezing intentions, and the current Root context. The values in the “WorkspaceHost” table under the “host” column must be consistent for each item.
///
/// @author kongweiguang
fn container_context_allows_request(
    source: Option<&ContainerPanelContext>,
    expected: Option<&ContainerPanelContext>,
    fresh: &ContainerPanelContext,
    require_host: bool,
) -> bool {
    expected.is_some_and(|expected| {
        source == Some(expected)
            && expected == fresh
            && matches!(
                fresh,
                ContainerPanelContext::Host { .. }
                    | ContainerPanelContext::WorkspaceHost { .. }
                    | ContainerPanelContext::ContainerInfo { .. }
            )
            && (!require_host
                || matches!(
                    fresh,
                    ContainerPanelContext::Host { .. }
                        | ContainerPanelContext::WorkspaceHost { .. }
                ))
    })
}

/// The Compose file can only be accessed via local files or SSH file browsers. Container endpoints, which belong to a different file system, must be denied access.
///
/// @author kongweiguang
fn read_compose_yaml_preview(
    root: &RootView,
    source: &Entity<OperationsView>,
    request_id: u64,
    endpoint: FileEndpoint,
    window: &mut Window,
    cx: &mut Context<RootView>,
) {
    let failure = if !is_host_file_endpoint(&endpoint) {
        Some(crate::locale::text(
            "Compose 配置必须来自本机或 SSH 主机文件。",
            "Compose configuration must come from a local or SSH host file.",
        ))
    } else {
        match (source.read(cx).container_panel_context(), &endpoint) {
            (
                Some(ContainerPanelContext::Host { host_id: None, .. }),
                FileEndpoint::Local { .. },
            )
            | (None, _) => None,
            (
                Some(ContainerPanelContext::Host {
                    host_id: Some(expected),
                    ..
                }),
                FileEndpoint::Remote { host_id, .. },
            ) if expected == host_id => None,
            (
                Some(ContainerPanelContext::WorkspaceHost {
                    host_id: expected, ..
                }),
                FileEndpoint::Remote { host_id, .. },
            ) if expected == host_id => None,
            _ => Some(crate::locale::text(
                "Compose 配置目标已变化，请重新选择项目。",
                "The Compose configuration target changed. Select the project again.",
            )),
        }
    };
    if let Some(message) = failure {
        source.update(cx, |view, cx| {
            view.report_compose_yaml_preview(
                request_id,
                endpoint,
                Err(message.to_string()),
                window,
                cx,
            );
        });
        return;
    }
    let Some(files) = root.services.files.clone() else {
        source.update(cx, |view, cx| {
            view.report_compose_yaml_preview(
                request_id,
                endpoint,
                Err(crate::locale::text(
                    "文件与传输服务尚未装配。",
                    "The file and transfer service is unavailable.",
                )
                .to_string()),
                window,
                cx,
            );
        });
        return;
    };
    let executor = root.services.executor.clone();
    let source = source.downgrade();
    let window_handle = window.window_handle();
    let read_endpoint = endpoint.clone();
    cx.spawn(async move |_, cx| {
        let result = executor
            .run(move |cancellation| async move {
                files
                    .preview_file(
                        cancellation,
                        read_endpoint,
                        crate::features::operations::COMPOSE_YAML_PREVIEW_MAX_BYTES,
                    )
                    .await
            })
            .await
            .map_err(|error| error.public_message().to_owned());
        let _ = window_handle.update(cx, |_, window, app| {
            let _ = source.update(app, |view, cx| {
                view.report_compose_yaml_preview(request_id, endpoint, result, window, cx)
            });
        });
    })
    .detach();
}

/// For Compose YAML, just open the central read-only file using the Tab key, as with the main
/// configuration. Keep the frozen endpoints intact and do not switch to the shared SFTP browser.
/// For existing endpoints, first tighten the access policies before reusing them. Ensure that any
/// failures in description registration or snapshot submission do not result in the creation of new
/// file aliases.
///
/// @author kongweiguang
fn open_compose_config(
    root: &mut RootView,
    endpoint: FileEndpoint,
    selection_name: &str,
    configured_root_path: Option<&str>,
    window: &mut Window,
    cx: &mut Context<RootView>,
) {
    if !is_host_file_endpoint(&endpoint) {
        root.status = Some(crate::locale::text(
            "Compose 配置必须来自本机或 SSH 主机文件。",
            "Compose configuration must come from a local or SSH host file.",
        ));
        cx.notify();
        return;
    }
    let Some(_editor) = root.file_editor_workspace.clone() else {
        root.status = Some(crate::locale::text(
            "文件编辑服务尚未配置。",
            "The file editor service is unavailable.",
        ));
        cx.notify();
        return;
    };
    let (target, path, machine_id, root_path) = match &endpoint {
        FileEndpoint::Remote { host_id, path } => (
            WorkspaceTargetRef::Ssh {
                host_id: host_id.clone(),
            },
            path.to_string(),
            host_id.as_str().to_owned(),
            path.parent().map(|parent| parent.to_string()),
        ),
        FileEndpoint::Local { path } => (
            WorkspaceTargetRef::Local { profile_id: None },
            path.to_string_lossy().into_owned(),
            "local".to_owned(),
            path.parent()
                .map(|parent| parent.to_string_lossy().into_owned()),
        ),
        FileEndpoint::Container { .. } => return,
    };
    let root_path = configured_root_path.map(str::to_owned).or(root_path);
    use kerminal_application::workspace::{
        WorkspaceFileAccess, WorkspaceFileSource, WorkspaceSessionTab,
    };
    let id = kerminal_domain::identity::TabId::new();
    let tab = WorkspaceSessionTab::WorkspaceFile {
        id: id.clone(),
        tab_group_id: None,
        title: selection_name.to_owned(),
        machine_id,
        target,
        path,
        root_path,
        access: WorkspaceFileAccess::Readonly,
        source: WorkspaceFileSource::ComposeYaml,
    };
    match root.open_host_document_descriptor(tab, endpoint, None, false, cx) {
        Ok(owner) => {
            root.refresh_workspace_views(cx);
            root.activate_workspace_tab(&owner, window, cx);
            root.persist_workspace_snapshot(cx);
        }
        Err(error) => {
            root.status = Some(error.public_message().into());
            cx.notify();
        }
    }
}

/// The Compose function only accepts the host file system endpoint, to avoid sending the host path incorrectly to the container's file browser.
///
/// @author kongweiguang
fn is_host_file_endpoint(endpoint: &FileEndpoint) -> bool {
    matches!(
        endpoint,
        FileEndpoint::Local { .. } | FileEndpoint::Remote { .. }
    )
}

/// Root refuses to establish connections with tmux, or when synchronization of global state is required, it fails to update the global state properly. As a result, the original operation panel is also affected, causing no visible feedback for users.
///
/// @author kongweiguang
fn report_tmux_rejection(
    root: &mut RootView,
    operations_view: &Entity<OperationsView>,
    target: &TmuxTarget,
    message: gpui_kit::SharedString,
    cx: &mut Context<RootView>,
) {
    let feedback = message.to_string();
    root.status = Some(message);
    operations_view.update(cx, |view, view_cx| {
        view.report_tmux_action_rejected(target, feedback, view_cx);
    });
    cx.notify();
}

/// Convert the TMUX shortcuts into precise UI input events, using pane-binding instead of bypassing the session FIFO or terminal protocol encoding.
///
/// @author kongweiguang
fn send_tmux_quickref(
    root: &mut RootView,
    request: TmuxQuickrefRequest<'_>,
    operations_view: &Entity<OperationsView>,
    cx: &mut Context<RootView>,
) {
    let TmuxQuickrefRequest {
        pane_id,
        binding,
        target,
        session_id,
        text,
        kind,
    } = request;
    if !tmux_quickref_is_current(root, pane_id, binding, target, session_id) {
        report_tmux_rejection(
            root,
            operations_view,
            target,
            crate::locale::text(
                "tmux 终端目标已变化；快捷内容未发送，请重新选择。",
                "The tmux terminal target changed; nothing was sent. Select it again.",
            ),
            cx,
        );
        return;
    }
    if target.validate().is_err() || !valid_quickref_text(text, kind) {
        report_tmux_rejection(
            root,
            operations_view,
            target,
            crate::locale::text(
                "tmux 快捷内容无效，未发送。",
                "The tmux quickref payload is invalid and was not sent.",
            ),
            cx,
        );
        return;
    }

    let first_event = match kind {
        TmuxQuickrefKind::Command => TerminalInputEvent::Paste(text.to_owned()),
        TmuxQuickrefKind::Shortcut => TerminalInputEvent::Key(TerminalKeyEvent {
            key: TerminalKey::Character('b'),
            phase: KeyPhase::Press,
            modifiers: InputModifiers {
                control: true,
                ..InputModifiers::default()
            },
        }),
    };
    if !enqueue_tmux_event(root, binding, first_event, cx) {
        report_tmux_rejection(
            root,
            operations_view,
            target,
            crate::locale::text(
                "终端输入队列已拒绝此 Quickref，内容未发送。",
                "The terminal input queue rejected this quickref; nothing was sent.",
            ),
            cx,
        );
        return;
    }

    match kind {
        TmuxQuickrefKind::Command => {
            if !enqueue_tmux_event(
                root,
                binding,
                TerminalInputEvent::Key(TerminalKeyEvent {
                    key: TerminalKey::Enter,
                    phase: KeyPhase::Press,
                    modifiers: InputModifiers::default(),
                }),
                cx,
            ) {
                report_tmux_rejection(
                    root,
                    operations_view,
                    target,
                    crate::locale::text(
                        "命令已粘贴，但提交键未能排队；请检查终端后再操作。",
                        "The command was pasted, but Enter could not be queued. Check the terminal before continuing.",
                    ),
                    cx,
                );
            }
        }
        TmuxQuickrefKind::Shortcut => {
            let Some(key) = text.chars().nth(1) else {
                return;
            };
            if !enqueue_tmux_event(root, binding, tmux_shortcut_key_event(key), cx) {
                report_tmux_rejection(
                    root,
                    operations_view,
                    target,
                    crate::locale::text(
                        "tmux 前缀已发送，但后续按键未能排队。",
                        "The tmux prefix was sent, but the following key could not be queued.",
                    ),
                    cx,
                );
            } else if key == 'd' {
                // When the quick command Ctrl-b d is triggered, it will clean up any attachments during the running period and trigger a gentle refresh. This behavior is consistent with the end-to-end exit button.
                if root.runtime_tmux_attachments.remove(pane_id).is_some() {
                    root.refresh_operations_panel_targets(cx);
                }
                schedule_tmux_panel_refresh(operations_view, cx);
                cx.notify();
            }
        }
    }
}

/// Character shortcuts allow you to enter text with just one key press. However, legacy terminals
/// do not generate characters for bare “Character” events. Therefore, it’s not possible to queue
/// only empty events. Additionally, the physical key assignments are retained, allowing Kitty mode
/// to encode data according to current protocols.
///
/// @author kongweiguang
fn tmux_shortcut_key_event(key: char) -> TerminalInputEvent {
    TerminalInputEvent::KeyWithText {
        event: TerminalKeyEvent {
            key: TerminalKey::Character(key),
            phase: KeyPhase::Press,
            modifiers: InputModifiers::default(),
        },
        text: key.to_string(),
        alternates: Default::default(),
    }
}

/// Force the event to be marked as “Invalidated”. Synthetic shortcuts should not interfere with the normal text in the command line. The “work” item should only be placed once in the FIFO.
///
/// @author kongweiguang
fn enqueue_tmux_event(
    root: &mut RootView,
    binding: &UiSessionBinding,
    event: TerminalInputEvent,
    cx: &mut Context<RootView>,
) -> bool {
    root.enqueue_session_command(
        SessionCommand::UiInput(Box::new(super::session_queue::UiInputWork::new(
            UiTerminalInputRequest {
                binding: binding.clone(),
                expected_context: None,
                projection: UiInputProjection::Invalidates,
                event,
            },
            None,
        ))),
        cx,
    )
}

/// The current workspace must still use the same focused Terminal pane, and the runtime, handler, and persistent tmux binding must all be consistent.
///
/// @author kongweiguang
fn tmux_quickref_is_current(
    root: &RootView,
    pane_id: &kerminal_domain::identity::PaneId,
    binding: &UiSessionBinding,
    target: &TmuxTarget,
    _session_id: &str,
) -> bool {
    if root.center_panel != CenterPanel::Terminal {
        return false;
    }
    let Some(controller) = root.workspace_controller.as_ref() else {
        return false;
    };
    let snapshot = controller.snapshot();
    let Some(tab_id) = snapshot.active_tab_id.as_ref() else {
        return false;
    };
    if snapshot.focused_pane_id.as_ref() != Some(pane_id)
        || !snapshot.terminal_tabs.iter().any(|tab| {
            tab.id() == tab_id
                && tab
                    .terminal_layout()
                    .is_some_and(|layout| layout.contains_pane(pane_id))
        })
    {
        return false;
    }
    let Some(pane) = root.workspace_runtime.pane(pane_id) else {
        return false;
    };
    let expected_owner = SessionOwner::Ui {
        tab_id: tab_id.clone(),
        pane_id: pane_id.clone(),
    };
    let Some(session) = pane.session_id.as_ref() else {
        return false;
    };
    let Some(registration) = root.pane_input_handlers.get(session) else {
        return false;
    };
    let target_is_same_transport = matches!(
        (pane.target.as_ref(), pane.persisted.target.as_ref()),
        (Some(SessionTarget::Ssh(actual)), Some(WorkspaceTargetRef::Ssh { host_id }))
            if &actual.host_id == host_id
    ) || matches!(
        (pane.target.as_ref(), pane.persisted.target.as_ref()),
        (
            Some(SessionTarget::Local(_)),
            Some(WorkspaceTargetRef::Local { .. })
        )
    );
    pane.tab_id == *tab_id
        && pane.phase == RuntimePanePhase::Ready
        && session == &binding.session_id
        && binding.owner == expected_owner
        && registration.binding == *binding
        && target_is_same_transport
        && focused_tmux_attach_binding(root)
            .is_some_and(|terminal| terminal.target.matches_tmux_target(target))
}

/// Compare the target identity saved during the `tmux attach` command. It’s important to ensure that the shortcut functions remain consistent, regardless of changes in the host machine used for the connection.
///
/// @author kongweiguang
fn tmux_binding_matches_request(
    binding: &WorkspaceTmuxBinding,
    target: &TmuxTarget,
    session_id: &str,
) -> bool {
    target.validate().is_ok()
        && binding.session_id == session_id
        && tmux_binding_target_ref(target).as_deref() == Some(binding.target_ref.as_str())
        && binding.socket_name == target.socket_name
        && binding.socket_path == target.socket_path
}

/// The size of the Quickref payload is limited to a single line of commands, or a single visible key press using tmux’s Ctrl-B mechanism.
///
/// @author kongweiguang
fn valid_quickref_text(text: &str, kind: TmuxQuickrefKind) -> bool {
    match kind {
        TmuxQuickrefKind::Command => {
            !text.is_empty()
                && text.len() <= 2_048
                && !text.chars().any(char::is_control)
                && !text
                    .chars()
                    .any(|character| matches!(character, '\r' | '\n'))
        }
        TmuxQuickrefKind::Shortcut => {
            let mut chars = text.chars();
            chars.next() == Some('\u{2}')
                && chars.next().is_some_and(|key| key.is_ascii_graphic())
                && chars.next().is_none()
        }
    }
}

/// Extract the read-only target of the tmux quickref from the current explicit focus of Root. If there is no focus or the connection fails, the sending interface will be hidden.
///
/// @author kongweiguang
pub(super) fn focused_tmux_quickref_binding(
    root: &RootView,
) -> Option<TmuxQuickrefTerminalBinding> {
    if root.center_panel != CenterPanel::Terminal {
        return None;
    }
    let snapshot = root.workspace_controller.as_ref()?.snapshot();
    let tab_id = snapshot.active_tab_id.as_ref()?;
    let pane_id = snapshot.focused_pane_id.as_ref()?;
    if !snapshot.terminal_tabs.iter().any(|tab| {
        tab.id() == tab_id
            && tab
                .terminal_layout()
                .is_some_and(|layout| layout.contains_pane(pane_id))
    }) {
        return None;
    }
    let pane = root.workspace_runtime.pane(pane_id)?;
    if pane.tab_id != *tab_id
        || pane.phase != RuntimePanePhase::Ready
        || !matches!(
            pane.target.as_ref(),
            Some(SessionTarget::Ssh(_) | SessionTarget::Local(_))
        )
    {
        return None;
    }
    let session_id = pane.session_id.as_ref()?;
    let binding = root.pane_input_handlers.get(session_id)?.binding.clone();
    if binding.session_id != *session_id
        || binding.owner
            != (SessionOwner::Ui {
                tab_id: tab_id.clone(),
                pane_id: pane_id.clone(),
            })
    {
        return None;
    }
    Some(TmuxQuickrefTerminalBinding {
        pane_id: pane_id.clone(),
        binding,
    })
}

/// Return the tmux session bound to the currently focused terminal: prioritize persistent tmux panes; otherwise, fallback to the running instance of the same session for additional logging.
///
/// @author kongweiguang
fn active_tmux_binding_for_terminal<'a>(
    root: &'a RootView,
    terminal: &TmuxAttachTerminalBinding,
) -> Option<&'a WorkspaceTmuxBinding> {
    let pane = root.workspace_runtime.pane(&terminal.pane_id)?;
    if let Some(persisted) = pane.persisted.tmux_binding.as_ref() {
        return Some(persisted);
    }
    root.runtime_tmux_attachments
        .get(&terminal.pane_id)
        .filter(|entry| {
            entry.session_id == terminal.binding.session_id
                && entry.session_generation == terminal.binding.session_generation
        })
        .map(|entry| &entry.binding)
}

/// The current session marker prioritizes reading the persistent data stored in the focused pane. Additionally, it reads the additional records generated during the same session. No guesses are made based on click history.
///
/// @author kongweiguang
pub(super) fn focused_tmux_current_session_id(root: &RootView) -> Option<String> {
    let terminal = focused_tmux_attach_binding(root)?;
    let binding = active_tmux_binding_for_terminal(root, &terminal)?;
    tmux_binding_matches_request(
        binding,
        &terminal.target.to_tmux_target(),
        &binding.session_id,
    )
    .then(|| binding.session_id.clone())
}

/// The name is only used to display the fallback in the current row. The precise pane/host and session generation are still used for validation. However, when executing commands, the session ID from the snapshot is still utilized.
///
/// @author kongweiguang
pub(super) fn focused_tmux_current_session_name(root: &RootView) -> Option<String> {
    let terminal = focused_tmux_attach_binding(root)?;
    let binding = active_tmux_binding_for_terminal(root, &terminal)?;
    let name = binding.session_name.trim();
    (tmux_binding_matches_request(
        binding,
        &terminal.target.to_tmux_target(),
        &binding.session_id,
    ) && !name.is_empty())
    .then(|| binding.session_name.clone())
}

/// Project only the focused, Ready host-local or SSH pane; typed target and owner prevent cross-pane fallback.
///
/// @author kongweiguang
pub(super) fn focused_tmux_attach_binding(root: &RootView) -> Option<TmuxAttachTerminalBinding> {
    if root.center_panel != CenterPanel::Terminal {
        return None;
    }
    let snapshot = root.workspace_controller.as_ref()?.snapshot();
    let tab_id = snapshot.active_tab_id.as_ref()?;
    let pane_id = snapshot.focused_pane_id.as_ref()?;
    if !snapshot.terminal_tabs.iter().any(|tab| {
        tab.id() == tab_id
            && tab
                .terminal_layout()
                .is_some_and(|layout| layout.contains_pane(pane_id))
    }) {
        return None;
    }
    let pane = root.workspace_runtime.pane(pane_id)?;
    let target = match (pane.target.as_ref()?, pane.persisted.target.as_ref()?) {
        (SessionTarget::Ssh(actual), WorkspaceTargetRef::Ssh { host_id })
            if &actual.host_id == host_id
                && pane
                    .persisted
                    .remote_host_id
                    .as_ref()
                    .is_none_or(|persisted| persisted == host_id)
                && pane.persisted.profile_id.is_none() =>
        {
            TmuxAttachTarget::Ssh {
                host_id: actual.host_id.clone(),
            }
        }
        (SessionTarget::Local(actual), WorkspaceTargetRef::Local { profile_id })
            if pane.persisted.remote_host_id.is_none()
                && !tmux_local_shell_is_wsl(&actual.program)
                && pane.persisted.profile_id.as_ref() == profile_id.as_ref() =>
        {
            TmuxAttachTarget::Local {
                profile_id: profile_id.clone(),
            }
        }
        _ => return None,
    };
    if pane.phase != RuntimePanePhase::Ready || pane.tab_id != *tab_id {
        return None;
    }
    let session_id = pane.session_id.as_ref()?;
    let binding = root.pane_input_handlers.get(session_id)?.binding.clone();
    if binding.session_id != *session_id
        || binding.owner
            != (SessionOwner::Ui {
                tab_id: tab_id.clone(),
                pane_id: pane_id.clone(),
            })
    {
        return None;
    }
    Some(TmuxAttachTerminalBinding {
        pane_id: pane_id.clone(),
        target,
        binding,
        working_directory: pane
            .persisted
            .current_cwd
            .clone()
            .or_else(|| pane.persisted.cwd.clone()),
    })
}

/// The service target of the local tmux is the host machine itself. It is recommended to avoid directly starting the WSL pane, so as not to send the list of hosts to the WSL tmux.
///
/// @author kongweiguang
fn tmux_local_shell_is_wsl(program: &OsStr) -> bool {
    let Some(program) = program.to_str() else {
        return false;
    };
    program.rsplit(['\\', '/']).next().is_some_and(|name| {
        name.eq_ignore_ascii_case("wsl.exe") || name.eq_ignore_ascii_case("wsl")
    })
}

/// Create endpoints for the container file panel, ensuring that file operations are always associated with the appropriate targets that trigger those events.
fn container_file_endpoint(
    target: &ContainerTarget,
    path: &str,
) -> Result<FileEndpoint, FilePathError> {
    Ok(FileEndpoint::Container {
        host_id: target.host_id.clone(),
        runtime: target.runtime,
        container_id: target.container_id.clone(),
        path: RemotePath::parse(path)?,
    })
}

/// Open the container directory specified by the Operations events. If any services are missing or the path is incorrect, relevant errors will be displayed.
///
/// Fixed items, Operations events, and outdated frames that are delayed will all be processed here.
/// Therefore, it is necessary to review the frozen plugin view in this area. We cannot rely solely
/// on the status of the calling party's buttons. Container files are executed via SSH: when there
/// is a host, the SSH unit must also be enabled, and the host still needs to be identified as an
/// SSH host in the navigation directory. An empty registry indicates that no declarations have been
/// injected during testing or offline assembly. It is treated as enabled, and the state is
/// consistent with the restoration of the workspace gate. Any failures only result in a write-only
/// status; no endpoints are created, nor remote I/O is initiated.
///
/// @author kongweiguang
pub(super) fn open_container_files(
    root: &mut RootView,
    target: &ContainerTarget,
    path: &str,
    window: &mut Window,
    cx: &mut Context<RootView>,
) {
    let containers_enabled = root.services.plugins.tools().is_empty()
        || root.services.plugins.tool_enabled("containers");
    if !containers_enabled {
        root.status = Some(crate::locale::text(
            "容器插件已禁用，请先在插件设置中启用。",
            "The containers plugin is disabled. Enable it in plugin settings first.",
        ));
        cx.notify();
        return;
    }
    if let Some(host_id) = target.host_id.as_ref() {
        if root
            .services
            .hosts
            .as_ref()
            .is_some_and(|hosts| !hosts.protocol_enabled(RemoteProtocol::Ssh))
        {
            root.status = Some(crate::locale::text(
                "SSH 已禁用，请先在插件设置中启用。",
                "SSH is disabled. Enable it in plugin settings first.",
            ));
            cx.notify();
            return;
        }
        let host_available = root
            .host_navigation
            .as_ref()
            .is_some_and(|navigation| navigation.read(cx).ssh_host_group_id(host_id).is_some());
        if !host_available {
            root.status = Some(crate::locale::text(
                "SSH 主机已不存在或协议已变化，无法打开容器文件。",
                "The SSH host no longer exists or its protocol changed; container files cannot be opened.",
            ));
            cx.notify();
            return;
        }
    }
    let endpoint = match container_file_endpoint(target, path) {
        Ok(endpoint) => endpoint,
        Err(_) => {
            root.status = Some(crate::locale::text(
                "容器路径无效。",
                "Invalid container path.",
            ));
            cx.notify();
            return;
        }
    };
    let Some(files_pane) = root.files_pane.clone() else {
        root.status = Some(crate::locale::text(
            "容器文件服务尚未配置。",
            "Container file service is unavailable.",
        ));
        cx.notify();
        return;
    };

    files_pane.update(cx, |pane, cx| pane.open_endpoint(endpoint, cx));
    root.open_shared_sftp_workbench(window, cx);
}

/// Convert the parameters of the container exec into pane intent that can be used by the Root renderer; one-time commands are not written into the recovery snapshot.
fn container_exec_intent(target: &ContainerTarget, command: &[String]) -> WorkspaceTerminalIntent {
    let workspace_target =
        target
            .host_id
            .as_ref()
            .map(|host_id| WorkspaceTargetRef::DockerContainer {
                host_id: host_id.clone(),
                container_id: target.container_id.clone(),
                runtime: match target.runtime {
                    ContainerRuntime::Docker => WorkspaceContainerRuntime::Docker,
                    ContainerRuntime::Podman => WorkspaceContainerRuntime::Podman,
                },
                container_name: None,
                user: None,
                workdir: None,
            });
    let machine_id = target.host_id.as_ref().map_or_else(
        || "machine-local-container".to_owned(),
        |host| host.as_str().to_owned(),
    );
    let shell = command.first().cloned();
    let args = Some(command.iter().skip(1).cloned().collect());
    let pane = workspace_pane(
        machine_id,
        WorkspacePaneMode::Container,
        workspace_target,
        target.host_id.clone(),
        Some(target.container_id.clone()),
        None,
        shell,
        args,
        None,
        None,
        None,
        None,
    );
    let title = crate::locale::text(
        format!("容器 {} 执行", short_id(&target.container_id)),
        format!("Container {} exec", short_id(&target.container_id)),
    )
    .to_string();
    WorkspaceTerminalIntent {
        pane,
        title,
        kind: WorkspaceTerminalOpenKind::ContainerExec {
            target: target.clone(),
            command: command.to_vec(),
        },
        // Custom commands cannot be safely replayed from workspace snapshots. Therefore, this execution is always a temporary pane.
        transient: true,
    }
}

/// The log continues to be output on the new host’s terminal. The title remains the same as the container name at the time of initiation. The command does not enter the workspace, and the replay path is not restored.
/// @author kongweiguang
fn container_logs_intent(target: &ContainerTarget, name: &str) -> WorkspaceTerminalIntent {
    let workspace_target = target
        .host_id
        .as_ref()
        .map(|host_id| WorkspaceTargetRef::Ssh {
            host_id: host_id.clone(),
        });
    let pane = workspace_pane(
        target
            .host_id
            .as_ref()
            .map_or_else(|| "machine-local".to_owned(), |id| id.as_str().to_owned()),
        if target.host_id.is_some() {
            WorkspacePaneMode::Ssh
        } else {
            WorkspacePaneMode::Local
        },
        workspace_target.or(Some(WorkspaceTargetRef::Local { profile_id: None })),
        target.host_id.clone(),
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
    );
    WorkspaceTerminalIntent {
        pane,
        title: format!("{name} logs"),
        kind: WorkspaceTerminalOpenKind::ContainerLogs {
            target: target.clone(),
        },
        transient: true,
    }
}

/// It will queue the original pane only when both precise pane binding and trusted shell dialects are satisfied. After queuing both the command and Enter key, it will return the binding, allowing the host to restore the focus of the original pane.
///
/// @author kongweiguang
fn attach_tmux_in_current_terminal(
    root: &mut RootView,
    target: &TmuxTarget,
    session_id: &str,
    session_name: &str,
    terminal: Option<&TmuxAttachTerminalBinding>,
    operations_view: &Entity<crate::features::operations::OperationsView>,
    cx: &mut Context<RootView>,
) -> Option<UiSessionBinding> {
    if !operations_view
        .read(cx)
        .tmux_session_attach_allowed(target, session_id)
    {
        report_tmux_rejection(
            root,
            operations_view,
            target,
            crate::locale::text(
                "tmux 会话状态已变化，请刷新会话列表后重试。",
                "The tmux session state changed; refresh the session list and retry.",
            ),
            cx,
        );
        return None;
    }
    if target.validate().is_err() || !valid_tmux_session_id(session_id) {
        report_tmux_rejection(
            root,
            operations_view,
            target,
            crate::locale::text(
                "tmux 会话目标无效，未发送连接命令。",
                "Invalid tmux session target; no command was sent.",
            ),
            cx,
        );
        return None;
    }
    let Some(terminal) = terminal else {
        report_tmux_rejection(
            root,
            operations_view,
            target,
            crate::locale::text(
                "请先聚焦一个已就绪的本机或 SSH 终端，再连接 tmux 会话。",
                "Focus a ready local or SSH terminal before attaching to a tmux session.",
            ),
            cx,
        );
        return None;
    };
    let Some(binding) = current_tmux_terminal_binding(root, target, terminal) else {
        report_tmux_rejection(
            root,
            operations_view,
            target,
            crate::locale::text(
                "当前终端或目标已变化；tmux 命令未发送，请切回对应终端后重试。",
                "The focused terminal or target changed; tmux was not sent. Return to the matching terminal and retry.",
            ),
            cx,
        );
        return None;
    };
    let Some(shell_dialect) = tmux_shell_dialect_for_binding(root, &binding) else {
        report_tmux_rejection(
            root,
            operations_view,
            target,
            crate::locale::text(
                "无法确认当前终端的 shell 方言，不能安全生成 tmux 命令；未发送。",
                "The focused terminal shell is not confirmed, so no tmux command was sent.",
            ),
            cx,
        );
        return None;
    };
    if shell_dialect == RemoteShellDialect::Unknown {
        report_tmux_rejection(
            root,
            operations_view,
            target,
            crate::locale::text(
                "无法确认当前终端的 shell 方言，不能安全生成 tmux 命令；未发送。",
                "The focused terminal shell is not confirmed, so no tmux command was sent.",
            ),
            cx,
        );
        return None;
    }
    let Some(command) = tmux_attach_command(target, session_id, shell_dialect) else {
        report_tmux_rejection(
            root,
            operations_view,
            target,
            crate::locale::text(
                "无法为当前终端安全编码 tmux 命令；未发送。",
                "The tmux command could not be encoded safely for this terminal; nothing was sent.",
            ),
            cx,
        );
        return None;
    };
    if let Some(current_tmux) = active_tmux_binding_for_terminal(root, terminal) {
        let message = if tmux_binding_matches_request(current_tmux, target, session_id) {
            crate::locale::text(
                "当前终端已经连接此 tmux 会话；如需退出请点击顶部或行右侧的退出按钮。",
                "This terminal is already attached to that tmux session; use the Exit/Detach button to leave.",
            )
        } else {
            crate::locale::text(
                "当前终端已连接其他 tmux 会话，请先退出当前 tmux 会话后再切换。",
                "This terminal is attached to another tmux session. Exit or detach before switching.",
            )
        };
        report_tmux_rejection(root, operations_view, target, message, cx);
        return None;
    }
    if !enqueue_tmux_event(root, &binding, TerminalInputEvent::Paste(command), cx) {
        report_tmux_rejection(
            root,
            operations_view,
            target,
            crate::locale::text(
                "当前终端暂时不能接收输入，连接命令未发送。",
                "The focused terminal cannot accept input; the attach command was not sent.",
            ),
            cx,
        );
        return None;
    }
    if !enqueue_tmux_event(
        root,
        &binding,
        TerminalInputEvent::Key(TerminalKeyEvent {
            key: TerminalKey::Enter,
            phase: KeyPhase::Press,
            modifiers: InputModifiers::default(),
        }),
        cx,
    ) {
        report_tmux_rejection(
            root,
            operations_view,
            target,
            crate::locale::text(
                "连接命令已写入，但提交键未能排队；请检查终端后再操作。",
                "The attach command was written, but Enter could not be queued. Check the terminal before continuing.",
            ),
            cx,
        );
        return None;
    }
    if let Some(target_ref) = tmux_binding_target_ref(target) {
        let observed_tmux_snapshot_generation = operations_view.read(cx).tmux_snapshot_generation();
        root.runtime_tmux_attachments.insert(
            terminal.pane_id.clone(),
            RuntimeTmuxAttachment {
                session_id: binding.session_id.clone(),
                session_generation: binding.session_generation,
                observed_tmux_snapshot_generation,
                binding: WorkspaceTmuxBinding {
                    target_ref,
                    session_id: session_id.to_owned(),
                    session_name: session_name.to_owned(),
                    attached_at: String::new(),
                    socket_name: target.socket_name.clone(),
                    socket_path: target.socket_path.clone(),
                },
            },
        );
    }
    operations_view.update(cx, |view, view_cx| {
        view.report_tmux_attach_queued(target, session_id, session_name, terminal, view_cx);
    });
    root.refresh_operations_panel_targets(cx);
    schedule_tmux_panel_refresh(operations_view, cx);
    cx.notify();
    Some(binding)
}

/// The detach operation only sends default prefix commands to the FIFO associated with the original
/// pane. It does not attempt to guess the number of clients based on the number of host clients,
/// nor does it attempt to process detach commands issued from unknown shells. The pane
/// owner/generation that becomes frozen during the process will be verified again before being
/// added to the queue. Failed or half-executed commands will not be automatically reattempted or
/// replayed.
///
/// @author kongweiguang
fn detach_tmux_in_current_terminal(
    root: &mut RootView,
    target: &TmuxTarget,
    terminal: &TmuxAttachTerminalBinding,
    operations_view: &Entity<OperationsView>,
    window: &mut Window,
    cx: &mut Context<RootView>,
) {
    let binding = current_tmux_terminal_binding(root, target, terminal);
    let Some(binding) = binding.filter(|_| {
        !root.tool_panel_overlay_focus_is_blocked(window, cx)
            && operations_view
                .read(cx)
                .tmux_detach_request_is_current(target, terminal)
    }) else {
        operations_view.update(cx, |view, cx| {
            view.report_tmux_detach_current_result(target, terminal, false, cx);
        });
        root.status = Some(crate::locale::text(
            "当前终端或目标已变化；tmux 分离按键未发送，请重新核对。",
            "The terminal or target changed; no tmux detach keys were sent. Review the target again.",
        ));
        cx.notify();
        return;
    };
    for event in tmux_detach_key_events() {
        if !enqueue_tmux_event(root, &binding, event, cx) {
            operations_view.update(cx, |view, cx| {
                view.report_tmux_detach_current_result(target, terminal, false, cx);
            });
            root.status = Some(crate::locale::text(
                "分离按键未能完整排队；请核对原终端，不会自动重放。",
                "The detach sequence could not be fully queued. Inspect the original terminal; it will not be replayed.",
            ));
            cx.notify();
            return;
        }
    }
    root.runtime_tmux_attachments.remove(&terminal.pane_id);
    operations_view.update(cx, |view, cx| {
        view.report_tmux_detach_current_result(target, terminal, true, cx);
    });
    root.refresh_operations_panel_targets(cx);
    schedule_tmux_panel_refresh(operations_view, cx);
    if let SessionOwner::Ui { tab_id, pane_id } = &binding.owner {
        root.focused_agent_terminal = false;
        root.request_workspace_pane_focus(tab_id.clone(), pane_id.clone(), window, cx);
    }
    cx.notify();
}

/// After the attach/detach operation is completed at the terminal, the tmux list is refreshed once to ensure that the number of clients and their attachment status are automatically synchronized with the panel.
///
/// @author kongweiguang
fn schedule_tmux_panel_refresh(
    operations_view: &Entity<OperationsView>,
    cx: &mut Context<RootView>,
) {
    let view = operations_view.downgrade();
    cx.spawn(async move |_, cx| {
        cx.background_executor()
            .timer(TMUX_POST_ACTION_REFRESH_DELAY)
            .await;
        let _ = view.update(cx, |view, cx| {
            view.refresh_tmux_if_idle(cx);
        });
    })
    .detach();
}

/// Use the authoritative `list_sessions` snapshot to verify additional records during operation, and automatically remove the attachments of panes that have been manually detached/destroyed or become invalid.
///
/// @author kongweiguang
fn reconcile_runtime_tmux_attachments(
    root: &mut RootView,
    target: &TmuxTarget,
    snapshot_generation: u64,
    sessions: &[TmuxSession],
    cx: &mut Context<RootView>,
) {
    let before_len = root.runtime_tmux_attachments.len();
    root.runtime_tmux_attachments
        .retain(|pane_id, _| root.workspace_runtime.pane(pane_id).is_some());
    let pruned = root.runtime_tmux_attachments.len() != before_len;
    let reconciled = reconcile_runtime_tmux_attachments_map(
        &mut root.runtime_tmux_attachments,
        target,
        snapshot_generation,
        sessions,
    );
    if pruned || reconciled {
        root.refresh_operations_panel_targets(cx);
        cx.notify();
    }
}

/// Run tmux with generation-based convergence and snapshot-based refresh; only consume new snapshots that occur after the attachment moment, to avoid accidentally clearing old lists during the newly established attachment state.
///
/// @author kongweiguang
fn reconcile_runtime_tmux_attachments_map(
    attachments: &mut HashMap<PaneId, RuntimeTmuxAttachment>,
    target: &TmuxTarget,
    snapshot_generation: u64,
    sessions: &[TmuxSession],
) -> bool {
    let Some(target_ref) = tmux_binding_target_ref(target) else {
        return false;
    };
    let mut changed = false;
    attachments.retain(|_, entry| {
        if snapshot_generation <= entry.observed_tmux_snapshot_generation
            || entry.binding.target_ref != target_ref
            || entry.binding.socket_name != target.socket_name
            || entry.binding.socket_path != target.socket_path
        {
            return true;
        }
        let Some(live) = sessions
            .iter()
            .find(|session| session.id == entry.binding.session_id)
        else {
            changed = true;
            return false;
        };
        if !live.attached || live.clients == 0 {
            changed = true;
            return false;
        }
        if entry.binding.session_name != live.name {
            entry.binding.session_name = live.name.clone();
            changed = true;
        }
        true
    });
    changed
}

/// Generate both Ctrl-B and d key events in the same FIFO based on the separation behavior of the main component. No shell commands are sent.
///
/// @author kongweiguang
fn tmux_detach_key_events() -> [TerminalInputEvent; 2] {
    [
        TerminalInputEvent::Key(TerminalKeyEvent {
            key: TerminalKey::Character('b'),
            phase: KeyPhase::Press,
            modifiers: InputModifiers {
                control: true,
                ..InputModifiers::default()
            },
        }),
        tmux_shortcut_key_event('d'),
    ]
}

/// Only services whose context matches that of the current session, owner, and generation are read. guessing the language based on local conditions or SSH parameters is prohibited.
///
/// @author kongweiguang
fn tmux_shell_dialect_for_binding(
    root: &RootView,
    binding: &UiSessionBinding,
) -> Option<RemoteShellDialect> {
    let cached = root.terminal_command_contexts.get(&binding.session_id)?;
    (cached.binding == *binding
        && cached.context.session_id == binding.session_id
        && cached.context.owner == binding.owner
        && cached.context.session_generation == binding.session_generation)
        .then_some(cached.context.shell_dialect)
}

/// The currently verified pane owner of the Root is associated with the key press queue. If the target changes, caching projections will be rejected.
///
/// @author kongweiguang
fn current_tmux_terminal_binding(
    root: &RootView,
    target: &TmuxTarget,
    expected: &TmuxAttachTerminalBinding,
) -> Option<UiSessionBinding> {
    if target.validate().is_err()
        || !expected.target.matches_tmux_target(target)
        || root.center_panel != CenterPanel::Terminal
    {
        return None;
    }
    let snapshot = root.workspace_controller.as_ref()?.snapshot();
    let tab_id = snapshot.active_tab_id.as_ref()?;
    let pane_id = snapshot.focused_pane_id.as_ref()?;
    if pane_id != &expected.pane_id
        || !snapshot.terminal_tabs.iter().any(|tab| {
            tab.id() == tab_id
                && tab
                    .terminal_layout()
                    .is_some_and(|layout| layout.contains_pane(pane_id))
        })
    {
        return None;
    }
    let pane = root.workspace_runtime.pane(pane_id)?;
    let session_id = pane.session_id.as_ref()?;
    let registration = root.pane_input_handlers.get(session_id)?;
    let owner = SessionOwner::Ui {
        tab_id: tab_id.clone(),
        pane_id: pane_id.clone(),
    };
    let persisted_host_matches = match expected.target.host_id() {
        Some(host_id) => pane
            .persisted
            .remote_host_id
            .as_ref()
            .is_none_or(|persisted| persisted == host_id),
        None => pane.persisted.remote_host_id.is_none(),
    };
    if pane.tab_id != *tab_id
        || pane.phase != RuntimePanePhase::Ready
        || !persisted_host_matches
        || !tmux_target_matches_terminal(
            target,
            pane.target.as_ref()?,
            pane.persisted.target.as_ref()?,
        )
        || session_id != &expected.binding.session_id
        || expected.binding.owner != owner
        || registration.binding != expected.binding
    {
        return None;
    }
    Some(registration.binding.clone())
}

/// Exact host/profile and persisted workspace target must agree with the runtime transport.
///
/// @author kongweiguang
fn tmux_target_matches_terminal(
    target: &TmuxTarget,
    session_target: &SessionTarget,
    workspace_target: &WorkspaceTargetRef,
) -> bool {
    if target.validate().is_err() {
        return false;
    }
    match (target.host_id.as_ref(), session_target, workspace_target) {
        (Some(requested), SessionTarget::Ssh(actual), WorkspaceTargetRef::Ssh { host_id }) => {
            target.profile_id.is_none() && requested == &actual.host_id && requested == host_id
        }
        (None, SessionTarget::Local(_), WorkspaceTargetRef::Local { profile_id }) => {
            target.profile_id.as_ref() == profile_id.as_ref()
        }
        _ => false,
    }
}

/// The argv is encoded according to the trusted shell dialect of the current terminal. In PowerShell, operators must be explicitly specified; values that are unknown should be rejected.
///
/// @author kongweiguang
fn tmux_attach_command(
    target: &TmuxTarget,
    session_id: &str,
    shell_dialect: RemoteShellDialect,
) -> Option<String> {
    if target.validate().is_err()
        || !valid_tmux_session_id(session_id)
        || shell_dialect == RemoteShellDialect::Unknown
    {
        return None;
    }
    let mut arguments = vec![
        target
            .tmux_path
            .as_deref()
            .filter(|path| !path.trim().is_empty())
            .unwrap_or("tmux")
            .to_owned(),
    ];
    if let Some(socket_name) = target.socket_name.as_deref() {
        arguments.extend(["-L".to_owned(), socket_name.to_owned()]);
    } else if let Some(socket_path) = target.socket_path.as_deref() {
        arguments.extend(["-S".to_owned(), socket_path.to_owned()]);
    }
    arguments.extend([
        "attach-session".to_owned(),
        "-t".to_owned(),
        session_id.to_owned(),
    ]);
    let arguments = arguments
        .iter()
        .map(|argument| crate::shell_arguments::quote_shell_argument(argument, shell_dialect))
        .collect::<Option<Vec<_>>>()?;
    let command = arguments.join(" ");
    Some(match shell_dialect {
        RemoteShellDialect::PowerShell => format!("& {command}"),
        RemoteShellDialect::Posix | RemoteShellDialect::Fish => command,
        RemoteShellDialect::Unknown => return None,
    })
}

/// Only accept tmux's stable `$N` session ID form so shell input cannot become an arbitrary command.
///
/// @author kongweiguang
fn valid_tmux_session_id(value: &str) -> bool {
    value.strip_prefix('$').is_some_and(|digits| {
        !digits.is_empty() && digits.bytes().all(|byte| byte.is_ascii_digit())
    })
}

/// Generates a minimal complete workspace pane DTO; all data is created simultaneously, and all data is assigned to the same reservation.
#[allow(clippy::too_many_arguments)]
fn workspace_pane(
    machine_id: String,
    mode: WorkspacePaneMode,
    target: Option<WorkspaceTargetRef>,
    remote_host_id: Option<kerminal_domain::identity::HostId>,
    container_id: Option<String>,
    profile_id: Option<String>,
    shell: Option<String>,
    args: Option<Vec<String>>,
    cwd: Option<String>,
    remote_command: Option<String>,
    tmux_binding: Option<WorkspaceTmuxBinding>,
    local_machine_scope: Option<WorkspaceLocalMachineScope>,
) -> WorkspaceSessionPane {
    WorkspaceSessionPane {
        id: kerminal_domain::identity::PaneId::new(),
        title: String::new(),
        machine_id,
        mode,
        target,
        remote_host_id,
        container_id,
        profile_id,
        shell,
        args,
        cwd,
        current_cwd: None,
        env: None,
        remote_command,
        tmux_binding,
        prompt: String::new(),
        status: WorkspaceMachineStatus::Online,
        latency_ms: None,
        local_machine_scope,
        output_history: None,
    }
}

/// Ensure that the persistent tmux target_ref is isomorphic to the recovery endpoint. Reject any dual-socket targets that cannot be expressed.
fn tmux_binding_target_ref(target: &TmuxTarget) -> Option<String> {
    let base = match (&target.host_id, &target.profile_id) {
        (Some(host_id), None) => format!("ssh:{host_id}"),
        (None, Some(profile_id)) => format!("local:{profile_id}"),
        (None, None) => "local".to_owned(),
        (Some(_), Some(_)) => return None,
    };
    let socket = match (&target.socket_name, &target.socket_path) {
        (Some(name), None) => format!("|L:{name}"),
        (None, Some(path)) => format!("|S:{path}"),
        (None, None) => String::new(),
        (Some(_), Some(_)) => return None,
    };
    Some(format!("{base}{socket}"))
}

/// Only short IDs are used for labeling purposes. Complete container identifiers are not included in high-frequency titles or error messages.
///
/// @author kongweiguang
fn short_id(value: &str) -> String {
    value.chars().take(8).collect()
}

/// Call the Root function to create a pipeline uniquely; cancel the reservation and remove the empty pane when synchronization fails.
fn open_operation_terminal(
    root: &mut RootView,
    intent: WorkspaceTerminalIntent,
    window: &mut Window,
    cx: &mut Context<RootView>,
) {
    let size: TerminalSize = super::terminal_size_for_window(
        window,
        super::recovery_banner_height(&root.configuration_recovery),
        &root.terminal_metrics,
    );
    let reservation = match root.reserve_new_workspace_terminal_tab(
        intent.pane,
        intent.title,
        size,
        intent.transient,
        cx,
    ) {
        Ok(reservation) => reservation,
        Err(error) => {
            root.status = Some(error);
            cx.notify();
            return;
        }
    };
    let pane_id = reservation.pane_id.clone();
    if let Err(error) = root.open_workspace_terminal_pane(
        super::terminal_open::WorkspaceTerminalOpenRequest {
            tab_id: reservation.tab_id,
            pane_id: pane_id.clone(),
            kind: intent.kind,
            size: reservation.size,
            lease: None,
            transient: reservation.transient,
            generation: reservation.generation,
            cancellation: reservation.cancellation,
        },
        cx,
    ) {
        root.cancel_workspace_restore(&pane_id);
        let _ = root.workspace_runtime.remove_empty_pane(&pane_id);
        root.status = Some(error);
        cx.notify();
    }
}

#[cfg(test)]
#[path = "../../tests/unit/root_operations.rs"]
mod tests;

#[cfg(test)]
#[path = "../../tests/unit/root_container_operations.rs"]
mod container_operation_tests;
