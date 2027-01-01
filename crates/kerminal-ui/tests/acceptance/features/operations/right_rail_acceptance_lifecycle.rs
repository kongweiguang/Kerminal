//! Only the acceptance driver is allowed to create and read-back a unique tmux session for this round, without affecting the pre-set session.
//!
//! @author kongweiguang

use gpui_kit::{Context, Window};
use kerminal_core::model::{identity::HostId, operations::TmuxSession};

use super::{OperationsSection, OperationsView, ToolRailOperationTarget, state::SectionPhase};

impl OperationsView {
    /// After confirming that the name is not already occupied in the fixed SSH snapshot, submit a unique acceptance session through the production dialog and confirmation callback.
    ///
    /// @author kongweiguang
    pub(crate) fn right_rail_acceptance_create_tmux_session(
        &mut self,
        host_id: &HostId,
        session_name: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Result<bool, String> {
        self.validate_acceptance_tmux_target(host_id)?;
        validate_acceptance_session_name(session_name)?;
        let snapshot = self
            .acceptance_tmux_snapshot(host_id)?
            .ok_or_else(|| "tmux 会话快照尚未就绪".to_owned())?;
        if !snapshot.capability.available {
            return Err("fixture SSH 主机没有可用的 tmux server".to_owned());
        }
        if snapshot
            .sessions
            .iter()
            .any(|session| session.name == session_name)
        {
            return Err("唯一验收 tmux session 名称已存在；拒绝覆盖或复用".to_owned());
        }
        if self.root_confirmation_active() || self.busy {
            return Err("Operations 有其他确认或写操作在途".to_owned());
        }

        self.request_tmux_create_dialog(window, cx);
        if !self.tmux_create_form_open {
            return Err("生产 tmux 创建表单未能打开".to_owned());
        }
        let Some(inputs) = self.inputs.as_ref() else {
            self.cancel_root_confirmation(cx);
            return Err("生产 tmux 创建表单缺少输入状态".to_owned());
        };
        inputs.tmux_name.update(cx, |state, cx| {
            state.set_value(session_name.to_owned(), window, cx);
        });
        self.confirm_root_confirmation(cx);
        if self.busy {
            Ok(true)
        } else {
            Err(self
                .status
                .clone()
                .unwrap_or_else(|| "生产 tmux 创建确认没有提交写操作".to_owned()))
        }
    }

    /// Returns the unique session ID in the snapshot that matches the target. It allows the driver to continue waiting until the write request or reading operation is completed.
    ///
    /// @author kongweiguang
    pub(crate) fn right_rail_acceptance_tmux_created_session_id(
        &self,
        host_id: &HostId,
        session_name: &str,
    ) -> Result<Option<String>, String> {
        self.validate_acceptance_tmux_target(host_id)?;
        validate_acceptance_session_name(session_name)?;
        if self.busy {
            return Ok(None);
        }
        let Some(snapshot) = self.acceptance_tmux_snapshot(host_id)? else {
            return Ok(None);
        };
        if let Some(session) = snapshot
            .sessions
            .iter()
            .find(|session| session.name == session_name)
        {
            return Ok(Some(session.id.clone()));
        }
        self.acceptance_tmux_operation_error().map_or(Ok(None), Err)
    }

    /// Only the session ID pointed to by the unique name in this round will be officially approved for renaming. The new name will then be submitted for acceptance.
    ///
    /// @author kongweiguang
    pub(crate) fn right_rail_acceptance_rename_tmux_session(
        &mut self,
        host_id: &HostId,
        session_id: &str,
        current_name: &str,
        next_name: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Result<bool, String> {
        self.validate_acceptance_tmux_target(host_id)?;
        validate_acceptance_session_name(current_name)?;
        validate_acceptance_renamed_session_name(current_name, next_name)?;
        let snapshot = self
            .acceptance_tmux_snapshot(host_id)?
            .ok_or_else(|| "tmux 会话快照尚未就绪".to_owned())?;
        require_fixture_session(snapshot, session_id, current_name)?;
        if self.root_confirmation_active() || self.busy {
            return Err("Operations 有其他确认或写操作在途".to_owned());
        }

        self.request_tmux_rename_dialog(session_id.to_owned(), window, cx);
        if self.tmux_rename_target.as_deref() != Some(session_id) {
            return Err("生产 tmux 改名表单未能绑定本轮 session".to_owned());
        }
        let Some(inputs) = self.inputs.as_ref() else {
            self.cancel_root_confirmation(cx);
            return Err("生产 tmux 改名表单缺少输入状态".to_owned());
        };
        inputs.tmux_rename.update(cx, |state, cx| {
            state.set_value(next_name.to_owned(), window, cx);
        });
        self.confirm_root_confirmation(cx);
        if self.busy {
            Ok(true)
        } else {
            Err(self
                .status
                .clone()
                .unwrap_or_else(|| "生产 tmux 改名确认没有提交写操作".to_owned()))
        }
    }

    /// The renaming is only reported as completed if the specified ID has been renamed in the target Ready snapshot.
    ///
    /// @author kongweiguang
    pub(crate) fn right_rail_acceptance_tmux_rename_ready(
        &self,
        host_id: &HostId,
        session_id: &str,
        expected_name: &str,
    ) -> Result<bool, String> {
        self.validate_acceptance_tmux_target(host_id)?;
        validate_acceptance_renamed_session_name_from_suffix(expected_name)?;
        if self.busy {
            return Ok(false);
        }
        let Some(snapshot) = self.acceptance_tmux_snapshot(host_id)? else {
            return Ok(false);
        };
        if snapshot
            .sessions
            .iter()
            .any(|session| session.id == session_id && session.name == expected_name)
        {
            return Ok(true);
        }
        self.acceptance_tmux_operation_error()
            .map_or(Ok(false), Err)
    }

    /// Only those session IDs still identified by the `rr-ui-` name in this round can be submitted for confirmation of production completion.
    ///
    /// @author kongweiguang
    pub(crate) fn right_rail_acceptance_kill_tmux_session(
        &mut self,
        host_id: &HostId,
        session_id: &str,
        expected_name: &str,
        cx: &mut Context<Self>,
    ) -> Result<bool, String> {
        self.validate_acceptance_tmux_target(host_id)?;
        validate_acceptance_owned_session_name(expected_name)?;
        let snapshot = self
            .acceptance_tmux_snapshot(host_id)?
            .ok_or_else(|| "tmux 会话快照尚未就绪".to_owned())?;
        require_fixture_session(snapshot, session_id, expected_name)?;
        if self.root_confirmation_active() || self.busy {
            return Err("Operations 有其他确认或写操作在途".to_owned());
        }

        self.request_tmux_kill_dialog(session_id.to_owned(), cx);
        if self.tmux_pending_kill.as_deref() != Some(session_id) {
            return Err("生产 tmux 结束确认未能绑定本轮 session".to_owned());
        }
        self.confirm_root_confirmation(cx);
        if self.busy {
            Ok(true)
        } else {
            Err(self
                .status
                .clone()
                .unwrap_or_else(|| "生产 tmux 结束确认没有提交写操作".to_owned()))
        }
    }

    /// The process will only be considered successful after the specified ID disappears in the target Ready snapshot. In case of failure, an error message will be returned to the driver.
    ///
    /// @author kongweiguang
    pub(crate) fn right_rail_acceptance_tmux_kill_ready(
        &self,
        host_id: &HostId,
        session_id: &str,
    ) -> Result<bool, String> {
        self.validate_acceptance_tmux_target(host_id)?;
        if self.busy {
            return Ok(false);
        }
        let Some(snapshot) = self.acceptance_tmux_snapshot(host_id)? else {
            return Ok(false);
        };
        if snapshot
            .sessions
            .iter()
            .any(|session| session.id == session_id)
        {
            return self
                .acceptance_tmux_operation_error()
                .map_or(Ok(false), Err);
        }
        Ok(true)
    }

    /// Reject this machine, the dashboard, other sections, other SSH hosts, and any non-fixed TMUX targets.
    ///
    /// @author kongweiguang
    pub(super) fn validate_acceptance_tmux_target(&self, host_id: &HostId) -> Result<(), String> {
        let target = self.tmux_target();
        if !self.active
            || !self.section_selection.is_fixed()
            || self.section_selection.active() != OperationsSection::Tmux
            || self.host_target.as_ref() != Some(host_id)
            || !matches!(
                self.tool_rail_target.as_ref(),
                Some(ToolRailOperationTarget::Ssh { host_id: target }) if target == host_id
            )
            || !self.tmux_target_available()
            || target.validate().is_err()
            || target.host_id.as_ref() != Some(host_id)
        {
            return Err("验收 tmux 操作目标与当前 fixture SSH host 不一致".to_owned());
        }
        Ok(())
    }

    /// It is necessary to distinguish between snapshots that are not ready and those with failed read-back responses. Old snapshots cannot be considered as successful read-back results of mutations.
    ///
    /// @author kongweiguang
    fn acceptance_tmux_snapshot(
        &self,
        host_id: &HostId,
    ) -> Result<Option<&super::TmuxSnapshot>, String> {
        self.validate_acceptance_tmux_target(host_id)?;
        match self.tmux.phase() {
            SectionPhase::Ready => {
                if let Some(error) = self.tmux.error() {
                    return Err(format!("tmux 会话读取失败：{error}"));
                }
                let snapshot = self
                    .tmux
                    .data()
                    .ok_or_else(|| "tmux 已标记完成但缺少会话快照".to_owned())?;
                if !snapshot
                    .sessions
                    .iter()
                    .all(|session| session.target_ref == snapshot.capability.target_ref)
                {
                    return Err("tmux session 快照包含其他 server target".to_owned());
                }
                Ok(Some(snapshot))
            }
            SectionPhase::Failed => Err(self
                .tmux
                .error()
                .map(|error| format!("tmux 会话读取失败：{error}"))
                .unwrap_or_else(|| "tmux 会话读取失败".to_owned())),
            SectionPhase::NotLoaded | SectionPhase::Loading | SectionPhase::Cancelled => Ok(None),
        }
    }

    /// The form failed to be read, and remains in the production confirmation state. Acceptance procedures will be terminated based on the original feedback provided, and time will be reserved for cleaning up the fixtures.
    ///
    /// @author kongweiguang
    fn acceptance_tmux_operation_error(&self) -> Option<String> {
        (!self.busy && self.tmux_dialog_context.is_some())
            .then(|| self.status.clone())
            .flatten()
    }
}

/// Only tmux sessions within the random fixture namespace of this round are accepted. Inputs from the input interface are not allowed to reference seed sessions.
///
/// @author kongweiguang
fn validate_acceptance_session_name(name: &str) -> Result<(), String> {
    let suffix = name.strip_prefix("rr-ui-").unwrap_or_default();
    if suffix.is_empty()
        || name.len() > 64
        || !suffix
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
    {
        return Err("验收 tmux session 必须使用唯一的 rr-ui-<id> 名称".to_owned());
    }
    Ok(())
}

/// The renaming can only result in the same `-renamed` name for the same fixture ID, thereby avoiding the situation where acceptance capabilities are shared between different sessions.
///
/// @author kongweiguang
fn validate_acceptance_renamed_session_name(current: &str, next: &str) -> Result<(), String> {
    validate_acceptance_session_name(current)?;
    let expected = format!("{current}-renamed");
    if next != expected {
        return Err("验收改名只能为本轮唯一 session 添加 -renamed 后缀".to_owned());
    }
    Ok(())
}

/// During the read-back phase, only the renaming results specified by the fixture are accepted, and any freely entered values are not considered as expected states.
///
/// @author kongweiguang
fn validate_acceptance_renamed_session_name_from_suffix(name: &str) -> Result<(), String> {
    let Some(current) = name.strip_suffix("-renamed") else {
        return Err("验收 tmux 改名结果缺少 -renamed 后缀".to_owned());
    };
    validate_acceptance_session_name(current)
}

/// Cleanup allows the use of the original name or its unique derived name. If cleanup fails, the driver will handle the cleanup of the resources involved in this round.
///
/// @author kongweiguang
fn validate_acceptance_owned_session_name(name: &str) -> Result<(), String> {
    if let Some(current) = name.strip_suffix("-renamed") {
        validate_acceptance_session_name(current)
    } else {
        validate_acceptance_session_name(name)
    }
}

/// Before writing, ensure that the session ID, fixture name, and server scope match the same row in the snapshot.
///
/// @author kongweiguang
fn require_fixture_session<'a>(
    snapshot: &'a super::TmuxSnapshot,
    session_id: &str,
    expected_name: &str,
) -> Result<&'a TmuxSession, String> {
    snapshot
        .sessions
        .iter()
        .find(|session| {
            session.id == session_id
                && session.name == expected_name
                && session.target_ref == snapshot.capability.target_ref
        })
        .ok_or_else(|| "验收操作拒绝触碰非本轮或已变化的 tmux session".to_owned())
}
