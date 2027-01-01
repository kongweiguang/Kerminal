//! The fingerprint policy, as well as initial trust and rejection procedures, are verified through real SFTP forms and detection pop-ups.
//!
//! @author kongweiguang

use std::{
    collections::VecDeque,
    sync::{Arc, Mutex},
};

use async_trait::async_trait;
use gpui_kit::{Entity, TestAppContext, VisualTestContext, component::WindowExt as _};
use kerminal_application::{
    AppError, AppResult,
    connections::{
        ChangedHostKey, HostKeyIdentity, HostKeyStatus, KnownHostsRepository, UnknownHostKey,
        management::{HostAuthenticationMode, HostTerminalOptions, ManagedHost},
        probe::{
            ConnectionProbeBackend, ConnectionProbeOutcome, ConnectionProbeService,
            ConnectionProbeTarget, ProbeVerificationLevel,
        },
    },
};
use kerminal_domain::{
    connections::{HostEndpoint, RemoteProtocol, SshHostKeyPolicy},
    identity::HostId,
    preferences::ConfigRevision,
};
use tokio::runtime::Runtime;
use tokio_util::sync::CancellationToken;

use super::{
    ConnectionsPanel, HostEditorSection,
    connections_editor_dirty_tests::{fixture, update_panel},
};

/// The saved configuration includes a terminal option with SFTP form hiding, to prevent accidental clearing of other values when the key policy is modified.
/// @author kongweiguang
fn saved_sftp() -> ManagedHost {
    ManagedHost {
        id: HostId::new(),
        group_id: None,
        name: "SFTP fixture".into(),
        note: None,
        protocol: RemoteProtocol::Sftp,
        endpoint: HostEndpoint {
            host: "sftp.example.test".into(),
            port: 22,
            username: "fixture".into(),
        },
        authentication: None,
        authentication_mode: HostAuthenticationMode::Agent,
        rdp_password: None,
        route: Default::default(),
        serial: None,
        tags: Vec::new(),
        sort_order: 0,
        connect_timeout_ms: 12_000,
        keepalive_interval_ms: None,
        terminal_options: HostTerminalOptions {
            term: Some("vt100".into()),
            initial_working_directory: Some("/work".into()),
            forward_agent: true,
            host_key_policy: SshHostKeyPolicy::Strict,
        },
        sftp_options: Default::default(),
        rdp_display: Default::default(),
        created_at: "1".into(),
        updated_at: "2".into(),
        revision: ConfigRevision::from_sha256("fixture".into()),
    }
}

/// Click on the actual radio button control. Also, ensure that the “SFTP Forwarding” option is not checked, and all hidden options are retained during the saving of the draft.
/// @author kongweiguang
#[gpui_kit::test]
fn saved_sftp_policy_is_editable_without_replacing_terminal_options(app: &mut TestAppContext) {
    let host = saved_sftp();
    let id = host.id.clone();
    let mut expected = host.terminal_options.clone();
    let (_runtime, panel, visual) = fixture(app, vec![host], vec![]);
    visual.simulate_resize(gpui_kit::size(gpui_kit::px(1200.), gpui_kit::px(1200.)));
    update_panel(&panel, visual, |panel, window, cx| {
        panel.edit_host(&id, window, cx);
        panel.select_editor_section(HostEditorSection::Network, window, cx);
        assert_eq!(
            panel.editor.as_ref().unwrap().host_key_policy,
            SshHostKeyPolicy::Strict
        );
    });
    let bounds = visual.update(|window, _| {
        let controls = gpui_kit::base::test_support::snapshots(window);
        let forward = crate::locale::text("转发本机 SSH Agent", "Forward local SSH agent");
        assert!(
            !controls
                .iter()
                .any(|item| item.label() == Some(forward.as_ref()))
        );
        let auto = crate::locale::text("自动信任", "Automatically trust");
        controls
            .iter()
            .find(|item| item.label() == Some(auto.as_ref()))
            .expect("SFTP 策略控件")
            .bounds()
    });
    visual.simulate_click(bounds.center(), Default::default());
    expected.host_key_policy = SshHostKeyPolicy::AutoTrust;
    update_panel(&panel, visual, |panel, _, cx| {
        let editor = panel.editor.as_ref().unwrap();
        assert!(editor.is_dirty(cx));
        assert_eq!(editor.to_draft(&[], cx).unwrap().terminal_options, expected);
    });
}

