//! The native acceptance window reuses the production connection form, providing only the necessary panels and read-only capabilities required for isolation and acceptance processes.
//!
//! @author kongweiguang

use std::sync::Arc;

use gpui_kit::{Context, Entity, Focusable as _, Render, Window, div, prelude::*};
use kerminal_application::{
    ProfileService,
    connections::{
        RdpLaunchService, SerialPortService,
        management::{HostAuthenticationMode, HostManagementService},
        probe::ConnectionProbeService,
    },
    executor::ApplicationTaskExecutor,
};
use kerminal_domain::{
    connections::RemoteProtocol,
    preferences::{ConfigurationMode, ConfigurationRecoveryState},
};

use super::{
    editor_text::{ListSeparator, format_list, parse_list},
    form::{HostEditorSection, PrivateKeyInputMode},
    local_hosts::LocalHostEditorSection,
    panel::{ConnectionsEditorKind, ConnectionsPanel},
};

/// Possessing a production panel entity allows for testing the ability to switch between different protocol views without having to duplicate the form rendering logic.
pub struct HostEditorAcceptanceState {
    panel: Entity<ConnectionsPanel>,
}

/// The expanded scenario only exposes state and geometric information, without exporting input values, secrets, or production service handles.
pub struct DenseFixtureState {
    pub proxy_enabled: bool,
    pub jump_count: usize,
    pub second_jump_private_key: bool,
    pub rdp_windowed: bool,
    pub prepared_values_match: bool,
    pub scroll_offset_y: f32,
    pub second_jump_lower_focused: bool,
    pub second_jump_lower_visible: bool,
}

impl HostEditorAcceptanceState {
    /// Dependencies are provided through a combination of root elements. Probes and serial ports are replaced with controllable fixtures, as approved during the desktop acceptance phase.
    ///
    /// @author kongweiguang
    pub fn new(
        hosts: HostManagementService,
        rdp: Option<Arc<RdpLaunchService>>,
        executor: ApplicationTaskExecutor,
        profiles: ProfileService,
        probe: Arc<ConnectionProbeService>,
        serial_ports: Arc<SerialPortService>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let recovery = ConfigurationRecoveryState {
            mode: ConfigurationMode::ReadWrite,
            issues: Vec::new(),
        };
        let panel = cx.new(|cx| {
            ConnectionsPanel::new(hosts, rdp, executor, recovery, window, cx)
                .with_profiles(profiles, cx)
                .with_serial_port_service(serial_ports)
                .with_connection_probe_service(probe)
        });
        panel.update(cx, |panel, cx| panel.begin_create_host(window, cx));
        Self { panel }
    }

    /// It shares the same activation interface as the “Production Agreement” button. When switching back to the local mode, it’s necessary to restore the remote draft instead of modifying an empty form.
    ///
    /// @author kongweiguang
    pub fn select_protocol(
        &mut self,
        protocol: RemoteProtocol,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.panel.update(cx, |panel, cx| {
            panel.activate_remote_protocol(protocol, window, cx)
        });
    }

    /// Keep the cross-protocol drafts and default target intentions intact, ensuring that the local round-trip paths match those used for user interactions.
    ///
    /// @author kongweiguang
    pub fn select_local(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.panel
            .update(cx, |panel, cx| panel.activate_local_host_editor(window, cx));
    }

