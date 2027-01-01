//! The MCP listening draft is submitted during startup, and no access tokens are stored in the page state.
//!
//! @author kongweiguang

use std::net::Ipv4Addr;

use gpui_kit::{
    AppContext as _, Context, Entity, Subscription, Window,
    component::input::{InputEvent, InputState},
};
use kerminal_application::{
    mcp_runtime::McpRuntimeState,
    preferences::settings::{McpBindMode, McpSettings},
};

use super::{PreferencesEvent, PreferencesPanel};
use crate::McpStdioLaunchInfo;

/// On the top of the MCP settings page, there is a option to switch between different access methods. By default, local STDIO is used (no need to open the desktop interface). HTTP services are reserved for the visible tabs and within the local network.
///
/// @author kongweiguang
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(in crate::features::preferences) enum McpAccessMode {
    #[default]
    Stdio,
    Http,
}

/// The local stdio configuration templates only apply to the core AI clients, thereby avoiding the need for redundant settings on pages that are not necessary.
///
/// @author kongweiguang
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(in crate::features::preferences) enum McpStdioClient {
    #[default]
    Claude,
    Codex,
    Pi,
}

/// The connection configuration displays the target. By default, it uses the local network. This
/// allows the running local network listener to directly display the network card configuration.
/// When this machine listens on the network, the render is forced to return to the loopback target.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(in crate::features::preferences) enum McpConfigTarget {
    Local,
    #[default]
    Lan,
}

/// The MCP draft is only submitted during startup. It does not interfere with any existing listeners during the editing process.
pub(in crate::features::preferences) struct McpSettingsState {
    pub(in crate::features::preferences) access_mode: McpAccessMode,
    pub(in crate::features::preferences) stdio_launch: Option<McpStdioLaunchInfo>,
    pub(in crate::features::preferences) stdio_client: McpStdioClient,
    pub(in crate::features::preferences) stdio_copied: bool,
    pub(in crate::features::preferences) stdio_copy_error: Option<String>,
    pub(in crate::features::preferences) stdio_path_copied: bool,
    pub(in crate::features::preferences) port: Entity<InputState>,
    _port_subscription: Subscription,
    pub(in crate::features::preferences) bind_mode: McpBindMode,
    baseline: McpSettings,
    pub(in crate::features::preferences) edited: bool,
    pub(in crate::features::preferences) conflict: bool,
    pub(in crate::features::preferences) outcome_unknown: bool,
    pub(in crate::features::preferences) busy: bool,
    pub(in crate::features::preferences) addresses: Vec<Ipv4Addr>,
    pub(in crate::features::preferences) selected_address: Option<Ipv4Addr>,
    pub(in crate::features::preferences) config_target: McpConfigTarget,
    pub(in crate::features::preferences) addresses_loading: bool,
    pub(in crate::features::preferences) addresses_generation: u64,
    pub(in crate::features::preferences) message: Option<String>,
    pub(in crate::features::preferences) is_error: bool,
    /// The runtime feature allows manual activation and deactivation of the automatic startup
    /// preference for individual persistence. It is only updated by authoritative read-back
    /// operations. This prevents failures when setting up a draft version due to uninstalled dirty
    /// edits, as it avoids reading expired values from the closed entry.
    pub(in crate::features::preferences) confirmed_auto_start: bool,
    generation: u64,
    pending: Option<McpSettings>,
}

impl McpSettingsState {
    /// Create stable input entities, maintaining the intermediate states and native focus during digital inputs.
    pub(super) fn new(window: &mut Window, cx: &mut Context<PreferencesPanel>) -> Self {
        let port = cx.new(|cx| InputState::new(window, cx).placeholder("37657"));
        let subscription = cx.subscribe(&port, |panel, _, event: &InputEvent, cx| {
            if matches!(event, InputEvent::Change) {
                panel.mcp_settings.refresh_edit_state(cx);
                cx.notify();
            }
        });
        Self {
            access_mode: McpAccessMode::Stdio,
            stdio_launch: None,
            stdio_client: McpStdioClient::Claude,
            stdio_copied: false,
            stdio_copy_error: None,
            stdio_path_copied: false,
            port,
            _port_subscription: subscription,
            bind_mode: McpBindMode::Loopback,
            baseline: McpSettings::default(),
            edited: false,
            conflict: false,
            outcome_unknown: false,
            busy: false,
            addresses: Vec::new(),
            selected_address: None,
            config_target: McpConfigTarget::Lan,
            addresses_loading: false,
            addresses_generation: 0,
            message: None,
            is_error: false,
            confirmed_auto_start: false,
            generation: 0,
            pending: None,
        }
    }

