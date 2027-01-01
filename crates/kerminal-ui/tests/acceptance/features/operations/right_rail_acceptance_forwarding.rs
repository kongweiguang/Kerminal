#![cfg(feature = "right-rail-acceptance")]

//! Fixed the four types of SSH tunnel acceptance bridges on the right rail; each action is reviewed according to the complete fixture configuration and stable IDs.
//!
//! @author kongweiguang

use gpui_kit::{Context, ElementId, Window};
use kerminal_application::operations::ManagedPortForwardSnapshot;
use kerminal_application::sessions::UiSessionBinding;
use kerminal_domain::{
    identity::HostId,
    operations::{
        ForwardEndpoint, ForwardKind, ForwardState, PortForwardConfig, ProxyApplyScope,
        ProxyProtocol, RemoteAccessScope,
    },
};

use super::{
    OperationsSection, OperationsView, forms::ForwardBindScope, proxy_panel::ProxyCurrentSession,
};

impl OperationsView {
    /// The same recovery action and busy gate during the read-back period still apply, and the original tunnel is not replaced after being deleted.
    ///
    /// @author kongweiguang
    pub(crate) fn right_rail_acceptance_proxy_action(
        &self,
        expected: &PortForwardConfig,
        forward_id: &str,
        binding: &UiSessionBinding,
        cx: &gpui_kit::App,
    ) -> Result<(bool, bool), String> {
        validate_acceptance_forward(expected)?;
        if self.host_target.as_ref() != Some(&expected.host_id) || !self.active {
            return Err("代理验收目标已变化".to_owned());
        }
        let panel = self
            .proxy_panel
            .as_ref()
            .ok_or_else(|| "代理面板不可用".to_owned())?
            .read(cx);
        let current = panel
            .current_session()
            .ok_or_else(|| "刷新时代理终端投影消失".to_owned())?;
        if current.binding != *binding || panel.current_recovery_forward_id() != Some(forward_id) {
            return Err("刷新时代理恢复目标已变化".to_owned());
        }
        let action = panel.action_state_for_forward(forward_id);
        Ok((action.busy, action.restore_current))
    }

