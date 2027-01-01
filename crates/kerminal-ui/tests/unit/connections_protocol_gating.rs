//! The disabled protocol is activated directly within the connection panel, along with the creation of new form entries.
//!
//! These entries do not go through Root’s ConnectRequested process. Therefore, it is necessary to check and enable the freeze view at this level.
//!
//! @author kongweiguang

use std::sync::atomic::{AtomicUsize, Ordering};

use async_trait::async_trait;
use kerminal_application::{
    AppError,
    connections::{
        CredentialResolver, HostConnectionRepository, RdpLaunchReceipt, RdpLaunchService,
        RdpLaunchTarget, RdpPlatformLauncher, ResolvedCredential,
    },
    plugins::{
        HostTypeDescriptor, HostTypeId, PluginDescriptor, PluginId, PluginRegistry,
        PluginRegistryBuilder,
    },
};
use kerminal_domain::connections::{CredentialRef, HostConnectionProfile, RemoteProtocol};
use tokio_util::sync::CancellationToken;

use crate::features::connections::ConnectionsEvent;

use super::*;

/// This configuration only applies to frozen directories of the specified host type. All other built-in host types remain permanently enabled using `kerminal`.
///
/// The core built-in provider cannot be disabled. During testing, the protocol’s host types will be
/// assigned to the default disabled external testing provider. As a result, `host_type_enabled`
/// will return `false`, while the complete host type declaration remains intact.
///
/// @author kongweiguang
fn registry_disabling(units: &[&str]) -> Arc<PluginRegistry> {
    let mut builder = PluginRegistryBuilder::new();
    let kerminal = PluginId::new("kerminal").expect("测试提供方 ID 应合法");
    let disabled_provider = PluginId::new("test.disabled").expect("停用提供方 ID 应合法");
    builder.register_provider(PluginDescriptor::builtin(
        kerminal.clone(),
        "Kerminal",
        false,
    ));
    builder.register_provider(PluginDescriptor::new(
        disabled_provider.clone(),
        "Disabled",
        false,
    ));
    for (kind, name) in [
        ("local", "Local"),
        ("ssh", "SSH"),
        ("sftp", "SFTP"),
        ("telnet", "Telnet"),
        ("serial", "Serial"),
        ("rdp", "RDP"),
    ] {
        let legacy_unit = format!("kerminal.{kind}");
        let provider = if units.contains(&legacy_unit.as_str()) || units.contains(&kind) {
            disabled_provider.clone()
        } else {
            kerminal.clone()
        };
        builder.register_host_type(HostTypeDescriptor::new(
            HostTypeId::new(format!("host.{kind}")).expect("测试主机类型 ID 应合法"),
            provider,
            kind,
            name,
            None,
        ));
    }
    Arc::new(builder.freeze().expect("测试目录应可冻结"))
}

/// It is only accumulated when actually called. The gate regression proves that disabling RDP does not create any startup requests.
struct CountingRdpLauncher(Arc<AtomicUsize>);

#[async_trait]
impl RdpPlatformLauncher for CountingRdpLauncher {
    async fn launch(
        &self,
        _: RdpLaunchTarget,
        _: CancellationToken,
    ) -> AppResult<RdpLaunchReceipt> {
        self.0.fetch_add(1, Ordering::SeqCst);
        Err(AppError::infrastructure("禁用 RDP 时平台启动器不得被调用"))
    }
}

/// Before starting the process, reading the host information should also be prevented by the gate. The counting mechanism allows the test to distinguish between situations where the system is not started and those where the reading fails after starting the process.
struct CountingHostConnections(Arc<AtomicUsize>);

#[async_trait]
impl HostConnectionRepository for CountingHostConnections {
    async fn load(&self, _: &HostId) -> AppResult<HostConnectionProfile> {
        self.0.fetch_add(1, Ordering::SeqCst);
        Err(AppError::infrastructure("禁用 RDP 时不应读取连接主机"))
    }
}

/// The disabled path does not require credential resolution; the fact that it is actually called indicates that the gate was triggered too late.
struct UnusedCredentialResolver;

#[async_trait]
impl CredentialResolver for UnusedCredentialResolver {
    async fn resolve(
        &self,
        _: &CredentialRef,
        _: &CancellationToken,
    ) -> AppResult<ResolvedCredential> {
        Err(AppError::infrastructure("禁用 RDP 时不应解析凭据"))
    }
}

