//! Isolate the read-only form trimming area required for native acceptance testing.
//!
//! @author kongweiguang

use super::ConnectionsPanel;

impl ConnectionsPanel {
    /// Read the actual cut-off area of the scroll bar. Make sure that during acceptance, only those production controls that are fully visible are selected.
    ///
    /// @author kongweiguang
    pub(crate) fn settings_acceptance_local_editor_bounds(
        &self,
    ) -> Option<gpui_kit::Bounds<gpui_kit::Pixels>> {
        self.local_hosts
            .editor
            .as_ref()
            .map(|editor| editor.scroll_handle.bounds())
    }
}
