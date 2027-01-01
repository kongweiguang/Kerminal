//! When the entire group is disabled, authorization is collected per document first. After final review, all changes are submitted at once. The actual content remains owned by the shared editor.
//!
//! @author kongweiguang

use gpui_kit::Context;
use kerminal_core::model::files::{FileEndpoint, FileRevision, editor::EditorPhase};

use super::workspace::{
    EditorTab, FileEditorWorkspace, FileEditorWorkspaceEvent, SearchPanelMode,
    confirmation_endpoint,
};

/// The authorization ticket serves merely as an immutable verification tool during the closure period. It does not create another editable version of the document, nor does it store any information related to the owner of the document.
#[derive(Clone, Debug, PartialEq, Eq)]
struct CloseSnapshot {
    load_generation: u64,
    document_generation: u64,
    revision: Option<FileRevision>,
    content: Option<String>,
    dirty: bool,
    loading: bool,
    phase: Option<EditorPhase>,
}

impl CloseSnapshot {
    /// Precise text verification is necessary to ensure that all InputEvents are properly processed. This helps prevent the loss of data that might be saved during or after authorization processes.
    ///
    /// @author kongweiguang
    fn capture(tab: &EditorTab, cx: &gpui_kit::App) -> Self {
        let content = tab
            .editor
            .as_ref()
            .map(|editor| editor.read(cx).text().to_string());
        Self {
            load_generation: tab.load_generation,
            document_generation: tab.document_generation,
            revision: tab
                .session
                .as_ref()
                .map(|session| session.revision().clone()),
            dirty: tab.dirty
                || tab
                    .session
                    .as_ref()
                    .zip(content.as_deref())
                    .is_some_and(|(session, content)| session.is_dirty(content)),
            content,
            loading: tab.loading,
            phase: tab.session.as_ref().map(|session| session.phase()),
        }
    }

    /// Neither unknown submissions, pending saves, nor loading of alternative versions of the original content can be processed in a way that bypasses the existing protections by discarding the tickets.
    ///
    /// @author kongweiguang
    fn permits_close(&self, discard: bool) -> bool {
        !matches!(
            self.phase,
            Some(EditorPhase::Saving | EditorPhase::OutcomeUnknown)
        ) && !(self.loading && self.phase.is_some())
            && (!self.dirty || discard)
    }
}

/// Retain the original file generation; only newly generated generations that have been officially confirmed can replace the current membership.
struct GroupMember {
    endpoint: FileEndpoint,
    load_generation: Option<u64>,
    approval: Option<(Option<CloseSnapshot>, bool)>,
}

/// The entire group uses a single operation confirmation message for all operations. Approval is granted individually for each file, and no physical shutdown events are sent to the Root node.
pub(super) struct PendingWorkspaceGroupClose {
    operation_id: String,
    generation: u64,
    members: Vec<GroupMember>,
    current: usize,
    /// Synchronous processing of clean files is achieved through iterative progression, thereby preventing the number of documents from exceeding the depth of the call stack.
    advancing: bool,
    /// The authorization has been collected, but the content still belongs to the editor. It can only be released after the Root closes the tool and submits the workspace.
    prepared: bool,
}

