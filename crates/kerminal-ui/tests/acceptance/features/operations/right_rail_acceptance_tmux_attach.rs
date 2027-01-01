//! It is used only for isolating the fixture verification, separating the production entry and service read-back from tmux Attach.
//!
//! @author kongweiguang

use kerminal_application::sessions::UiSessionBinding;
use kerminal_domain::{identity::HostId, operations::TmuxSession, sessions::SessionOwner};

use super::super::{OperationsView, TmuxSnapshot, state::SectionPhase};

impl OperationsView {
    /// Find the name of the random session that belongs to a fixed SSH tmux server. Distinguish
    /// between snapshots that are not ready and those that do not exist. The outer value “None”
    /// indicates continuing to wait, while the inner value “None” indicates that the name does not
    /// exist in the Ready snapshots.
    ///
    /// @author kongweiguang
    pub(crate) fn right_rail_acceptance_tmux_session_id_for_name(
        &self,
        host_id: &HostId,
        session_name: &str,
        binding: &UiSessionBinding,
    ) -> Result<Option<Option<String>>, String> {
        self.validate_acceptance_tmux_target(host_id)?;
        validate_attach_acceptance_session_name(session_name)?;
        if !self.active || self.busy {
            return Ok(None);
        }
        self.validate_attach_acceptance_binding(host_id, binding)?;
        let Some(snapshot) = self.attach_acceptance_tmux_snapshot(host_id)? else {
            return Ok(None);
        };
        Ok(Some(
            snapshot
                .sessions
                .iter()
                .find(|session| session.name == session_name)
                .map(|session| session.id.clone()),
        ))
    }

    /// The production entry point for invoking the Attach button is used when the Ops target still matches the original UI owner/generation.
    ///
    /// @author kongweiguang
    pub(crate) fn right_rail_acceptance_request_tmux_attach(
        &mut self,
        host_id: &HostId,
        session_id: &str,
        session_name: &str,
        binding: &UiSessionBinding,
        cx: &mut gpui_kit::Context<Self>,
    ) -> Result<bool, String> {
        self.validate_acceptance_tmux_target(host_id)?;
        validate_attach_acceptance_session_name(session_name)?;
        self.validate_attach_acceptance_binding(host_id, binding)?;
        if self.busy || self.root_confirmation_active() {
            return Err("tmux Attach 被其它 Operations 写入或确认占用".to_owned());
        }
        let Some(session) =
            self.attach_acceptance_tmux_session(host_id, session_id, session_name)?
        else {
            return Ok(false);
        };
        if session.attached || session.clients != 0 {
            return Err("本轮新建 tmux session 已有 client；拒绝把它当作未连接 fixture".to_owned());
        }
        if !self.tmux_attach_ready() {
            return Err("当前 fixture pane 不再是 tmux Attach 的同目标终端".to_owned());
        }

        self.request_tmux_attach(session_id.to_owned(), session_name.to_owned(), cx);
        Ok(self.tmux_pending_attach.as_ref().is_some_and(|pending| {
            pending.session_id == session_id
                && pending.terminal.binding == *binding
                && pending.terminal.target.host_id() == Some(host_id)
        }))
    }

    /// Production refresh is only initiated when tmux reads incomplete data and there are no other write operations. This prevents the cancellation of previous requests during acceptance polling.
    ///
    /// @author kongweiguang
    pub(crate) fn right_rail_acceptance_refresh_tmux_snapshot(
        &mut self,
        host_id: &HostId,
        binding: &UiSessionBinding,
        cx: &mut gpui_kit::Context<Self>,
    ) -> Result<(), String> {
        self.validate_acceptance_tmux_target(host_id)?;
        if !self.active {
            return Err("tmux 验收面板当前未显示".to_owned());
        }
        self.validate_attach_acceptance_binding(host_id, binding)?;
        if !self.busy && self.tmux.phase() != SectionPhase::Loading {
            self.load_tmux(cx);
        }
        Ok(())
    }

    /// Returns the number of attached/clients in this session. When reading data, old values are not reported as completed.
    ///
    /// @author kongweiguang
    pub(crate) fn right_rail_acceptance_tmux_session_clients(
        &self,
        host_id: &HostId,
        session_id: &str,
        session_name: &str,
        binding: &UiSessionBinding,
    ) -> Result<Option<(bool, u32)>, String> {
        self.validate_acceptance_tmux_target(host_id)?;
        validate_attach_acceptance_session_name(session_name)?;
        self.validate_attach_acceptance_binding(host_id, binding)?;
        if !self.active || self.busy || self.tmux_detach_pending.is_some() {
            return Ok(None);
        }
        let Some(session) =
            self.attach_acceptance_tmux_session(host_id, session_id, session_name)?
        else {
            return Ok(None);
        };
        Ok(Some((session.attached, session.clients)))
    }

