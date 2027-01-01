//! Excludes runtime transient workspace resources from the v3 persistence projection.
//!
//! @author kongweiguang

use std::collections::BTreeSet;

use kerminal_core::model::{
    identity::{PaneId, TabId},
    workspace::TerminalLayoutNode,
};
use kerminal_core::{
    AppError, AppResult,
    workspace::{
        WorkspaceSessionPane, WorkspaceSessionSnapshot, WorkspaceSessionTab, WorkspaceTargetRef,
    },
};

/// Removes runtime transient tabs/panes and all external HostIds, producing a snapshot copy that is safe to write back.
///
/// The explicit transient ID is the authoritative marker of a Root runtime owner; the additional typed HostId check is a fail-closed line of defense,
/// preventing a new path that forgot the marker from writing an external profile ID — invalid once the process exits — into `~/.kerminal`.
///
/// @author kongweiguang
pub(super) fn without_transient_resources(
    source: &WorkspaceSessionSnapshot,
    transient_tabs: &BTreeSet<TabId>,
    transient_panes: &BTreeSet<PaneId>,
) -> AppResult<WorkspaceSessionSnapshot> {
    source
        .validate()
        .map_err(|_| AppError::invalid("工作区快照无效，拒绝建立持久化投影"))?;

    let mut removed_tabs = transient_tabs.clone();
    let mut removed_panes = transient_panes.clone();
    for tab in &source.terminal_tabs {
        if tab_has_external_target(tab) {
            removed_tabs.insert(tab.id().clone());
        }
        if removed_tabs.contains(tab.id())
            && let Some(layout) = tab.terminal_layout()
        {
            removed_panes.extend(layout.pane_ids());
        }
    }
    removed_panes.extend(
        source
            .terminal_panes
            .iter()
            .filter(|pane| pane_has_external_target(pane))
            .map(|pane| pane.id.clone()),
    );

    let mut projected = source.clone();
    let mut surviving_tabs = Vec::with_capacity(projected.terminal_tabs.len());
    for mut tab in projected.terminal_tabs {
        if removed_tabs.contains(tab.id()) || tab_has_external_target(&tab) {
            continue;
        }
        if let WorkspaceSessionTab::Terminal { layout, .. } = &mut tab {
            let Some(next_layout) = layout_without_panes(layout, &removed_panes)? else {
                continue;
            };
            *layout = next_layout;
        }
        surviving_tabs.push(tab);
    }
    projected.terminal_tabs = surviving_tabs;

    let referenced_panes = projected
        .terminal_tabs
        .iter()
        .filter_map(WorkspaceSessionTab::terminal_layout)
        .flat_map(TerminalLayoutNode::pane_ids)
        .collect::<BTreeSet<_>>();
    projected.terminal_panes.retain(|pane| {
        referenced_panes.contains(&pane.id)
            && !removed_panes.contains(&pane.id)
            && !pane_has_external_target(pane)
    });
    normalize_selection(&mut projected);
    projected
        .validate()
        .map_err(|_| AppError::invalid("临时资源清理后工作区快照仍无效，拒绝写入"))?;
    Ok(projected)
}

/// Strips transient panes one by one using domain layout removal rules, folding single-child splits and remapping ratio keys along the way.
fn layout_without_panes(
    layout: &TerminalLayoutNode,
    removed_panes: &BTreeSet<PaneId>,
) -> AppResult<Option<TerminalLayoutNode>> {
    let mut projected = Some(layout.clone());
    for pane_id in layout.pane_ids() {
        if !removed_panes.contains(&pane_id) {
            continue;
        }
        let Some(current) = projected.take() else {
            break;
        };
        projected = current
            .remove_pane(&pane_id)
            .map_err(|_| AppError::invalid("工作区 split 无法安全移除临时 pane"))?;
    }
    Ok(projected)
}

/// Re-selects a valid active object; the focused pane must belong to the active terminal tab, and the machine ID updates with the active object.
fn normalize_selection(snapshot: &mut WorkspaceSessionSnapshot) {
    let active_tab_id = snapshot
        .active_tab_id
        .as_ref()
        .filter(|active| snapshot.terminal_tabs.iter().any(|tab| tab.id() == *active))
        .cloned()
        .or_else(|| snapshot.terminal_tabs.first().map(|tab| tab.id().clone()));
    snapshot.active_tab_id = active_tab_id.clone();

    let Some(active_tab) = active_tab_id
        .as_ref()
        .and_then(|active| snapshot.terminal_tabs.iter().find(|tab| tab.id() == active))
    else {
        snapshot.focused_pane_id = None;
        snapshot.selected_machine_id = None;
        return;
    };

    if let Some(layout) = active_tab.terminal_layout() {
        let pane_ids = layout.pane_ids();
        let focused = snapshot
            .focused_pane_id
            .as_ref()
            .filter(|focused| pane_ids.contains(focused))
            .cloned()
            .or_else(|| pane_ids.first().cloned());
        snapshot.selected_machine_id = focused.as_ref().and_then(|focused| {
            snapshot
                .terminal_panes
                .iter()
                .find(|pane| &pane.id == focused)
                .map(|pane| pane.machine_id.clone())
        });
        snapshot.focused_pane_id = focused;
    } else {
        snapshot.focused_pane_id = None;
        snapshot.selected_machine_id = tab_machine_id(active_tab).map(str::to_owned);
    }
}

