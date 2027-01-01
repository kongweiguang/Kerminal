//! The pure selection model within the file directory; after the navigation is refreshed, the list is projected and cliped, without saving the selection in the remote state.
//!
//! @author kongweiguang

use std::collections::BTreeSet;

/// The mouse modifier keys are mapped to stable selection intentions. The model itself does not rely on GPUI event types.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum SelectionGesture {
    Replace,
    Toggle,
    Extend,
    AddRange,
}

/// Saves the set of names and range anchors in the current directory. The file endpoint is isolated from the associated BrowserPanel.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct FileSelection {
    names: BTreeSet<String>,
    anchor: Option<String>,
}

impl FileSelection {
    /// Use a single item for resetting the directory selection, with the anchor point aligned with the visible collection. This ensures consistency between the selected items and the actual visual representation of the collection.
    ///
    /// @author kongweiguang
    pub(super) fn select_only(&mut self, name: &str) {
        self.names.clear();
        self.names.insert(name.to_owned());
        self.anchor = Some(name.to_owned());
    }

    /// Apply the selection based on the order of the currently visible rows. You can use the single-choice or modifier keys to make selections, or choose by continuous range selection.
    ///
    /// @author kongweiguang
    pub(super) fn apply(
        &mut self,
        name: &str,
        ordered_names: &[String],
        gesture: SelectionGesture,
    ) {
        if !ordered_names.iter().any(|visible| visible == name) {
            return;
        }

        match gesture {
            SelectionGesture::Replace => {
                self.names.clear();
                self.names.insert(name.to_owned());
                self.anchor = Some(name.to_owned());
            }
            SelectionGesture::Toggle => {
                if !self.names.remove(name) {
                    self.names.insert(name.to_owned());
                }
                self.anchor = Some(name.to_owned());
            }
            SelectionGesture::Extend | SelectionGesture::AddRange => {
                let Some(target) = ordered_names.iter().position(|visible| visible == name) else {
                    return;
                };
                let anchor_name = self
                    .anchor
                    .as_deref()
                    .filter(|anchor| ordered_names.iter().any(|visible| visible == anchor))
                    .unwrap_or(name);
                let Some(anchor) = ordered_names
                    .iter()
                    .position(|visible| visible == anchor_name)
                else {
                    return;
                };
                if gesture == SelectionGesture::Extend {
                    self.names.clear();
                }
                for visible in &ordered_names[anchor.min(target)..=anchor.max(target)] {
                    self.names.insert(visible.clone());
                }
                self.anchor = Some(anchor_name.to_owned());
            }
        }
    }

    /// Only select the items that have been filtered and sorted. Avoid performing bulk operations on hidden or outdated items.
    ///
    /// @author kongweiguang
    pub(super) fn select_all(&mut self, ordered_names: &[String]) {
        self.names = ordered_names.iter().cloned().collect();
        if self
            .anchor
            .as_ref()
            .is_none_or(|anchor| !self.names.contains(anchor))
        {
            self.anchor = ordered_names.first().cloned();
        }
    }

    /// The list is refreshed periodically, or items that are no longer visible are removed after any changes occur. This helps prevent the misuse of old directories when selecting new endpoints.
    ///
    /// @author kongweiguang
    pub(super) fn retain_visible(&mut self, ordered_names: &[String]) {
        self.names
            .retain(|name| ordered_names.iter().any(|visible| visible == name));
        if self
            .anchor
            .as_ref()
            .is_some_and(|anchor| !ordered_names.iter().any(|visible| visible == anchor))
        {
            self.anchor = None;
        }
    }

    /// Clear the directory-level selections and range anchors, allowing for successful navigation, closing, and explicit removal of reused elements.
    ///
    /// @author kongweiguang
    pub(super) fn clear(&mut self) {
        self.names.clear();
        self.anchor = None;
    }

    /// Check whether a line is located in the current directory’s selection set.
    ///
    /// @author kongweiguang
    pub(super) fn contains(&self, name: &str) -> bool {
        self.names.contains(name)
    }

    /// For virtual list row callbacks, select the snapshot to be read as needed; for empty selections, directly return `None` to achieve zero allocation.
    ///
    /// @author kongweiguang
    pub(super) fn snapshot_names(&self) -> Option<std::sync::Arc<BTreeSet<String>>> {
        (!self.names.is_empty()).then(|| std::sync::Arc::new(self.names.clone()))
    }
}

#[cfg(test)]
#[path = "../../../tests/unit/files_selection.rs"]
mod tests;