impl FileEditorWorkspace {
    /// First, perform serial reuse of the single file for protection purposes. Only after all permissions have been granted can the file be removed. The owner’s rights are also protected from being overwritten by new group requests.
    ///
    /// @author kongweiguang
    pub fn request_workspace_group_close(
        &mut self,
        operation_id: String,
        endpoints: Vec<FileEndpoint>,
        cx: &mut Context<Self>,
    ) {
        let mut unique = Vec::new();
        for endpoint in endpoints {
            if !unique.contains(&endpoint) {
                unique.push(endpoint);
            }
        }
        if let Some(group) = &self.pending_workspace_group_close {
            let same_request = group.operation_id == operation_id
                && group
                    .members
                    .iter()
                    .map(|member| &member.endpoint)
                    .eq(unique.iter());
            if same_request {
                // Controller failed, attempting to retry the operation with the same ID. Only the preparation acknowledgments are resent, allowing the Root to continue with the tooling and submission phases.
                if group.prepared {
                    cx.emit(FileEditorWorkspaceEvent::WorkspaceGroupClosePrepared {
                        operation_id: group.operation_id.clone(),
                    });
                }
                return;
            }
            if !group.prepared {
                cx.emit(FileEditorWorkspaceEvent::WorkspaceGroupCloseResolved {
                    operation_id,
                    closed: false,
                });
                return;
            }
        }
        // The corresponding old attempts have been prepared. These attempts failed or were abandoned. The new operation will revoke the old authorization, preventing the group slot from being occupied permanently.
        self.cancel_workspace_group_close(cx);
        if self.pending_workspace_close.is_some()
            || self.confirmation.is_some()
            || self.quit_flow
            || self
                .tabs
                .iter()
                .any(|tab| tab.save_operation.is_some() || tab.close_after_readback.is_pending())
        {
            cx.emit(FileEditorWorkspaceEvent::WorkspaceGroupCloseResolved {
                operation_id,
                closed: false,
            });
            return;
        }
        let members = unique
            .into_iter()
            .map(|endpoint| GroupMember {
                load_generation: self
                    .tabs
                    .iter()
                    .find(|tab| tab.endpoint == endpoint)
                    .map(|tab| tab.load_generation),
                endpoint,
                approval: None,
            })
            .collect();
        let generation = self.next_workspace_group_generation;
        self.next_workspace_group_generation = generation.wrapping_add(1).max(1);
        self.pending_workspace_group_close = Some(PendingWorkspaceGroupClose {
            operation_id,
            generation,
            members,
            current: 0,
            advancing: false,
            prepared: false,
        });
        self.advance_workspace_group_close(cx);
    }

    /// Canceling a single file/exit only revokes the intention to close the group; submitted files and those still in transit will continue to be settled according to the original task, without any fake cancellations.
    ///
    /// @author kongweiguang
    pub(super) fn cancel_workspace_group_close(&mut self, cx: &mut Context<Self>) {
        let Some(group) = self.pending_workspace_group_close.take() else {
            return;
        };
        if self.confirmation.as_ref().is_some_and(|confirmation| {
            group
                .members
                .get(group.current)
                .is_some_and(|member| &member.endpoint == confirmation_endpoint(confirmation))
        }) {
            self.confirmation = None;
        }
        for tab in &mut self.tabs {
            if group
                .members
                .iter()
                .any(|member| member.endpoint == tab.endpoint)
            {
                tab.close_after_readback.clear();
            }
        }
        cx.emit(FileEditorWorkspaceEvent::WorkspaceGroupCloseResolved {
            operation_id: group.operation_id,
            closed: false,
        });
        cx.notify();
    }

    /// Only the actual endpoint/reading generation at each step can cancel the same group of owners. Old tasks should not be incorrectly closed for new groups.
    ///
    /// @author kongweiguang
    pub(super) fn workspace_group_close_matches(
        &self,
        endpoint: &FileEndpoint,
        generation: Option<u64>,
    ) -> bool {
        self.pending_workspace_group_close
            .as_ref()
            .and_then(|group| group.members.get(group.current))
            .is_some_and(|member| {
                &member.endpoint == endpoint && member.load_generation == generation
            })
    }

    /// The generation is only updated when it is confirmed to be bound and loaded. Normal retries cannot inherit the closed authorization.
    ///
    /// @author kongweiguang
    pub(super) fn bind_workspace_group_readback(
        &mut self,
        endpoint: &FileEndpoint,
        generation: u64,
    ) {
        if let Some(member) = self
            .pending_workspace_group_close
            .as_mut()
            .and_then(|group| group.members.get_mut(group.current))
            .filter(|member| &member.endpoint == endpoint)
        {
            member.load_generation = Some(generation);
        }
    }

