//! The left and right host tags each maintain their own browsing states, while the active panel is still organized by the file workspace.
//!
//! @author kongweiguang

use gpui_kit::Context;
use kerminal_core::model::{files::FileEndpoint, identity::HostId};

use super::transfer_refresh::{TransferRefreshScope, panel_needs_transfer_refresh};
use super::{BrowserPanel, FilePaneSide, FilesPane};

/// The tag identity is independent of the HostId. Multiple tags associated with the same host can be stored in different directories.
pub(super) struct HostTab {
    pub(super) id: u64,
    pub(super) target: FileEndpoint,
    dirty: bool,
    panel: Option<BrowserPanel>,
}

/// The BrowserPanel of the currently active tab is located within the FilesPane. In contrast, inactive tabs maintain their own independent BrowserPanels.
#[derive(Default)]
pub(super) struct HostTabs {
    pub(super) sides: [Vec<HostTab>; 2],
    pub(super) active: [Option<u64>; 2],
    next_id: u64,
    panel_generations: [u64; 2],
    preferred_right_host: Option<HostId>,
}

impl HostTabs {
    /// The new tags use stable identities within the process, without using host names or array indices as control keys.
    ///
    /// @author kongweiguang
    fn next_id(&mut self) -> u64 {
        self.next_id = self.next_id.wrapping_add(1).max(1);
        self.next_id
    }
}

impl HostTab {
    /// The active tag borrows the current panel, while other tags read from their respective saved panels. This prevents prompts from appearing in the directory where the panel was created.
    ///
    /// @author kongweiguang
    pub(super) fn display_endpoint<'a>(
        &'a self,
        active_panel: &'a BrowserPanel,
    ) -> &'a FileEndpoint {
        self.panel
            .as_ref()
            .map_or(&active_panel.endpoint, |panel| &panel.endpoint)
    }

    /// This device uses the “Stable” tag for identification; remote devices use separate serial numbers for identification purposes.
    ///
    /// @author kongweiguang
    pub(super) fn key(&self) -> String {
        if self.id == 0 {
            "local".to_owned()
        } else {
            self.id.to_string()
        }
    }
}

impl FilesPane {
    /// The restoration process directly uses two confirmed endpoints. The local tags on the left side remain active and cannot be disabled.
    ///
    /// @author kongweiguang
    pub(super) fn initialize_host_tabs(&mut self) {
        if !self.host_picker.host_tabs.sides[0].is_empty()
            || self.host_picker.host_tabs.active[0].is_some()
        {
            return;
        }
        let left = self.panels[0].endpoint.clone();
        let left_is_local = matches!(left, FileEndpoint::Local { .. });
        let local = FileEndpoint::Local {
            path: self.local_directories[0].clone(),
        };
        self.host_picker.host_tabs.sides[0].push(HostTab {
            id: 0,
            target: local.clone(),
            dirty: false,
            panel: (!left_is_local).then(|| BrowserPanel::new(local)),
        });
        if left_is_local {
            self.host_picker.host_tabs.active[0] = Some(0);
        } else {
            let id = self.host_picker.host_tabs.next_id();
            self.host_picker.host_tabs.sides[0].push(HostTab {
                id,
                target: left,
                dirty: false,
                panel: None,
            });
            self.host_picker.host_tabs.active[0] = Some(id);
        }

        if !self.host_picker.target_unselected[1] {
            let right = self.panels[1].endpoint.clone();
            self.host_picker.host_tabs.preferred_right_host = right.host_id().cloned();
            let id = if matches!(right, FileEndpoint::Local { .. }) {
                0
            } else {
                self.host_picker.host_tabs.next_id()
            };
            self.host_picker.host_tabs.sides[1].push(HostTab {
                id,
                target: right,
                dirty: false,
                panel: None,
            });
            self.host_picker.host_tabs.active[1] = Some(id);
        }
    }

    /// For remote selection, create a new independent tag using “main”. The local entries on each side will use the existing tags instead.
    ///
    /// @author kongweiguang
    pub(super) fn add_host_tab(
        &mut self,
        side: FilePaneSide,
        endpoint: FileEndpoint,
        cx: &mut Context<Self>,
    ) {
        let index = side.index();
        if matches!(endpoint, FileEndpoint::Local { .. })
            && self.host_picker.host_tabs.sides[index]
                .iter()
                .any(|tab| tab.id == 0)
        {
            self.activate_host_tab(side, 0, cx);
            return;
        }
        let id = if matches!(endpoint, FileEndpoint::Local { .. }) {
            0
        } else {
            self.host_picker.host_tabs.next_id()
        };
        self.host_picker.host_tabs.sides[index].push(HostTab {
            id,
            target: endpoint.clone(),
            dirty: false,
            panel: Some(BrowserPanel::new(endpoint)),
        });
        self.activate_host_tab(side, id, cx);
    }

