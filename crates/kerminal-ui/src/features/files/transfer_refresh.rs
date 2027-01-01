//! Derive the read-back range based on the confirmed receipt, without changing the status of the transfer task.
//!
//! @author kongweiguang

use std::path::{Component, Path};

use gpui_kit::Context;
use kerminal_core::model::files::{FileEndpoint, TransferKind, TransferStatus, TransferSummary};

use super::{FilesPane, panel_refresh_target, parent_endpoint};

/// A single file only affects the parent directory; directory transfers may also alter the open descendant directories within the target tree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum TransferRefreshScope {
    Directory(FileEndpoint),
    Tree(FileEndpoint),
    All,
}

impl FilesPane {
    /// When it is not possible to obtain a snapshot of the queue, it is still recommended to read-back the displayed directories to prevent the loss of facts due to read failures.
    ///
    /// @author kongweiguang
    pub(super) fn refresh_after_uncertain_transfer_change(&mut self, cx: &mut Context<Self>) {
        let scopes = [TransferRefreshScope::All];
        self.invalidate_inactive_transfer_directories(&scopes);
        for side in 0..self.panels.len() {
            let panel = &self.panels[side];
            if panel_needs_transfer_refresh(
                &panel.endpoint,
                panel.requested_endpoint.as_ref(),
                panel.loading,
                panel.listing.is_some(),
                &scopes,
            ) {
                self.refresh_panel(side, cx);
            }
        }
    }
}

/// Only tasks that have newly entered states that can be read-back and for which confirmation
/// receipts have been submitted are consumed. Tasks with unknown submissions remain in their
/// original state. Once the final state of the same task has been processed, it will not be
/// refreshed again. If the actual target is missing, the path after renaming will not be guessed.
///
/// @author kongweiguang
pub(super) fn completed_transfer_refresh_directories(
    previous: &[TransferSummary],
    current: &[TransferSummary],
) -> Vec<TransferRefreshScope> {
    let mut scopes = Vec::new();
    for summary in current {
        if !has_refreshable_commit(summary)
            || previous
                .iter()
                .any(|old| old.id == summary.id && has_refreshable_commit(old))
        {
            continue;
        }
        let Some(destination) = summary.actual_destination.as_ref() else {
            continue;
        };
        if let Some(parent) = parent_endpoint(destination) {
            let scope = TransferRefreshScope::Directory(parent);
            if !scopes.contains(&scope) {
                scopes.push(scope);
            }
        }
        if summary.request.kind == TransferKind::Directory {
            let scope = TransferRefreshScope::Tree(destination.clone());
            if !scopes.contains(&scope) {
                scopes.push(scope);
            }
        }
    }
    scopes
}

/// Failures or cancellations can include confirmed directory items; read-only refreshes do not change the semantics of failures and unknown submissions.
///
/// @author kongweiguang
fn has_refreshable_commit(summary: &TransferSummary) -> bool {
    matches!(
        summary.status,
        TransferStatus::Succeeded | TransferStatus::Failed | TransferStatus::Cancelled
    ) && summary.commit_summary.committed_entries() > 0
        && summary.actual_destination.is_some()
}

/// Retain the target of the user's current or ongoing requests, and only read-back when the specific endpoint is within the scope of confirmed submissions.
///
/// @author kongweiguang
pub(super) fn panel_needs_transfer_refresh(
    committed_endpoint: &FileEndpoint,
    requested_endpoint: Option<&FileEndpoint>,
    loading: bool,
    has_listing: bool,
    refresh_scopes: &[TransferRefreshScope],
) -> bool {
    (has_listing || loading)
        && panel_refresh_target(committed_endpoint, requested_endpoint, loading).is_some_and(
            |target| {
                refresh_scopes.iter().any(|scope| match scope {
                    TransferRefreshScope::Directory(directory) => directory == target,
                    TransferRefreshScope::Tree(root) => endpoint_in_tree(root, target),
                    TransferRefreshScope::All => true,
                })
            },
        )
}

/// In the process of matching descendants, the identity of each endpoint is first checked, and then the path components on each platform are compared. Similar prefixes are not considered as directories.
///
/// @author kongweiguang
fn endpoint_in_tree(root: &FileEndpoint, candidate: &FileEndpoint) -> bool {
    if !root.same_filesystem(candidate) {
        return false;
    }
    match (root, candidate) {
        (FileEndpoint::Local { path: root }, FileEndpoint::Local { path: candidate }) => {
            if root == Path::new(".") && candidate.is_relative() {
                return !candidate
                    .components()
                    .any(|component| component == Component::ParentDir);
            }
            candidate.strip_prefix(root).is_ok_and(|suffix| {
                !suffix
                    .components()
                    .any(|component| component == Component::ParentDir)
            })
        }
        _ => match (root.remote_path(), candidate.remote_path()) {
            (Some(root), Some(candidate)) => {
                let root = root.as_str();
                let candidate = candidate.as_str();
                let suffix = if root == candidate {
                    Some("")
                } else if root == "/" {
                    candidate.strip_prefix('/')
                } else if root == "." && !candidate.starts_with('/') {
                    Some(candidate)
                } else {
                    candidate
                        .strip_prefix(root)
                        .and_then(|rest| rest.strip_prefix('/'))
                };
                suffix.is_some_and(|suffix| !suffix.split('/').any(|part| part == ".."))
            }
            _ => false,
        },
    }
}
