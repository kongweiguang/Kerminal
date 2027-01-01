//! This is a controlled file operation interface, intended solely for use in verifying the compatibility of native SFTP features.
//!
//! @author kongweiguang

#[path = "right_rail_acceptance_transfers.rs"]
pub(super) mod transfers;

use gpui_kit::{Context, Window};
use kerminal_core::model::{
    files::{DirectoryListing, FileEndpoint, FileEntryKind},
    identity::HostId,
};

use super::{
    FilesPane, NameAction, child_endpoint, create_directory_destination, endpoint_name,
    parent_endpoint, selection::SelectionGesture, valid_item_name, view_mode::FilesViewMode,
};

const ACCEPTANCE_NAME_PREFIX: &str = "rr-ui-";

impl FilesPane {
    /// It only reflects the actual state of the controls, useful for native acceptance checks to verify click results. It does not replace the events triggered by the production buttons.
    ///
    /// @author kongweiguang
    pub(crate) fn right_rail_acceptance_follow_enabled(&self) -> bool {
        self.follow_terminal_directory
    }

    /// Only read-back the terminal targets that have been received by the panel, to avoid misjudging immediate synchronization when the Root update occurs before the panel receives the data.
    ///
    /// @author kongweiguang
    pub(crate) fn right_rail_acceptance_follow_target(&self) -> Option<&FileEndpoint> {
        self.current_terminal_endpoint.as_ref()
    }

    /// Only the refresh facts related to the same fixture directory are read. The status of items that are still in process must also be retained, along with all submitted lists.
    ///
    /// @author kongweiguang
    pub(crate) fn right_rail_acceptance_refresh_snapshot(
        &self,
        host_id: &HostId,
        directory: &str,
    ) -> Result<Option<(bool, usize, bool, u64)>, String> {
        let expected = acceptance_directory_endpoint(host_id, directory)?;
        let panel = &self.panels[1];
        if !self.compact_layout || panel.endpoint != expected {
            return Err("Refresh acceptance is not bound to the fixture directory".to_owned());
        }
        if panel.loading && panel.requested_endpoint.as_ref() != Some(&expected) {
            return Err("Refresh acceptance observed a different requested directory".to_owned());
        }
        let Some(listing) = panel.listing.as_ref() else {
            return Ok(None);
        };
        if listing.directory != expected {
            return Err("Refresh acceptance observed a stale directory listing".to_owned());
        }
        Ok(Some((
            panel.loading,
            listing.entries.len(),
            self.status.is_none(),
            panel.generation,
        )))
    }

    /// It also verifies the current directory against the user’s selection, enabling accurate selection and verification after the compact column is chosen.
    ///
    /// @author kongweiguang
    pub(crate) fn right_rail_acceptance_file_selected(
        &self,
        host_id: &HostId,
        directory: &str,
        name: &str,
    ) -> Result<bool, String> {
        validate_acceptance_name(name)?;
        let Some(listing) = self.acceptance_directory_listing(host_id, directory)? else {
            return Ok(false);
        };
        let Some(entry) = self.acceptance_listing_entry(listing, directory, name)? else {
            return Ok(false);
        };
        if entry.kind != FileEntryKind::File {
            return Err("The fixture selection target is not a regular file".to_owned());
        }
        let panel = &self.panels[1];
        Ok(self.compact_layout
            && self.active_side == 1
            && panel
                .selected
                .as_ref()
                .is_some_and(|selected| selected.endpoint == entry.endpoint))
    }

    /// Only the files for this round can be opened from the confirmed fixture list. The events and target lease gate operations used in previous rounds should continue to be applied.
    ///
    /// @author kongweiguang
    pub(crate) fn right_rail_acceptance_open_file(
        &mut self,
        host_id: &HostId,
        directory: &str,
        name: &str,
        cx: &mut Context<Self>,
    ) -> Result<bool, String> {
        validate_acceptance_name(name)?;
        if !self.compact_layout || self.pending_global_dialog() {
            return Ok(false);
        }
        let Some(listing) = self.acceptance_directory_listing(host_id, directory)? else {
            return Ok(false);
        };
        let Some(entry) = self.acceptance_listing_entry(listing, directory, name)? else {
            return Ok(false);
        };
        if entry.kind != FileEntryKind::File {
            return Err("The fixture editor target is not a regular file".to_owned());
        }
        self.open_entry(1, entry, cx);
        Ok(true)
    }

