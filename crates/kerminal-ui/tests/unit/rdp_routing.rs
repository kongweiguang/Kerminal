//! RDP 客户端分派与单次覆盖使用真实连接面板和隔离主机目录。
//!
//! @author kongweiguang

use super::*;
use gpui_kit::TestAppContext;
use kerminal_application::connections::management::{
    HostAuthenticationMode, HostRouteSettings, HostSftpOptions, HostTerminalOptions,
    RdpDisplayOptions,
};
use kerminal_domain::{connections::HostEndpoint, preferences::ConfigRevision};
use std::{cell::RefCell, rc::Rc};

/// 构造完整但不含凭据的主机快照，避免测试触及用户配置。
fn rdp_host(id: HostId, mode: RdpClientMode) -> ManagedHost {
    ManagedHost {
        id,
        group_id: None,
        name: "test RDP".into(),
        note: None,
        protocol: RemoteProtocol::Rdp,
        endpoint: HostEndpoint {
            host: "rdp.example.test".into(),
            port: 3389,
            username: "test".into(),
        },
        authentication: None,
        authentication_mode: HostAuthenticationMode::Password,
        rdp_password: None,
        route: HostRouteSettings::default(),
        serial: None,
        tags: Vec::new(),
        sort_order: 0,
        connect_timeout_ms: 30_000,
        keepalive_interval_ms: None,
        terminal_options: HostTerminalOptions::default(),
        sftp_options: HostSftpOptions::default(),
        rdp_display: RdpDisplayOptions {
            client_mode: mode,
            ..Default::default()
        },
        created_at: "1".into(),
        updated_at: "1".into(),
        revision: ConfigRevision::from_sha256("revision".into()),
    }
}

/// 默认模式决定分派；一次覆盖不写回主机配置，也不会在外部启动器缺失时回退内置。
#[gpui_kit::test]
fn rdp_routing_saved_mode_and_temporary_override(app: &mut TestAppContext) {
    let embedded = HostId::new();
    let external = HostId::new();
    let (runtime, panel, visual) = super::connections_editor_dirty_tests::fixture(
        app,
        vec![
            rdp_host(embedded.clone(), RdpClientMode::Embedded),
            rdp_host(external.clone(), RdpClientMode::External),
        ],
        Vec::new(),
    );
    let events = Rc::new(RefCell::new(Vec::new()));
    let recorded = events.clone();
    let subscription = visual.update(|_, app| {
        app.subscribe(&panel, move |_, event: &ConnectionsEvent, _| {
            recorded.borrow_mut().push(event.clone())
        })
    });
    visual
        .update(|_, app| panel.update(app, |panel, cx| panel.request_connect_host(&embedded, cx)));
    visual.run_until_parked();
    assert!(events.borrow().iter().any(|event| matches!(event, ConnectionsEvent::RdpSessionRequested { host_id, .. } if host_id == &embedded)));
    events.borrow_mut().clear();
    visual.update(|_, app| {
        panel.update(app, |panel, cx| {
            panel.request_connect_rdp_with_mode(&embedded, RdpClientMode::External, cx);
            assert_eq!(
                panel
                    .rows
                    .iter()
                    .find(|host| host.id == embedded)
                    .expect("host")
                    .rdp_display
                    .client_mode,
                RdpClientMode::Embedded
            );
            assert!(
                panel.status.is_some(),
                "missing external launcher must be visible"
            );
        })
    });
    visual.run_until_parked();
    assert!(
        !events
            .borrow()
            .iter()
            .any(|event| matches!(event, ConnectionsEvent::RdpSessionRequested { .. }))
    );
    visual.update(|_, app| {
        panel.update(app, |panel, cx| {
            panel.request_connect_rdp_with_mode(&external, RdpClientMode::Embedded, cx);
            assert_eq!(
                panel
                    .rows
                    .iter()
                    .find(|host| host.id == external)
                    .expect("host")
                    .rdp_display
                    .client_mode,
                RdpClientMode::External
            );
        })
    });
    visual.run_until_parked();
    assert!(events.borrow().iter().any(|event| matches!(event, ConnectionsEvent::RdpSessionRequested { host_id, .. } if host_id == &external)));
    drop(subscription);
    runtime.block_on(tokio::task::yield_now());
}
