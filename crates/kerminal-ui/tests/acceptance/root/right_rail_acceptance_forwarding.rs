#![cfg(feature = "right-rail-acceptance")]

//! The right rail contains the SSH tunnel acceptance bridge. Each time it is called, the active fixture pane needs to be re-bound.
//!
//! @author kongweiguang

use gpui_kit::{Context, ElementId, Entity, Window};
use kerminal_application::{preferences::settings::ToolRailToolId, sessions::UiSessionBinding};
use kerminal_domain::{
    identity::HostId,
    operations::{ForwardState, PortForwardConfig},
};

use crate::features::operations::{OperationsView, proxy_panel::ProxyCurrentSession};

use super::RootView;

impl RootView {
    /// Read the status of active and recovered ports on the Ports panel. Still need to verify the sessions and generations associated with the original fixture.
    ///
    /// @author kongweiguang
    pub fn right_rail_acceptance_proxy_action(
        &self,
        expected: &PortForwardConfig,
        forward_id: &str,
        binding: &UiSessionBinding,
        cx: &Context<Self>,
    ) -> Result<(bool, bool), String> {
        self.validate_right_rail_acceptance_forward_fixture(expected)?;
        if self
            .right_rail_acceptance_fixture_binding(&expected.host_id)?
            .as_ref()
            != Some(binding)
        {
            return Err("代理验收终端绑定已变化".to_owned());
        }
        let operations = self
            .right_rail_acceptance_operations_view(ToolRailToolId::Ports)
            .ok_or_else(|| "SSH 隧道 Operations 视图不可用".to_owned())?;
        operations
            .read(cx)
            .right_rail_acceptance_proxy_action(expected, forward_id, binding, cx)
    }

    /// Only check whether the production list has actually entered the “Loading” state. The test does not involve any fake operations or attempts to manipulate the refresh status.
    ///
    /// @author kongweiguang
    pub fn right_rail_acceptance_forward_loading(
        &self,
        host_id: &HostId,
        cx: &Context<Self>,
    ) -> Result<bool, String> {
        if self.right_rail_acceptance_active_tool() != Some(ToolRailToolId::Ports)
            || self
                .right_rail_acceptance_fixture_binding(host_id)?
                .is_none()
        {
            return Err("刷新验收目标已变化".to_owned());
        }
        self.right_rail_acceptance_operations_view(ToolRailToolId::Ports)
            .map(|view| view.read(cx).right_rail_acceptance_forward_loading())
            .ok_or_else(|| "SSH 隧道 Operations 视图不可用".to_owned())
    }