/// The default settings for creating a new protocol are independent. After setting up a connection, it’s necessary to apply the server’s caching policies and default terminal settings.
/// @author kongweiguang
#[gpui_kit::test]
fn new_sftp_draft_keeps_its_policy_across_protocol_switches(app: &mut TestAppContext) {
    let (_runtime, panel, visual) = fixture(app, vec![], vec![]);
    update_panel(&panel, visual, |panel, window, cx| {
        panel.create_host_with_protocol(RemoteProtocol::Sftp, window, cx);
        let editor = panel.editor.as_mut().unwrap();
        assert_eq!(editor.host_key_policy, SshHostKeyPolicy::AutoTrust);
        editor.host_key_policy = SshHostKeyPolicy::Strict;
        panel.activate_remote_protocol(RemoteProtocol::Ssh, window, cx);
        assert_eq!(
            panel.editor.as_ref().unwrap().host_key_policy,
            SshHostKeyPolicy::AutoTrust
        );
        panel.activate_remote_protocol(RemoteProtocol::Sftp, window, cx);
        let editor = panel.editor.as_ref().unwrap();
        assert_eq!(
            editor.to_draft(&[], cx).unwrap().terminal_options,
            HostTerminalOptions {
                host_key_policy: SshHostKeyPolicy::Strict,
                ..Default::default()
            }
        );
    });
}

/// The challenge comes from another endpoint. Make sure that what is written is indeed the handshake key. This ensures that the form address isn’t used incorrectly, even when using a proxy server.
/// @author kongweiguang
fn peer_key() -> UnknownHostKey {
    UnknownHostKey {
        endpoint: HostEndpoint {
            host: "jump.example.test".into(),
            port: 2222,
            username: "hop".into(),
        },
        identity: HostKeyIdentity {
            algorithm: "ssh-ed25519".into(),
            fingerprint_sha256: "SHA256:fixture".into(),
            public_key_openssh: "ssh-ed25519 fixture".into(),
        },
    }
}

/// According to public information, the text deliberately avoids using any words related to fingerprints. Therefore, it’s impossible to obtain this information from any structured sources.
/// @author kongweiguang
fn unknown_error() -> AppError {
    AppError::infrastructure_with_source("fixture handshake failed", peer_key())
}

#[derive(Default)]
struct ProbePorts {
    results: Mutex<VecDeque<AppResult<ConnectionProbeOutcome>>>,
    calls: Mutex<Vec<&'static str>>,
    write_error: Option<AppError>,
    readback: Option<HostKeyStatus>,
}

#[async_trait]
impl ConnectionProbeBackend for ProbePorts {
    /// The fixed response queue limits the number of retries. It is also verified that retries still follow the same strict policies as before.
    /// @author kongweiguang
    async fn probe(
        &self,
        target: ConnectionProbeTarget,
        _: CancellationToken,
    ) -> AppResult<ConnectionProbeOutcome> {
        assert_eq!(target.profile.host_key_policy, SshHostKeyPolicy::Strict);
        self.calls.lock().unwrap().push("probe");
        self.results.lock().unwrap().pop_front().expect("额外探测")
    }
}

#[async_trait]
impl KnownHostsRepository for ProbePorts {
    /// Only strict read-back paths are allowed to avoid misinterpreting relaxed checks as confirmed.
    /// @author kongweiguang
    async fn inspect(&self, _: &HostEndpoint, _: &HostKeyIdentity) -> AppResult<HostKeyStatus> {
        panic!("严格回读不得使用宽松检查")
    }

    /// Check the endpoints and the entire public key, and verify that the state after the modifications has been successfully applied, as per the test scenarios.
    /// @author kongweiguang
    async fn inspect_strict(
        &self,
        endpoint: &HostEndpoint,
        identity: &HostKeyIdentity,
    ) -> AppResult<HostKeyStatus> {
        let key = peer_key();
        assert_eq!((endpoint, identity), (&key.endpoint, &key.identity));
        self.calls.lock().unwrap().push("verify");
        Ok(self.readback.clone().unwrap_or(HostKeyStatus::Known))
    }

    /// Automatic overwriting of paths will undermine the mechanism for rejecting changes to keys. Any attempt to access such paths will result in a failure.
    /// @author kongweiguang
    async fn record(&self, _: &HostEndpoint, _: &HostKeyIdentity) -> AppResult<()> {
        panic!("严格策略不得覆盖公钥")
    }