    /// Only the detach requests related to generating headers are called; any new attach processes must be confirmed by the service, with at least one client being involved in those processes.
    ///
    /// @author kongweiguang
    pub(crate) fn right_rail_acceptance_request_tmux_header_exit(
        &mut self,
        host_id: &HostId,
        session_id: &str,
        session_name: &str,
        binding: &UiSessionBinding,
        cx: &mut gpui_kit::Context<Self>,
    ) -> Result<bool, String> {
        self.validate_acceptance_tmux_target(host_id)?;
        validate_attach_acceptance_session_name(session_name)?;
        self.validate_attach_acceptance_binding(host_id, binding)?;
        let Some(session) =
            self.attach_acceptance_tmux_session(host_id, session_id, session_name)?
        else {
            return Ok(false);
        };
        if !session.attached && session.clients == 0 {
            return Err("生产快照尚未确认本轮 session 有 attached client".to_owned());
        }
        if !self.tmux_panel_session_is_current(session) {
            return Err("当前终端附着的 tmux 会话不是本轮唯一 session".to_owned());
        }
        if !self.tmux_detach_ready() || self.tmux_detach_pending.is_some() {
            return Err("生产 tmux header 分离按钮当前不可用".to_owned());
        }

        self.request_tmux_detach_current(cx);
        Ok(self.tmux_detach_pending.as_ref().is_some_and(|pending| {
            pending.terminal.binding == *binding
                && pending.terminal.target.host_id() == Some(host_id)
        }))
    }

    /// Wait until the separation acknowledgment arrives before proceeding; only when the original fixture binding is still valid will the header action be considered completed.
    ///
    /// @author kongweiguang
    pub(crate) fn right_rail_acceptance_tmux_detach_idle(
        &self,
        host_id: &HostId,
        binding: &UiSessionBinding,
    ) -> Result<bool, String> {
        self.validate_acceptance_tmux_target(host_id)?;
        self.validate_attach_acceptance_binding(host_id, binding)?;
        Ok(self.tmux_detach_pending.is_none())
    }

    /// Each I/O response is associated with a specific SSH host and the entire session between the client and the server.
    ///
    /// @author kongweiguang
    fn validate_attach_acceptance_binding(
        &self,
        host_id: &HostId,
        binding: &UiSessionBinding,
    ) -> Result<(), String> {
        let terminal = self
            .tmux_attach_binding
            .as_ref()
            .ok_or_else(|| "tmux 验收缺少 Root 投影的 fixture pane".to_owned())?;
        let owner_matches_pane = matches!(
            &binding.owner,
            SessionOwner::Ui { pane_id, .. } if pane_id == &terminal.pane_id
        );
        if terminal.binding != *binding
            || terminal.target.host_id() != Some(host_id)
            || !owner_matches_pane
        {
            return Err("tmux 验收的 Root pane owner 或 generation 已变化".to_owned());
        }
        Ok(())
    }

    /// The rows in the snapshot must match the current round’s ID, name, and unique tmux capability target simultaneously.
    ///
    /// @author kongweiguang
    fn attach_acceptance_tmux_session<'a>(
        &'a self,
        host_id: &HostId,
        session_id: &str,
        session_name: &str,
    ) -> Result<Option<&'a TmuxSession>, String> {
        validate_attach_acceptance_session_name(session_name)?;
        let Some(snapshot) = self.attach_acceptance_tmux_snapshot(host_id)? else {
            return Ok(None);
        };
        snapshot
            .sessions
            .iter()
            .find(|session| {
                session.id == session_id
                    && session.name == session_name
                    && session.target_ref == snapshot.capability.target_ref
            })
            .map(Some)
            .ok_or_else(|| "本轮 tmux session 已从 fixture server 消失或身份变化".to_owned())
    }

    /// Only the complete successful snapshot of the current fixed tmux section is consumed. Errors, loading, and cancel operations cannot falsify resource facts.
    ///
    /// @author kongweiguang
    fn attach_acceptance_tmux_snapshot(
        &self,
        host_id: &HostId,
    ) -> Result<Option<&TmuxSnapshot>, String> {
        self.validate_acceptance_tmux_target(host_id)?;
        match self.tmux.phase() {
            SectionPhase::Ready => {
                if let Some(error) = self.tmux.error() {
                    return Err(format!("tmux 验收服务读取失败：{error}"));
                }
                let snapshot = self
                    .tmux
                    .data()
                    .ok_or_else(|| "tmux Ready 状态缺少生产 session 快照".to_owned())?;
                if !snapshot.capability.available {
                    return Err(snapshot
                        .capability
                        .reason
                        .clone()
                        .unwrap_or_else(|| "fixture host 的 tmux server 不可用".to_owned()));
                }
                if !snapshot
                    .sessions
                    .iter()
                    .all(|session| session.target_ref == snapshot.capability.target_ref)
                {
                    return Err("tmux 验收快照混入其它 server target".to_owned());
                }
                Ok(Some(snapshot))
            }
            SectionPhase::Failed => Err(self
                .tmux
                .error()
                .map(|error| format!("tmux 验收服务读取失败：{error}"))
                .unwrap_or_else(|| "tmux 验收服务读取失败".to_owned())),
            SectionPhase::NotLoaded | SectionPhase::Loading | SectionPhase::Cancelled => Ok(None),
        }
    }
}

/// The name of the acceptance session uses a fixed product prefix and a single run identifier. It cannot reference fixture seeds or other sessions.
///
/// @author kongweiguang
fn validate_attach_acceptance_session_name(name: &str) -> Result<(), String> {
    let suffix = name.strip_prefix("rr-ui-").unwrap_or_default();
    if suffix.is_empty()
        || name.len() > 64
        || !suffix
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
    {
        return Err("Attach 验收只允许 rr-ui- 前缀的本轮唯一 session 名".to_owned());
    }
    Ok(())
}