    /// The intermediate state remains within the form; both submission and rendering share the same validation process, ensuring that buttons are not available when submission fails.
    pub(in crate::features::preferences) fn valid_port(&self, cx: &gpui_kit::App) -> Option<u16> {
        let value = self.port.read(cx).value();
        let value = value.trim();
        if value.is_empty() || !value.bytes().all(|byte| byte.is_ascii_digit()) {
            return None;
        }
        value.parse::<u16>().ok().filter(|port| *port != 0)
    }

    /// Compare the draft version with the actual values. After returning to the original range or port, the startup process can be resumed without causing any invalidations in the application.
    fn refresh_edit_state(&mut self, cx: &gpui_kit::App) {
        self.edited = self.bind_mode != self.baseline.bind_mode
            || self.valid_port(cx) != Some(self.baseline.port);
        if !self.outcome_unknown {
            self.message = None;
            self.is_error = false;
        }
    }

    /// After the operation returns an unknown result, only a successful read-back can release the
    /// gate. If it is confirmed that no data has been saved, the input will be retained for an
    /// explicit retry. Read-back related to the same revision must also be processed; otherwise,
    /// submissions that have not persisted to disk will remain in the "verification results" state
    /// indefinitely.
    ///
    /// Only the monitoring fields are compared. Manual activation or deactivation will also update
    /// the `auto_start` parameter. If this value is considered part of the “whether the operation
    /// was successful”, then any changes to these fields may be falsely reported as being in a
    /// draft state, without actually being saved.
    pub(super) fn reconcile_readback(
        &mut self,
        settings: &McpSettings,
        window: &mut Window,
        cx: &mut Context<PreferencesPanel>,
    ) {
        // Each read-back updates the preference view, even if the current dirty draft is not
        // installed. In this way, the exit point after failure always appears or disappears based
        // on the disk confirmation value.
        self.confirmed_auto_start = settings.auto_start;
        if !self.outcome_unknown || self.busy {
            return;
        }
        self.outcome_unknown = false;
        let Some(pending) = self.pending.take() else {
            // For manual start/stop operations, simply read back the preferences stored in memory. Keep the draft messages active during processing, and avoid replaying any start/stop events.
            self.message = None;
            self.is_error = false;
            return;
        };
        if same_listener(&pending, settings) {
            self.edited = false;
            self.message = None;
            self.is_error = false;
            self.sync(settings, window, cx);
        } else {
            self.conflict = !same_listener(settings, &self.baseline);
            self.refresh_edit_state(cx);
            if !self.conflict {
                self.message = Some(
                    crate::locale::text(
                        "更改尚未保存，点击启动重试。",
                        "Changes were not saved. Choose Start to retry.",
                    )
                    .to_string(),
                );
            }
        }
    }

    /// External repetitions cannot overwrite the ports that the user is currently editing. Different baselines must be explicitly restored before applying any changes.
    ///
    /// In conflicts, only the listening fields are considered. Changes to the auto_start setting
    /// during manual activation or deactivation should not mistakenly be interpreted as external
    /// conflicts. However, the latest preferences still need to be saved as a baseline, so that
    /// they can be used for future manual activations.
    pub(in crate::features::preferences) fn sync(
        &mut self,
        settings: &McpSettings,
        window: &mut Window,
        cx: &mut Context<PreferencesPanel>,
    ) {
        // The installation or reset should use the same authoritative snapshot; the preferred view must not be behind the actual persistent value.
        self.confirmed_auto_start = settings.auto_start;
        if self.outcome_unknown {
            if !self
                .pending
                .as_ref()
                .is_some_and(|pending| same_listener(pending, settings))
            {
                self.conflict = true;
                return;
            }
            self.outcome_unknown = false;
            self.pending = None;
            self.edited = false;
            self.message = None;
            self.is_error = false;
        }
        if self.edited {
            self.conflict = !same_listener(settings, &self.baseline);
            if !self.conflict {
                // When the monitoring fields are consistent, only persistent fields such as auto_start will be synchronized, without overwriting any values entered by the user.
                self.baseline = settings.clone();
            }
            return;
        }
        self.baseline = settings.clone();
        self.bind_mode = settings.bind_mode;
        self.conflict = false;
        super::set_input(&self.port, settings.port.to_string(), window, cx);
    }
}