    /// Accept the explicit handle of the "Close Button" during read-back, to avoid relying solely on the form to determine whether the initial focus is correct.
    ///
    /// @author kongweiguang
    pub(crate) fn right_rail_acceptance_dialog_close_focused(&self, window: &Window) -> bool {
        self.pending_global_dialog()
            && self
                .global_dialog_close_focus
                .as_ref()
                .is_some_and(|focus| focus.is_focused(window))
    }

    /// Only create directories with the acceptance prefix in the submitted listings within the fixture directory. Actual submissions will still follow the production form state machine.
    ///
    /// @author kongweiguang
    pub(crate) fn right_rail_acceptance_open_create_directory(
        &mut self,
        host_id: &HostId,
        directory: &str,
        name: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Result<bool, String> {
        validate_acceptance_name(name)?;
        if !self.compact_layout {
            return Err("SFTP file acceptance requires the compact rail pane".to_owned());
        }
        if self.name_action_busy || self.pending_global_dialog() {
            return Ok(false);
        }
        let Some(listing) = self.acceptance_directory_listing(host_id, directory)? else {
            return Ok(false);
        };
        if self
            .acceptance_listing_entry(listing, directory, name)?
            .is_some()
        {
            return Err("The fixture directory name already exists".to_owned());
        }

        let target = acceptance_directory_endpoint(host_id, directory)?;
        self.active_side = 1;
        self.prepare_create_directory(window, cx);
        if self.name_action != Some(NameAction::CreateDirectory)
            || self.name_action_side != Some(1)
            || self.name_action_target.as_ref() != Some(&target)
        {
            return Err(
                "The production create-directory form did not bind to the fixture directory"
                    .to_owned(),
            );
        }
        self.set_acceptance_name_input(name, window, cx)?;
        Ok(self.pending_global_dialog())
    }

    /// Simply rename the directory items in the fixture directory that have prefixes. The source and destination endpoints are both determined precisely based on the current listing.
    ///
    /// @author kongweiguang
    pub(crate) fn right_rail_acceptance_open_rename(
        &mut self,
        host_id: &HostId,
        directory: &str,
        source_name: &str,
        destination_name: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Result<bool, String> {
        validate_acceptance_name(source_name)?;
        validate_acceptance_name(destination_name)?;
        if source_name == destination_name {
            return Err("The fixture rename must change the directory name".to_owned());
        }
        if !self.compact_layout {
            return Err("SFTP file acceptance requires the compact rail pane".to_owned());
        }
        if self.name_action_busy || self.pending_global_dialog() {
            return Ok(false);
        }
        let Some(listing) = self.acceptance_directory_listing(host_id, directory)? else {
            return Ok(false);
        };
        let source = self
            .acceptance_listing_entry(listing, directory, source_name)?
            .ok_or_else(|| "The fixture directory to rename is missing".to_owned())?;
        if source.kind != FileEntryKind::Directory {
            return Err("The fixture rename target is not a directory".to_owned());
        }
        if self
            .acceptance_listing_entry(listing, directory, destination_name)?
            .is_some()
        {
            return Err("The fixture rename destination already exists".to_owned());
        }

        self.select_acceptance_entry(source.clone(), cx)?;
        self.prepare_rename(window, cx);
        if self.name_action != Some(NameAction::Rename)
            || self.name_action_side != Some(1)
            || self.name_action_target.as_ref() != Some(&source.endpoint)
        {
            return Err(
                "The production rename form did not bind to the fixture directory".to_owned(),
            );
        }
        self.set_acceptance_name_input(destination_name, window, cx)?;
        Ok(self.pending_global_dialog())
    }

    /// Recheck the frozen target and current inputs before confirmation, to ensure that the input data matches the data submitted by an ordinary user via any submission path.
    ///
    /// @author kongweiguang
    pub(crate) fn right_rail_acceptance_confirm_name_action(
        &mut self,
        host_id: &HostId,
        directory: &str,
        cx: &mut Context<Self>,
    ) -> Result<bool, String> {
        if self.name_action_busy {
            return Ok(false);
        }
        let Some(listing) = self.acceptance_directory_listing(host_id, directory)? else {
            return Ok(false);
        };
        if !self.compact_layout
            || !self.pending_global_dialog()
            || self.delete_confirmation.is_some()
            || self.pending_transfer_conflict_count().is_some()
            || self.permission_dialog_target.is_some()
        {
            return Ok(false);
        }
        let Some(action) = self.name_action else {
            return Ok(false);
        };
        if self.name_action_side != Some(1) {
            return Err("The file form is not bound to the fixture SFTP pane".to_owned());
        }
        let directory_endpoint = acceptance_directory_endpoint(host_id, directory)?;
        let target = self
            .name_action_target
            .clone()
            .ok_or_else(|| "The file form target is no longer available".to_owned())?;
        let input = self
            .name_input
            .as_ref()
            .ok_or_else(|| "The file form input is unavailable".to_owned())?;
        let name = input.read(cx).value().to_string();
        validate_acceptance_name(&name)?;

        match action {
            NameAction::CreateDirectory => {
                if target != directory_endpoint {
                    return Err(
                        "The create-directory target no longer matches the fixture path".to_owned(),
                    );
                }
                let destination = child_endpoint(&directory_endpoint, &name).ok_or_else(|| {
                    "The fixture directory name is not a valid child path".to_owned()
                })?;
                if create_directory_destination(&directory_endpoint, &name)
                    .ok()
                    .as_ref()
                    != Some(&destination)
                {
                    return Err(
                        "The create-directory input does not resolve inside the fixture path"
                            .to_owned(),
                    );
                }
                if self
                    .acceptance_listing_entry(listing, directory, &name)?
                    .is_some()
                {
                    return Err("The fixture directory name already exists".to_owned());
                }
            }
            NameAction::Rename => {
                if parent_endpoint(&target).as_ref() != Some(&directory_endpoint) {
                    return Err(
                        "The rename source no longer belongs to the fixture directory".to_owned(),
                    );
                }
                let source_name = endpoint_name(&target)
                    .ok_or_else(|| "The fixture rename source has no directory name".to_owned())?;
                validate_acceptance_name(&source_name)?;
                let source = self
                    .acceptance_listing_entry(listing, directory, &source_name)?
                    .ok_or_else(|| "The fixture directory to rename is missing".to_owned())?;
                if source.kind != FileEntryKind::Directory || source.endpoint != target {
                    return Err(
                        "The rename source is not the expected fixture directory".to_owned()
                    );
                }
                if source_name == name {
                    return Err("The fixture rename must change the directory name".to_owned());
                }
                if self
                    .acceptance_listing_entry(listing, directory, &name)?
                    .is_some()
                {
                    return Err("The fixture rename destination already exists".to_owned());
                }
            }
        }

        self.confirm_global_dialog(cx);
        Ok(self.name_action_busy)
    }

    /// Only the deletion confirmation will be displayed for the fixture directory that matches the current listing. No deletion requests will be sent during the deletion process.
    ///
    /// @author kongweiguang
    pub(crate) fn right_rail_acceptance_open_delete_confirmation(
        &mut self,
        host_id: &HostId,
        directory: &str,
        name: &str,
        cx: &mut Context<Self>,
    ) -> Result<bool, String> {
        validate_acceptance_name(name)?;
        if self.name_action_busy || self.pending_global_dialog() {
            return Ok(false);
        }
        let Some(listing) = self.acceptance_directory_listing(host_id, directory)? else {
            return Ok(false);
        };
        let entry = self
            .acceptance_listing_entry(listing, directory, name)?
            .ok_or_else(|| "The fixture directory to delete is missing".to_owned())?;
        if entry.kind != FileEntryKind::Directory {
            return Err("The fixture delete target is not a directory".to_owned());
        }

        self.select_acceptance_entry(entry.clone(), cx)?;
        self.delete_selected(cx);
        Ok(self.acceptance_delete_confirmation_matches(&entry.endpoint))
    }

    /// Cancel only accepting the snapshot for a single directory that exactly matches the fixture endpoint. The file will be retained, and no IO operations will be performed.
    ///
    /// @author kongweiguang
    pub(crate) fn right_rail_acceptance_cancel_delete_confirmation(
        &mut self,
        host_id: &HostId,
        directory: &str,
        name: &str,
        cx: &mut Context<Self>,
    ) -> Result<bool, String> {
        validate_acceptance_name(name)?;
        let Some(listing) = self.acceptance_directory_listing(host_id, directory)? else {
            return Ok(false);
        };
        let entry = self
            .acceptance_listing_entry(listing, directory, name)?
            .ok_or_else(|| "The fixture directory to cancel is missing".to_owned())?;
        if entry.kind != FileEntryKind::Directory {
            return Err("The fixture delete target is not a directory".to_owned());
        }
        if !self.acceptance_delete_confirmation_matches(&entry.endpoint) {
            return Ok(false);
        }

        self.cancel_delete_confirmation(cx);
        Ok(self.delete_confirmation.is_none())
    }

    /// True deletion only confirms that the production confirmation snapshot is still open and points to the same fixture directory.
    ///
    /// @author kongweiguang
    pub(crate) fn right_rail_acceptance_confirm_delete(
        &mut self,
        host_id: &HostId,
        directory: &str,
        name: &str,
        cx: &mut Context<Self>,
    ) -> Result<bool, String> {
        validate_acceptance_name(name)?;
        let Some(listing) = self.acceptance_directory_listing(host_id, directory)? else {
            return Ok(false);
        };
        let entry = self
            .acceptance_listing_entry(listing, directory, name)?
            .ok_or_else(|| "The fixture directory to delete is missing".to_owned())?;
        if entry.kind != FileEntryKind::Directory {
            return Err("The fixture delete target is not a directory".to_owned());
        }
        if !self.acceptance_delete_confirmation_matches(&entry.endpoint) {
            return Ok(false);
        }

        self.confirm_delete_confirmation(cx);
        Ok(self.delete_confirmation.is_none() && self.delete_action_busy)
    }

    /// During status queries, it is necessary to wait for the production mutations, root dialog
    /// boxes, and listing reloading to complete before checking the precise directory items.
    /// Deleting resources that are currently occupied by owners should be done carefully, without
    /// relying on any dependent display texts that may need to be disabled or adjusted as required.
    ///
    /// @author kongweiguang
    pub(crate) fn right_rail_acceptance_file_entry_ready(
        &self,
        host_id: &HostId,
        directory: &str,
        name: &str,
        should_exist: bool,
    ) -> Result<bool, String> {
        validate_acceptance_name(name)?;
        if self.name_action_busy || self.pending_global_dialog() || self.delete_action_busy {
            return Ok(false);
        }
        let Some(listing) = self.acceptance_directory_listing(host_id, directory)? else {
            return Ok(false);
        };
        let entry = self.acceptance_listing_entry(listing, directory, name)?;
        if entry
            .as_ref()
            .is_some_and(|entry| entry.kind != FileEntryKind::Directory)
        {
            return Err(
                "The fixture path contains a non-directory item with the expected name".to_owned(),
            );
        }
        let exists = entry.is_some();
        if exists == should_exist {
            return Ok(true);
        }
        if let Some(status) = self.status.as_ref() {
            return Err(status.clone());
        }
        Ok(false)
    }

    /// Only references to the currently completed listings are returned. Pending navigation requests will wait for responses from the server. Requests that have already landed in other directories will be rejected directly.
    ///
    /// @author kongweiguang
    fn acceptance_directory_listing<'a>(
        &'a self,
        host_id: &HostId,
        directory: &str,
    ) -> Result<Option<&'a DirectoryListing>, String> {
        let expected = acceptance_directory_endpoint(host_id, directory)?;
        let Some(FileEndpoint::Remote {
            host_id: terminal_host_id,
            ..
        }) = self.current_terminal_endpoint.as_ref()
        else {
            return Err("The active terminal is not bound to an SSH host".to_owned());
        };
        if terminal_host_id != host_id {
            return Err("The active terminal is bound to a different SSH host".to_owned());
        }

        let panel = &self.panels[1];
        if panel.endpoint != expected {
            if panel.loading || panel.requested_endpoint.as_ref() == Some(&expected) {
                return Ok(None);
            }
            return Err("The SFTP pane is not showing the exact fixture directory".to_owned());
        }
        if panel.loading || panel.requested_endpoint.is_some() {
            return Ok(None);
        }
        if let Some(error) = panel.directory_error.as_ref() {
            return Err(error.clone());
        }
        let Some(listing) = panel.listing.as_ref() else {
            return Ok(None);
        };
        if listing.directory != expected {
            return Err(
                "The committed SFTP listing does not match the fixture directory".to_owned(),
            );
        }
        Ok(Some(listing))
    }

