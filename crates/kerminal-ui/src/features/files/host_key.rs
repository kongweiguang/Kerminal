//! The file tree and the root directory share the same rules regarding single-connection operations.
//!
//! @author kongweiguang

use super::*;
use crate::features::connections::host_key_dialog::host_key_issue_from_error;
use kerminal_application::AppError;

#[derive(Clone, Copy)]
pub(super) enum DirectoryReadAttempt {
    Initial,
    AfterTrust,
}

impl DirectoryReadAttempt {
    /// Retain the handshake credentials before localization process. If challenges persist during retries, a failure message should be displayed, allowing users to initiate the process again.
    pub(super) fn failure(
        self,
        endpoint: &FileEndpoint,
        error: &AppError,
    ) -> (String, Option<HostKeyIssue>) {
        let issue = matches!(endpoint, FileEndpoint::Remote { .. })
            .then(|| host_key_issue_from_error(error))
            .flatten();
        let message = match &issue {
            Some(HostKeyIssue::Changed(_)) => locale::text(
                "主机密钥已变化，已拒绝打开目录。",
                "The host key changed. Directory access was refused.",
            )
            .to_string(),
            Some(HostKeyIssue::Unknown(_)) => locale::text(
                "主机密钥未经验证，目录未打开。",
                "The host key is unverified. The directory was not opened.",
            )
            .to_string(),
            None => localized_error(error),
        };
        (
            message,
            if matches!(self, Self::Initial) {
                issue
            } else {
                None
            },
        )
    }
}

impl FilesPane {
    /// Only after completing the original read operation can you register the challenge. This ensures that the Root can recheck the data after writing it back.
    pub(super) fn emit_host_key_challenge(
        &mut self,
        side: usize,
        generation: u64,
        endpoint: FileEndpoint,
        issue: HostKeyIssue,
        cx: &mut Context<Self>,
    ) {
        if let Some(side) = FilePaneSide::from_index(side) {
            self.panels[side.index()].host_key_endpoint = Some(endpoint.clone());
            cx.emit(FilesPaneEvent::HostKeyChallenge {
                side,
                generation,
                endpoint,
                issue,
            });
        }
    }

    /// After switching the panel’s menu, collapsing nodes, or reloading the data, previous confirmations become invalid. This applies even if two connections are made to the same host.
    pub(crate) fn host_key_challenge_is_current(
        &self,
        side: FilePaneSide,
        generation: u64,
        endpoint: &FileEndpoint,
    ) -> bool {
        let panel = &self.panels[side.index()];
        panel.generation == generation && panel.host_key_endpoint.as_ref() == Some(endpoint)
    }

    /// Consume the pending endpoints on the local side, and re-open the root directories or tree nodes. If the attempt fails again, only directory-related errors will be displayed.
    pub(crate) fn retry_after_host_trust(
        &mut self,
        side: FilePaneSide,
        generation: u64,
        endpoint: FileEndpoint,
        cx: &mut Context<Self>,
    ) {
        if !self.host_key_challenge_is_current(side, generation, &endpoint) {
            return;
        }
        let side = side.index();
        self.panels[side].host_key_endpoint = None;
        if self.panels[side].failed_directory.as_ref() == Some(&endpoint) {
            self.read_panel_directory(side, endpoint, DirectoryReadAttempt::AfterTrust, cx);
        } else {
            self.read_tree_directory(side, endpoint, DirectoryReadAttempt::AfterTrust, cx);
        }
    }
}