impl PreferencesPanel {
    /// Inject the local STDIO MCP startup path derived from the combined root configuration. Do not modify the states of any other preference panels.
    ///
    /// @author kongweiguang
    pub(crate) fn with_mcp_stdio_launch(mut self, launch: Option<McpStdioLaunchInfo>) -> Self {
        self.mcp_settings.stdio_launch = launch;
        self
    }

    /// Switched between the "Local STDIO" and "HTTP Service" views. This only changes the display mode, without actually starting or stopping any listeners, or modifying configuration files.
    ///
    /// @author kongweiguang
    pub(in crate::features::preferences) fn select_mcp_access_mode(
        &mut self,
        mode: McpAccessMode,
        cx: &mut Context<Self>,
    ) {
        if self.mcp_settings.access_mode == mode {
            return;
        }
        self.mcp_settings.access_mode = mode;
        self.mcp_settings.stdio_copied = false;
        self.mcp_settings.stdio_copy_error = None;
        self.mcp_settings.stdio_path_copied = false;
        self.connectivity.mcp_copied = false;
        self.connectivity.mcp_copy_error = None;
        if mode == McpAccessMode::Http && self.connectivity.mcp_connection_expanded {
            self.refresh_mcp_addresses(cx);
        } else {
            cx.notify();
        }
    }

    /// Switched to the local stdio client configuration template. Only the preview text has been updated, and the previous copy settings have been reset.
    ///
    /// @author kongweiguang
    pub(in crate::features::preferences) fn select_mcp_stdio_client(
        &mut self,
        client: McpStdioClient,
        cx: &mut Context<Self>,
    ) {
        if self.mcp_settings.stdio_client == client {
            return;
        }
        self.mcp_settings.stdio_client = client;
        self.mcp_settings.stdio_copied = false;
        self.mcp_settings.stdio_copy_error = None;
        cx.notify();
    }

    /// Copy the stdio configuration text of the currently selected client, ensuring consistency with the system clipboard contents.
    ///
    /// @author kongweiguang
    pub(in crate::features::preferences) fn copy_mcp_stdio_config(
        &mut self,
        cx: &mut Context<Self>,
    ) {
        let Some(launch) = self.mcp_settings.stdio_launch.as_ref() else {
            return;
        };
        let payload = render_stdio_client_config(launch, self.mcp_settings.stdio_client);
        cx.write_to_clipboard(gpui_kit::ClipboardItem::new_string(payload.clone()));
        let matches = cx
            .read_from_clipboard()
            .and_then(|clipboard| clipboard.text())
            .as_deref()
            == Some(payload.as_str());
        self.mcp_settings.stdio_copied = matches;
        self.mcp_settings.stdio_path_copied = false;
        self.mcp_settings.stdio_copy_error = (!matches).then(|| {
            crate::locale::text("复制失败，请重试。", "Copy failed. Try again.").to_string()
        });
        cx.notify();
    }

    /// Copy the path to the `kerminal-mcp` executable file locally, also based on the read-back from the clipboard.
    ///
    /// @author kongweiguang
    pub(in crate::features::preferences) fn copy_mcp_stdio_command(
        &mut self,
        cx: &mut Context<Self>,
    ) {
        let Some(command) = self
            .mcp_settings
            .stdio_launch
            .as_ref()
            .map(|launch| launch.command.clone())
        else {
            return;
        };
        cx.write_to_clipboard(gpui_kit::ClipboardItem::new_string(command.clone()));
        let matches = cx
            .read_from_clipboard()
            .and_then(|clipboard| clipboard.text())
            .as_deref()
            == Some(command.as_str());
        self.mcp_settings.stdio_path_copied = matches;
        self.mcp_settings.stdio_copied = false;
        self.mcp_settings.stdio_copy_error = (!matches).then(|| {
            crate::locale::text("复制失败，请重试。", "Copy failed. Try again.").to_string()
        });
        cx.notify();
    }

