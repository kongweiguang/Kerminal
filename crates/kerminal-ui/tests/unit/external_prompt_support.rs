//! This is the test interface for accessing the external startup credential card.
//!
//! The production module only retains the actual interface behaviors. The entry points for testing
//! are centralized here, to avoid errors caused by special implementations for testing within
//! `src/` due to gate issues. These methods are compiled only under `cfg(test)`.
//!
//! @author kongweiguang

use gpui_kit::{Context, SharedString, Window};

use super::super::panel::{ConnectionsPanel, ExternalPromptMessage};

impl ConnectionsPanel {
    /// The root-level regression is used to read messages specific to cards. It verifies that errors/progresses are actually reported under the prompt-only mode, rather than just writing general status information.
    ///
    /// @author kongweiguang
    pub(crate) fn external_prompt_message(&self) -> Option<(SharedString, bool)> {
        self.external_prompt_message
            .as_ref()
            .map(|message: &ExternalPromptMessage| (message.text.clone(), message.is_error))
    }

    /// Test by directly filling in the password, to avoid relying on whether the accessible snapshot exposes the values after masking.
    ///
    /// @author kongweiguang
    pub(crate) fn seed_external_password_for_test(
        &mut self,
        value: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.external_password_input
            .update(cx, |state, cx| state.set_value(value, window, cx));
    }

    /// Reading the boolean value during authentication, verifying that the password input disables and cancels the use of the gate.
    ///
    /// @author kongweiguang
    pub(crate) fn external_authenticating_for_test(&self) -> bool {
        self.external_authenticating
    }

    /// The prompts for failure in diagnostic tests are not displayed on the production interface.
    ///
    /// @author kongweiguang
    pub(crate) fn debug_external_prompt_state(&self) -> (bool, bool, Option<String>) {
        (
            self.pending_external_username.is_some(),
            self.pending_external_password.is_some(),
            self.status.clone(),
        )
    }

    /// For root-level testing, it is necessary to directly trigger the submission process in order to observe the progress of each frame. The visibility of these tests does not affect the production environment.
    ///
    /// @author kongweiguang
    pub(crate) fn submit_external_username_for_test(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.submit_external_username(window, cx);
    }

    /// The password submission interface follows the same rules as the username input interface.
    ///
    /// @author kongweiguang
    pub(crate) fn submit_external_password_for_test(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.submit_external_password(window, cx);
    }
}