    /// Confirm that only the original public key provided during the handshake is recorded. For scenarios where writing the data fails, the reason for the failure should be retained as an error message.
    /// @author kongweiguang
    async fn record_unknown(
        &self,
        endpoint: &HostEndpoint,
        identity: &HostKeyIdentity,
    ) -> AppResult<()> {
        let key = peer_key();
        assert_eq!((endpoint, identity), (&key.endpoint, &key.identity));
        self.calls.lock().unwrap().push("record");
        self.write_error.clone().map_or(Ok(()), Err)
    }
}

/// Alternating between the UI for testing evacuation processes and the single-thread application executor ensures that all operations—detection, writing, and retries—go through real-time callbacks.
/// @author kongweiguang
fn settle(runtime: &Runtime, visual: &mut VisualTestContext) {
    for _ in 0..4 {
        visual.run_until_parked();
        runtime.block_on(tokio::task::yield_now());
    }
    visual.run_until_parked();
    visual.update(|window, app| window.draw(app).clear(app));
    visual.run_until_parked();
}

/// Send the complete press and release sequence; in gpui-component 1.2.0, the focused AlertDialog’s default button is activated when the key is released.
/// @author kongweiguang
fn press_key(visual: &mut VisualTestContext, key: &'static str) {
    let keystroke = gpui_kit::Keystroke::parse(key).unwrap();
    visual.simulate_event(gpui_kit::KeyDownEvent {
        keystroke: keystroke.clone(),
        is_held: false,
        prefer_character_input: false,
    });
    visual.simulate_event(gpui_kit::KeyUpEvent { keystroke });
}

/// Reuse the read-only host directory as the production testing entry point. You can skip the trusted storage mechanism in certain scenarios, and directly check the actual pop-ups.
/// @author kongweiguang
fn start_probe<'a>(
    app: &'a mut TestAppContext,
    ports: &Arc<ProbePorts>,
    results: impl IntoIterator<Item = AppResult<ConnectionProbeOutcome>>,
    inject_store: bool,
) -> (Runtime, Entity<ConnectionsPanel>, &'a mut VisualTestContext) {
    ports.results.lock().unwrap().extend(results);
    let host = saved_sftp();
    let id = host.id.clone();
    let (runtime, panel, visual) = fixture(app, vec![host], vec![]);
    update_panel(&panel, visual, |panel, window, cx| {
        panel.probe_service = Some(Arc::new(ConnectionProbeService::new(ports.clone())));
        if inject_store {
            panel.known_hosts = Some(ports.clone());
        }
        panel.edit_host(&id, window, cx);
    });
    update_panel(&panel, visual, |panel, window, cx| {
        panel.test_connection(window, cx)
    });
    settle(&runtime, visual);
    (runtime, panel, visual)
}

/// The user can only perform the read-back again after confirming and successfully completing the read-back process. If an unknown key is encountered during the second attempt, it will also result in an error state.
/// @author kongweiguang
#[gpui_kit::test]
fn unknown_key_confirmation_verifies_before_a_single_retry(app: &mut TestAppContext) {
    let verified =
        ConnectionProbeOutcome::Verified(ProbeVerificationLevel::SftpDirectoryAccessible);
    for retry in [Ok(verified.clone()), Err(unknown_error())] {
        let expected = retry.clone().ok();
        let ports = Arc::new(ProbePorts::default());
        let (runtime, panel, visual) =
            start_probe(app, &ports, [Err(unknown_error()), retry], true);
        assert!(visual.update(|window, app| window.has_active_dialog(app)));
        assert_eq!(*ports.calls.lock().unwrap(), ["probe"]);
        press_key(visual, "enter");
        settle(&runtime, visual);
        visual.update(|window, app| {
            assert!(!window.has_active_dialog(app));
            let panel = panel.read(app);
            assert!(!panel.probe_running);
            assert_eq!(panel.probe_outcome, expected);
            assert_eq!(panel.probe_error.is_some(), expected.is_none());
        });
        assert_eq!(
            *ports.calls.lock().unwrap(),
            ["probe", "record", "verify", "probe"]
        );
    }
}