    /// When manually starting or stopping writing, it’s necessary to read back the previous preferences to avoid repeated attempts without verification. Synchronous retries are not applicable for cases where there are no prior preferences to follow.
    pub(super) fn finish_mcp_toggle(
        &mut self,
        generation: u64,
        result: kerminal_application::AppResult<
            kerminal_application::mcp_runtime::McpRuntimeSnapshot,
        >,
        writes_preference: bool,
        cx: &mut Context<Self>,
    ) {
        let unknown = result.as_ref().is_err_and(|error| {
            error.public_code() == kerminal_application::PublicErrorCode::OutcomeUnknown
        });
        if !self
            .connectivity
            .finish_mcp_operation(generation, result, cx)
            || !writes_preference
        {
            return;
        }
        if unknown {
            self.mcp_settings.outcome_unknown = true;
        }
        self.spawn_settings_revision_check(cx);
    }

    /// Even after the startup fails, the automatic startup function should still be retained. Use
    /// the same manual stop method to cancel the preference. In the failed state, there may be no
    /// endpoint or no owner to clean up, so it is not possible to use the conventional method to
    /// stop the gate. When monitoring draft writes that are in transit or the results are unknown,
    /// wait for verification before proceeding, to avoid overlapping of two sets of settings.
    pub(in crate::features::preferences) fn disable_mcp_auto_start(
        &mut self,
        cx: &mut Context<Self>,
    ) {
        if self.mcp_settings.busy || self.mcp_settings.outcome_unknown {
            return;
        }
        self.connectivity.stop_mcp(cx);
    }

    /// The explicit start/stop mechanism allows saving preferences for subsequent runs. When monitoring the draft state, it’s necessary to verify the parameters carefully to avoid binding to outdated ports.
    pub(in crate::features::preferences) fn toggle_mcp_settings(&mut self, cx: &mut Context<Self>) {
        if self.mcp_settings.busy
            || self.mcp_settings.outcome_unknown
            || self.connectivity.mcp_operation.is_some()
        {
            return;
        }
        match self.connectivity.current_mcp_snapshot().state {
            McpRuntimeState::Stopped | McpRuntimeState::Failed if self.mcp_settings.edited => {
                self.start_mcp_with_settings(cx);
            }
            _ => self.connectivity.toggle_mcp(cx),
        }
    }

    /// The draft monitoring mode does not trigger any file saves or service restarts, thereby avoiding potential network issues caused by accidental mouse clicks.
    pub(in crate::features::preferences) fn select_mcp_bind_mode(
        &mut self,
        mode: McpBindMode,
        cx: &mut Context<Self>,
    ) {
        if self.mcp_settings.busy
            || self.connectivity.mcp_operation.is_some()
            || self.mcp_settings.outcome_unknown
            || self.settings_controls_locked()
        {
            return;
        }
        self.mcp_settings.bind_mode = mode;
        self.mcp_settings.refresh_edit_state(cx);
        cx.notify();
    }

    /// The connection configuration only affects the preview and replication of content. Tokens are not read during selection, and no network operations are triggered.
    pub(in crate::features::preferences) fn select_mcp_config_target(
        &mut self,
        target: McpConfigTarget,
        address: Option<Ipv4Addr>,
        cx: &mut Context<Self>,
    ) {
        self.mcp_settings.config_target = target;
        if let Some(address) = address {
            self.mcp_settings.selected_address = Some(address);
        }
        self.connectivity.mcp_copied = false;
        self.connectivity.mcp_copy_error = None;
        cx.notify();
    }

    /// For unified replication, select either the local machine or the local network as the target. This helps prevent confusion between the two buttons.
    pub(in crate::features::preferences) fn copy_mcp_config(&mut self, cx: &mut Context<Self>) {
        let snapshot = self.connectivity.current_mcp_snapshot();
        let lan = snapshot.state == McpRuntimeState::Running
            && snapshot.bind_mode == McpBindMode::Lan
            && self.mcp_settings.config_target == McpConfigTarget::Lan
            && self.mcp_settings.selected_address.is_some();
        if lan {
            self.copy_mcp_lan_config(cx);
        } else {
            self.connectivity.copy_mcp_json(cx);
        }
    }

