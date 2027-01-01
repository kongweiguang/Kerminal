//! Desktop settings and embedded About state; never duplicates shared configuration or the update transaction.
//!
//! @author kongweiguang

use gpui_kit::{Context, Entity};

use crate::features::updates::UpdatesPanel;

use super::PreferencesPanel;

/// Only keeps the local presentation state of Disclosure; all other values are always read from the settings snapshot and the shared updates panel.
#[derive(Default)]
pub(in crate::features::preferences) struct DesktopAboutState {
    pub(in crate::features::preferences) advanced_expanded: bool,
}

impl PreferencesPanel {
    /// Attach the UpdatesPanel whose lifecycle events are already subscribed by Root to About; observe only triggers repainting.
    ///
    /// @author kongweiguang
    pub(crate) fn attach_inline_updates(
        &mut self,
        updates: Entity<UpdatesPanel>,
        cx: &mut Context<Self>,
    ) {
        self._inline_updates_subscription = Some(cx.observe(&updates, |_, _, cx| cx.notify()));
        self.inline_updates = Some(updates);
        cx.notify();
    }

    /// About update actions are only forwarded to the single UpdatesPanel; installation still goes through the Root exit protection.
    ///
    /// @author kongweiguang
    pub(in crate::features::preferences) fn run_inline_update_action(
        &mut self,
        action: crate::features::updates::AboutUpdateAction,
        cx: &mut Context<Self>,
    ) {
        if let Some(updates) = self.inline_updates.clone() {
            updates.update(cx, |panel, cx| panel.settings_action(action, cx));
        }
    }
}