    /// Save the receipt and carry the generation number of the internal group. Even if the outer layer reuses the operation ID, the old receipt will not grant the permission to close the new group.
    ///
    /// @author kongweiguang
    pub(super) fn workspace_group_save_generation(&self, endpoint: &FileEndpoint) -> Option<u64> {
        self.pending_workspace_group_close
            .as_ref()
            .filter(|group| {
                group
                    .members
                    .get(group.current)
                    .is_some_and(|member| &member.endpoint == endpoint)
            })
            .map(|group| group.generation)
    }

    /// The function of remove_tab within the group is simply to approve the current snapshot. Discarding does not require an early rewrite of the text. The second option, cancel, can be used to retain the first option.
    ///
    /// @author kongweiguang
    pub(super) fn approve_workspace_group_tab(
        &mut self,
        endpoint: &FileEndpoint,
        discard: bool,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(group) = self.pending_workspace_group_close.as_ref() else {
            return false;
        };
        let Some(member) = group.members.get(group.current) else {
            return false;
        };
        if &member.endpoint != endpoint {
            // The removal of a member who is not currently part of the group is another instance of an intention to close the group as a whole, rather than simply canceling individual requests.
            self.cancel_workspace_group_close(cx);
            return false;
        }
        let snapshot = self
            .tabs
            .iter()
            .find(|tab| &tab.endpoint == endpoint)
            .map(|tab| CloseSnapshot::capture(tab, cx));
        if snapshot.as_ref().map(|snapshot| snapshot.load_generation) != member.load_generation
            || snapshot
                .as_ref()
                .is_some_and(|snapshot| !snapshot.permits_close(discard))
        {
            self.cancel_workspace_group_close(cx);
            return true;
        }
        let Some(group) = self.pending_workspace_group_close.as_mut() else {
            return true;
        };
        group.members[group.current].approval = Some((snapshot, discard));
        group.current += 1;
        let advancing = group.advancing;
        self.confirmation = None;
        if !advancing {
            self.advance_workspace_group_close(cx);
        }
        true
    }

    /// For clean files, synchronization is performed in a cyclic manner; for dirty files, they wait until they receive confirmation from the original source. If the final review fails, the entire group of files will be retained, allowing users to retry explicitly.
    ///
    /// @author kongweiguang
    fn advance_workspace_group_close(&mut self, cx: &mut Context<Self>) {
        if let Some(group) = self.pending_workspace_group_close.as_mut() {
            if group.prepared || group.advancing {
                return;
            }
            group.advancing = true;
        }
        loop {
            let Some(group) = self.pending_workspace_group_close.as_ref() else {
                return;
            };
            let Some(member) = group.members.get(group.current) else {
                self.commit_workspace_group_close(cx);
                return;
            };
            let endpoint = member.endpoint.clone();
            let current = group.current;
            if member.load_generation.is_none() {
                self.approve_workspace_group_tab(&endpoint, false, cx);
            } else {
                self.active_endpoint = Some(endpoint.clone());
                self.publish_workspace_projection_if_changed(cx);
                self.request_close_impl(endpoint, cx);
            }
            let Some(group) = self.pending_workspace_group_close.as_mut() else {
                return;
            };
            if group.current == current {
                group.advancing = false;
                cx.notify();
                return;
            }
        }
    }

    /// In the same UI update, all tickets must be verified before marking them as ready. No changes
    /// are allowed to be deleted before the other approved members have been processed. The text
    /// remains intact in this case. If the Root closes the tool or fails to submit the workspace,
    /// it can be restored to its original state.
    ///
    /// @author kongweiguang
    fn commit_workspace_group_close(&mut self, cx: &mut Context<Self>) {
        let Some(group) = self.pending_workspace_group_close.as_ref() else {
            return;
        };
        if group.prepared {
            return;
        }
        let valid = group.members.iter().all(|member| {
            let current = self
                .tabs
                .iter()
                .find(|tab| tab.endpoint == member.endpoint)
                .map(|tab| CloseSnapshot::capture(tab, cx));
            member.approval.as_ref().is_some_and(|(approved, discard)| {
                approved == &current
                    && current
                        .as_ref()
                        .is_none_or(|snapshot| snapshot.permits_close(*discard))
            })
        });
        if !valid {
            self.cancel_workspace_group_close(cx);
            return;
        }
        let Some(group) = self.pending_workspace_group_close.as_mut() else {
            return;
        };
        group.prepared = true;
        group.advancing = false;
        let operation_id = group.operation_id.clone();
        cx.emit(FileEditorWorkspaceEvent::WorkspaceGroupClosePrepared { operation_id });
        cx.notify();
    }