    /// The names of these categories are derived from the production enumeration. This ensures that there are no missing entries in the screenshot matrix, and all pages supported by the current protocol are included.
    /// @author kongweiguang
    pub fn sections(&self, cx: &gpui_kit::App) -> Vec<&'static str> {
        let panel = self.panel.read(cx);
        if panel.active_editor_kind == Some(ConnectionsEditorKind::Local) {
            return vec!["general", "startup"];
        }
        panel.editor.as_ref().map_or_else(Vec::new, |editor| {
            HostEditorSection::for_protocol(editor.protocol)
                .iter()
                .map(|section| section_name(*section, editor.protocol))
                .collect()
        })
    }

    /// When the categories of compact windows are folded into menus, the production selection use case is still reused. The report will indicate that the method is driven by user actions.
    /// @author kongweiguang
    pub fn select_section(
        &mut self,
        section: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        self.panel.update(cx, |panel, cx| {
            if panel.active_editor_kind == Some(ConnectionsEditorKind::Local) {
                let section = match section {
                    "general" => LocalHostEditorSection::Properties,
                    "startup" => LocalHostEditorSection::Terminal,
                    _ => return false,
                };
                panel.select_local_host_section(section, window, cx);
            } else {
                let Some(editor) = panel.editor.as_ref() else {
                    return false;
                };
                let Some(section) = HostEditorSection::for_protocol(editor.protocol)
                    .iter()
                    .copied()
                    .find(|value| section_name(*value, editor.protocol) == section)
                else {
                    return false;
                };
                panel.select_editor_section(section, window, cx);
            }
            true
        })
    }

    /// The classification is read-only. After a real click occurs, it will be confirmed that the event has entered the active state. This helps prevent the situation where screenshots are considered to be successful clicks.
    /// @author kongweiguang
    pub fn current_section(&self, cx: &gpui_kit::App) -> Option<&'static str> {
        let panel = self.panel.read(cx);
        if panel.active_editor_kind == Some(ConnectionsEditorKind::Local) {
            return panel
                .local_hosts
                .editor
                .as_ref()
                .map(|editor| match editor.section {
                    LocalHostEditorSection::Properties => "general",
                    LocalHostEditorSection::Terminal => "startup",
                });
        }
        panel
            .editor
            .as_ref()
            .map(|editor| section_name(editor.section, editor.protocol))
    }

    /// Read the identity of the active production editor. The actual protocol must be changed accordingly. Hidden cached drafts are not considered part of the current view.
    /// @author kongweiguang
    pub fn current_protocol(&self, cx: &gpui_kit::App) -> Option<Option<RemoteProtocol>> {
        let panel = self.panel.read(cx);
        if panel.active_editor_kind == Some(ConnectionsEditorKind::Local) {
            panel.local_hosts.editor.as_ref().map(|_| None)
        } else {
            panel.editor.as_ref().map(|editor| Some(editor.protocol))
        }
    }

    /// The public synthesis values cover both delimiters and multi-line lists. The local environment is stored in a real Vault, without using any user-specific secrets.
    /// @author kongweiguang
    pub fn prepare_save_fixture(
        &mut self,
        protocol: Option<RemoteProtocol>,
        name: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        self.panel.update(cx, |panel, cx| {
            panel.cancel_editor(window, cx);
            if panel.pending_editor_discard {
                panel.confirm_discard_editor(window, cx);
            }
            if let Some(protocol) = protocol {
                panel.activate_remote_protocol(protocol, window, cx);
                let Some(editor) = panel.editor.as_mut() else {
                    return false;
                };
                let host = if protocol == RemoteProtocol::Serial {
                    "COM-ACCEPTANCE-01"
                } else {
                    "fixture.invalid"
                };
                let port = match protocol {
                    RemoteProtocol::Rdp => "3389",
                    RemoteProtocol::Telnet => "23",
                    _ => "22",
                };
                for (input, value) in [
                    (&editor.inputs.name, name),
                    (&editor.inputs.host, host),
                    (&editor.inputs.port, port),
                    (&editor.inputs.username, "acceptance"),
                    (&editor.inputs.serial_baud, "115200"),
                ] {
                    input.update(cx, |input, cx| {
                        input.set_value(value.to_owned(), window, cx)
                    });
                }
                editor.inputs.tags.update(cx, |input, cx| {
                    input.set_value(
                        format_list(&fixture_tags(), ListSeparator::Commas),
                        window,
                        cx,
                    )
                });
                if matches!(protocol, RemoteProtocol::Ssh | RemoteProtocol::Sftp) {
                    panel.set_authentication_mode(HostAuthenticationMode::Agent, window, cx);
                }
            } else {
                panel.activate_local_host_editor(window, cx);
                let Some(editor) = panel.local_hosts.editor.as_mut() else {
                    return false;
                };
                editor
                    .name
                    .update(cx, |input, cx| input.set_value(name.to_owned(), window, cx));
                editor
                    .shell
                    .update(cx, |input, cx| input.set_value(fixture_shell(), window, cx));
                editor.args.update(cx, |input, cx| {
                    input.set_value(
                        format_list(&fixture_arguments(), ListSeparator::Lines),
                        window,
                        cx,
                    )
                });
                editor.env.update(cx, |input, cx| {
                    input.set_value(fixture_environment(), window, cx)
                });
            }
            cx.notify();
            true
        })
    }

    /// Just change the name and save the file. This ensures that the unmodified lists will not be redivided or lost when the form is read back again.
    /// @author kongweiguang
    pub fn rename_saved_fixture(
        &mut self,
        name: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        self.panel.update(cx, |panel, cx| {
            let input = if panel.active_editor_kind == Some(ConnectionsEditorKind::Local) {
                panel
                    .local_hosts
                    .editor
                    .as_ref()
                    .map(|editor| editor.name.clone())
            } else {
                panel
                    .editor
                    .as_ref()
                    .map(|editor| editor.inputs.name.clone())
            };
            let Some(input) = input else { return false };
            input.update(cx, |input, cx| {
                input.replace_all(name.to_owned(), window, cx)
            });
            cx.notify();
            true
        })
    }

    /// After the saving process is completed, it is still necessary to wait for the directory to be reloaded from the configuration storage. The closure of forms or the existence of memory records cannot solely serve as evidence of persistent storage.
    /// @author kongweiguang
    pub fn saved_fixture_id(
        &self,
        protocol: Option<RemoteProtocol>,
        name: &str,
        cx: &gpui_kit::App,
    ) -> Option<String> {
        let panel = self.panel.read(cx);
        if panel.saving
            || panel.loading
            || panel.local_hosts.saving
            || panel.local_hosts.loading
            || panel.editor.is_some()
            || panel.local_hosts.editor.is_some()
        {
            return None;
        }
        if let Some(protocol) = protocol {
            panel
                .rows
                .iter()
                .find(|host| host.name == name && host.protocol == protocol)
                .map(|host| host.id.to_string())
        } else {
            panel
                .local_hosts
                .rows
                .iter()
                .find(|host| host.profile.name == name)
                .map(|host| host.profile.id.clone())
        }
    }

    /// Reopen the production editing process: The remote side retrieves the updated configuration data, while the Local side performs asynchronous read-back operations based on the Profile ID.
    /// @author kongweiguang
    pub fn reopen_saved_fixture(
        &mut self,
        protocol: Option<RemoteProtocol>,
        name: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        self.panel.update(cx, |panel, cx| {
            if let Some(protocol) = protocol {
                let Some(id) = panel
                    .rows
                    .iter()
                    .find(|host| host.name == name && host.protocol == protocol)
                    .map(|host| host.id.clone())
                else {
                    return false;
                };
                panel.edit_host(&id, window, cx);
            } else {
                let Some(id) = panel
                    .local_hosts
                    .rows
                    .iter()
                    .find(|host| host.profile.name == name)
                    .map(|host| host.profile.id.clone())
                else {
                    return false;
                };
                panel.begin_edit_local_host(id, window, cx);
            }
            true
        })
    }

    /// At the same time, it checks whether the stored list matches the re-submitted list. The report only indicates whether there are any matches or not, without revealing any configuration details.
    /// @author kongweiguang
    pub fn saved_fixture_matches(
        &self,
        protocol: Option<RemoteProtocol>,
        name: &str,
        cx: &gpui_kit::App,
    ) -> bool {
        let panel = self.panel.read(cx);
        if let Some(protocol) = protocol {
            let Some(editor) = panel.editor.as_ref() else {
                return false;
            };
            let host = if protocol == RemoteProtocol::Serial {
                "COM-ACCEPTANCE-01"
            } else {
                "fixture.invalid"
            };
            editor.original.is_some()
                && editor
                    .original
                    .as_ref()
                    .is_some_and(|host| host.tags == fixture_tags())
                && parse_list(
                    editor.inputs.tags.read(cx).value().as_ref(),
                    ListSeparator::Commas,
                )
                .is_ok_and(|tags| tags == fixture_tags())
                && editor.protocol == protocol
                && editor.inputs.name.read(cx).value().as_ref() == name
                && editor.inputs.host.read(cx).value().as_ref() == host
                && (protocol == RemoteProtocol::Serial
                    || editor.inputs.port.read(cx).value().as_ref()
                        == match protocol {
                            RemoteProtocol::Rdp => "3389",
                            RemoteProtocol::Telnet => "23",
                            _ => "22",
                        })
                && (matches!(protocol, RemoteProtocol::Serial | RemoteProtocol::Telnet)
                    || editor.inputs.username.read(cx).value().as_ref() == "acceptance")
                && (!matches!(protocol, RemoteProtocol::Ssh | RemoteProtocol::Sftp)
                    || editor.authentication_mode == HostAuthenticationMode::Agent)
                && (protocol != RemoteProtocol::Serial
                    || editor.inputs.serial_baud.read(cx).value().as_ref() == "115200")
        } else {
            panel.local_hosts.editor.as_ref().is_some_and(|editor| {
                editor.revision.is_some()
                    && editor.name.read(cx).value().as_ref() == name
                    && editor.shell.read(cx).value().as_ref() == fixture_shell()
                    && parse_list(editor.args.read(cx).value().as_ref(), ListSeparator::Lines)
                        .is_ok_and(|args| args == fixture_arguments())
                    && editor.env.read(cx).value().as_ref() == fixture_environment()
            })
        }
    }

    /// The read-only detection status does not expose credentials, host drafts, or storage handles.
    ///
    /// @author kongweiguang
    pub fn probe_state(
        &self,
        cx: &gpui_kit::App,
    ) -> (
        bool,
        Option<kerminal_application::connections::probe::ConnectionProbeOutcome>,
    ) {
        let panel = self.panel.read(cx);
        (panel.probe_running, panel.probe_outcome.clone())
    }

    /// Cancel can only result in a neutral state; it only reports whether an error exists, avoiding the need to include diagnostic details or input into the report.
    /// @author kongweiguang
    pub fn probe_feedback(&self, cx: &gpui_kit::App) -> (bool, bool) {
        let panel = self.panel.read(cx);
        (panel.probe_cancelled, panel.probe_error.is_some())
    }

    /// Only the correctness of the publicly available summary is verified; any errors in the actual content are not included in the acceptance report.
    /// @author kongweiguang
    pub fn probe_error_content(&self, expected: &str, cx: &gpui_kit::App) -> (bool, usize) {
        let panel = self.panel.read(cx);
        panel.probe_error.as_ref().map_or((false, 0), |error| {
            (error.contains(expected), error.chars().count())
        })
    }

    /// Fill in the effective SSH draft that is non-sensitive for isolation acceptance testing. This ensures that the actual test button path operates through the controlled detection port.
    ///
    /// @author kongweiguang
    pub fn set_probe_target(
        &mut self,
        host: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let host = host.to_owned();
        self.panel.update(cx, |panel, cx| {
            let Some(editor) = panel.editor.as_mut() else {
                return false;
            };
            editor.inputs.name.update(cx, |input, cx| {
                input.set_value("Acceptance fixture".to_owned(), window, cx)
            });
            editor
                .inputs
                .host
                .update(cx, |input, cx| input.set_value(host, window, cx));
            editor
                .inputs
                .port
                .update(cx, |input, cx| input.set_value("22".to_owned(), window, cx));
            editor.inputs.username.update(cx, |input, cx| {
                input.set_value("acceptance".to_owned(), window, cx)
            });
            panel.set_authentication_mode(
                kerminal_application::connections::management::HostAuthenticationMode::Agent,
                window,
                cx,
            );
            true
        })
    }

    /// It is necessary to send actual Change events. The set_value operation is only used for initialization purposes; it does not cause any invalidation of the ongoing requests within the subscription mechanism.
    ///
    /// @author kongweiguang
    pub fn change_probe_host(
        &mut self,
        host: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let host = host.to_owned();
        self.panel.update(cx, |panel, cx| {
            let Some(editor) = panel.editor.as_ref() else {
                return false;
            };
            editor
                .inputs
                .host
                .update(cx, |input, cx| input.replace_all(host, window, cx));
            true
        })
    }

    /// Only controllable error ports are used; error states still need to be generated by real test buttons, use cases, and production callbacks.
    /// @author kongweiguang
    pub fn replace_probe_service(
        &mut self,
        probe: Arc<ConnectionProbeService>,
        cx: &mut Context<Self>,
    ) {
        self.panel.update(cx, |panel, cx| {
            panel.reset_connection_probe();
            panel.probe_service = Some(probe);
            cx.notify();
        });
    }

    /// Switch the source of the data from the production entry point. Use the actual input boundary to determine the location for taking screenshots during the acceptance process.
    /// @author kongweiguang
    pub fn prepare_private_key_source(
        &mut self,
        paste: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        self.panel.update(cx, |panel, cx| {
            panel.set_authentication_mode(HostAuthenticationMode::PrivateKey, window, cx);
            let Some(editor) = panel.editor.as_mut() else {
                return false;
            };
            let mode = if paste {
                PrivateKeyInputMode::Paste
            } else {
                PrivateKeyInputMode::File
            };
            editor.select_private_key_input_mode(mode, window, cx);
            let selected = editor.private_key_input_mode == mode;
            panel.reset_connection_probe();
            cx.notify();
            selected
        })
    }

    /// Hiding a window does not trigger the native focus change event. Instead, the focus is explicitly moved to the mounted source control before checking its visibility.
    /// @author kongweiguang
    pub fn reveal_private_key_source(
        &self,
        paste: bool,
        window: &mut Window,
        cx: &gpui_kit::App,
    ) -> bool {
        let Some(editor) = self.panel.read(cx).editor.as_ref() else {
            return false;
        };
        let bounds = if paste {
            editor.inputs.private_key.read(cx).input_bounds()
        } else {
            editor.inputs.key_path.read(cx).input_bounds()
        };
        let viewport = editor.scroll_handle.bounds();
        if bounds.size.width <= gpui_kit::px(0.) || bounds.size.height <= gpui_kit::px(0.) {
            return false;
        }
        if bounds.top() >= viewport.top() && bounds.bottom() <= viewport.bottom() {
            return true;
        }
        let mut offset = editor.scroll_handle.offset();
        offset.y = (offset.y + viewport.center().y - bounds.center().y)
            .max(-editor.scroll_handle.max_offset().y)
            .min(gpui_kit::px(0.));
        editor.scroll_handle.set_offset(offset);
        window.refresh();
        false
    }

    /// Only the public synthesis fields need to be filled in. The proxy switch settings, new RDP modes, and authentication processes are all determined by actual mouse events during acceptance testing.
    /// @author kongweiguang
    pub fn prepare_dense_fields(
        &mut self,
        scene: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        self.panel.update(cx, |panel, cx| {
            let Some(editor) = panel.editor.as_mut() else {
                return false;
            };
            match scene {
                "proxy" if editor.protocol == RemoteProtocol::Ssh && editor.proxy_enabled => {
                    for (input, value) in [
                        (&editor.inputs.proxy_host, "proxy-acceptance.invalid"),
                        (&editor.inputs.proxy_port, "1080"),
                        (&editor.inputs.proxy_username, "acceptance-proxy"),
                    ] {
                        input.update(cx, |input, cx| input.set_value(value, window, cx));
                    }
                }
                "jump-hosts"
                    if editor.protocol == RemoteProtocol::Ssh && editor.jumps.len() == 2 =>
                {
                    for (index, jump) in editor.jumps.iter().enumerate() {
                        let name = format!("第 {} 跳 · 验收样本", index + 1);
                        let host = format!("jump-{}-acceptance.invalid", index + 1);
                        for (input, value) in [
                            (&jump.name, name.as_str()),
                            (&jump.host, host.as_str()),
                            (&jump.port, "22"),
                            (&jump.username, "acceptance"),
                        ] {
                            input.update(cx, |input, cx| {
                                input.set_value(value.to_owned(), window, cx)
                            });
                        }
                    }
                    editor.jumps[1].key_path.update(cx, |input, cx| {
                        input.set_value("C:\\acceptance\\jump-2.pem", window, cx)
                    });
                }
                "rdp-windowed"
                    if editor.protocol == RemoteProtocol::Rdp && !editor.rdp_fullscreen =>
                {
                    for (input, value) in [
                        (&editor.inputs.rdp_width, "1280"),
                        (&editor.inputs.rdp_height, "720"),
                    ] {
                        input.update(cx, |input, cx| input.set_value(value, window, cx));
                    }
                }
                _ => return false,
            }
            cx.notify();
            true
        })
    }

    /// Generate the button IDs based on the identity of the production jumpstart entity. No assumptions need to be made regarding the entity number, or the logic for copying authentication switches.
    /// @author kongweiguang
    pub fn second_jump_private_key_selector(&self, cx: &gpui_kit::App) -> Option<String> {
        let editor = self.panel.read(cx).editor.as_ref()?;
        let jump = editor.jumps.get(1)?;
        Some(format!(
            "connections-jump-{:?}-auth-PrivateKey",
            jump.host.entity_id()
        ))
    }

    /// Hiding windows does not rely on native focus-in mechanisms; explicit use of the production focus and scroll handle for positioning. Reports should not claim that automatic scrolling is verified.
    /// @author kongweiguang
    pub fn position_dense_jumps(
        &mut self,
        position: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        self.panel.update(cx, |panel, cx| {
            let Some(editor) = panel.editor.as_ref() else {
                return false;
            };
            let Some(jump) = editor.jumps.get(1) else {
                return false;
            };
            let focus = match position {
                "top" | "second-auth" => panel.editor_fields_focus.clone(),
                "lower" if jump.authentication_mode == HostAuthenticationMode::PrivateKey => {
                    jump.passphrase.read(cx).focus_handle(cx)
                }
                _ => return false,
            };
            window.focus(&focus, cx);
            if position == "top" {
                editor.scroll_handle.set_offset(Default::default());
            } else {
                editor.scroll_handle.scroll_to_bottom();
            }
            cx.notify();
            true
        })
    }

    /// Reading the production status and determining the actual value of ‘bounds’ is necessary. The screenshot at the bottom must demonstrate that the second element is visible and has focus.
    /// @author kongweiguang
    pub fn dense_fixture_state(
        &self,
        window: &Window,
        cx: &gpui_kit::App,
    ) -> Option<DenseFixtureState> {
        let editor = self.panel.read(cx).editor.as_ref()?;
        let second_jump = editor.jumps.get(1);
        let second_jump_private_key = second_jump
            .is_some_and(|jump| jump.authentication_mode == HostAuthenticationMode::PrivateKey);
        let second_jump_lower_focused = second_jump
            .is_some_and(|jump| jump.passphrase.read(cx).focus_handle(cx).is_focused(window));
        let second_jump_lower_visible = second_jump.is_some_and(|jump| {
            let bounds = jump.passphrase.read(cx).input_bounds();
            let viewport = editor.scroll_handle.bounds();
            bounds.size.width > gpui_kit::px(0.)
                && bounds.size.height > gpui_kit::px(0.)
                && bounds.left() >= viewport.left()
                && bounds.right() <= viewport.right()
                && bounds.top() >= viewport.top()
                && bounds.bottom() <= viewport.bottom()
        });
        let prepared_values_match = match editor.section {
            HostEditorSection::Proxy => {
                editor.inputs.proxy_host.read(cx).value().as_ref() == "proxy-acceptance.invalid"
                    && editor.inputs.proxy_port.read(cx).value().as_ref() == "1080"
                    && editor.inputs.proxy_username.read(cx).value().as_ref() == "acceptance-proxy"
            }
            HostEditorSection::JumpHosts => {
                editor.jumps.len() == 2
                    && editor.jumps.iter().enumerate().all(|(index, jump)| {
                        jump.name.read(cx).value().as_ref()
                            == format!("第 {} 跳 · 验收样本", index + 1)
                            && jump.host.read(cx).value().as_ref()
                                == format!("jump-{}-acceptance.invalid", index + 1)
                            && jump.port.read(cx).value().as_ref() == "22"
                            && jump.username.read(cx).value().as_ref() == "acceptance"
                    })
                    && second_jump.is_some_and(|jump| {
                        jump.key_path.read(cx).value().as_ref() == "C:\\acceptance\\jump-2.pem"
                    })
            }
            HostEditorSection::Display => {
                editor.inputs.rdp_width.read(cx).value().as_ref() == "1280"
                    && editor.inputs.rdp_height.read(cx).value().as_ref() == "720"
            }
            _ => false,
        };
        Some(DenseFixtureState {
            proxy_enabled: editor.proxy_enabled,
            jump_count: editor.jumps.len(),
            second_jump_private_key,
            rdp_windowed: !editor.rdp_fullscreen,
            prepared_values_match,
            scroll_offset_y: editor.scroll_handle.offset().y.as_f32(),
            second_jump_lower_focused,
            second_jump_lower_visible,
        })
    }

    /// Start the test through the production panel interface, covering the same verification, cancel tokens, and result state machine.
    ///
    /// @author kongweiguang
    pub fn start_probe(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.panel
            .update(cx, |panel, cx| panel.test_connection(window, cx));
    }

    /// The acceptance process only calls the cancel entry of the panel, ensuring that the old request invalidation rules are consistent with the user’s actions.
    ///
    /// @author kongweiguang
    pub fn cancel_probe(&mut self, cx: &mut Context<Self>) {
        self.panel
            .update(cx, |panel, cx| panel.cancel_connection_probe(cx));
    }
}