    /// When canceling the tab, the entire browsing panel is moved, and the old root provider is canceled. Uncompleted directory reads will be resent upon returning.
    ///
    /// @author kongweiguang
    pub(super) fn activate_host_tab(
        &mut self,
        side: FilePaneSide,
        tab_id: u64,
        cx: &mut Context<Self>,
    ) {
        let index = side.index();
        if self.host_picker.host_tabs.active[index] == Some(tab_id) {
            self.cancel_pending_host_selection(side, cx);
            self.activate_side(index, cx);
            cx.notify();
            return;
        }
        let Some(position) = self.host_picker.host_tabs.sides[index]
            .iter()
            .position(|tab| tab.id == tab_id)
        else {
            return;
        };
        let needs_refresh = self.host_picker.host_tabs.sides[index][position].dirty;
        let Some(next_panel) = self.host_picker.host_tabs.sides[index][position]
            .panel
            .take()
        else {
            return;
        };
        self.cancel_pending_host_selection(side, cx);
        self.status = None;
        self.cancel_pending_side_actions(index, cx);
        let previous_id = self.host_picker.host_tabs.active[index];
        let mut previous = std::mem::replace(&mut self.panels[index], next_panel);
        previous.cancel_root_request_cancellation();
        let generation = self.host_picker.host_tabs.panel_generations[index]
            .max(previous.generation)
            .max(self.panels[index].generation)
            .wrapping_add(1)
            .max(1);
        self.host_picker.host_tabs.panel_generations[index] = generation;
        previous.generation = generation;
        self.panels[index].generation = generation;
        self.panels[index].tree.rebind_generation(generation);
        if let Some(requested) = previous.requested_endpoint.take()
            && previous.endpoint != requested
        {
            previous.endpoint = requested;
            previous.set_listing(None);
            previous.selected = None;
            previous.selection.clear();
            previous.keyboard_focus.clear();
            previous.tree.cancel_pending_requests();
            previous.tree = super::tree::FileTreeBrowser::default();
            previous.tree_widget = None;
        }
        previous.loading = false;
        previous.tree.cancel_pending_requests();
        if let Some(previous_id) = previous_id
            && let Some(tab) = self.host_picker.host_tabs.sides[index]
                .iter_mut()
                .find(|tab| tab.id == previous_id)
        {
            tab.panel = Some(previous);
        }
        self.host_picker.host_tabs.active[index] = Some(tab_id);
        self.host_picker.target_unselected[index] = false;
        self.host_picker.target_errors[index] = None;
        self.host_picker.expanded_side = None;
        self.active_side = index;
        self.sync_target_name_requests(cx);
        self.load_bookmarks(index, cx);
        let ready = self.panels[index]
            .listing
            .as_ref()
            .is_some_and(|listing| listing.directory == self.panels[index].endpoint);
        if !ready || needs_refresh {
            self.load_panel(index, cx);
        }
        self.emit_transfer_endpoints_changed(cx);
        cx.notify();
    }

