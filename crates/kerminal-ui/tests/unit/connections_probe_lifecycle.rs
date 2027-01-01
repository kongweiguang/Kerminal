//! Through the Real Connection Panel, it was confirmed that asynchronous notifications and private key drafts are isolated from the application probe service.
//!
//! @author kongweiguang

use std::{
    future::Future,
    pin::Pin,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use kerminal_application::{
    AppError, AppResult,
    connections::probe::{
        ConnectionProbeBackend, ConnectionProbeOutcome, ConnectionProbeService,
        ConnectionProbeTarget, ProbeCredentialMaterial, ProbeVerificationLevel,
    },
};
use kerminal_domain::connections::SshAuthentication;
use tokio::sync::{Semaphore, mpsc};
use tokio_util::sync::CancellationToken;

use super::*;

const PASTED_PRIVATE_KEY: &str =
    "-----BEGIN PRIVATE KEY-----\nfixture-probe-material\n-----END PRIVATE KEY-----";

/// Only whether this detection has received temporary materials is exposed, to avoid testing the channel and saving the private key text again.
struct ProbeStarted {
    id: usize,
    endpoint_host: String,
    cancellation: CancellationToken,
    private_key_matches: bool,
    private_key_reference_is_ephemeral: bool,
    authentication_reference_matches: bool,
    credential_count: usize,
    credential_debug_redacts_material: bool,
}

/// Detect the race condition where the backend intentionally ignores the cancel request and waits for the test to pass, thereby reproducing the race condition where the slowest response overwrites the current form.
struct GatedProbeBackend {
    started: mpsc::UnboundedSender<ProbeStarted>,
    finished: mpsc::UnboundedSender<usize>,
    release: Arc<Semaphore>,
    next_id: AtomicUsize,
}

impl ConnectionProbeBackend for GatedProbeBackend {
    /// It is only completed after the controlled receipt is released, and only masked observation values are sent. The successful result of canceling is the regression input of the old receipt gate.
    fn probe<'port, 'async_trait>(
        &'port self,
        target: ConnectionProbeTarget,
        cancellation: CancellationToken,
    ) -> Pin<Box<dyn Future<Output = AppResult<ConnectionProbeOutcome>> + Send + 'async_trait>>
    where
        'port: 'async_trait,
        Self: 'async_trait,
    {
        Box::pin(async move {
            let id = self.next_id.fetch_add(1, Ordering::Relaxed);
            let authentication_reference = match target.profile.authentication.as_ref() {
                Some(SshAuthentication::PrivateKey { secret, .. }) => secret.as_ref(),
                _ => None,
            };
            let matching_credential = target.transient_credentials.iter().find(|credential| {
                authentication_reference.is_some_and(|reference| reference == &credential.reference)
            });
            let private_key_matches = matching_credential.is_some_and(|credential| {
                matches!(
                    &credential.material,
                    ProbeCredentialMaterial::PrivateKey(value)
                        if value.as_slice() == PASTED_PRIVATE_KEY.as_bytes()
                )
            });
            let credential_debug_redacts_material = matching_credential
                .is_some_and(|credential| !format!("{credential:?}").contains(PASTED_PRIVATE_KEY));
            let observation = ProbeStarted {
                id,
                endpoint_host: target.profile.endpoint.host.clone(),
                cancellation,
                private_key_matches,
                private_key_reference_is_ephemeral: authentication_reference
                    .is_some_and(|reference| reference.as_str().starts_with("probe-")),
                authentication_reference_matches: matching_credential.is_some(),
                credential_count: target.transient_credentials.len(),
                credential_debug_redacts_material,
            };
            self.started
                .send(observation)
                .map_err(|_| AppError::infrastructure("测试探测观察者已关闭"))?;

            let permit = self
                .release
                .acquire()
                .await
                .map_err(|_| AppError::infrastructure("测试探测回执门禁已关闭"))?;
            permit.forget();
            let _ = self.finished.send(id);
            Ok(ConnectionProbeOutcome::Verified(
                ProbeVerificationLevel::SshAuthenticated,
            ))
        })
    }
}

/// Every request goes through the actual `ConnectionProbeService` process. Semaphores allow for the release of late acknowledgments individually.
fn gated_probe_service() -> (
    Arc<ConnectionProbeService>,
    mpsc::UnboundedReceiver<ProbeStarted>,
    mpsc::UnboundedReceiver<usize>,
    Arc<Semaphore>,
) {
    let (started_tx, started_rx) = mpsc::unbounded_channel();
    let (finished_tx, finished_rx) = mpsc::unbounded_channel();
    let release = Arc::new(Semaphore::new(0));
    let backend = Arc::new(GatedProbeBackend {
        started: started_tx,
        finished: finished_tx,
        release: release.clone(),
        next_id: AtomicUsize::new(0),
    });
    (
        Arc::new(ConnectionProbeService::new(backend)),
        started_rx,
        finished_rx,
        release,
    )
}

/// Connect the real service to the existing read-only panel fixture. Once the storage receives a write operation, the regression will fail.
fn install_probe_service(
    panel: &Entity<ConnectionsPanel>,
    visual: &mut VisualTestContext,
    service: Arc<ConnectionProbeService>,
) {
    update_panel(panel, visual, move |panel, _, _| {
        panel.probe_service = Some(service);
    });
}

/// Create a detectable SSH draft by using the production input entity. Do not open any sockets, and do not access user directories.
fn configure_ssh_editor(
    panel: &Entity<ConnectionsPanel>,
    visual: &mut VisualTestContext,
    create_new: bool,
    name: &str,
    host: &str,
    authentication_mode: HostAuthenticationMode,
    private_key: Option<&str>,
) {
    let name = name.to_owned();
    let host = host.to_owned();
    let private_key = private_key.map(str::to_owned);
    update_panel(panel, visual, move |panel, window, cx| {
        if create_new {
            panel.begin_create_host(window, cx);
        }
        panel.set_authentication_mode(authentication_mode, window, cx);
        if private_key.is_some() {
            panel
                .editor
                .as_mut()
                .unwrap()
                .select_private_key_input_mode(
                    super::super::super::form::PrivateKeyInputMode::Paste,
                    window,
                    cx,
                );
        }
        let editor = panel.editor.as_ref().expect("SSH 编辑器已打开");
        editor
            .inputs
            .name
            .update(cx, |input, cx| input.replace_all(name, window, cx));
        editor
            .inputs
            .host
            .update(cx, |input, cx| input.replace_all(host, window, cx));
        editor.inputs.username.update(cx, |input, cx| {
            input.replace_all("fixture-user", window, cx)
        });
        if let Some(private_key) = private_key {
            editor.inputs.private_key.update(cx, |state, cx| {
                state.set_value(private_key, window, cx);
            });
        }
    });
}

/// Use the original button to trigger the test or cancel it, to avoid bypassing the disabled, busy, and click distribution rules of the control.
/// @author kongweiguang
fn click_probe_action(visual: &mut VisualTestContext) {
    let bounds = visual.update(|window, _| {
        gpui_kit::base::test_support::snapshots(window)
            .into_iter()
            .find(|item| {
                item.path()
                    .iter()
                    .any(|id| id == &gpui_kit::ElementId::from("connections-editor-probe"))
            })
            .expect("生产测试按钮必须始终使用稳定标识")
            .bounds()
    });
    visual.simulate_click(bounds.center(), Default::default());
    draw(visual);
}

/// Click the “Production Test” button to start the backend process, and wait for the actual requests to reach the controlled boundary.
/// @author kongweiguang
fn start_probe(
    runtime: &Runtime,
    _panel: &Entity<ConnectionsPanel>,
    visual: &mut VisualTestContext,
    started: &mut mpsc::UnboundedReceiver<ProbeStarted>,
) -> ProbeStarted {
    click_probe_action(visual);
    pump_runtime(runtime, visual);
    runtime.block_on(async {
        tokio::time::timeout(Duration::from_secs(2), started.recv())
            .await
            .expect("连接测试应到达注入的后端")
            .expect("测试观察通道保持打开")
    })
}

/// The test does not involve platform frame cycles. It explicitly delivers subsequent frames for errors in focus and ScrollAnchor, thereby avoiding only verifying the old focus.
/// @author kongweiguang
fn settle_validation_focus(visual: &mut VisualTestContext) {
    draw(visual);
    for _ in 0..2 {
        visual.update(|window, cx| window.simulate_next_frame(cx));
        draw(visual);
    }
}

/// It is important to choose an empty file as the source of the key. Do not use any old Vault private keys in this process. The same validation mechanism must be applied to both the “Test” and “Save” buttons. When switching back to the paste option, the previous values can still be retained.
/// @author kongweiguang
#[gpui_kit::test]
fn empty_file_source_blocks_probe_and_save_without_clearing_saved_key(app: &mut TestAppContext) {
    use super::super::super::form::{HostEditorField, PrivateKeyInputMode};
    use gpui_kit::Focusable as _;
    use kerminal_domain::connections::CredentialRef;

    for protocol in [RemoteProtocol::Ssh, RemoteProtocol::Sftp] {
        let mut host = existing_host();
        host.protocol = protocol;
        host.authentication_mode = HostAuthenticationMode::PrivateKey;
        let saved = SshAuthentication::PrivateKey {
            path: None,
            secret: Some(CredentialRef::new("fixture-saved-private-key").unwrap()),
            passphrase: None,
        };
        host.authentication = Some(saved.clone());
        let id = host.id.clone();
        let (runtime, panel, visual) = fixture(app, vec![host], Vec::new());
        let (service, mut started, mut finished, release) = gated_probe_service();
        install_probe_service(&panel, visual, service);
        update_panel(&panel, visual, |panel, window, cx| {
            panel.edit_host(&id, window, cx);
            panel
                .editor
                .as_mut()
                .unwrap()
                .select_private_key_input_mode(PrivateKeyInputMode::File, window, cx);
            let focus = panel
                .editor
                .as_ref()
                .unwrap()
                .inputs
                .username
                .read(cx)
                .focus_handle(cx);
            window.focus(&focus, cx);
        });
        click_probe_action(visual);
        let save = visual.debug_bounds("connections-editor-save").unwrap();
        visual.simulate_click(save.center(), Default::default());
        draw(visual);
        pump_runtime(&runtime, visual);
        settle_validation_focus(visual);
        assert!(matches!(
            started.try_recv(),
            Err(mpsc::error::TryRecvError::Empty)
        ));
        update_panel(&panel, visual, |panel, window, cx| {
            assert!(!panel.saving && !panel.probe_running);
            let editor = panel.editor.as_mut().unwrap();
            assert_eq!(
                editor.validation_issue.as_ref().unwrap().field,
                HostEditorField::PrivateKey
            );
            assert!(
                editor.private_key_focus_handle(cx).is_focused(window),
                "私钥来源 {:?}：应聚焦 {:?}，实际 {:?}",
                editor.private_key_input_mode,
                editor.private_key_focus_handle(cx),
                window.focused(cx)
            );
            assert!(editor.credential_changes(cx).is_empty());
            assert_eq!(
                editor.original.as_ref().unwrap().authentication,
                Some(saved.clone())
            );
            editor.select_private_key_input_mode(PrivateKeyInputMode::Paste, window, cx);
            assert_eq!(
                editor.to_draft(&[], cx).unwrap().authentication,
                Some(saved.clone())
            );
        });
        let probe = start_probe(&runtime, &panel, visual, &mut started);
        assert_eq!(
            probe.credential_count, 0,
            "继续使用旧引用，不创建临时替换材料"
        );
        assert!(!probe.private_key_reference_is_ephemeral);
        release_probe(&runtime, visual, &release, &mut finished, probe.id);
    }
}

/// Memory credential parser: Used for the UI to display the controlled plaintext returned from regression testing, without touching the actual Vault files.
/// @author kongweiguang
struct StaticCredentialResolver {
    entries:
        std::collections::HashMap<String, kerminal_application::connections::ResolvedCredential>,
}

impl kerminal_application::connections::CredentialResolver for StaticCredentialResolver {
    fn resolve<'a, 'b, 'c, 'f>(
        &'a self,
        reference: &'b kerminal_domain::connections::CredentialRef,
        cancel: &'c CancellationToken,
    ) -> Pin<
        Box<
            dyn Future<Output = AppResult<kerminal_application::connections::ResolvedCredential>>
                + Send
                + 'f,
        >,
    >
    where
        'a: 'f,
        'b: 'f,
        'c: 'f,
        Self: 'f,
    {
        Box::pin(async move {
            if cancel.is_cancelled() {
                return Err(AppError::cancelled("测试凭据解析已取消"));
            }
            match self.entries.get(reference.as_str()) {
                Some(kerminal_application::connections::ResolvedCredential::Password(value)) => Ok(
                    kerminal_application::connections::ResolvedCredential::Password(value.clone()),
                ),
                Some(kerminal_application::connections::ResolvedCredential::KeyPassphrase(
                    value,
                )) => Ok(
                    kerminal_application::connections::ResolvedCredential::KeyPassphrase(
                        value.clone(),
                    ),
                ),
                Some(kerminal_application::connections::ResolvedCredential::PrivateKey(value)) => {
                    Ok(
                        kerminal_application::connections::ResolvedCredential::PrivateKey(
                            value.clone(),
                        ),
                    )
                }
                None => Err(AppError::not_found("测试凭据缺失")),
            }
        })
    }
}

/// In cases where both sources of historical data are cleared, or when the private key text is copied and removed from the vault, users must manually provide the correct text or select a new file. Hidden paths cannot bypass these original sources.
/// @author kongweiguang
#[gpui_kit::test]
fn pasted_key_does_not_fall_back_to_hidden_file_after_clear_or_duplicate(app: &mut TestAppContext) {
    use super::super::super::form::{HostEditorField, PrivateKeyInputMode};
    use kerminal_application::connections::ResolvedCredential;
    use kerminal_domain::connections::CredentialRef;
    use zeroize::Zeroizing;

    for (protocol, duplicate) in [
        (RemoteProtocol::Ssh, false),
        (RemoteProtocol::Sftp, false),
        (RemoteProtocol::Ssh, true),
        (RemoteProtocol::Sftp, true),
    ] {
        let mut host = existing_host();
        host.protocol = protocol;
        host.authentication_mode = HostAuthenticationMode::PrivateKey;
        let saved_ref = CredentialRef::new("fixture-saved-private-key").unwrap();
        let saved = SshAuthentication::PrivateKey {
            path: Some("historical-private-key".into()),
            secret: Some(saved_ref.clone()),
            passphrase: None,
        };
        host.authentication = Some(saved.clone());
        let id = host.id.clone();
        let resolver = Arc::new(StaticCredentialResolver {
            entries: std::collections::HashMap::from([(
                saved_ref.as_str().to_owned(),
                ResolvedCredential::PrivateKey(Zeroizing::new(
                    PASTED_PRIVATE_KEY.as_bytes().to_vec(),
                )),
            )]),
        });
        let (runtime, panel, visual) =
            fixture_with_credential_resolver(app, vec![host], Vec::new(), resolver);
        visual.simulate_resize(gpui_kit::size(gpui_kit::px(1200.), gpui_kit::px(1200.)));
        let (service, mut started, mut finished, release) = gated_probe_service();
        install_probe_service(&panel, visual, service);
        update_panel(&panel, visual, |panel, window, cx| {
            if duplicate {
                panel.duplicate_saved_host(&id, window, cx);
            } else {
                panel.edit_host(&id, window, cx);
            }
            assert_eq!(
                panel.editor.as_ref().unwrap().private_key_input_mode,
                PrivateKeyInputMode::Paste
            );
        });
        pump_runtime(&runtime, visual);
        draw(visual);
        if !duplicate {
            update_panel(&panel, visual, |panel, window, cx| {
                let editor = panel.editor.as_ref().unwrap();
                assert_eq!(
                    editor.inputs.private_key.read(cx).value().as_ref(),
                    PASTED_PRIVATE_KEY
                );
                assert!(!editor.is_dirty(cx));
                editor
                    .inputs
                    .private_key
                    .update(cx, |state, cx| state.set_value("", window, cx));
            });
            draw(visual);
        }
        click_probe_action(visual);
        let save = visual.debug_bounds("connections-editor-save").unwrap();
        visual.simulate_click(save.center(), Default::default());
        draw(visual);
        pump_runtime(&runtime, visual);
        settle_validation_focus(visual);
        assert!(matches!(
            started.try_recv(),
            Err(mpsc::error::TryRecvError::Empty)
        ));
        update_panel(&panel, visual, |panel, window, cx| {
            assert!(!panel.saving && !panel.probe_running);
            let editor = panel.editor.as_ref().unwrap();
            assert_eq!(
                editor.validation_issue.as_ref().unwrap().field,
                HostEditorField::PrivateKey
            );
            assert!(
                editor.private_key_focus_handle(cx).is_focused(window),
                "私钥来源 {:?}：应聚焦 {:?}，实际 {:?}",
                editor.private_key_input_mode,
                editor.private_key_focus_handle(cx),
                window.focused(cx)
            );
            assert_eq!(
                editor
                    .original
                    .as_ref()
                    .map(|host| host.authentication.clone()),
                (!duplicate).then(|| Some(saved.clone()))
            );
        });
        update_panel(&panel, visual, |panel, window, cx| {
            let editor = panel.editor.as_mut().unwrap();
            if duplicate {
                editor.select_private_key_input_mode(PrivateKeyInputMode::File, window, cx);
            } else {
                editor.inputs.private_key.update(cx, |state, cx| {
                    state.set_value(PASTED_PRIVATE_KEY, window, cx)
                });
            }
            assert!(editor.credential_changes(cx).is_empty());
            assert_eq!(
                editor.to_draft(&[], cx).unwrap().authentication,
                if duplicate {
                    Some(SshAuthentication::PrivateKey {
                        path: Some("historical-private-key".into()),
                        secret: None,
                        passphrase: None,
                    })
                } else {
                    Some(saved.clone())
                }
            );
        });
        let probe = start_probe(&runtime, &panel, visual, &mut started);
        assert_eq!(probe.credential_count, 0);
        assert!(!probe.private_key_reference_is_ephemeral);
        release_probe(&runtime, visual, &release, &mut finished, probe.id);
    }
}

/// When editing RDP, SSH passwords, private key credentials, proxy passwords, and jump server
/// passwords, all values are displayed in the mask box. The “clear” button is not shown. If no
/// changes are made, the status remains unchanged. “Clear” and “Replace” actions are used to delete
/// or overwrite the values respectively.
/// @author kongweiguang
#[gpui_kit::test]
fn host_editor_echoes_all_saved_passwords_without_clear_buttons(app: &mut TestAppContext) {
    use kerminal_application::connections::{
        ResolvedCredential,
        management::{HostCredentialChange, HostCredentialSlot, ManagedJumpHost},
    };
    use kerminal_domain::connections::{CredentialRef, HostEndpoint, ProxyProfile, ProxyProtocol};
    use zeroize::Zeroizing;

    let rdp_ref = CredentialRef::new("fixture-rdp-pass").unwrap();
    let ssh_ref = CredentialRef::new("fixture-ssh-pass").unwrap();
    let proxy_ref = CredentialRef::new("fixture-proxy-pass").unwrap();
    let jump_pass_ref = CredentialRef::new("fixture-jump-pass").unwrap();
    let jump_phrase_ref = CredentialRef::new("fixture-jump-phrase").unwrap();

    let mut rdp_host = existing_host();
    rdp_host.id = HostId::parse("host-rdp-echo").unwrap();
    rdp_host.protocol = RemoteProtocol::Rdp;
    rdp_host.authentication = None;
    rdp_host.authentication_mode = HostAuthenticationMode::Password;
    rdp_host.rdp_password = Some(rdp_ref.clone());

    let mut ssh_host = existing_host();
    ssh_host.id = HostId::parse("host-ssh-echo").unwrap();
    ssh_host.protocol = RemoteProtocol::Ssh;
    ssh_host.authentication_mode = HostAuthenticationMode::Password;
    ssh_host.authentication = Some(SshAuthentication::Password {
        secret: ssh_ref.clone(),
    });
    ssh_host.route.proxy = Some(ProxyProfile {
        protocol: ProxyProtocol::Socks5,
        endpoint: HostEndpoint {
            host: "proxy.example".to_owned(),
            port: 1080,
            username: "proxy-user".to_owned(),
        },
        password: Some(proxy_ref.clone()),
    });
    ssh_host.route.jump_hosts = vec![
        ManagedJumpHost {
            name: "Jump 1".to_owned(),
            endpoint: HostEndpoint {
                host: "jump1.example".to_owned(),
                port: 22,
                username: "jump-user".to_owned(),
            },
            authentication_mode: HostAuthenticationMode::Password,
            authentication: Some(SshAuthentication::Password {
                secret: jump_pass_ref.clone(),
            }),
        },
        ManagedJumpHost {
            name: "Jump 2".to_owned(),
            endpoint: HostEndpoint {
                host: "jump2.example".to_owned(),
                port: 22,
                username: "jump-key".to_owned(),
            },
            authentication_mode: HostAuthenticationMode::PrivateKey,
            authentication: Some(SshAuthentication::PrivateKey {
                path: Some("~/.ssh/id_ed25519".into()),
                secret: None,
                passphrase: Some(jump_phrase_ref.clone()),
            }),
        },
    ];

    let resolver = Arc::new(StaticCredentialResolver {
        entries: std::collections::HashMap::from([
            (
                rdp_ref.as_str().to_owned(),
                ResolvedCredential::Password(Zeroizing::new("rdp-secret-123".to_owned())),
            ),
            (
                ssh_ref.as_str().to_owned(),
                ResolvedCredential::Password(Zeroizing::new("ssh-secret-456".to_owned())),
            ),
            (
                proxy_ref.as_str().to_owned(),
                ResolvedCredential::Password(Zeroizing::new("proxy-secret-789".to_owned())),
            ),
            (
                jump_pass_ref.as_str().to_owned(),
                ResolvedCredential::Password(Zeroizing::new("jump-secret-abc".to_owned())),
            ),
            (
                jump_phrase_ref.as_str().to_owned(),
                ResolvedCredential::KeyPassphrase(Zeroizing::new("jump-phrase-def".to_owned())),
            ),
        ]),
    });

    let rdp_id = rdp_host.id.clone();
    let ssh_id = ssh_host.id.clone();
    let (runtime, panel, visual) =
        fixture_with_credential_resolver(app, vec![rdp_host, ssh_host], Vec::new(), resolver);
    visual.simulate_resize(gpui_kit::size(gpui_kit::px(1200.), gpui_kit::px(900.)));

    // 1. Verify that the RDP password prompt is enabled, and there is no “Clear” button. Then click “Clear” to complete the submission.
    update_panel(&panel, visual, |panel, window, cx| {
        panel.edit_host(&rdp_id, window, cx);
    });
    pump_runtime(&runtime, visual);
    draw(visual);
    let rdp_labels: Vec<String> = visual.update(|window, _| {
        gpui_kit::base::test_support::snapshots(window)
            .into_iter()
            .filter_map(|item| item.label().map(str::to_owned))
            .collect()
    });
    assert!(
        !rdp_labels
            .iter()
            .any(|label| label.contains("清除已保存") || label.contains("Clear saved")),
        "RDP 编辑表单不应出现清除已保存密码按钮：{rdp_labels:?}"
    );
    update_panel(&panel, visual, |panel, window, cx| {
        let editor = panel.editor.as_mut().unwrap();
        assert_eq!(
            editor.inputs.secret.read(cx).value().as_ref(),
            "rdp-secret-123"
        );
        assert!(!editor.is_dirty(cx));
        assert!(editor.credential_changes(cx).is_empty());

        editor
            .inputs
            .secret
            .update(cx, |state, cx| state.set_value("", window, cx));
        assert!(editor.is_dirty(cx));
        assert!(matches!(
            editor.credential_changes(cx).as_slice(),
            [HostCredentialChange::Clear {
                slot: HostCredentialSlot::RdpPassword
            }]
        ));
    });

    // 2. Verified that the SSH target password, proxy password, and bastion password/password are all displayed properly. There is no option to clear them.
    update_panel(&panel, visual, |panel, window, cx| {
        panel.close_unified_editor(window, cx);
        panel.edit_host(&ssh_id, window, cx);
    });
    pump_runtime(&runtime, visual);
    draw(visual);
    let ssh_labels: Vec<String> = visual.update(|window, _| {
        gpui_kit::base::test_support::snapshots(window)
            .into_iter()
            .filter_map(|item| item.label().map(str::to_owned))
            .collect()
    });
    assert!(
        !ssh_labels
            .iter()
            .any(|label| label.contains("清除已保存") || label.contains("Clear saved")),
        "SSH 编辑表单不应出现清除已保存密码按钮：{ssh_labels:?}"
    );
    update_panel(&panel, visual, |panel, window, cx| {
        let editor = panel.editor.as_mut().unwrap();
        assert_eq!(
            editor.inputs.secret.read(cx).value().as_ref(),
            "ssh-secret-456"
        );
        assert_eq!(
            editor.inputs.proxy_password.read(cx).value().as_ref(),
            "proxy-secret-789"
        );
        assert_eq!(
            editor.jumps[0].secret.read(cx).value().as_ref(),
            "jump-secret-abc"
        );
        assert_eq!(
            editor.jumps[1].passphrase.read(cx).value().as_ref(),
            "jump-phrase-def"
        );
        assert!(!editor.is_dirty(cx));
        assert!(editor.credential_changes(cx).is_empty());

        editor.inputs.secret.update(cx, |state, cx| {
            state.set_value("ssh-secret-new", window, cx)
        });
        editor
            .inputs
            .proxy_password
            .update(cx, |state, cx| state.set_value("", window, cx));
        editor.jumps[0].secret.update(cx, |state, cx| {
            state.set_value("jump-secret-new", window, cx)
        });
        editor.jumps[1]
            .passphrase
            .update(cx, |state, cx| state.set_value("", window, cx));
        assert!(editor.is_dirty(cx));
        let changes = editor.credential_changes(cx);
        assert!(changes.iter().any(|change| matches!(
            change,
            HostCredentialChange::Replace {
                slot: HostCredentialSlot::TargetPassword,
                ..
            }
        )));
        assert!(changes.iter().any(|change| matches!(
            change,
            HostCredentialChange::Clear {
                slot: HostCredentialSlot::ProxyPassword
            }
        )));
        assert!(changes.iter().any(|change| matches!(
            change,
            HostCredentialChange::Replace {
                slot: HostCredentialSlot::JumpPassword(0),
                ..
            }
        )));
        assert!(changes.iter().any(|change| matches!(
            change,
            HostCredentialChange::Clear {
                slot: HostCredentialSlot::JumpKeyPassphrase(1)
            }
        )));
    });
}

/// The three actions in the bottom bar share the same size. During detection, only local states are replaced; editing will cancel the old requests, and late successes cannot be restored.
/// @author kongweiguang
#[gpui_kit::test]
fn pending_probe_keeps_form_stable_and_input_edits_cancel_old_result(app: &mut TestAppContext) {
    let (runtime, panel, visual) = fixture(app, Vec::new(), Vec::new());
    let (service, mut started, mut finished, release) = gated_probe_service();
    install_probe_service(&panel, visual, service);
    configure_ssh_editor(
        &panel,
        visual,
        true,
        "stable",
        "stable.example.test",
        HostAuthenticationMode::Agent,
        None,
    );
    update_panel(&panel, visual, |panel, window, cx| {
        panel.select_editor_section(HostEditorSection::Network, window, cx);
    });
    let before = visual.update(|_, app| {
        let editor = panel.read(app).editor.as_ref().unwrap();
        (
            editor.inputs.keepalive.entity_id(),
            editor.scroll_handle.offset(),
        )
    });
    let save_bounds = visual
        .debug_bounds("connections-editor-save")
        .expect("保存按钮可见");
    let cancel_bounds = visual
        .debug_bounds("connections-editor-footer-cancel")
        .expect("取消按钮可见");
    let probe_bounds = visual
        .debug_bounds("connections-editor-probe")
        .expect("测试按钮可见");
    assert_eq!(save_bounds.size, cancel_bounds.size);
    assert_eq!(save_bounds.size, probe_bounds.size);
    let viewport_bounds = visual
        .debug_bounds("connections-editor-viewport")
        .expect("正文视口可见");
    let probe = start_probe(&runtime, &panel, visual, &mut started);
    visual.update(|_, app| {
        let panel = panel.read(app);
        let editor = panel.editor.as_ref().unwrap();
        assert!(panel.probe_running);
        assert!(
            !panel.host_editor_fields_disabled(),
            "测试不应使整张表单变灰"
        );
        assert_eq!(editor.section, HostEditorSection::Network);
        assert_eq!(editor.inputs.keepalive.entity_id(), before.0);
        assert_eq!(editor.scroll_handle.offset(), before.1);
    });
    assert_eq!(
        visual.debug_bounds("connections-editor-save"),
        Some(save_bounds)
    );
    assert_eq!(
        visual.debug_bounds("connections-editor-probe"),
        Some(probe_bounds)
    );
    assert_eq!(
        visual.debug_bounds("connections-editor-footer-cancel"),
        Some(cancel_bounds)
    );
    assert_eq!(
        visual.debug_bounds("connections-editor-viewport"),
        Some(viewport_bounds)
    );
    update_panel(&panel, visual, |panel, window, cx| {
        panel
            .editor
            .as_ref()
            .unwrap()
            .inputs
            .keepalive
            .update(cx, |input, cx| input.replace_all("45", window, cx));
    });
    assert!(probe.cancellation.is_cancelled());
    release_probe(&runtime, visual, &release, &mut finished, probe.id);
    visual.update(|_, app| {
        let panel = panel.read(app);
        let editor = panel.editor.as_ref().unwrap();
        assert_eq!(editor.inputs.keepalive.read(app).value().as_str(), "45");
        assert!(!panel.probe_running);
        assert!(panel.probe_outcome.is_none());
        assert!(panel.probe_error.is_none());
    });
    assert_eq!(
        visual.debug_bounds("connections-editor-save"),
        Some(save_bounds)
    );
    assert_eq!(
        visual.debug_bounds("connections-editor-viewport"),
        Some(viewport_bounds)
    );
}

/// The additional jumpers also need to cause the test to fail. The rearrangement ensures that both the input entities and the ownership of the credentials are moved along with them.
/// @author kongweiguang
#[gpui_kit::test]
fn added_jump_input_invalidates_probe_and_reorder_keeps_identity(app: &mut TestAppContext) {
    let (runtime, panel, visual) = fixture(app, Vec::new(), Vec::new());
    let (service, mut started, mut finished, release) = gated_probe_service();
    install_probe_service(&panel, visual, service);
    configure_ssh_editor(
        &panel,
        visual,
        true,
        "jump draft",
        "target.example.test",
        HostAuthenticationMode::Agent,
        None,
    );
    update_panel(&panel, visual, |panel, window, cx| {
        for index in 0..2 {
            panel.add_jump(window, cx);
            let jump = &panel.editor.as_ref().unwrap().jumps[index];
            jump.host.update(cx, |input, cx| {
                input.replace_all(format!("jump-{index}.example.test"), window, cx)
            });
            jump.username.update(cx, |input, cx| {
                input.replace_all("fixture-user", window, cx)
            });
        }
    });
    let first = visual.update(|_, app| {
        panel.read(app).editor.as_ref().unwrap().jumps[0]
            .host
            .entity_id()
    });
    let probe = start_probe(&runtime, &panel, visual, &mut started);
    update_panel(&panel, visual, |panel, window, cx| {
        panel.editor.as_ref().unwrap().jumps[0]
            .host
            .update(cx, |input, cx| {
                input.replace_all("edited.example.test", window, cx)
            });
    });
    assert!(
        probe.cancellation.is_cancelled(),
        "新增跳板的输入变化也必须取消旧测试"
    );
    release_probe(&runtime, visual, &release, &mut finished, probe.id);
    update_panel(&panel, visual, |panel, window, cx| {
        panel.move_jump(0, false, window, cx)
    });
    visual.update(|_, app| {
        let panel = panel.read(app);
        let editor = panel.editor.as_ref().unwrap();
        assert_eq!(editor.jumps[1].host.entity_id(), first);
        assert_eq!(
            editor.jumps[1].host.read(app).value().as_str(),
            "edited.example.test"
        );
        assert!(panel.probe_outcome.is_none());
    });
}

/// Wait for the adapter that has been explicitly allowed to finish processing, then pump the GPUI queue to verify the actual panel callbacks.
fn release_probe(
    runtime: &Runtime,
    visual: &mut VisualTestContext,
    release: &Semaphore,
    finished: &mut mpsc::UnboundedReceiver<usize>,
    expected_id: usize,
) {
    release.add_permits(1);
    let finished_id = runtime.block_on(async {
        tokio::time::timeout(Duration::from_secs(2), finished.recv())
            .await
            .expect("受控 probe 应按测试放行完成")
            .expect("测试完成通道保持打开")
    });
    assert_eq!(finished_id, expected_id);
    pump_runtime(runtime, visual);
}

/// When the cancel operation is performed and the draft is closed and reopened again, the old successful notification message should not affect the status of the new editor or its pending status.
#[gpui_kit::test]
fn canceled_closed_probe_receipt_cannot_mutate_reopened_editor(app: &mut TestAppContext) {
    let (runtime, panel, visual) = fixture(app, Vec::new(), Vec::new());
    let (service, mut started, mut finished, release) = gated_probe_service();
    install_probe_service(&panel, visual, service);
    configure_ssh_editor(
        &panel,
        visual,
        true,
        "cancel draft",
        "cancel.example.test",
        HostAuthenticationMode::Agent,
        None,
    );

    let cancelled = start_probe(&runtime, &panel, visual, &mut started);
    click_probe_action(visual);
    assert!(cancelled.cancellation.is_cancelled());
    visual.update(|_, app| {
        let panel = panel.read(app);
        assert!(!panel.probe_running);
        assert!(panel.probe_cancelled);
        assert!(panel.probe_error.is_none());
        assert!(panel.probe_outcome.is_none());
    });
    update_panel(&panel, visual, |panel, window, cx| {
        panel.cancel_editor(window, cx);
    });
    visual.update(|_, app| assert!(panel.read(app).pending_editor_discard));
    update_panel(&panel, visual, |panel, window, cx| {
        panel.confirm_discard_editor(window, cx);
    });
    visual.update(|_, app| {
        let panel = panel.read(app);
        assert!(panel.editor.is_none(), "确认关闭应销毁原 SSH 草稿");
        assert!(!panel.editor_open());
    });

    configure_ssh_editor(
        &panel,
        visual,
        true,
        "new draft",
        "new.example.test",
        HostAuthenticationMode::Agent,
        None,
    );
    let current = start_probe(&runtime, &panel, visual, &mut started);
    assert!(cancelled.cancellation.is_cancelled());
    assert_ne!(cancelled.id, current.id);

    release_probe(&runtime, visual, &release, &mut finished, cancelled.id);
    visual.update(|_, app| {
        let panel = panel.read(app);
        let editor = panel.editor.as_ref().expect("新 SSH 草稿仍打开");
        assert_eq!(
            editor.inputs.host.read(app).value().as_str(),
            "new.example.test"
        );
        assert!(panel.probe_running, "旧成功回执不能结束新 probe");
        assert!(panel.probe_error.is_none());
        assert!(panel.probe_outcome.is_none());
    });

    release_probe(&runtime, visual, &release, &mut finished, current.id);
    visual.update(|_, app| {
        let panel = panel.read(app);
        assert!(!panel.probe_running);
        assert_eq!(
            panel.probe_outcome,
            Some(ConnectionProbeOutcome::Verified(
                ProbeVerificationLevel::SshAuthenticated,
            ))
        );
    });
}

/// The actual input provided in multiple Textarea fields is converted into one-time private key materials through the production form and the application probe service. These keys are not stored on the host’s storage paths.
#[gpui_kit::test]
fn pasted_private_key_textarea_reaches_ephemeral_probe_without_host_write(
    app: &mut TestAppContext,
) {
    let (runtime, panel, visual) = fixture(app, Vec::new(), Vec::new());
    let (service, mut started, mut finished, release) = gated_probe_service();
    install_probe_service(&panel, visual, service);
    configure_ssh_editor(
        &panel,
        visual,
        true,
        "pasted key draft",
        "key.example.test",
        HostAuthenticationMode::PrivateKey,
        Some(PASTED_PRIVATE_KEY),
    );
    let private_key_input = visual.update(|_, app| {
        panel
            .read(app)
            .editor
            .as_ref()
            .expect("SSH 编辑器已打开")
            .inputs
            .private_key
            .clone()
    });

    let probe = start_probe(&runtime, &panel, visual, &mut started);
    assert_eq!(probe.endpoint_host, "key.example.test");
    assert!(
        probe.private_key_matches,
        "textarea 私钥正文应进入 probe material"
    );
    assert!(probe.private_key_reference_is_ephemeral);
    assert!(probe.authentication_reference_matches);
    assert_eq!(probe.credential_count, 1);
    assert!(probe.credential_debug_redacts_material);
    visual.update(|_, app| {
        let panel = panel.read(app);
        assert!(!panel.saving, "测试连接不得启动主机保存事务");
        assert!(panel.pending_host_save_recovery.is_none());
        assert!(!panel.save_outcome_unknown);
    });

    release_probe(&runtime, visual, &release, &mut finished, probe.id);
    visual.update(|_, app| {
        let panel = panel.read(app);
        assert_eq!(
            panel.probe_outcome,
            Some(ConnectionProbeOutcome::Verified(
                ProbeVerificationLevel::SshAuthenticated,
            ))
        );
        assert!(!panel.saving);
    });

    update_panel(&panel, visual, |panel, window, cx| {
        panel.cancel_editor(window, cx);
    });
    update_panel(&panel, visual, |panel, window, cx| {
        panel.confirm_discard_editor(window, cx);
    });
    visual.update(|_, app| {
        assert!(private_key_input.read(app).value().is_empty());
        let panel = panel.read(app);
        assert!(panel.editor.is_none());
        assert!(panel.pending_host_save_recovery.is_none());
    });
}
