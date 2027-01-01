//! The container requests in the left column only track explicit hosts and fixed items; they do not borrow later-activating terminal targets.
//!
//! @author kongweiguang

use std::time::Duration;

use gpui_kit::{AppContext as _, Context, Window};
use kerminal_application::preferences::ToolRailToolId;
use kerminal_domain::{
    identity::{HostId, PaneId, TabId},
    operations::ContainerTarget,
    sessions::{SessionOwner, SessionTarget},
};

use crate::features::operations::{ContainerPanelContext, SidebarContainerReveal};

use super::{
    PendingTerminalCreationOwner, RootView, TerminalTargetRequest,
    workspace_runtime::RuntimePanePhase,
};

/// Asynchronous requests retain the object that was initially selected. Subsequent operations can only be performed by the same pane and within the same generation.
/// @author kongweiguang
#[derive(Clone)]
pub(super) struct SidebarContainerRequest {
    id: String,
    host_id: HostId,
    pin: Option<(String, ContainerTarget)>,
    navigation_generation: u64,
    owner: Option<PendingTerminalCreationOwner>,
    tool_opened: bool,
}

/// The failure and cancel notifications on the panel immediately reclaims the intention of not creating a pane yet; the error returns to the current workbench, and the connection confirmation does not set a user decision timeout.
/// @author kongweiguang
pub(super) fn sync_preflight(
    root: &mut RootView,
    panel: &crate::features::connections::ConnectionsPanel,
) -> bool {
    if root
        .pending_sidebar_container
        .as_ref()
        .is_some_and(|request| {
            request.owner.is_none()
                && (request.navigation_generation != root.surface_navigation_generation
                    || !panel.sidebar_container_intent_is_current(&request.id))
        })
    {
        if let Some(message) = root
            .pending_sidebar_container
            .as_ref()
            .filter(|request| request.navigation_generation == root.surface_navigation_generation)
            .and_then(|request| panel.sidebar_container_failure(&request.id))
        {
            root.status = Some(message.to_owned().into());
        }
        root.pending_sidebar_container = None;
        return true;
    }
    false
}

/// Parse fixed objects from the current snapshot; it is not possible to infer the container identity based on the name, selected items, or another host.
/// @author kongweiguang
fn pinned_target(root: &RootView, stable_id: &str) -> Option<ContainerTarget> {
    root.workspace_controller
        .as_ref()?
        .snapshot()
        .pinned_containers
        .iter()
        .find(|pin| pin.stable_id() == stable_id)
        .map(|pin| pin.target.clone())
}

/// Only those hosts listed in the directory that are explicitly marked as SSH-compatible can be used to access containers or perform file operations.
/// @author kongweiguang
fn host_is_available(root: &RootView, host_id: &HostId, cx: &Context<RootView>) -> bool {
    root.host_navigation
        .as_ref()
        .is_some_and(|navigation| navigation.read(cx).ssh_host_group_id(host_id).is_some())
}

/// For file access, directly use the complete host/runtime/container endpoints of the fixed items; never fall back to the host SFTP.
///
/// The fixed-item menu may be triggered by old frames before the disabling process. Therefore, it
/// is necessary to review the containers unit before accessing the shared container file entry.
/// During disabling, only the status is updated, and no panes or remote I/O operations are
/// performed. An empty registry indicates that the test/offline assembly has not been injected with
/// any declarations; it is treated as enabled, and its semantics are consistent with those of the
/// workspace.
///
/// @author kongweiguang
pub(super) fn open_pinned_files(
    root: &mut RootView,
    stable_id: &str,
    window: &mut Window,
    cx: &mut Context<RootView>,
) {
    root.pending_sidebar_container = None;
    let Some(target) = pinned_target(root, stable_id) else {
        root.status = Some(crate::locale::text(
            "固定容器已不存在。",
            "The pinned container no longer exists.",
        ));
        cx.notify();
        return;
    };
    if !(root.services.plugins.tools().is_empty()
        || root.services.plugins.tool_enabled("containers"))
    {
        root.status = Some(crate::locale::text(
            "容器插件已禁用，请先在插件设置中启用。",
            "The containers plugin is disabled. Enable it in plugin settings first.",
        ));
        cx.notify();
        return;
    }
    if !target
        .host_id
        .as_ref()
        .is_some_and(|id| host_is_available(root, id, cx))
    {
        root.status = Some(crate::locale::text(
            "固定容器的 SSH 主机已不存在或协议已变化。",
            "The pinned container's SSH host no longer exists or its protocol changed.",
        ));
        cx.notify();
        return;
    }
    super::operations::open_container_files(root, &target, "/", window, cx);
}