    /// Create a unique, invalid listening port for the purpose of performing formal verification. Ensure that both the fixture form and the host identity remain unchanged during this process.
    ///
    /// @author kongweiguang
    pub(crate) fn right_rail_acceptance_invalid_forward_port(
        &mut self,
        host_id: &HostId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Result<ElementId, String> {
        if self.busy || self.forward_form_host_id().as_ref() != Some(host_id) {
            return Err("SSH 隧道表单目标不匹配或正在提交".to_owned());
        }
        let inputs = self
            .inputs
            .as_ref()
            .filter(|inputs| inputs.forward_form_open)
            .ok_or_else(|| "SSH 隧道表单尚未打开".to_owned())?;
        let port = inputs.forward_bind_port.clone();
        port.update(cx, |state, cx| state.set_value("0", window, cx));
        Ok(("input", port.entity_id()).into())
    }

    /// During the acceptance process, it is necessary to observe both the loading phase of the actual list and the stable sequence numbers of the requests. This helps to prevent blank frames from being mistaken for refresh effects.
    ///
    /// @author kongweiguang
    pub(crate) fn right_rail_acceptance_forward_loading(&self) -> bool {
        self.forwards.phase() == super::state::SectionPhase::Loading
    }

    /// Only the proxy projections of the current fixture are read. It is necessary to keep the
    /// original recovery records even after stopping or deleting the original forwarding
    /// mechanisms. Read-only entities use the app context, allowing the Root verifier to avoid
    /// constructing variable contexts for operations.
    ///
    /// @author kongweiguang
    pub(crate) fn right_rail_acceptance_proxy_session(
        &self,
        expected: &PortForwardConfig,
        forward_id: &str,
        cx: &gpui_kit::App,
    ) -> Result<Option<(ProxyCurrentSession, Option<String>, String)>, String> {
        validate_acceptance_forward(expected)?;
        if expected.kind != ForwardKind::RemoteDynamic {
            return Err("代理验收要求远端 SOCKS 隧道".to_owned());
        }
        if !self.right_rail_acceptance_ready(OperationsSection::PortForwards, &expected.host_id)? {
            return Ok(None);
        }
        let Some(panel) = &self.proxy_panel else {
            return Ok(None);
        };
        let panel_id = panel.entity_id();
        let panel = panel.read(cx);
        let Some(current) = panel.current_session().cloned() else {
            return Ok(None);
        };
        if current.host_id != expected.host_id {
            return Err("代理投影不属于 fixture 主机".to_owned());
        }
        Ok(Some((
            current,
            panel.current_recovery_forward_id().map(str::to_owned),
            format!(
                "panel={panel_id:?}, action={:?}",
                panel.action_state_for_forward(forward_id)
            ),
        )))
    }

    /// Only the unique rr-ui definitions are saved by generating the Add form, and all direction and endpoint fields are strictly compared.
    ///
    /// @author kongweiguang
    pub(crate) fn right_rail_acceptance_create_forward(
        &mut self,
        expected: &PortForwardConfig,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Result<bool, String> {
        let expected = acceptance_forward_config(expected)?;
        let rows = self
            .acceptance_forward_rows(&expected.host_id)?
            .ok_or_else(|| "SSH 隧道快照尚未就绪".to_owned())?;
        if rows
            .iter()
            .any(|row| row.forward.config.name == expected.name)
        {
            return Err("本轮 rr-ui 隧道名称已存在；拒绝覆盖或复用".to_owned());
        }
        if self.busy || self.forward_save_pending.is_some() || self.root_confirmation_active() {
            return Err("Operations 有其他确认或写操作在途".to_owned());
        }

        self.prepare_forward_add(window, cx);
        let form_open = self
            .inputs
            .as_ref()
            .is_some_and(|inputs| inputs.forward_form_open);
        if !form_open || self.forward_form_host_id().as_ref() != Some(&expected.host_id) {
            if form_open {
                self.cancel_forward_form(cx);
            }
            return Err("生产隧道表单未绑定 fixture SSH 主机".to_owned());
        }
        self.switch_forward_kind(expected.kind, window, cx);
        if self.forward_kind != expected.kind {
            self.cancel_forward_form(cx);
            return Err("生产隧道表单未能切换到 fixture 转发类型".to_owned());
        }
        let Some(inputs) = self.inputs.as_ref() else {
            self.cancel_forward_form(cx);
            return Err("生产隧道表单缺少输入状态".to_owned());
        };
        inputs.forward_name.update(cx, |state, cx| {
            state.set_value(expected.name.clone(), window, cx)
        });
        inputs.forward_bind_scope.update(cx, |select, cx| {
            select.set_selected_value(&ForwardBindScope::Loopback, window, cx);
        });
        inputs.forward_bind_host.update(cx, |state, cx| {
            state.set_value(expected.bind.host.clone(), window, cx);
        });
        inputs.forward_bind_port.update(cx, |state, cx| {
            state.set_value(expected.bind.port.get().to_string(), window, cx);
        });
        let (destination_host, destination_port) = expected.destination.as_ref().map_or_else(
            || (String::new(), String::new()),
            |endpoint| (endpoint.host.clone(), endpoint.port.get().to_string()),
        );
        inputs.forward_destination_host.update(cx, |state, cx| {
            state.set_value(destination_host, window, cx);
        });
        inputs.forward_destination_port.update(cx, |state, cx| {
            state.set_value(destination_port, window, cx);
        });

        self.save_forward(false, cx);
        if self.busy {
            Ok(true)
        } else {
            Err(self
                .status
                .clone()
                .unwrap_or_else(|| "生产隧道表单没有提交保存操作".to_owned()))
        }
    }

    /// Read-back the saved stop definitions from the actual production list of the target host, and return its stable ID.
    ///
    /// @author kongweiguang
    pub(crate) fn right_rail_acceptance_forward_id(
        &self,
        expected: &PortForwardConfig,
    ) -> Result<Option<String>, String> {
        validate_acceptance_forward(expected)?;
        if self.busy {
            return Ok(None);
        }
        let Some(rows) = self.acceptance_forward_rows(&expected.host_id)? else {
            return Ok(None);
        };
        let mut matches = rows
            .iter()
            .filter(|row| row.forward.config.name == expected.name);
        let Some(row) = matches.next() else {
            return self.acceptance_operation_error().map_or(Ok(None), Err);
        };
        if matches.next().is_some() {
            return Err("fixture 清单中存在重复的 rr-ui 隧道名称".to_owned());
        }
        if row.forward.config != *expected
            || !row.persistent
            || row.forward.state != ForwardState::Stopped
        {
            return Err("生产隧道回执与本轮 fixture 配置不一致".to_owned());
        }
        Ok(Some(row.forward.id.clone()))
    }

    /// Before starting the process, ensure that the same stop definition is used again. Then, proceed with the official activation process using the stable ID of the product.
    ///
    /// @author kongweiguang
    pub(crate) fn right_rail_acceptance_start_forward(
        &mut self,
        expected: &PortForwardConfig,
        forward_id: &str,
        cx: &mut Context<Self>,
    ) -> Result<bool, String> {
        let row = self.require_acceptance_forward(expected, forward_id)?;
        if row.forward.state != ForwardState::Stopped {
            return Err("本轮 fixture 隧道不处于可启动的停止态".to_owned());
        }
        if self.busy || self.root_confirmation_active() {
            return Err("Operations 有其他确认或写操作在途".to_owned());
        }
        self.start_saved_forward(forward_id.to_owned(), cx);
        self.mutation_started("生产隧道启动")
    }

    /// Read-back the actual status of the same ID, allowing the driver to distinguish between failed startup, active, and stopped states, rather than just looking at the acceptance results.
    ///
    /// @author kongweiguang
    pub(crate) fn right_rail_acceptance_forward_state(
        &self,
        expected: &PortForwardConfig,
        forward_id: &str,
    ) -> Result<Option<ForwardState>, String> {
        validate_acceptance_forward(expected)?;
        if self.busy {
            return Ok(None);
        }
        let Some(rows) = self.acceptance_forward_rows(&expected.host_id)? else {
            return Ok(None);
        };
        let row = rows
            .iter()
            .find(|row| row.forward.id == forward_id)
            .ok_or_else(|| "本轮 fixture 隧道 ID 已从生产清单消失".to_owned())?;
        validate_fixture_forward_row(row, expected, forward_id)?;
        Ok(Some(row.forward.state))
    }

    /// Only the same fixture ID that is in active, failed, or closed state can be stopped; when the result is unknown, the driver should first read-back the status.
    ///
    /// @author kongweiguang
    pub(crate) fn right_rail_acceptance_stop_forward(
        &mut self,
        expected: &PortForwardConfig,
        forward_id: &str,
        cx: &mut Context<Self>,
    ) -> Result<bool, String> {
        let row = self.require_acceptance_forward(expected, forward_id)?;
        if !matches!(
            row.forward.state,
            ForwardState::Active | ForwardState::Failed | ForwardState::Closing
        ) {
            return Err("本轮 fixture 隧道不处于可停止状态".to_owned());
        }
        if self.busy || self.root_confirmation_active() {
            return Err("Operations 有其他确认或写操作在途".to_owned());
        }
        self.stop_forward(forward_id.to_owned(), cx);
        self.mutation_started("生产隧道停止")
    }

    /// Confirm the deletion of the same fixture. This prevents any situations where acceptance processes bypass the necessary production verifications, or where other definitions are used instead.
    ///
    /// @author kongweiguang
    pub(crate) fn right_rail_acceptance_open_forward_delete_confirmation(
        &mut self,
        expected: &PortForwardConfig,
        forward_id: &str,
        cx: &mut Context<Self>,
    ) -> Result<bool, String> {
        self.require_acceptance_forward(expected, forward_id)?;
        if self.busy || self.root_confirmation_active() {
            return Err("Operations 有其他确认或写操作在途".to_owned());
        }
        self.request_delete_forward_definition(forward_id.to_owned(), cx);
        if self.right_rail_acceptance_forward_delete_confirmation_ready(expected, forward_id)? {
            Ok(true)
        } else {
            Err("生产隧道删除确认未打开".to_owned())
        }
    }

    /// Only deletion confirmations that match the complete configuration, stable ID, and target generation are accepted.
    ///
    /// @author kongweiguang
    pub(crate) fn right_rail_acceptance_forward_delete_confirmation_ready(
        &self,
        expected: &PortForwardConfig,
        forward_id: &str,
    ) -> Result<bool, String> {
        self.require_acceptance_forward(expected, forward_id)?;
        let Some((definition, generation)) = self.forward_pending_delete.as_ref() else {
            return Ok(false);
        };
        if definition.id != forward_id
            || definition.config != *expected
            || *generation != self.target_generation
        {
            return Err("隧道删除确认与验收目标不一致".to_owned());
        }
        Ok(true)
    }

    /// Cancel will only revoke the confirmation of the draft, and re-check the original definitions, which still remain in the current target list.
    ///
    /// @author kongweiguang
    pub(crate) fn right_rail_acceptance_cancel_forward_delete_confirmation(
        &mut self,
        expected: &PortForwardConfig,
        forward_id: &str,
        cx: &mut Context<Self>,
    ) -> Result<bool, String> {
        if !self.right_rail_acceptance_forward_delete_confirmation_ready(expected, forward_id)? {
            return Err("没有待取消的验收隧道删除确认".to_owned());
        }
        self.cancel_root_confirmation(cx);
        if self.forward_pending_delete.is_some() || self.busy {
            return Err("隧道删除确认未被取消".to_owned());
        }
        self.require_acceptance_forward(expected, forward_id)?;
        Ok(true)
    }

    /// Only delete after confirming that the stop definition with the same ID is correct. The final confirmation still depends on the production repository and the inventory read-back.
    ///
    /// @author kongweiguang
    pub(crate) fn right_rail_acceptance_delete_forward(
        &mut self,
        expected: &PortForwardConfig,
        forward_id: &str,
        cx: &mut Context<Self>,
    ) -> Result<bool, String> {
        let row = self.require_acceptance_forward(expected, forward_id)?;
        if row.forward.state != ForwardState::Stopped {
            return Err("必须先停止本轮 fixture 隧道才能删除定义".to_owned());
        }
        if self.busy
            || !self
                .right_rail_acceptance_forward_delete_confirmation_ready(expected, forward_id)?
        {
            return Err("本轮 fixture 隧道的删除确认尚未就绪".to_owned());
        }
        self.confirm_root_confirmation(cx);
        self.mutation_started("生产隧道删除")
    }

    /// Deletion is only completed when the target host’s “Ready” list no longer includes this ID and unique name.
    ///
    /// @author kongweiguang
    pub(crate) fn right_rail_acceptance_forward_deleted(
        &self,
        expected: &PortForwardConfig,
        forward_id: &str,
    ) -> Result<bool, String> {
        validate_acceptance_forward(expected)?;
        if self.busy {
            return Ok(false);
        }
        let Some(rows) = self.acceptance_forward_rows(&expected.host_id)? else {
            return Ok(false);
        };
        if rows
            .iter()
            .any(|row| row.forward.id == forward_id || row.forward.config.name == expected.name)
        {
            return self.acceptance_operation_error().map_or(Ok(false), Err);
        }
        Ok(true)
    }

    /// Both reading and writing are limited to the Ports view of the current fixture host. No switching between global lists and other targets is allowed.
    ///
    /// @author kongweiguang
    fn acceptance_forward_rows(
        &self,
        host_id: &HostId,
    ) -> Result<Option<&[ManagedPortForwardSnapshot]>, String> {
        if !self.right_rail_acceptance_ready(OperationsSection::PortForwards, host_id)? {
            return Ok(None);
        }
        Ok(self.forwards.data().map(Vec::as_slice))
    }

    /// The configuration should be precise in terms of binding, host, durability, and ID. It is unacceptable for the acceptance name to be reused with another forwarding object.
    ///
    /// @author kongweiguang
    fn require_acceptance_forward(
        &self,
        expected: &PortForwardConfig,
        forward_id: &str,
    ) -> Result<&ManagedPortForwardSnapshot, String> {
        validate_acceptance_forward(expected)?;
        let rows = self
            .acceptance_forward_rows(&expected.host_id)?
            .ok_or_else(|| "SSH 隧道快照尚未就绪".to_owned())?;
        let row = rows
            .iter()
            .find(|row| row.forward.id == forward_id)
            .ok_or_else(|| "本轮 fixture 隧道 ID 不在当前生产清单中".to_owned())?;
        validate_fixture_forward_row(row, expected, forward_id)?;
        Ok(row)
    }

    /// Production actions should be marked as “busy” simultaneously. Otherwise, any verification failures or issues related to incorrect wiring should be treated as explicit errors.
    ///
    /// @author kongweiguang
    fn mutation_started(&self, action: &str) -> Result<bool, String> {
        if self.busy {
            Ok(true)
        } else {
            Err(self
                .status
                .clone()
                .unwrap_or_else(|| format!("{action}没有提交写操作")))
        }
    }

    /// In cases of successful write operations, error messages are retained as records of the process. This helps prevent the driver from blindly repeating requests, which could lead to further problems.
    ///
    /// @author kongweiguang
    fn acceptance_operation_error(&self) -> Option<String> {
        (!self.busy).then(|| self.status.clone()).flatten()
    }
}

/// Strict restrictions are imposed on the four types of loopback modes, as well as on those scenarios where proxies are not used during acceptance processes.
///
/// @author kongweiguang
fn validate_acceptance_forward(expected: &PortForwardConfig) -> Result<(), String> {
    validate_acceptance_forward_name(&expected.name)?;
    expected
        .validate()
        .map_err(|_| "验收隧道配置未通过领域校验".to_owned())?;
    let loopback_bind = expected.bind.host == "127.0.0.1";
    let destination_is_loopback = expected
        .destination
        .as_ref()
        .is_some_and(|endpoint| endpoint.host == "127.0.0.1");
    let dynamic = matches!(
        expected.kind,
        ForwardKind::Dynamic | ForwardKind::RemoteDynamic
    );
    let remote = matches!(
        expected.kind,
        ForwardKind::Remote | ForwardKind::RemoteDynamic
    );
    if !loopback_bind
        || expected.proxy_apply_scope != ProxyApplyScope::None
        || dynamic != expected.destination.is_none()
        || dynamic != (expected.proxy_protocol == Some(ProxyProtocol::Socks5))
        || (remote && expected.remote_access_scope != Some(RemoteAccessScope::Loopback))
        || (!remote && expected.remote_access_scope.is_some())
        || (!dynamic && !destination_is_loopback)
    {
        return Err("验收隧道必须使用 loopback、fixture SOCKS5/TCP 端点且不应用代理".to_owned());
    }
    Ok(())
}

/// Review the configuration field by field before proceeding with any actions. This helps prevent operations that might lead to tunnels being created for users with the same name or using fake prefixes.
///
/// @author kongweiguang
fn validate_fixture_forward_row(
    row: &ManagedPortForwardSnapshot,
    expected: &PortForwardConfig,
    forward_id: &str,
) -> Result<(), String> {
    if row.forward.id != forward_id || row.forward.config != *expected || !row.persistent {
        return Err("验收隧道身份不匹配；拒绝操作其他转发".to_owned());
    }
    Ok(())
}

/// Only the unique `rr-ui-<suffix>` namespace in this round is allowed. This prevents any attempts to write data to the ordinary tunnel by unauthorized users.
///
/// @author kongweiguang
fn validate_acceptance_forward_name(name: &str) -> Result<(), String> {
    let suffix = name.strip_prefix("rr-ui-").unwrap_or_default();
    if suffix.is_empty()
        || name.len() > 64
        || suffix.starts_with('-')
        || suffix.ends_with('-')
        || !suffix
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
    {
        return Err("验收隧道名称必须使用唯一的 rr-ui-<id> 格式".to_owned());
    }
    Ok(())
}

/// Unique acceptance configurations are created based on the endpoint resolvers used in the actual UI. The product reuses the field specifications for all four modes.
///
/// @author kongweiguang
fn acceptance_forward_config(expected: &PortForwardConfig) -> Result<PortForwardConfig, String> {
    validate_acceptance_forward(expected)?;
    let (destination_host, destination_port) = expected.destination.as_ref().map_or_else(
        || (String::new(), String::new()),
        |endpoint: &ForwardEndpoint| (endpoint.host.clone(), endpoint.port.get().to_string()),
    );
    let rebuilt = super::forms::forward_config(
        Some(expected.host_id.clone()),
        &expected.name,
        expected.kind,
        &expected.bind.host,
        &expected.bind.port.get().to_string(),
        &destination_host,
        &destination_port,
    )
    .map_err(|error| error.message())?;
    if rebuilt != *expected {
        return Err("验收隧道配置与生产表单解析结果不一致".to_owned());
    }
    Ok(rebuilt)
}