    /// The name must be a unique child endpoint, mapped from the current directory listing. Other paths with the same name will be rejected.
    ///
    /// @author kongweiguang
    fn acceptance_listing_entry(
        &self,
        listing: &DirectoryListing,
        directory: &str,
        name: &str,
    ) -> Result<Option<super::FileEntry>, String> {
        let expected_directory = acceptance_directory_endpoint(
            listing
                .directory
                .host_id()
                .ok_or_else(|| "The fixture listing is not remote".to_owned())?,
            directory,
        )?;
        if listing.directory != expected_directory {
            return Err("The listing changed away from the fixture directory".to_owned());
        }
        let expected_endpoint = child_endpoint(&expected_directory, name)
            .ok_or_else(|| "The fixture item name is not a valid child path".to_owned())?;
        let mut matches = listing.entries.iter().filter(|entry| entry.name == name);
        let Some(entry) = matches.next() else {
            return Ok(None);
        };
        if matches.next().is_some() {
            return Err("The fixture directory listing contains duplicate item names".to_owned());
        }
        if entry.endpoint != expected_endpoint {
            return Err("The fixture item name resolves to a different endpoint".to_owned());
        }
        Ok(Some(entry.clone()))
    }

    /// When a single fixture directory item is selected, the current file list or tree structure will be reused, and the selection will be updated accordingly.
    ///
    /// @author kongweiguang
    fn select_acceptance_entry(
        &mut self,
        entry: super::FileEntry,
        cx: &mut Context<Self>,
    ) -> Result<(), String> {
        if self.view_mode == FilesViewMode::Tree {
            if self.panels[1].tree.entry(&entry.endpoint).is_none() {
                return Err(
                    "The fixture directory is not present in the visible file tree".to_owned(),
                );
            }
            self.select_tree_entry(1, entry.endpoint.clone(), SelectionGesture::Replace, cx);
        } else {
            self.select_entry(
                1,
                entry.clone(),
                SelectionGesture::Replace,
                std::slice::from_ref(&entry.name),
                cx,
            );
        }
        let selected = self.selected_entries(1);
        if selected.len() != 1 || selected[0].endpoint != entry.endpoint {
            return Err(
                "The production file selection did not isolate the fixture directory".to_owned(),
            );
        }
        Ok(())
    }

