//! The directory is only updated with the existing directory information from the session, without modifying the remote shell startup file.
//!
//! @author kongweiguang

use gpui_kit::Context;
use kerminal_core::model::files::FileEndpoint;

use super::FilesPane;

impl FilesPane {
    /// Explicitly enable immediate synchronization of the latest SSH directory; disable automatic follow-up reading, while retaining the option for users to manually navigate the existing list.
    ///
    /// @author kongweiguang
    pub(crate) fn set_follow_terminal_directory(&mut self, enabled: bool, cx: &mut Context<Self>) {
        if enabled
            && (self.current_terminal_binding.is_none()
                || !self.compact_layout
                || !matches!(
                    self.current_terminal_endpoint.as_ref(),
                    Some(FileEndpoint::Remote { .. })
                ))
        {
            return;
        }
        if self.follow_terminal_directory == enabled {
            return;
        }
        self.follow_terminal_directory = enabled;
        if enabled {
            if let Some(endpoint) = self.current_terminal_endpoint.clone() {
                let panel = &self.panels[1];
                if panel.endpoint != endpoint
                    || panel
                        .requested_endpoint
                        .as_ref()
                        .is_some_and(|pending| pending != &endpoint)
                    || panel.failed_directory.is_some()
                    || panel.listing.is_none()
                {
                    self.follow_terminal_directory_to(endpoint, false, cx);
                }
            }
        } else {
            self.cancel_terminal_directory_follow_request(cx);
        }
        cx.notify();
    }

    /// Cancel the qualification for automatic reading only for this session; ongoing requests
    /// directed to the same directory will continue to be processed, avoiding constant restarts of
    /// slow connections. `arm_entrance` is used only for reading the actual new directory caused by
    /// split pane switching: it advances the generation and registers the target before the request
    /// is initiated, ensuring that late results become invalid according to the original target
    /// identity; requests from the same path are returned in advance without being armed,
    /// preventing the waiting for a window that will never be consumed.
    ///
    /// @author kongweiguang
    pub(super) fn follow_terminal_directory_to(
        &mut self,
        endpoint: FileEndpoint,
        arm_entrance: bool,
        cx: &mut Context<Self>,
    ) {
        if self.panels[1].loading && self.panels[1].requested_endpoint.as_ref() == Some(&endpoint) {
            return;
        }
        if arm_entrance {
            self.begin_target_data_entrance(endpoint.clone(), cx);
        }
        self.open_endpoint_on_side(1, endpoint, cx);
        self.terminal_directory_follow_generation = Some(self.panels[1].generation);
    }

    /// At the same time, we should promote both generation and cancellation of providers. Whether
    /// it is a successful or failed attempt, it cannot be canceled after closing and changing the
    /// directory or encountering an error. The tree continues to use the already submitted cache;
    /// only the generation is re-bound, and the user’s expanded position will not be lost due to
    /// automatic navigation cancellation. The disarm operation returns before take: when the target
    /// reading fails, the return receipt is cleared, canceling the qualification. If the disarm
    /// operation is only performed when cancellation is still possible, any remaining waiting time
    /// will be compensated by subsequent normal refresh operations and borrowing replenishments.
    ///
    /// @author kongweiguang
    pub(super) fn cancel_terminal_directory_follow_request(&mut self, cx: &mut Context<Self>) {
        // Cancel the operation, and there will no longer be any “first-time success” related to that target. Whether the qualification is still valid or not, the waiting period must be completed.
        self.disarm_target_data_entrance(cx);
        let Some(generation) = self.terminal_directory_follow_generation.take() else {
            return;
        };
        let panel = &mut self.panels[1];
        if panel.generation != generation || !panel.loading {
            return;
        }
        panel.cancel_root_request_cancellation();
        panel.generation = panel.generation.wrapping_add(1);
        panel.loading = false;
        panel.requested_endpoint = None;
        panel.pending_selection = None;
        panel.tree.rebind_generation(panel.generation);
        panel.keyboard_focus.reset_for_directory(&panel.endpoint);
    }
}

#[cfg(test)]
#[path = "../../../tests/unit/files_directory_follow.rs"]
mod tests;