/// If you try to copy an existing host that is blocked from using certain protocols, the new editor will not be able to open properly. This prevents the creation of copies that will never be able to connect to the original host.
/// @author kongweiguang
#[gpui_kit::test]
fn disabled_protocol_duplicate_is_rejected(app: &mut TestAppContext) {
    let registry = registry_disabling(&["kerminal.ssh"]);
    let host = existing_host();
    let host_id = host.id.clone();
    let (_runtime, panel, visual) =
        fixture_with_services(app, vec![host], Vec::new(), Some(registry), None);
    update_panel(&panel, visual, |panel, window, cx| {
        panel.duplicate_saved_host(&host_id, window, cx);
        assert!(panel.editor.is_none(), "禁用协议不能打开复制草稿");
        assert!(
            panel.status.as_ref().is_some_and(|status| {
                status.contains("SSH is disabled") || status.contains("SSH 已禁用")
            }),
            "复制拒绝应复用状态栏说明原因"
        );
    });
}

/// “Copy to SSH” will create a temporary SSH copy. If SSH is disabled, requests will be rejected, even if the source SFTP host is still available.
/// @author kongweiguang
#[gpui_kit::test]
fn disabled_ssh_copy_as_ssh_is_rejected(app: &mut TestAppContext) {
    let registry = registry_disabling(&["kerminal.ssh"]);
    let mut host = existing_host();
    host.protocol = RemoteProtocol::Sftp;
    host.sftp_options.enabled = true;
    let host_id = host.id.clone();
    let (_runtime, panel, visual) =
        fixture_with_services(app, vec![host], Vec::new(), Some(registry), None);
    update_panel(&panel, visual, |panel, window, cx| {
        panel.duplicate_saved_host_as_ssh(&host_id, window, cx);
        assert!(panel.editor.is_none(), "SSH 禁用不能打开转换后的草稿");
        assert!(
            panel.status.as_ref().is_some_and(|status| {
                status.contains("SSH is disabled") || status.contains("SSH 已禁用")
            }),
            "复制为 SSH 拒绝应复用状态栏"
        );
    });
}

/// After the form is opened, the protocol becomes disabled from external sources. Saving the form requires local processing; no new host IDs are assigned, and no data is written to the storage system.
/// @author kongweiguang
#[gpui_kit::test]
fn disabled_protocol_save_keeps_editor_without_persisting(app: &mut TestAppContext) {
    let registry = registry_disabling(&["kerminal.ssh"]);
    let host = existing_host();
    let host_id = host.id.clone();
    let (_runtime, panel, visual) =
        fixture_with_services(app, vec![host], Vec::new(), Some(registry), None);
    update_panel(&panel, visual, |panel, window, cx| {
        panel.edit_host(&host_id, window, cx);
        assert!(panel.editor.is_some(), "配置查看/编辑仍允许打开");
        panel.save_editor(window, cx);
        assert!(panel.editor.is_some(), "拒绝保存不得关闭原编辑器");
        assert!(!panel.saving);
        assert!(
            panel.status.as_ref().is_some_and(|status| {
                status.contains("SSH is disabled") || status.contains("SSH 已禁用")
            }),
            "保存拒绝应复用状态栏说明原因"
        );
    });
}

/// By default, new hosts are created without disabling any protocols. This ensures that the form’s initial values do not lead to unconnected transmissions.
/// @author kongweiguang
#[gpui_kit::test]
fn disabled_protocols_redirect_new_host_to_first_enabled(app: &mut TestAppContext) {
    let registry = registry_disabling(&["kerminal.ssh", "kerminal.sftp"]);
    let (_runtime, panel, visual) =
        fixture_with_services(app, Vec::new(), Vec::new(), Some(registry), None);
    update_panel(&panel, visual, |panel, window, cx| {
        assert!(panel.create_host(window, cx));
        assert_eq!(
            panel.editor.as_ref().expect("应打开新主机表单").protocol,
            RemoteProtocol::Telnet
        );
    });
}

/// When all remote protocols are disabled, no targets can be created. As a result, it’s not possible to open a form that later cannot be saved or connected to.
/// @author kongweiguang
#[gpui_kit::test]
fn all_disabled_protocols_do_not_open_the_editor(app: &mut TestAppContext) {
    let registry = registry_disabling(&[
        "kerminal.ssh",
        "kerminal.sftp",
        "kerminal.telnet",
        "kerminal.serial",
        "kerminal.rdp",
    ]);
    let (_runtime, panel, visual) =
        fixture_with_services(app, Vec::new(), Vec::new(), Some(registry), None);
    update_panel(&panel, visual, |panel, window, cx| {
        assert!(!panel.create_host(window, cx));
        assert!(panel.editor.is_none());
        assert!(
            panel.status.as_ref().is_some_and(|status| {
                status.contains("All remote protocols are disabled")
                    || status.contains("所有远端协议均已禁用")
            }),
            "全部禁用应复用状态栏说明原因"
        );
    });
}