    /// Abandon the local MCP draft and reapply the confirmed setup baseline. Please ensure that the running listeners are not affected by this change.
    pub(in crate::features::preferences) fn reset_mcp_settings(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.mcp_settings.outcome_unknown {
            return;
        }
        let Some(settings) = self
            .settings
            .as_ref()
            .map(|draft| draft.value().mcp.clone())
        else {
            return;
        };
        self.mcp_settings.edited = false;
        self.mcp_settings.message = None;
        self.mcp_settings.sync(&settings, window, cx);
        cx.notify();
    }

    /// Save the current settings using CAS before starting the process. If the save fails or there are unknown results, do not proceed with the startup to avoid duplicate monitoring efforts.
    fn start_mcp_with_settings(&mut self, cx: &mut Context<Self>) {
        if self.mcp_settings.busy
            || self.connectivity.mcp_operation.is_some()
            || self.mcp_settings.conflict
            || self.mcp_settings.outcome_unknown
            || !matches!(
                self.connectivity.current_mcp_snapshot().state,
                McpRuntimeState::Stopped | McpRuntimeState::Failed
            )
        {
            return;
        }
        let Some(draft) = self.settings.as_ref() else {
            return;
        };
        if draft.is_dirty()
            || !matches!(
                draft.status(),
                super::super::DraftStatus::Ready | super::super::DraftStatus::Failed
            )
        {
            self.mcp_settings.is_error = true;
            self.mcp_settings.message = Some(
                crate::locale::text(
                    "请先完成或重新读取其他设置。",
                    "Finish or reload the other settings first.",
                )
                .to_string(),
            );
            cx.notify();
            return;
        }
        let port = self.mcp_settings.valid_port(cx);
        let Some(port) = port else {
            self.mcp_settings.is_error = true;
            self.mcp_settings.message = Some(
                crate::locale::text(
                    "请输入 1 至 65535 的端口。",
                    "Enter a port from 1 to 65535.",
                )
                .to_string(),
            );
            cx.notify();
            return;
        };
        let Some(runtime) = self.connectivity.runtime.clone() else {
            return;
        };
        let expected_revision = draft.revision().clone();
        let requested = McpSettings {
            bind_mode: self.mcp_settings.bind_mode,
            port,
            token_ref: draft.value().mcp.token_ref.clone(),
            // This entry only stores the listening parameters. The `auto_start` parameter is
            // persisted through manual control at the entry level. We continue to use the values
            // that have been confirmed so as to avoid overwriting the preferences that were just
            // written during runtime.
            auto_start: draft.value().mcp.auto_start,
        };
        let mut pending = requested.clone();
        if pending.bind_mode == McpBindMode::Lan && pending.token_ref.is_none() {
            pending.token_ref =
                Some(kerminal_application::mcp_runtime::MCP_TOKEN_REFERENCE.to_owned());
        }
        let executor = self.connectivity.executor.clone();
        self.mcp_settings.generation = self.mcp_settings.generation.wrapping_add(1).max(1);
        let generation = self.mcp_settings.generation;
        self.mcp_settings.busy = true;
        self.mcp_settings.message = None;
        cx.notify();
        cx.spawn(async move |this, cx| {
            let revision = expected_revision.clone();
            let result = executor
                .run(move |cancellation| async move {
                    runtime
                        .apply_settings(requested, expected_revision, cancellation)
                        .await
                })
                .await;
            let _ = this.update_in(cx, |panel, window, cx| {
                if panel.mcp_settings.generation != generation {
                    return;
                }
                panel.mcp_settings.busy = false;
                match result {
                    Ok(mut saved) => {
                        Self::resolve_legacy_terminal_theme(&mut saved.settings, window, cx);
                        panel.mcp_settings.edited = false;
                        panel.mcp_settings.is_error = false;
                        // The watcher may receive the write operation immediately. However, the same save operation cannot invalidate any already submitted startup intentions.
                        let can_install = panel.settings.as_ref().is_some_and(|draft| {
                            !draft.is_dirty()
                                && (draft.revision() == &revision
                                    || (draft.revision() == &saved.revision
                                        && draft.value() == &saved.settings))
                        });
                        if can_install {
                            let settings = saved.settings.clone();
                            panel.install_settings(saved, window, cx);
                            cx.emit(PreferencesEvent::SettingsSaved(settings));
                            panel.connectivity.start_mcp(cx);
                        } else {
                            panel.mcp_settings.conflict = true;
                        }
                    }
                    Err(error) => {
                        panel.mcp_settings.is_error = true;
                        if error.public_code()
                            == kerminal_application::PublicErrorCode::OutcomeUnknown
                        {
                            panel.mcp_settings.outcome_unknown = true;
                            panel.mcp_settings.pending = Some(pending);
                        }
                        if matches!(
                            error.public_code(),
                            kerminal_application::PublicErrorCode::Conflict
                                | kerminal_application::PublicErrorCode::OutcomeUnknown
                        ) {
                            panel.spawn_settings_revision_check(cx);
                        }
                        panel.mcp_settings.message = Some(super::localized_error(&error));
                        panel.connectivity.refresh_mcp(cx);
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// The unknown submission result only triggers a read-only verification process, without re-performing the previous monitoring or file writing operations.
    pub(in crate::features::preferences) fn check_mcp_settings(&mut self, cx: &mut Context<Self>) {
        self.spawn_settings_revision_check(cx);
    }

    /// The address is obtained from the currently running listener, thereby avoiding the need to specify 0.0.0.0 or invalid network interfaces in the client configuration.
    pub(in crate::features::preferences) fn refresh_mcp_addresses(
        &mut self,
        cx: &mut Context<Self>,
    ) {
        let snapshot = self.connectivity.current_mcp_snapshot();
        if snapshot.state != McpRuntimeState::Running || snapshot.bind_mode != McpBindMode::Lan {
            self.mcp_settings.addresses_generation = self
                .mcp_settings
                .addresses_generation
                .wrapping_add(1)
                .max(1);
            self.mcp_settings.addresses_loading = false;
            self.mcp_settings.addresses.clear();
            self.mcp_settings.selected_address = None;
            self.connectivity.mcp_copied = false;
            self.connectivity.mcp_copy_error = None;
            cx.notify();
            return;
        }
        let Some(runtime) = self.connectivity.runtime.clone() else {
            return;
        };
        let executor = self.connectivity.executor.clone();
        self.mcp_settings.addresses_generation = self
            .mcp_settings
            .addresses_generation
            .wrapping_add(1)
            .max(1);
        let generation = self.mcp_settings.addresses_generation;
        self.mcp_settings.addresses_loading = true;
        cx.notify();
        cx.spawn(async move |this, cx| {
            let result = executor
                .run(move |_| async move { runtime.lan_addresses().await })
                .await;
            let _ = this.update(cx, |panel, cx| {
                if panel.mcp_settings.addresses_generation != generation {
                    return;
                }
                panel.mcp_settings.addresses_loading = false;
                panel.connectivity.mcp_copied = false;
                panel.connectivity.mcp_copy_error = None;
                match result {
                    Ok(addresses) => {
                        if panel.mcp_settings.is_error && !panel.mcp_settings.outcome_unknown {
                            panel.mcp_settings.is_error = false;
                            panel.mcp_settings.message = None;
                        }
                        let selection = panel
                            .mcp_settings
                            .selected_address
                            .filter(|ip| addresses.contains(ip))
                            .or_else(|| addresses.iter().copied().find(Ipv4Addr::is_private))
                            .or_else(|| addresses.first().copied());
                        panel.mcp_settings.addresses = addresses;
                        panel.mcp_settings.selected_address = selection;
                    }
                    Err(error) => {
                        panel.mcp_settings.addresses.clear();
                        panel.mcp_settings.selected_address = None;
                        panel.mcp_settings.is_error = true;
                        panel.mcp_settings.message = Some(super::localized_error(&error));
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// The token is only accessed after the user clicks to copy it. The success status is determined based on the system clipboard read-back.
    pub(in crate::features::preferences) fn copy_mcp_lan_config(&mut self, cx: &mut Context<Self>) {
        let Some(address) = self.mcp_settings.selected_address else {
            return;
        };
        let Some(runtime) = self.connectivity.runtime.clone() else {
            return;
        };
        let executor = self.connectivity.executor.clone();
        cx.spawn(async move |this, cx| {
            let result = executor
                .run(move |_| async move { runtime.lan_client_config(address).await })
                .await;
            let _ = this.update(cx, |panel, cx| {
                // During the token retrieval process, the target or the running state may have changed. The clipboard still carries the original request, but any feedback provided is only applicable to the current target.
                let running_lan = panel.connectivity.runtime.as_ref().is_some_and(|runtime| {
                    let snapshot = runtime.snapshot();
                    snapshot.state == McpRuntimeState::Running
                        && snapshot.bind_mode == McpBindMode::Lan
                });
                let still_current = panel.mcp_settings.config_target == McpConfigTarget::Lan
                    && panel.mcp_settings.selected_address == Some(address)
                    && running_lan;
                match result {
                    Ok(config) => {
                        cx.write_to_clipboard(gpui_kit::ClipboardItem::new_string(
                            config.as_str().to_owned(),
                        ));
                        let matches = cx
                            .read_from_clipboard()
                            .and_then(|clipboard| clipboard.text())
                            .as_deref()
                            == Some(config.as_str());
                        if still_current {
                            panel.connectivity.mcp_copied = matches;
                            panel.connectivity.mcp_copy_error = (!matches).then(|| {
                                crate::locale::text("复制失败，请重试。", "Copy failed. Try again.")
                                    .to_string()
                            });
                        }
                    }
                    Err(error) => {
                        if still_current {
                            panel.connectivity.mcp_copied = false;
                            panel.connectivity.mcp_copy_error =
                                Some(super::localized_error(&error));
                        }
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }
}

/// The STDIO MCP configuration is generated according to client specifications, and can be directly pasted into the system. Both the path and environment variables are escaped using standard serialization techniques.
///
/// Claude and Pi use `mcpServers` JSON for data exchange; Codex, on the other hand, uses
/// `[mcp_servers.kerminal]` TOML tables based on `~/.codex/config.toml`. This ensures that all
/// backslashes, spaces, and non-ASCII characters in Windows path notations are properly handled.
///
/// @author kongweiguang
pub(in crate::features::preferences) fn render_stdio_client_config(
    launch: &McpStdioLaunchInfo,
    client: McpStdioClient,
) -> String {
    match client {
        McpStdioClient::Claude | McpStdioClient::Pi => {
            let mut server = serde_json::Map::new();
            server.insert(
                "command".to_owned(),
                serde_json::Value::String(launch.command.clone()),
            );
            if let Some(root) = launch.config_root_override.as_ref() {
                server.insert(
                    "env".to_owned(),
                    serde_json::json!({ "KERMINAL_CONFIG_ROOT": root }),
                );
            }
            let document = serde_json::json!({
                "mcpServers": {
                    "kerminal": server,
                },
            });
            serde_json::to_string_pretty(&document).unwrap_or_else(|_| document.to_string())
        }
        McpStdioClient::Codex => {
            let escaped_command = toml_basic_string(&launch.command);
            let mut output = format!("[mcp_servers.kerminal]\ncommand = {escaped_command}");
            if let Some(root) = launch.config_root_override.as_ref() {
                let escaped_root = toml_basic_string(root);
                output.push_str(&format!(
                    "\n\n[mcp_servers.kerminal.env]\nKERMINAL_CONFIG_ROOT = {escaped_root}"
                ));
            }
            output
        }
    }
}

/// Escape any UTF-8 string according to the basic TOML string rules. Avoid writing custom logic for handling potential character replacements manually.
///
/// @author kongweiguang
fn toml_basic_string(value: &str) -> String {
    serde_json::to_string(value).unwrap_or_else(|_| format!("\"{}\"", value.replace('"', "\\\"")))
}

/// Determine whether the two configurations point to the same listening target.
///
/// Manual start/stop will overwrite the auto_start setting. If multiple comparisons are performed,
/// it may lead the watcher to misinterpret changes in preferences as external conflicts related to
/// ports/ranges, or mistakenly consider already saved listening drafts as not saved at all.
fn same_listener(left: &McpSettings, right: &McpSettings) -> bool {
    left.bind_mode == right.bind_mode
        && left.port == right.port
        && left.token_ref == right.token_ref
}