/// The report uses a standardized English format for labeling items. The serial port is identified using the “Terminal” enumeration method, but it must be distinguished from SSH terminals.
/// @author kongweiguang
fn section_name(section: HostEditorSection, protocol: RemoteProtocol) -> &'static str {
    match section {
        HostEditorSection::Properties | HostEditorSection::Authentication => "general",
        HostEditorSection::Proxy => "proxy",
        HostEditorSection::JumpHosts => "jump-hosts",
        HostEditorSection::Terminal if protocol == RemoteProtocol::Serial => "serial",
        HostEditorSection::Terminal => "terminal",
        HostEditorSection::Network => "network",
        HostEditorSection::Transfer => "files",
        HostEditorSection::Display => "display",
    }
}

/// Only those Shell paths known on the platform are stored here. No programs are executed, and the system does not rely on the user’s default profile.
/// @author kongweiguang
fn fixture_shell() -> &'static str {
    if cfg!(target_os = "windows") {
        "C:\\Windows\\System32\\cmd.exe"
    } else {
        "/bin/sh"
    }
}

/// Using empty parameters, multi-line scripts, and Windows literal paths to verify the lossless round-trip functionality; the acceptance test does not involve executing this synthesis command.
/// @author kongweiguang
fn fixture_arguments() -> Vec<String> {
    [
        "",
        "-Command",
        "Write-Output 1\nWrite-Output 2",
        r"C:\temp\new",
        "\"literal quote\"",
    ]
    .map(str::to_owned)
    .to_vec()
}