/// If there are issues with invalid fingerprints, rejected requests due to insufficient storage space, etc., these issues should be clearly indicated as reasons for the failure. This will prevent any attempts at rewriting data or retrying the request.
/// @author kongweiguang
#[gpui_kit::test]
fn cancelled_changed_and_unrecordable_challenges_stop_the_probe(app: &mut TestAppContext) {
    let key = peer_key();
    let changed = AppError::infrastructure_with_source(
        "fixture handshake failed",
        ChangedHostKey {
            endpoint: key.endpoint,
            identity: key.identity,
            previous_fingerprint_sha256: "SHA256:old".into(),
        },
    );
    for (error, store, decision) in [
        (unknown_error(), true, Some("escape")),
        (changed, true, Some("enter")),
        (unknown_error(), false, None),
    ] {
        let ports = Arc::new(ProbePorts::default());
        let (runtime, panel, visual) = start_probe(app, &ports, [Err(error)], store);
        assert_eq!(
            visual.update(|window, app| window.has_active_dialog(app)),
            decision.is_some()
        );
        if let Some(key) = decision {
            press_key(visual, key);
        }
        settle(&runtime, visual);
        visual.update(|window, app| {
            assert!(!window.has_active_dialog(app));
            let panel = panel.read(app);
            assert_eq!(panel.probe_cancelled, decision == Some("escape"));
            assert!(!panel.probe_running);
            assert!(panel.probe_error.is_some());
            assert!(panel.probe_outcome.is_none());
        });
        assert_eq!(*ports.calls.lock().unwrap(), ["probe"]);
    }
}

/// Both write failure and mismatch with the read-back can occur after the user has confirmed the operation. Therefore, it is not possible to claim success based solely on the confirmation action.
/// @author kongweiguang
#[gpui_kit::test]
fn unverified_host_key_write_reports_failure_without_retry(app: &mut TestAppContext) {
    for write_fails in [true, false] {
        let ports = Arc::new(ProbePorts {
            write_error: write_fails
                .then(|| AppError::infrastructure("SSH known_hosts atomic commit failed")),
            readback: Some(HostKeyStatus::Unknown),
            ..Default::default()
        });
        let (runtime, panel, visual) = start_probe(app, &ports, [Err(unknown_error())], true);
        press_key(visual, "enter");
        settle(&runtime, visual);
        visual.update(|_, app| {
            let panel = panel.read(app);
            assert!(!panel.probe_running);
            assert!(panel.probe_outcome.is_none());
            let error = panel.probe_error.as_deref().expect("信任失败必须可见");
            let cause = if write_fails {
                crate::locale::text("无法写入 known_hosts", "Could not write to known_hosts")
            } else {
                crate::locale::text(
                    "回读的主机指纹与确认值不一致",
                    "The stored host fingerprint did not match",
                )
            };
            assert!(error.contains(cause.as_ref()), "{error}");
        });
        let expected: &[_] = if write_fails {
            &["probe", "record"]
        } else {
            &["probe", "record", "verify"]
        };
        assert_eq!(ports.calls.lock().unwrap().as_slice(), expected);
    }
}

/// When the form is modified before confirmation, no changes can be made. Similarly, if the form is modified after confirmation, no retries are allowed, and the old feedback cannot be written back into the new draft.
/// @author kongweiguang
#[gpui_kit::test]
fn editing_invalidates_pending_dialog_and_verified_receipt(app: &mut TestAppContext) {
    for already_written in [false, true] {
        let ports = Arc::new(ProbePorts::default());
        let (runtime, panel, visual) = start_probe(app, &ports, [Err(unknown_error())], true);
        if already_written {
            press_key(visual, "enter");
            runtime.block_on(tokio::task::yield_now());
            assert_eq!(*ports.calls.lock().unwrap(), ["probe", "record", "verify"]);
        }
        update_panel(&panel, visual, |panel, window, cx| {
            panel
                .editor
                .as_ref()
                .unwrap()
                .inputs
                .host
                .update(cx, |input, cx| {
                    input.replace_all("new.example.test", window, cx)
                });
        });
        if !already_written {
            visual.simulate_keystrokes("enter");
        }
        settle(&runtime, visual);
        visual.update(|_, app| {
            let panel = panel.read(app);
            assert!(!panel.probe_running);
            assert!(panel.probe_error.is_none());
            assert!(panel.probe_outcome.is_none());
        });
        let expected: &[_] = if already_written {
            &["probe", "record", "verify"]
        } else {
            &["probe"]
        };
        assert_eq!(ports.calls.lock().unwrap().as_slice(), expected);
    }
}