/// File hosts keep their own machine ID; the selection after stripping transient items must not fall back to other hosts.
/// @author kongweiguang
fn tab_machine_id(tab: &WorkspaceSessionTab) -> Option<&str> {
    match tab {
        WorkspaceSessionTab::SftpTransfer { machine_id, .. }
        | WorkspaceSessionTab::FileWorkspace { machine_id, .. }
        | WorkspaceSessionTab::WorkspaceFile { machine_id, .. } => Some(machine_id),
        WorkspaceSessionTab::Terminal { .. }
        | WorkspaceSessionTab::Extension { .. }
        | WorkspaceSessionTab::Unsupported { .. } => None,
    }
}

/// File hosts decide externality by explicit target; runtime transient IDs are separately marked by the owner and must never be guessed from machine copy.
/// @author kongweiguang
fn tab_has_external_target(tab: &WorkspaceSessionTab) -> bool {
    match tab {
        WorkspaceSessionTab::Terminal { machine_id, .. } => machine_id.starts_with("external:"),
        WorkspaceSessionTab::Unsupported { raw, .. } => raw_contains_external_host_reference(raw),
        WorkspaceSessionTab::Extension { state, .. } => raw_contains_external_host_reference(state),
        WorkspaceSessionTab::SftpTransfer {
            left_host_id,
            locked_left_host_id,
            right_host_id,
            external_launch_id,
            ..
        } => {
            [left_host_id, locked_left_host_id, right_host_id]
                .into_iter()
                .flatten()
                .any(host_id_is_external)
                || external_launch_id.is_some()
        }
        WorkspaceSessionTab::FileWorkspace { target, .. }
        | WorkspaceSessionTab::WorkspaceFile { target, .. } => target_is_external(target),
    }
}

/// When a future-version tab retains raw JSON, only fields that explicitly express host identity are inspected, avoiding guessing or rewriting unknown business data.
fn raw_contains_external_host_reference(value: &serde_json::Value) -> bool {
    match value {
        serde_json::Value::Object(fields) => fields.iter().any(|(name, value)| {
            let is_host_reference = matches!(
                name.as_str(),
                "hostId"
                    | "machineId"
                    | "remoteHostId"
                    | "leftHostId"
                    | "lockedLeftHostId"
                    | "rightHostId"
                    | "externalLaunchId"
            );
            (is_host_reference
                && value
                    .as_str()
                    .is_some_and(|identity| identity.starts_with("external:")))
                || raw_contains_external_host_reference(value)
        }),
        serde_json::Value::Array(values) => values.iter().any(raw_contains_external_host_reference),
        serde_json::Value::Null
        | serde_json::Value::Bool(_)
        | serde_json::Value::Number(_)
        | serde_json::Value::String(_) => false,
    }
}

/// Checks all persistable connection references of a pane; host credentials in the external registry must never be written to disk across processes.
fn pane_has_external_target(pane: &WorkspaceSessionPane) -> bool {
    pane.remote_host_id
        .as_ref()
        .is_some_and(host_id_is_external)
        || pane.target.as_ref().is_some_and(target_is_external)
}

/// Confines the safety filtering to non-persistable external ID prefixes, leaving normal saved host references unchanged.
fn host_id_is_external(host_id: &kerminal_core::model::identity::HostId) -> bool {
    host_id.as_str().starts_with("external:")
}

/// Uniformly detects host identity across all typed remote targets, including container files and plugin host references that may hold a remote host.
///
/// @author kongweiguang
fn target_is_external(target: &WorkspaceTargetRef) -> bool {
    match target {
        WorkspaceTargetRef::Ssh { host_id }
        | WorkspaceTargetRef::Telnet { host_id }
        | WorkspaceTargetRef::Serial { host_id }
        | WorkspaceTargetRef::DockerContainer { host_id, .. }
        | WorkspaceTargetRef::PluginHost { host_id } => host_id_is_external(host_id),
        WorkspaceTargetRef::Local { .. } | WorkspaceTargetRef::Unavailable { .. } => false,
    }
}

#[cfg(test)]
#[path = "../../tests/unit/root_workspace_transient.rs"]
mod tests;