/// After parsing the fixed items, reuse the host request. During the waiting period, continue to verify the identity based on the complete fixed items.
/// @author kongweiguang
pub(super) fn open_pinned_details(
    root: &mut RootView,
    stable_id: &str,
    window: &mut Window,
    cx: &mut Context<RootView>,
) {
    let Some(target) = pinned_target(root, stable_id) else {
        root.status = Some(crate::locale::text(
            "固定容器已不存在。",
            "The pinned container no longer exists.",
        ));
        cx.notify();
        return;
    };
    let Some(host_id) = target.host_id.clone() else {
        root.status = Some(crate::locale::text(
            "固定容器没有 SSH 宿主。",
            "The pinned container has no SSH host.",
        ));
        cx.notify();
        return;
    };
    open_host(
        root,
        host_id,
        Some((stable_id.to_owned(), target)),
        window,
        cx,
    );
}

/// Prioritize the reuse of the current or only available SSH connection with the same host. If no suitable connection is available, connection preparation will be performed through the connection panel.
/// @author kongweiguang
pub(super) fn open_host(
    root: &mut RootView,
    host_id: HostId,
    pin: Option<(String, ContainerTarget)>,
    window: &mut Window,
    cx: &mut Context<RootView>,
) {
    root.pending_sidebar_container = None;
    if !host_is_available(root, &host_id, cx) {
        root.status = Some(crate::locale::text(
            "SSH 主机已不存在或协议已变化。",
            "The SSH host no longer exists or its protocol changed.",
        ));
        cx.notify();
        return;
    }
    let id = uuid::Uuid::new_v4().to_string();
    let mut request = SidebarContainerRequest {
        id: id.clone(),
        host_id: host_id.clone(),
        pin,
        navigation_generation: root.surface_navigation_generation,
        owner: None,
        tool_opened: false,
    };
    match existing_ssh_pane(root, &host_id) {
        ExistingSshPane::One { tab_id, pane_id } => {
            root.activate_workspace_tab(&tab_id, window, cx);
            root.focus_workspace_pane(tab_id.clone(), pane_id.clone(), window, cx);
            request.navigation_generation = root.surface_navigation_generation;
            request.owner = Some(PendingTerminalCreationOwner {
                generation: root
                    .workspace_restore_generations
                    .get(&pane_id)
                    .copied()
                    .unwrap_or(0),
                tab_id,
                pane_id,
            });
            root.pending_sidebar_container = Some(request);
            watch_request(root, id, cx);
        }
        ExistingSshPane::Multiple => {
            root.status = Some(crate::locale::text(
                "此主机有多个终端，请先在工作区选择要使用的终端。",
                "This host has multiple terminals. Select the intended terminal in the workspace first.",
            ));
            cx.notify();
        }
        ExistingSshPane::None => {
            let Some(panel) = root.connections_panel.clone() else {
                root.status = Some(crate::locale::text(
                    "主机连接服务尚未配置。",
                    "Host connection services are unavailable.",
                ));
                cx.notify();
                return;
            };
            root.pending_sidebar_container = Some(request);
            let started = panel.update(cx, |panel, cx| {
                panel.request_connect_host_for_container(&host_id, id, cx)
            });
            if !started {
                root.pending_sidebar_container = None;
                root.status = Some(crate::locale::text(
                    "主机目录已变化，请刷新后重试。",
                    "The host directory changed. Refresh and try again.",
                ));
                cx.notify();
            }
        }
    }
}

