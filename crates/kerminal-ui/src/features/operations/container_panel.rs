//! Fix the target context and read-write boundaries of the right rail container tool.
//!
//! @author kongweiguang

use kerminal_application::sessions::UiSessionBinding;
use kerminal_domain::{
    identity::{HostId, TabId},
    operations::{ContainerRuntime, ContainerTarget},
};

/// When the container tools fail to execute, the reason for retaining the Root determination is preserved. The view does not attempt to guess the target based on the title or selection state.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ContainerPanelUnavailableReason {
    NoTerminal,
    NotReady,
    TerminalEnded,
    TargetMismatch,
    UnsupportedProtocol,
}

impl ContainerPanelUnavailableReason {
    /// The unavailable status follows the same description as for the main host without SSH. No special settings are added for this host, either for this machine or for non-SSH targets.
    ///
    /// @author kongweiguang
    pub(super) fn label(self) -> (&'static str, &'static str) {
        match self {
            Self::NoTerminal => (
                "当前没有可用于容器管理的 SSH 主机。",
                "No SSH host is available for container management.",
            ),
            Self::NotReady => ("当前终端尚未就绪。", "The current terminal is not ready."),
            Self::TerminalEnded => (
                "当前 SSH 主机连接已结束。",
                "The SSH host connection has ended.",
            ),
            Self::TargetMismatch => (
                "当前终端与容器 SSH 主机不匹配。",
                "The active terminal does not match the container SSH host.",
            ),
            Self::UnsupportedProtocol => (
                "容器仅支持 SSH 主机上的 Docker 和 Podman。",
                "Containers are supported only on SSH hosts using Docker and Podman.",
            ),
        }
    }
}

/// The explicit panel context after root verification; the file tab uses the actual tab/host identity, without faking session binding.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ContainerPanelContext {
    Unavailable {
        reason: ContainerPanelUnavailableReason,
    },
    Host {
        binding: UiSessionBinding,
        host_id: Option<HostId>,
    },
    WorkspaceHost {
        tab_id: TabId,
        host_id: HostId,
    },
    ContainerInfo {
        binding: UiSessionBinding,
        target: ContainerTarget,
        terminal_running: bool,
    },
}

/// For the "Read-Only Container" page, the "On-Demand Reading" type is used. The Overview section uses the inspect method, while other sections require requesting stats and logs respectively.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ContainerReadKind {
    Inspect,
    Stats,
    Logs,
}

/// When the UI callback is created, the target/runtime/context generation is frozen. As a result, the old menu cannot submit new operations after the panel switch.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct ContainerPanelActionTicket {
    pub(super) context: Option<ContainerPanelContext>,
    pub(super) runtime: ContainerRuntime,
    pub(super) generation: u64,
    pub(super) target: Option<ContainerTarget>,
}

/// Determine whether the projections of two ContainerInfo have only changed the terminal running status, so as to retain the same object snapshot.
///
/// @author kongweiguang
pub(super) fn same_container_info_identity(
    current: &ContainerPanelContext,
    next: &ContainerPanelContext,
) -> bool {
    matches!(
        (current, next),
        (
            ContainerPanelContext::ContainerInfo {
                binding: current_binding,
                target: current_target,
                ..
            },
            ContainerPanelContext::ContainerInfo {
                binding: next_binding,
                target: next_target,
                ..
            }
        ) if current_binding == next_binding && current_target == next_target
    )
}

/// The status information is only updated during runtime; the in-transit read operations for the same container target or host (including file tabs) remain valid.
///
/// @author kongweiguang
pub(super) fn same_read_context_scope(
    current: Option<&ContainerPanelContext>,
    expected: Option<&ContainerPanelContext>,
) -> bool {
    match (current, expected) {
        (None, None) => true,
        (Some(current), Some(expected)) => {
            current == expected
                || same_container_info_identity(current, expected)
                || same_host_context_scope(current, expected)
        }
        _ => false,
    }
}

/// When switching between panes or files using the Tab key, the same host can be reused for reading; however, write operations still maintain a complete context.
///
/// @author kongweiguang
pub(super) fn same_host_context_scope(
    current: &ContainerPanelContext,
    expected: &ContainerPanelContext,
) -> bool {
    match (current, expected) {
        (
            ContainerPanelContext::Host {
                host_id: current, ..
            },
            ContainerPanelContext::Host {
                host_id: expected, ..
            },
        ) => current == expected,
        (
            ContainerPanelContext::Host {
                host_id: Some(current),
                ..
            },
            ContainerPanelContext::WorkspaceHost {
                host_id: expected, ..
            },
        )
        | (
            ContainerPanelContext::WorkspaceHost {
                host_id: current, ..
            },
            ContainerPanelContext::Host {
                host_id: Some(expected),
                ..
            },
        ) => current == expected,
        (
            ContainerPanelContext::WorkspaceHost {
                host_id: current, ..
            },
            ContainerPanelContext::WorkspaceHost {
                host_id: expected, ..
            },
        ) => current == expected,
        _ => false,
    }
}

/// It is limited that the host management requests can only be processed by the host associated with Root and the current Docker/Podman runtime.
///
/// @author kongweiguang
pub(super) fn host_context_matches_target(
    context: &ContainerPanelContext,
    host_id: Option<&HostId>,
    runtime: ContainerRuntime,
    target: &ContainerTarget,
) -> bool {
    let context_matches = match context {
        ContainerPanelContext::Host { host_id: bound, .. } => bound.as_ref() == host_id,
        ContainerPanelContext::WorkspaceHost { host_id: bound, .. } => Some(bound) == host_id,
        _ => false,
    };
    context_matches && target.host_id.as_ref() == host_id && target.runtime == runtime
}

#[cfg(test)]
#[path = "../../../tests/unit/operations_container_panel.rs"]
mod tests;