    /// Fill in the opened forms with data from the production input system. This helps prevent situations where the acceptance process directly calls FileService or bypasses name validation procedures.
    ///
    /// @author kongweiguang
    fn set_acceptance_name_input(
        &mut self,
        name: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Result<(), String> {
        let input = self
            .name_input
            .clone()
            .ok_or_else(|| "The production file form input is unavailable".to_owned())?;
        input.update(cx, |state, cx| state.set_value(name.to_owned(), window, cx));
        Ok(())
    }

    /// The deleted snapshot must exactly contain the unique expected directory, to avoid confirming old selections or extending them for batch deletion.
    ///
    /// @author kongweiguang
    fn acceptance_delete_confirmation_matches(&self, endpoint: &FileEndpoint) -> bool {
        self.delete_confirmation.as_ref().is_some_and(|entries| {
            entries.len() == 1
                && entries[0].endpoint == *endpoint
                && entries[0].kind == FileEntryKind::Directory
        })
    }
}

/// The Fixture directory only accepts absolute SFTP paths. Host identities must be saved before using this directory; local or container endpoints are not allowed.
///
/// @author kongweiguang
fn acceptance_directory_endpoint(
    host_id: &HostId,
    directory: &str,
) -> Result<FileEndpoint, String> {
    let endpoint = FileEndpoint::remote(host_id.clone(), directory)
        .map_err(|_| "The fixture SFTP directory path is invalid".to_owned())?;
    if !matches!(
        &endpoint,
        FileEndpoint::Remote { path, .. } if path.as_str().starts_with('/')
    ) {
        return Err("The fixture SFTP directory path must be absolute".to_owned());
    }
    Ok(endpoint)
}

/// The file names used for acceptance testing must follow a specific prefix structure and consist of a single directory entry. This ensures that test commands do not affect paths outside of the fixture directory.
///
/// @author kongweiguang
fn validate_acceptance_name(name: &str) -> Result<(), String> {
    let suffix = name
        .strip_prefix(ACCEPTANCE_NAME_PREFIX)
        .unwrap_or_default();
    if suffix.is_empty()
        || !suffix
            .chars()
            .all(|character| character.is_ascii_alphanumeric() || matches!(character, '-' | '_'))
        || !valid_item_name(name)
    {
        return Err(
            "SFTP acceptance accepts only a single rr-ui- fixture directory name".to_owned(),
        );
    }
    Ok(())
}
