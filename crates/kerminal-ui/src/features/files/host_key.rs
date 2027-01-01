//! 文件树和根目录共用严格握手的单次续接规则。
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
    /// 在本地化之前保留握手身份。重试仍遇到挑战时直接展示失败，留给用户重新发起。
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
    /// 只有完成原读取的侧才能登记挑战，以便 Root 在弹框与写回后再次核对。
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

    /// 面板切换目录、收起节点或重新加载后旧确认失效，即使两次连接位于同一主机。
    pub(crate) fn host_key_challenge_is_current(
        &self,
        side: FilePaneSide,
        generation: u64,
        endpoint: &FileEndpoint,
    ) -> bool {
        let panel = &self.panels[side.index()];
        panel.generation == generation && panel.host_key_endpoint.as_ref() == Some(endpoint)
    }

    /// 消费本侧待决端点，分别重开原根目录或树节点。再次失败仅显示目录错误。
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