/// The tag array also includes a separator, literal quotes, and valid empty entries. This helps prevent errors from being overlooked, especially when only regular tags are tested.
/// @author kongweiguang
fn fixture_tags() -> Vec<String> {
    ["ops,prod", "\"quoted\"", "中文", ""]
        .map(str::to_owned)
        .to_vec()
}

/// The values in the environmental samples contain newline characters and equal signs. If we split them line by line, we will end up with more variables. In reality, when reading back the data from the Vault, these changes will be evident.
/// @author kongweiguang
fn fixture_environment() -> &'static str {
    "\"ACCEPTANCE_MULTILINE=first\nEXTRA=second\"\nACCEPTANCE_PATH=C:\\temp\\new"
}

impl Render for HostEditorAcceptanceState {
    /// Adopt the same dimensions for the dialog box and panel elements as before. This ensures that the test window doesn’t fill up the dialog box too much, thereby avoiding covering up any real whitespace around the elements.
    /// @author kongweiguang
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let editor_size = super::form_layout::host_editor_size(window);
        let theme = crate::theme::ThemeTokens::current(window, cx);
        div()
            .size_full()
            .flex()
            .items_center()
            .justify_center()
            .bg(theme.dialog_scrim)
            .child(
                div()
                    .w(editor_size.width)
                    .h(editor_size.height)
                    .overflow_hidden()
                    .rounded(theme.radius_dialog)
                    .border_1()
                    .border_color(theme.border)
                    .bg(theme.panel)
                    .child(self.panel.clone()),
            )
    }
}