/// Bind the prepared original request to the newly created pane. Expired receipts cannot be used to open terminals or container panels.
/// @author kongweiguang
pub(super) fn accept_connection(
    root: &mut RootView,
    intent_id: &str,
    host_id: &HostId,
    target: &SessionTarget,
    window: &mut Window,
    cx: &mut Context<RootView>,
) {
    let Some(mut request) = root.pending_sidebar_container.take() else {
        return;
    };
    if request.id != intent_id {
        root.pending_sidebar_container = Some(request);
        return;
    }
    if !preflight_matches(
        &request,
        intent_id,
        host_id,
        target,
        root.surface_navigation_generation,
    ) || !request_pin_is_current(root, &request)
    {
        return;
    }
    if root.is_creating_session {
        root.status = Some(crate::locale::text(
            "正在创建其他终端，请稍后重试。",
            "Another terminal is being created. Try again when it finishes.",
        ));
        cx.notify();
        return;
    }
    root.create_terminal_for_target(
        TerminalTargetRequest::ExplicitHost {
            host_id: host_id.clone(),
            target: target.clone(),
        },
        window,
        cx,
    );
    let Some(owner) = root.pending_terminal_creation_owner.clone() else {
        return;
    };
    request.owner = Some(owner);
    request.navigation_generation = root.surface_navigation_generation;
    root.pending_sidebar_container = Some(request);
    watch_request(root, intent_id.to_owned(), cx);
}

/// Regular connections to the same host are not container requests; the precise ID, navigation generation, and interactive SSH targets must all be consistent.
/// @author kongweiguang
fn preflight_matches(
    request: &SidebarContainerRequest,
    intent_id: &str,
    host_id: &HostId,
    target: &SessionTarget,
    navigation_generation: u64,
) -> bool {
    request.id == intent_id
        && request.navigation_generation == navigation_generation
        && &request.host_id == host_id
        && matches!(target, SessionTarget::Ssh(ssh) if &ssh.host_id == host_id && ssh.command.is_none())
}

/// The priority activity panel is used only when there is a single candidate. For multiple candidates, the user must manually select one of them.
/// @author kongweiguang
fn existing_ssh_pane(root: &RootView, host_id: &HostId) -> ExistingSshPane {
    let Some(controller) = root.workspace_controller.as_ref() else {
        return ExistingSshPane::None;
    };
    let snapshot = controller.snapshot();
    let candidates = root.workspace_runtime.panes().filter_map(|(pane_id, pane)| {
        if pane.phase != RuntimePanePhase::Ready || pane.session_id.is_none()
            || !matches!(pane.target.as_ref(), Some(SessionTarget::Ssh(ssh)) if &ssh.host_id == host_id && ssh.command.is_none())
            || !snapshot.terminal_tabs.iter().any(|tab| tab.id() == &pane.tab_id && tab.terminal_layout().is_some_and(|layout| layout.contains_pane(pane_id)))
        { return None; }
        Some((pane.tab_id.clone(), pane_id.clone()))
    }).collect::<Vec<_>>();
    select_ssh_pane(
        candidates,
        snapshot.active_tab_id.as_ref(),
        snapshot.focused_pane_id.as_ref(),
    )
}