    /// Close the left-side option at the far end, and return to this machine. For the right-side options, prioritize the original host; then select the first remaining option.
    ///
    /// @author kongweiguang
    pub(super) fn close_host_tab(
        &mut self,
        side: FilePaneSide,
        tab_id: u64,
        cx: &mut Context<Self>,
    ) {
        let index = side.index();
        if side == FilePaneSide::Left && tab_id == 0 {
            return;
        }
        if !self.host_picker.host_tabs.sides[index]
            .iter()
            .any(|tab| tab.id == tab_id)
        {
            return;
        }
        self.cancel_pending_host_selection(side, cx);
        if self.host_picker.host_tabs.active[index] == Some(tab_id) {
            let fallback = if side == FilePaneSide::Left {
                Some(0)
            } else {
                let candidates = self.host_picker.host_tabs.sides[index]
                    .iter()
                    .filter(|tab| tab.id != tab_id);
                self.host_picker
                    .host_tabs
                    .preferred_right_host
                    .as_ref()
                    .and_then(|host| {
                        candidates
                            .clone()
                            .find(|tab| tab.target.host_id() == Some(host))
                    })
                    .or_else(|| candidates.into_iter().next())
                    .map(|tab| tab.id)
            };
            if let Some(next_id) = fallback {
                self.activate_host_tab(side, next_id, cx);
            } else {
                self.status = None;
                self.cancel_pending_side_actions(index, cx);
                let local = FileEndpoint::Local {
                    path: self.local_directories[index].clone(),
                };
                let mut old = std::mem::replace(&mut self.panels[index], BrowserPanel::new(local));
                old.tree.cancel_pending_requests();
                self.host_picker.host_tabs.panel_generations[index] =
                    old.generation.wrapping_add(1).max(1);
                self.panels[index].generation = self.host_picker.host_tabs.panel_generations[index];
                self.host_picker.host_tabs.active[index] = None;
                self.host_picker.target_unselected[index] = true;
                if self.active_side == index && !self.host_picker.target_unselected[1 - index] {
                    self.activate_side(1 - index, cx);
                }
                self.emit_transfer_endpoints_changed(cx);
            }
        }
        if let Some(position) = self.host_picker.host_tabs.sides[index]
            .iter()
            .position(|tab| tab.id == tab_id)
        {
            self.host_picker.host_tabs.sides[index].remove(position);
        }
        cx.notify();
    }

    /// When the host directory is refreshed, any deleted or disabled target objects will be removed. Temporary external connections, however, are still managed under their respective lease agreements.
    ///
    /// @author kongweiguang
    pub(super) fn reconcile_host_tabs(&mut self, cx: &mut Context<Self>) {
        let available = self
            .host_picker
            .hosts
            .iter()
            .map(|host| &host.id)
            .collect::<std::collections::HashSet<_>>();
        let stale = self
            .host_picker
            .host_tabs
            .sides
            .iter()
            .enumerate()
            .flat_map(|(side, tabs)| {
                let available = &available;
                tabs.iter().filter_map(move |tab| match &tab.target {
                    FileEndpoint::Remote { host_id, .. }
                        if !host_id.as_str().starts_with("external:")
                            && !available.contains(host_id) =>
                    {
                        FilePaneSide::from_index(side).map(|side| (side, tab.id))
                    }
                    _ => None,
                })
            })
            .collect::<Vec<_>>();
        for (side, tab_id) in stale {
            self.close_host_tab(side, tab_id, cx);
        }
    }

    /// The non-active tag markers affected by the read-back have been confirmed; after returning to normal, they will still use their own directory and selections.
    ///
    /// @author kongweiguang
    pub(super) fn invalidate_inactive_transfer_directories(
        &mut self,
        scopes: &[TransferRefreshScope],
    ) {
        for tabs in &mut self.host_picker.host_tabs.sides {
            for tab in tabs {
                let Some(panel) = &tab.panel else { continue };
                if panel_needs_transfer_refresh(
                    &panel.endpoint,
                    panel.requested_endpoint.as_ref(),
                    panel.loading,
                    panel.listing.is_some(),
                    scopes,
                ) {
                    tab.dirty = true;
                }
            }
        }
    }

    /// The read-back flag will only be cleared after the reading of the current tag is successful. If the reading fails, the tag can still be retried.
    ///
    /// @author kongweiguang
    pub(super) fn complete_active_host_tab_refresh(&mut self, side: usize) {
        let Some(id) = self
            .host_picker
            .host_tabs
            .active
            .get(side)
            .copied()
            .flatten()
        else {
            return;
        };
        if let Some(tab) = self.host_picker.host_tabs.sides[side]
            .iter_mut()
            .find(|tab| tab.id == id)
        {
            tab.dirty = false;
        }
    }

    /// Cancel any pending panel actions. Transfers that are still in the queue, as well as those
    /// already submitted, will continue to use their original targets. Closing tabs also grants
    /// independent navigation capabilities. However, the “busy” status remains active; no cached
    /// panels can restore these previously written acknowledgments.
    ///
    /// @author kongweiguang
    fn cancel_pending_side_actions(&mut self, side: usize, cx: &mut Context<Self>) {
        self.invalidate_file_action_presentation(side);
        self.cancel_transfer_preparation_for_side(side, cx);
    }
}