/// When RDP is disabled, the panel should directly initiate the branch process before generating any requests or starting any processes.
/// @author kongweiguang
#[gpui_kit::test]
fn disabled_rdp_never_reaches_launcher(app: &mut TestAppContext) {
    let registry = registry_disabling(&["kerminal.rdp"]);
    let calls = Arc::new(AtomicUsize::new(0));
    let rdp = Arc::new(RdpLaunchService::new(
        Arc::new(CountingHostConnections(calls.clone())),
        Arc::new(UnusedCredentialResolver),
        Arc::new(CountingRdpLauncher(calls.clone())),
    ));
    let mut host = existing_host();
    host.protocol = RemoteProtocol::Rdp;
    host.endpoint.port = 3389;
    let host_id = host.id.clone();
    let (runtime, panel, visual) =
        fixture_with_services(app, vec![host], Vec::new(), Some(registry), Some(rdp));

    update_panel(&panel, visual, |panel, _, cx| {
        panel.select_host(host_id, cx);
        panel.connect_selected(false, cx);
        assert_eq!(
            panel.rdp_request_gate.generation(),
            0,
            "禁用协议不得生成新的 RDP 请求代次"
        );
        assert!(
            panel.status.as_ref().is_some_and(|status| {
                status.contains("RDP is disabled") || status.contains("RDP 已禁用")
            }),
            "拒绝应写入现有状态栏"
        );
    });
    pump_runtime(&runtime, visual);
    assert_eq!(
        calls.load(Ordering::SeqCst),
        0,
        "禁用 RDP 不得读取主机或调用平台启动器"
    );
}

/// When SFTP is disabled, the option to use the shared workspace must be paused within the panel.
/// No request ID is generated, and SftpSelectionReady is not sent. The Root queue can be advanced
/// to the next stage immediately, and the remote directory will not be accessed at all.
///
/// @author kongweiguang
#[gpui_kit::test]
fn disabled_sftp_selection_is_rejected_before_pending(app: &mut TestAppContext) {
    let registry = registry_disabling(&["kerminal.sftp"]);
    let mut host = existing_host();
    host.protocol = RemoteProtocol::Sftp;
    host.sftp_options.enabled = true;
    let host_id = host.id.clone();
    let (_runtime, panel, visual) =
        fixture_with_services(app, vec![host], Vec::new(), Some(registry), None);
    let events = Rc::new(RefCell::new(Vec::new()));
    let captured = events.clone();
    let subscription = visual.update(|_, app| {
        app.subscribe(&panel, move |_, event: &ConnectionsEvent, _| {
            captured.borrow_mut().push(event.clone())
        })
    });

    update_panel(&panel, visual, |panel, _, cx| {
        panel.request_sftp_selection(&host_id, "request-sftp-disabled".into(), cx);
        assert!(
            panel.sftp_selection_request_id.is_none(),
            "拒绝不得占用文件选择请求通道"
        );
    });

    let events = events.borrow();
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, ConnectionsEvent::SftpSelectionReady { .. })),
        "禁用后不得交给 Root 读取远端目录"
    );
    assert!(
        events.iter().any(|event| matches!(
            event,
            ConnectionsEvent::SftpSelectionFinished {
                message: Some(message),
                interrupted: false,
                ..
            } if message.contains("SFTP")
        )),
        "拒绝应通过原回执出口说明 SFTP 已禁用"
    );
    drop(subscription);
}

/// SFTP on the SSH host also relies on an SSH connection. Therefore, SFTP must be disabled as well.
/// This prevents the panel from adding inaccessible remote directories to the pending tasks queue.
///
/// @author kongweiguang
#[gpui_kit::test]
fn disabled_ssh_selection_on_ssh_host_is_rejected(app: &mut TestAppContext) {
    let registry = registry_disabling(&["kerminal.ssh"]);
    let host = existing_host();
    let host_id = host.id.clone();
    let (_runtime, panel, visual) =
        fixture_with_services(app, vec![host], Vec::new(), Some(registry), None);
    let events = Rc::new(RefCell::new(Vec::new()));
    let captured = events.clone();
    let subscription = visual.update(|_, app| {
        app.subscribe(&panel, move |_, event: &ConnectionsEvent, _| {
            captured.borrow_mut().push(event.clone())
        })
    });

    update_panel(&panel, visual, |panel, _, cx| {
        panel.request_sftp_selection(&host_id, "request-ssh-disabled".into(), cx);
        assert!(
            panel.sftp_selection_request_id.is_none(),
            "SSH 禁用时不得进入 pending"
        );
    });

    let events = events.borrow();
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, ConnectionsEvent::SftpSelectionReady { .. })),
        "SSH 禁用时不得创建远端目录读取"
    );
    assert!(
        events.iter().any(|event| matches!(
            event,
            ConnectionsEvent::SftpSelectionFinished {
                message: Some(message),
                interrupted: false,
                ..
            } if message.contains("SSH")
        )),
        "拒绝应通过原回执出口说明 SSH 已禁用"
    );
    drop(subscription);
}