/// When there are multiple panes, only the current focus has a clear purpose. Users cannot choose elements based on their order in the list.
/// @author kongweiguang
fn select_ssh_pane(
    candidates: Vec<(TabId, PaneId)>,
    active_tab: Option<&TabId>,
    focused_pane: Option<&PaneId>,
) -> ExistingSshPane {
    if let Some((tab_id, pane_id)) = candidates
        .iter()
        .find(|(tab, pane)| Some(tab) == active_tab && Some(pane) == focused_pane)
    {
        return ExistingSshPane::One {
            tab_id: tab_id.clone(),
            pane_id: pane_id.clone(),
        };
    }
    match candidates.as_slice() {
        [] => ExistingSshPane::None,
        [(tab_id, pane_id)] => ExistingSshPane::One {
            tab_id: tab_id.clone(),
            pane_id: pane_id.clone(),
        },
        _ => ExistingSshPane::Multiple,
    }
}

#[derive(Debug, Eq, PartialEq)]
enum ExistingSshPane {
    None,
    One { tab_id: TabId, pane_id: PaneId },
    Multiple,
}

/// When a fixed object is deleted or replaced during its waiting period, any previous details related to that object cannot be opened again.
/// @author kongweiguang
fn request_pin_is_current(root: &RootView, request: &SidebarContainerRequest) -> bool {
    request
        .pin
        .as_ref()
        .is_none_or(|(id, target)| pinned_target(root, id).as_ref() == Some(target))
}

/// Finite waiting time. Live binding and container list are involved; any navigation or request replacement will stop the continuation of the process, without reacquiring the focus of the subsequent operation.
/// @author kongweiguang
fn watch_request(root: &mut RootView, id: String, cx: &mut Context<RootView>) {
    let window_handle = root.window_handle;
    cx.spawn(async move |root, cx| {
        for _ in 0..300 {
            cx.background_executor()
                .timer(Duration::from_millis(100))
                .await;
            let result = cx.update_window(window_handle, |_, window, app| {
                root.update(app, |root, cx| advance_request(root, &id, window, cx))
            });
            if !matches!(result, Ok(Ok(true))) {
                return;
            }
        }
        let _ = root.update(cx, |root, cx| {
            if root
                .pending_sidebar_container
                .as_ref()
                .is_some_and(|pending| pending.id == id)
            {
                root.pending_sidebar_container = None;
                root.status = Some(crate::locale::text(
                    "容器目标未能及时确认，请重试。",
                    "The container target could not be confirmed in time. Try again.",
                ));
                cx.notify();
            }
        });
    })
    .detach();
}