    /// Based on this query, Root distinguishes between “group preparations for reference only” and completion receipts for old single files that have been physically removed.
    ///
    /// @author kongweiguang
    pub fn has_prepared_workspace_group_close(&self, operation_id: &str) -> bool {
        self.pending_workspace_group_close
            .as_ref()
            .is_some_and(|group| group.prepared && group.operation_id == operation_id)
    }

    /// Before releasing, recheck the text, generation, and save status. Ensure that any new inputs during the tool shutdown period are not lost due to group tickets errors.
    ///
    /// @author kongweiguang
    pub fn revalidate_workspace_group_close(&self, operation_id: &str, cx: &gpui_kit::App) -> bool {
        self.pending_workspace_group_close
            .as_ref()
            .is_some_and(|group| {
                group.prepared
                    && group.operation_id == operation_id
                    && group.members.iter().all(|member| {
                        let current = self
                            .tabs
                            .iter()
                            .find(|tab| tab.endpoint == member.endpoint)
                            .map(|tab| CloseSnapshot::capture(tab, cx));
                        member.approval.as_ref().is_some_and(|(approved, discard)| {
                            approved == &current
                                && current
                                    .as_ref()
                                    .is_none_or(|snapshot| snapshot.permits_close(*discard))
                        })
                    })
            })
    }

    /// The text will only be removed after both the tool and the workspace submissions are successful. If the verification fails, it will be treated as a cancellation, and no half-group tags will be retained.
    ///
    /// @author kongweiguang
    pub fn release_workspace_group_close(
        &mut self,
        operation_id: &str,
        cx: &mut Context<Self>,
    ) -> bool {
        let prepared = self
            .pending_workspace_group_close
            .as_ref()
            .is_some_and(|group| group.prepared && group.operation_id == operation_id);
        if !prepared {
            return false;
        }
        if !self.revalidate_workspace_group_close(operation_id, cx) {
            self.cancel_workspace_group_close(cx);
            return false;
        }
        let Some(group) = self.pending_workspace_group_close.take() else {
            return false;
        };
        self.clear_search_projection(cx);
        self.tabs.retain(|tab| {
            !group
                .members
                .iter()
                .any(|member| member.endpoint == tab.endpoint)
        });
        if self.active_endpoint.as_ref().is_some_and(|endpoint| {
            group
                .members
                .iter()
                .any(|member| &member.endpoint == endpoint)
        }) {
            self.active_endpoint = self.tabs.last().map(|tab| tab.endpoint.clone());
        }
        self.confirmation = None;
        self.sync_target_name_requests(cx);
        if self.tabs.is_empty() {
            self.search_panel_mode = SearchPanelMode::Closed;
            if matches!(
                self.status,
                Some(super::workspace::EditorStatus::SaveCompleted)
            ) {
                self.status = None;
            }
        } else if self.search_visible() {
            let query = self.current_search_query(cx);
            self.sync_search_query(query, cx);
        }
        self.publish_workspace_projection_if_changed(cx);
        cx.emit(FileEditorWorkspaceEvent::WorkspaceGroupCloseResolved {
            operation_id: group.operation_id,
            closed: true,
        });
        cx.notify();
        true
    }

    /// When the tool cancels, timeout occurs, or the workspace submission fails, the preparation state is revoked. The text and editing states remain unchanged for the user to try again.
    ///
    /// @author kongweiguang
    pub fn abort_prepared_workspace_group_close(
        &mut self,
        operation_id: &str,
        cx: &mut Context<Self>,
    ) -> bool {
        let prepared = self
            .pending_workspace_group_close
            .as_ref()
            .is_some_and(|group| group.prepared && group.operation_id == operation_id);
        if !prepared {
            return false;
        }
        self.cancel_workspace_group_close(cx);
        true
    }
}
