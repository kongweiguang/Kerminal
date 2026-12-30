//! 通过真实 SFTP 表单和探测弹窗验证指纹策略、首次信任和拒绝路径。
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

/// 已保存配置带有 SFTP 表单隐藏的终端选项，以便发现修改密钥策略时误清其它值的回归。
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

/// 点击实际单选控件，同时核对 SFTP 无转发开关，以及隐藏选项在保存草稿中逐项保留。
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

/// 新建协议的默认值独立，往返后必须从 SFTP 自己的缓存投影严格策略及默认终端字段。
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

/// 挑战刻意来自另一个端点，确保确认写入的是握手密钥，包含跳板时也不会误用表单地址。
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

/// 公开消息刻意不含指纹关键词，面板只能从类型化来源取得挑战。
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
    /// 固定响应队列限制实际探测次数，并验证重试也收到了原草稿的严格策略。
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
    /// 只允许走严格回读路径，避免测试把宽松检查误认为已确认。
    /// @author kongweiguang
    async fn inspect(&self, _: &HostEndpoint, _: &HostKeyIdentity) -> AppResult<HostKeyStatus> {
        panic!("严格回读不得使用宽松检查")
    }

    /// 检查端点和完整公钥，并按测试场景返回写入后的可观察状态。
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

    /// 自动覆盖路径会破坏变化密钥的拒绝语义，触达即判为失败。
    /// @author kongweiguang
    async fn record(&self, _: &HostEndpoint, _: &HostKeyIdentity) -> AppResult<()> {
        panic!("严格策略不得覆盖公钥")
    }

    /// 确认只记录握手提供的原公钥，对写入失败的场景保留可见错误原因。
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

/// 交替排空测试 UI 与单线程应用执行器，使探测、写入和重试均经过真实回调。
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

/// 发送完整按下与释放序列；gpui-component 1.2.0 聚焦的 AlertDialog 默认按钮在按键释放时激活。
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

/// 复用只读主机目录与生产测试入口，可按场景省略信任仓储并检查真实弹窗。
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

/// 用户确认和严格回读成功后才可再次握手，第二次遇到未知密钥也必须停在错误终态。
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

/// Escape、拒绝已变化的指纹和缺少仓储都应留下可见原因，且不会触发写入或重试。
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

/// 写入失败与回读不匹配都可能发生在用户已确认之后，不能据确认动作宣称成功。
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

/// 表单在确认前修改时不能写入，在写入后修改时不能重试或把旧回执写回新草稿。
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