    /// Only those recoverable invalid inputs are set in the production form of the original fixture. The actual Input value is returned for verification by the geometry system.
    ///
    /// @author kongweiguang
    pub fn right_rail_acceptance_invalid_forward_port(
        &mut self,
        host_id: &HostId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Result<ElementId, String> {
        let view = self.right_rail_acceptance_forward_form_view(host_id)?;
        view.update(cx, |view, cx| {
            view.right_rail_acceptance_invalid_forward_port(host_id, window, cx)
        })
    }

    /// Before each verification, clear the old toast messages to ensure that the new feedback actually comes from the current form action.
    ///
    /// @author kongweiguang
    pub fn clear_right_rail_acceptance_forward_form_status(
        &mut self,
        host_id: &HostId,
        cx: &mut Context<Self>,
    ) -> Result<(), String> {
        self.right_rail_acceptance_forward_form_view(host_id)?;
        self.status = None;
        self.status_toast_observed = None;
        self.status_toast_revision = self.status_toast_revision.wrapping_add(1).max(1);
        cx.notify();
        Ok(())
    }

    /// Both feedback and form submissions must be associated with the current fixture. Do not consider the prompts displayed on other backend panels as part of this verification process.
    ///
    /// @author kongweiguang
    pub fn right_rail_acceptance_forward_form_status(
        &self,
        host_id: &HostId,
    ) -> Result<Option<String>, String> {
        self.right_rail_acceptance_forward_form_view(host_id)?;
        Ok(self.status.as_ref().map(ToString::to_string))
    }

    /// Acceptance allows reading and writing of the original view when the popover is opened, but switching to other confirmations or sessions is not allowed.
    ///
    /// @author kongweiguang
    fn right_rail_acceptance_forward_form_view(
        &self,
        host_id: &HostId,
    ) -> Result<Entity<OperationsView>, String> {
        if self.right_rail_acceptance_active_tool() != Some(ToolRailToolId::Ports)
            || self
                .right_rail_acceptance_fixture_binding(host_id)?
                .is_none()
            || self.root_confirmation_owner != Some(super::RootConfirmationOwner::Operations)
        {
            return Err("隧道表单不再属于原 fixture".to_owned());
        }
        let view = self
            .right_rail_acceptance_operations_view(ToolRailToolId::Ports)
            .ok_or_else(|| "SSH 隧道 Operations 视图不可用".to_owned())?;
        if self
            .root_confirmation_operations_view
            .as_ref()
            .is_none_or(|owner| owner.entity_id() != view.entity_id())
        {
            return Err("隧道表单确认所有者已变化".to_owned());
        }
        Ok(view)
    }

    /// The proxy projection is limited to the still-active fixture pane. Even after the original tunnel is removed, the ability to check the same binding remains intact.
    ///
    /// @author kongweiguang
    pub fn right_rail_acceptance_proxy_session(
        &self,
        expected: &PortForwardConfig,
        forward_id: &str,
        cx: &Context<Self>,
    ) -> Result<Option<(ProxyCurrentSession, Option<String>, String)>, String> {
        if !self.right_rail_acceptance_forward_fixture_ready(expected)? {
            return Ok(None);
        }
        let binding = self
            .right_rail_acceptance_fixture_binding(&expected.host_id)?
            .ok_or_else(|| "fixture 终端绑定不可用".to_owned())?;
        let operations = self
            .right_rail_acceptance_operations_view(
                kerminal_application::preferences::settings::ToolRailToolId::Ports,
            )
            .ok_or_else(|| "SSH 隧道 Operations 视图不可用".to_owned())?;
        let mut state = operations
            .read(cx)
            .right_rail_acceptance_proxy_session(expected, forward_id, cx)?;
        if state
            .as_ref()
            .is_some_and(|(current, _, _)| current.binding != binding)
        {
            return Err("代理投影与 fixture 终端 binding 不一致".to_owned());
        }
        if let Some((_, _, diagnostic)) = state.as_mut()
            && let Some(panel) = self.proxy_panel.as_ref()
        {
            let current = panel.read(cx);
            diagnostic.push_str(&format!(
                ", main_panel={:?}, main_session={:?}, main_recovery={:?}",
                panel.entity_id(),
                current.current_session(),
                current.current_recovery_forward_id()
            ));
        }
        Ok(state)
    }

    /// The read-back test only checks the feedback in the lower-right corner of the current fixture, to prevent the reuse of residual messages from previous operations.
    ///
    /// @author kongweiguang
    pub fn right_rail_acceptance_forward_status(
        &self,
        expected: &PortForwardConfig,
    ) -> Result<Option<String>, String> {
        self.validate_right_rail_acceptance_forward_fixture(expected)?;
        Ok(self.status.as_ref().map(ToString::to_string))
    }

    /// Before performing any actions, the isolation fixture clears any old feedback to ensure that the new toast results are indeed caused by this specific menu operation.
    ///
    /// @author kongweiguang
    pub fn clear_right_rail_acceptance_forward_status(
        &mut self,
        expected: &PortForwardConfig,
        cx: &mut Context<Self>,
    ) -> Result<(), String> {
        self.validate_right_rail_acceptance_forward_fixture(expected)?;
        self.status = None;
        cx.notify();
        Ok(())
    }

    /// Check the actual prompt status after the shell probe executes. It is not possible to use the old projection for the next acceptance operation.
    ///
    /// @author kongweiguang
    pub fn refresh_right_rail_acceptance_proxy(
        &mut self,
        expected: &PortForwardConfig,
        cx: &mut Context<Self>,
    ) -> Result<(), String> {
        self.validate_right_rail_acceptance_forward_fixture(expected)?;
        self.refresh_proxy_panel(cx);
        Ok(())
    }

    /// Only the grid visible in the original fixture panel is read, to determine whether the commands processed have contaminated the terminal display during acceptance testing.
    ///
    /// @author kongweiguang
    pub fn right_rail_acceptance_forward_terminal_text(
        &self,
        expected: &PortForwardConfig,
    ) -> Result<Option<String>, String> {
        self.validate_right_rail_acceptance_forward_fixture(expected)?;
        let Some(binding) = self.right_rail_acceptance_fixture_binding(&expected.host_id)? else {
            return Ok(None);
        };
        Ok(self
            .terminal_snapshot_for_binding(&binding)
            .map(|snapshot| {
                snapshot
                    .rows
                    .iter()
                    .map(|row| {
                        row.runs
                            .iter()
                            .map(|run| run.text.as_ref())
                            .collect::<String>()
                    })
                    .collect::<Vec<_>>()
                    .join("\n")
            }))
    }

    /// By using the production form in the current active fixture’s SSH panel, four types of tunnels with precise configurations can be created.
    ///
    /// @author kongweiguang
    pub fn create_right_rail_acceptance_forward(
        &mut self,
        expected: &PortForwardConfig,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Result<bool, String> {
        self.validate_right_rail_acceptance_forward_fixture(expected)?;
        let operations = self
            .right_rail_acceptance_operations_view(
                kerminal_application::preferences::settings::ToolRailToolId::Ports,
            )
            .ok_or_else(|| "SSH 隧道 Operations 视图不可用".to_owned())?;
        operations.update(cx, |view, view_cx| {
            view.right_rail_acceptance_create_forward(expected, window, view_cx)
        })
    }

    /// Read-back the stable ID of the saved configuration from the production forwarding list of the current fixture host.
    ///
    /// @author kongweiguang
    pub fn right_rail_acceptance_forward_id(
        &self,
        expected: &PortForwardConfig,
        cx: &Context<Self>,
    ) -> Result<Option<String>, String> {
        if !self.right_rail_acceptance_forward_fixture_ready(expected)? {
            return Ok(None);
        }
        let operations = self
            .right_rail_acceptance_operations_view(
                kerminal_application::preferences::settings::ToolRailToolId::Ports,
            )
            .ok_or_else(|| "SSH 隧道 Operations 视图不可用".to_owned())?;
        operations
            .read(cx)
            .right_rail_acceptance_forward_id(expected)
    }

    /// Only those fixture definitions that match both the complete configuration requirements and the stable ID will be called to execute the corresponding actions.
    ///
    /// @author kongweiguang
    pub fn start_right_rail_acceptance_forward(
        &mut self,
        expected: &PortForwardConfig,
        forward_id: &str,
        cx: &mut Context<Self>,
    ) -> Result<bool, String> {
        self.validate_right_rail_acceptance_forward_fixture(expected)?;
        let operations = self
            .right_rail_acceptance_operations_view(
                kerminal_application::preferences::settings::ToolRailToolId::Ports,
            )
            .ok_or_else(|| "SSH 隧道 Operations 视图不可用".to_owned())?;
        operations.update(cx, |view, view_cx| {
            view.right_rail_acceptance_start_forward(expected, forward_id, view_cx)
        })
    }

    /// The current status is only read-back from the production list of the fixture host bound to the Active Ports panel.
    ///
    /// @author kongweiguang
    pub fn right_rail_acceptance_forward_state(
        &self,
        expected: &PortForwardConfig,
        forward_id: &str,
        cx: &Context<Self>,
    ) -> Result<Option<ForwardState>, String> {
        if !self.right_rail_acceptance_forward_fixture_ready(expected)? {
            return Ok(None);
        }
        let operations = self
            .right_rail_acceptance_operations_view(
                kerminal_application::preferences::settings::ToolRailToolId::Ports,
            )
            .ok_or_else(|| "SSH 隧道 Operations 视图不可用".to_owned())?;
        operations
            .read(cx)
            .right_rail_acceptance_forward_state(expected, forward_id)
    }

    /// The status can only be changed after it comes from the same fixture configuration and has the same ID.
    ///
    /// @author kongweiguang
    pub fn right_rail_acceptance_forward_state_ready(
        &self,
        expected: &PortForwardConfig,
        forward_id: &str,
        expected_state: ForwardState,
        cx: &Context<Self>,
    ) -> Result<bool, String> {
        Ok(
            self.right_rail_acceptance_forward_state(expected, forward_id, cx)?
                == Some(expected_state),
        )
    }

    /// Upon termination, the original configuration and ID will be reviewed. This process will override any active or failed running instances.
    ///
    /// @author kongweiguang
    pub fn stop_right_rail_acceptance_forward(
        &mut self,
        expected: &PortForwardConfig,
        forward_id: &str,
        cx: &mut Context<Self>,
    ) -> Result<bool, String> {
        self.validate_right_rail_acceptance_forward_fixture(expected)?;
        let operations = self
            .right_rail_acceptance_operations_view(
                kerminal_application::preferences::settings::ToolRailToolId::Ports,
            )
            .ok_or_else(|| "SSH 隧道 Operations 视图不可用".to_owned())?;
        operations.update(cx, |view, view_cx| {
            view.right_rail_acceptance_stop_forward(expected, forward_id, view_cx)
        })
    }

    /// Deletion must be confirmed through the production environment. Testing also requires freezing the original configuration and stabilizing the IDs.
    ///
    /// @author kongweiguang
    pub fn open_right_rail_acceptance_forward_delete(
        &mut self,
        expected: &PortForwardConfig,
        forward_id: &str,
        cx: &mut Context<Self>,
    ) -> Result<bool, String> {
        self.validate_right_rail_acceptance_forward_fixture(expected)?;
        let operations = self
            .right_rail_acceptance_operations_view(
                kerminal_application::preferences::settings::ToolRailToolId::Ports,
            )
            .ok_or_else(|| "SSH 隧道 Operations 视图不可用".to_owned())?;
        operations.update(cx, |view, view_cx| {
            view.right_rail_acceptance_open_forward_delete_confirmation(
                expected, forward_id, view_cx,
            )
        })
    }

    /// Confirm that the popover can still be read-back during the Root mount process, and that it is not blocked by the new operation’s popover gate.
    ///
    /// @author kongweiguang
    pub fn right_rail_acceptance_forward_delete_confirmation_ready(
        &self,
        expected: &PortForwardConfig,
        forward_id: &str,
        cx: &Context<Self>,
    ) -> Result<bool, String> {
        if !self.right_rail_acceptance_forward_fixture_ready(expected)? {
            return Ok(false);
        }
        let operations = self
            .right_rail_acceptance_operations_view(
                kerminal_application::preferences::settings::ToolRailToolId::Ports,
            )
            .ok_or_else(|| "SSH 隧道 Operations 视图不可用".to_owned())?;
        if self.root_confirmation_owner != Some(super::RootConfirmationOwner::Operations)
            || self
                .root_confirmation_operations_view
                .as_ref()
                .is_none_or(|owner| owner.entity_id() != operations.entity_id())
        {
            return Ok(false);
        }
        operations
            .read(cx)
            .right_rail_acceptance_forward_delete_confirmation_ready(expected, forward_id)
    }

    /// Cancel the production shutdown action, and then perform the read-back of the original definition, which still exists and has not been deleted.
    ///
    /// @author kongweiguang
    pub fn cancel_right_rail_acceptance_forward_delete(
        &mut self,
        expected: &PortForwardConfig,
        forward_id: &str,
        cx: &mut Context<Self>,
    ) -> Result<bool, String> {
        if !self.right_rail_acceptance_forward_fixture_ready(expected)? {
            return Ok(false);
        }
        let operations = self
            .right_rail_acceptance_operations_view(
                kerminal_application::preferences::settings::ToolRailToolId::Ports,
            )
            .ok_or_else(|| "SSH 隧道 Operations 视图不可用".to_owned())?;
        operations.update(cx, |view, view_cx| {
            view.right_rail_acceptance_cancel_forward_delete_confirmation(
                expected, forward_id, view_cx,
            )
        })
    }

    /// Only those stop definitions and confirmation actions with the same stable ID can be submitted for deletion from the production environment.
    ///
    /// @author kongweiguang
    pub fn delete_right_rail_acceptance_forward(
        &mut self,
        expected: &PortForwardConfig,
        forward_id: &str,
        cx: &mut Context<Self>,
    ) -> Result<bool, String> {
        if !self.right_rail_acceptance_forward_fixture_ready(expected)? {
            return Ok(false);
        }
        let operations = self
            .right_rail_acceptance_operations_view(
                kerminal_application::preferences::settings::ToolRailToolId::Ports,
            )
            .ok_or_else(|| "SSH 隧道 Operations 视图不可用".to_owned())?;
        operations.update(cx, |view, view_cx| {
            view.right_rail_acceptance_delete_forward(expected, forward_id, view_cx)
        })
    }

    /// Deletion will be confirmed only when the Ready list of the current fixture host contains neither this ID nor a unique name.
    ///
    /// @author kongweiguang
    pub fn right_rail_acceptance_forward_deleted(
        &self,
        expected: &PortForwardConfig,
        forward_id: &str,
        cx: &Context<Self>,
    ) -> Result<bool, String> {
        if !self.right_rail_acceptance_forward_fixture_ready(expected)? {
            return Ok(false);
        }
        let operations = self
            .right_rail_acceptance_operations_view(
                kerminal_application::preferences::settings::ToolRailToolId::Ports,
            )
            .ok_or_else(|| "SSH 隧道 Operations 视图不可用".to_owned())?;
        operations
            .read(cx)
            .right_rail_acceptance_forward_deleted(expected, forward_id)
    }

    /// Each write operation requires re-validation of the Ports panel, as well as confirmation by the Root node regarding the ownership and status of the relevant fixtures.
    ///
    /// @author kongweiguang
    fn validate_right_rail_acceptance_forward_fixture(
        &self,
        expected: &PortForwardConfig,
    ) -> Result<(), String> {
        use kerminal_application::preferences::settings::ToolRailToolId;

        if self.right_rail_acceptance_active_tool() != Some(ToolRailToolId::Ports) {
            return Err("Ports 工具不是当前验收面板".to_owned());
        }
        if self.root_confirmation_owner.is_some() {
            return Err("Root 有其他确认弹层在途".to_owned());
        }
        if self
            .right_rail_acceptance_fixture_binding(&expected.host_id)?
            .is_none()
        {
            return Err("当前 Root pane 尚未绑定验收 SSH host".to_owned());
        }
        Ok(())
    }

    /// State reading only processes tasks related to active ports and proper fixture bindings. No data is sent to other panels.
    ///
    /// @author kongweiguang
    fn right_rail_acceptance_forward_fixture_ready(
        &self,
        expected: &PortForwardConfig,
    ) -> Result<bool, String> {
        use kerminal_application::preferences::settings::ToolRailToolId;

        if self.right_rail_acceptance_active_tool() != Some(ToolRailToolId::Ports) {
            return Ok(false);
        }
        Ok(self
            .right_rail_acceptance_fixture_binding(&expected.host_id)?
            .is_some())
    }
}