/// Every time the process is initiated, it’s necessary to recheck the pane, session, window, and pin settings. Only those panels that pass the verification can be used to access the fixed container.
/// @author kongweiguang
fn advance_request(
    root: &mut RootView,
    id: &str,
    window: &mut Window,
    cx: &mut Context<RootView>,
) -> bool {
    let Some(request) = root.pending_sidebar_container.clone() else {
        return false;
    };
    if request.id != id {
        return false;
    }
    if request.navigation_generation != root.surface_navigation_generation
        || !request_pin_is_current(root, &request)
        || !host_is_available(root, &request.host_id, cx)
        || root.host_shutdown_requested
        || root.connections_modal_is_active()
        || root.connection_prompt_modal_open
        || window.has_active_prompt()
    {
        root.pending_sidebar_container = None;
        return false;
    }
    let Some(owner) = request.owner.as_ref() else {
        return false;
    };
    let Some(pane) = root.workspace_runtime.pane(&owner.pane_id) else {
        root.pending_sidebar_container = None;
        return false;
    };
    if root
        .workspace_restore_generations
        .get(&owner.pane_id)
        .copied()
        .unwrap_or(0)
        != owner.generation
    {
        root.pending_sidebar_container = None;
        return false;
    }
    if pane.phase == RuntimePanePhase::RestorePending {
        return true;
    }
    if pane.phase != RuntimePanePhase::Ready
        || pane.tab_id != owner.tab_id
        || !matches!(pane.target.as_ref(), Some(SessionTarget::Ssh(ssh)) if ssh.host_id == request.host_id && ssh.command.is_none())
    {
        root.pending_sidebar_container = None;
        return false;
    }
    let snapshot_matches = root
        .workspace_controller
        .as_ref()
        .is_some_and(|controller| {
            let snapshot = controller.snapshot();
            snapshot.active_tab_id.as_ref() == Some(&owner.tab_id)
                && snapshot.focused_pane_id.as_ref() == Some(&owner.pane_id)
        });
    if !snapshot_matches {
        root.pending_sidebar_container = None;
        return false;
    }
    let context = root.current_container_panel_context();
    let context_matches = matches!(&context, ContainerPanelContext::Host { binding, host_id: Some(host_id) }
        if host_id == &request.host_id && pane.session_id.as_ref() == Some(&binding.session_id)
        && binding.owner == (SessionOwner::Ui { tab_id: owner.tab_id.clone(), pane_id: owner.pane_id.clone() }));
    if !context_matches {
        return true;
    }
    if !request.tool_opened {
        show_container_tool(root, window, cx);
        if let Some(current) = root.pending_sidebar_container.as_mut() {
            current.tool_opened = true;
        }
        if request.pin.is_none() {
            root.pending_sidebar_container = None;
            return false;
        }
        return true;
    }
    if !container_tool_is_visible(root) {
        root.pending_sidebar_container = None;
        return false;
    }
    let Some((_, target)) = request.pin.as_ref() else {
        root.pending_sidebar_container = None;
        return false;
    };
    let Some(view) = root
        .tool_rail_operations_views
        .get(&ToolRailToolId::Containers)
        .cloned()
    else {
        return true;
    };
    match view.update(cx, |view, cx| {
        view.reveal_sidebar_container(&context, target, cx)
    }) {
        SidebarContainerReveal::Waiting => true,
        SidebarContainerReveal::Opened => {
            root.pending_sidebar_container = None;
            false
        }
        SidebarContainerReveal::Unavailable => {
            root.pending_sidebar_container = None;
            root.status = Some(crate::locale::text(
                "无法在当前主机的容器列表中确认固定容器，请刷新后重试。",
                "The pinned container could not be confirmed in the current host's container list. Refresh and try again.",
            ));
            cx.notify();
            false
        }
    }
}

/// After closing or replacing the container tool, the user can end the waiting process. This prevents the system from having to revert back to the previous state when the list is delayed.
/// @author kongweiguang
fn container_tool_is_visible(root: &mut RootView) -> bool {
    if root.tool_rail_rendered_compact.0 {
        return root.compact_tool_drawer_open
            && root.tool_rail_rendered_compact.1 == Some(ToolRailToolId::Containers);
    }
    let settings = root.current_tool_rail_settings();
    let slots = root.tool_rail_state.project(&settings).panels;
    [slots.left, slots.bottom, slots.center].contains(&Some(ToolRailToolId::Containers))
        || (slots.attached == Some(ToolRailToolId::Containers) && !root.right_dock_collapsed)
}

/// The existing tools are displayed idempotently, maintaining the layout and host position determined by user settings.
/// @author kongweiguang
fn show_container_tool(root: &mut RootView, window: &mut Window, cx: &mut Context<RootView>) {
    if root.tool_rail_rendered_compact.0 {
        root.show_compact_tool_panel(ToolRailToolId::Containers, window, cx);
    } else {
        let settings = root.current_tool_rail_settings();
        let slots = root.tool_rail_state.project(&settings).panels;
        let visible = [slots.attached, slots.left, slots.bottom, slots.center]
            .contains(&Some(ToolRailToolId::Containers));
        if !visible
            || (slots.attached == Some(ToolRailToolId::Containers) && root.right_dock_collapsed)
        {
            root.toggle_tool_rail_panel(ToolRailToolId::Containers, window, cx);
        }
    }
    root.refresh_operations_panel_targets(cx);
}

#[cfg(test)]
#[path = "../../tests/unit/root_sidebar_containers.rs"]
mod tests;
