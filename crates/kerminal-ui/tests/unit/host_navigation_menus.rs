//! The real right-click and menu actions of the production host navigation have returned to normal. Only memory snapshots are retained in the storage.
//!
//! @author kongweiguang

use std::{cell::RefCell, rc::Rc, sync::Arc};

use async_trait::async_trait;
use gpui_kit::{
    AppContext as _, Entity, Focusable as _, MouseButton, Role, Subscription, TestAppContext,
    VisualTestContext, Window,
};
use kerminal_application::{
    AppResult, ApplicationTaskExecutor,
    connections::{
        host_types::{HostConfigurationCatalog, PluginHost, PluginHostService},
        management::{
            HostDocumentRevision, HostDraft, HostGroupDeletionReceipt, HostGroupDraft,
            HostGroupSnapshot, HostManagementRepository, HostManagementService,
        },
    },
    plugins::{
        HostTypeDescriptor, HostTypeId, PluginDescriptor, PluginId, PluginRegistry,
        PluginRegistryBuilder,
    },
    workspace::WorkspaceTargetRef,
};
use kerminal_domain::preferences::{ConfigurationMode, ConfigurationRecoveryState};
use tokio::runtime::{Builder, Runtime};

use super::super::HostNavigation;
use super::{ConfigRevision, HostGroup, HostId, HostNavigationEvent, ManagedHost, RemoteProtocol};

/// The directory only returns fixed snapshots; any write operation indicates that the menu test has exceeded its range.
struct MenuDirectory {
    rows: Vec<ManagedHost>,
    plugin_rows: Vec<PluginHost>,
    groups: Vec<HostGroup>,
}

#[async_trait]
impl HostManagementRepository for MenuDirectory {
    /// Opening the menu only generates intentions; it should not lead to persistent access to the gate.
    async fn ensure_host_writable(&self) -> AppResult<()> {
        panic!("菜单回归不得申请写入")
    }

    /// The actual navigation constructor still performs an asynchronous reload, and the data comes from the isolated snapshot.
    async fn list_hosts(&self) -> AppResult<std::sync::Arc<[ManagedHost]>> {
        Ok(std::sync::Arc::from(self.rows.clone()))
    }

    /// Read the snapshot with a stable identity, without enabling user configurations.
    async fn load_host(&self, host_id: &HostId) -> AppResult<Option<ManagedHost>> {
        Ok(self.rows.iter().find(|host| &host.id == host_id).cloned())
    }

    /// The extended host and the built-in host originate from the same isolated snapshot. You can review the activation and deactivation of the plugin based on this information.
    async fn list_plugin_hosts(&self) -> AppResult<std::sync::Arc<[PluginHost]>> {
        Ok(std::sync::Arc::from(self.plugin_rows.clone()))
    }

    /// The test does not generate any new or edited drafts.
    async fn save_host(
        &self,
        _: HostId,
        _: HostDraft,
        _: Option<ConfigRevision>,
    ) -> AppResult<ManagedHost> {
        panic!("菜单回归不得保存主机")
    }

    /// The test does not involve deleting hosts, even if there is a delete option in the menu.
    async fn delete_host(&self, _: &HostId, _: &ConfigRevision) -> AppResult<ManagedHost> {
        panic!("菜单回归不得删除主机")
    }

    /// Ensure that both the group and the host originate from the same isolated directory. This will override the group-based matching rules used during actual reload operations.
    async fn load_groups(&self) -> AppResult<HostGroupSnapshot> {
        Ok(HostGroupSnapshot {
            groups: self.groups.clone(),
            revision: None,
        })
    }

    /// Only menu events are verified. The grouping and writing operations need to be tested by other transactions.
    async fn save_group(
        &self,
        _: HostGroupDraft,
        _: Option<ConfigRevision>,
    ) -> AppResult<HostGroupSnapshot> {
        panic!("菜单回归不得保存分组")
    }

    /// This configuration prevents incorrect menu actions from causing the deletion of members or other related operations.
    async fn delete_group_and_reassign(
        &self,
        _: String,
        _: Option<String>,
        _: ConfigRevision,
        _: Vec<HostDocumentRevision>,
    ) -> AppResult<HostGroupDeletionReceipt> {
        panic!("菜单回归不得删除分组")
    }
}

/// Mount the actual navigation in the independent Tokio executor and GPUI test window, and keep the subscription until the assertion is completed.
fn fixture(
    app: &mut TestAppContext,
    rows: Vec<ManagedHost>,
    groups: Vec<HostGroup>,
    mode: ConfigurationMode,
    events: Rc<RefCell<Vec<HostNavigationEvent>>>,
) -> (
    Runtime,
    Entity<HostNavigation>,
    Subscription,
    &mut VisualTestContext,
) {
    fixture_with_plugins(app, rows, Vec::new(), groups, mode, events, None)
}

/// The same mount entry can be used to inject frozen plugin views; the plugin host still undergoes production storage and navigation reload.
fn fixture_with_plugins(
    app: &mut TestAppContext,
    rows: Vec<ManagedHost>,
    plugin_rows: Vec<PluginHost>,
    groups: Vec<HostGroup>,
    mode: ConfigurationMode,
    events: Rc<RefCell<Vec<HostNavigationEvent>>>,
    plugins: Option<Arc<PluginRegistry>>,
) -> (
    Runtime,
    Entity<HostNavigation>,
    Subscription,
    &mut VisualTestContext,
) {
    let runtime = Builder::new_current_thread().enable_all().build().unwrap();
    let executor = ApplicationTaskExecutor::new(runtime.handle().clone());
    let hosts = HostManagementService::new(Arc::new(MenuDirectory {
        rows,
        plugin_rows,
        groups,
    }));
    let hosts = match plugins {
        Some(plugins) => hosts.with_plugins(plugins),
        None => hosts,
    };
    let slot = Rc::new(RefCell::new(None));
    let mounted = slot.clone();
    let (_, visual) = app.add_window_view(move |window, cx| {
        let navigation = cx.new(|cx| {
            HostNavigation::new(
                hosts,
                None,
                executor,
                ConfigurationRecoveryState {
                    mode,
                    issues: Vec::new(),
                },
                window,
                cx,
            )
        });
        *mounted.borrow_mut() = Some(navigation.clone());
        gpui_kit::base::Root::new(navigation, window, cx)
    });
    let navigation = slot.borrow_mut().take().expect("生产导航已挂载");
    let subscription = visual.update(|_, app| {
        app.subscribe(&navigation, move |_, event: &HostNavigationEvent, _| {
            events.borrow_mut().push(event.clone());
        })
    });
    for _ in 0..4 {
        visual.run_until_parked();
        runtime.block_on(tokio::task::yield_now());
    }
    draw(visual);
    visual.update(|_, app| {
        let navigation = navigation.read(app);
        assert!(!navigation.loading, "隔离目录 reload 必须完成");
        assert!(navigation.status.is_none(), "隔离目录读取不能失败");
    });
    (runtime, navigation, subscription, visual)
}

/// This configuration only disables the frozen views for specified host types. All other core-related settings remain static, registered as `kerminal`.
///
/// @author kongweiguang
fn registry_with_disabled(disabled: &[&str]) -> Arc<PluginRegistry> {
    let mut builder = PluginRegistryBuilder::new();
    let kerminal = PluginId::new("kerminal").expect("核心提供方 ID 应合法");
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
        let provider = if disabled.contains(&legacy_unit.as_str()) || disabled.contains(&kind) {
            disabled_provider.clone()
        } else {
            kerminal.clone()
        };
        builder.register_host_type(HostTypeDescriptor::new(
            HostTypeId::new(format!("host.{kind}")).expect("主机类型 ID 应合法"),
            provider,
            kind,
            name,
            None,
        ));
    }
    Arc::new(builder.freeze().expect("测试目录应可冻结"))
}

/// The plugin host snapshot maintains a minimum viable identity, which is used by Navigation and PluginHostService with the same provider/type.
fn plugin_host(provider_id: &str, type_id: &str) -> PluginHost {
    PluginHost {
        id: HostId::new(),
        provider_id: provider_id.to_owned(),
        type_id: type_id.to_owned(),
        name: "Plugin fixture".to_owned(),
        group_id: None,
        sort_order: 0,
        configuration_version: 1,
        configuration: Some(toml::from_str("text = 'fixture'").expect("合法测试配置")),
        runtime_available: true,
        revision: ConfigRevision::from_sha256("plugin-fixture-revision".to_owned()),
    }
}

/// The Kit global initialization is performed only once. Parametric scenarios allow for the creation of multiple windows within the same test application.
fn init(app: &mut TestAppContext) {
    app.update(|app| {
        crate::init(app);
        app.set_reduce_motion(true);
    });
}

/// Allow the deferred menu and its accessible nodes to complete their rendering, then read the actual state of the current frame.
fn draw(visual: &mut VisualTestContext) {
    visual.run_until_parked();
    visual.update(|window, app| window.draw(app).clear(app));
    visual.run_until_parked();
    visual.update(|window, app| window.draw(app).clear(app));
}

/// Use the boundaries of the current control to perform the right-click operation. Make sure that no attempts are made to bypass the hit testing or menu event bubbling mechanisms.
fn open_menu(visual: &mut VisualTestContext, selector: &str) -> Vec<String> {
    draw(visual);
    let target = visual.update(|window, _| {
        let id = selector.to_owned().into();
        gpui_kit::base::test_support::find(window, &[], &id)
            .expect("导航行必须存在")
            .bounds()
            .center()
    });
    visual.simulate_mouse_down(target, MouseButton::Right, Default::default());
    visual.simulate_mouse_up(target, MouseButton::Right, Default::default());
    draw(visual);
    visual.update(|window, _| {
        let nodes = gpui_kit::base::test_support::snapshots(window);
        assert_eq!(
            nodes
                .iter()
                .filter(|node| node.visible() && node.role() == Some(Role::Menu))
                .count(),
            1,
            "单次右键不得同时打开行菜单与背景菜单",
        );
        nodes
            .into_iter()
            .filter(|node| node.visible() && node.role() == Some(Role::MenuItem))
            .filter_map(|node| node.label().map(str::to_owned))
            .collect()
    })
}

/// You can obtain the action coordinates by selecting a node from the current menu, and then click on it. This avoids the need to use indices that are tied to the menu order.
fn click_menu_item(visual: &mut VisualTestContext, label: &str) {
    let target = visual.update(|window, _| {
        gpui_kit::base::test_support::snapshots(window)
            .into_iter()
            .find(|node| {
                node.visible() && node.role() == Some(Role::MenuItem) && node.label() == Some(label)
            })
            .unwrap_or_else(|| panic!("菜单项不存在: {label}"))
            .bounds()
            .center()
    });
    visual.simulate_mouse_move(target, None, Default::default());
    visual.simulate_click(target, Default::default());
    draw(visual);
}

/// Verified that the icons on both sides share the same outer border space, ensuring that the delete button doesn’t become too compact. In reality, it’s still necessary to restore the focus of the directory and input field when clicking on the button.
/// @author kongweiguang
#[gpui_kit::test]
fn clear_search_restores_directory_and_focus(app: &mut TestAppContext) {
    init(app);
    let row = super::host("fixture", "fixture.invalid", None, &[]);
    let selector = format!("host-navigation-host-{}", row.id.as_str()).into();
    let (_runtime, navigation, _subscription, visual) = fixture(
        app,
        vec![row],
        Vec::new(),
        ConfigurationMode::ReadWrite,
        Rc::new(RefCell::new(Vec::new())),
    );
    let label = crate::locale::text("清除搜索", "Clear search");
    let clear_button = |window: &Window| {
        gpui_kit::base::test_support::snapshots(window)
            .into_iter()
            .find(|node| node.visible() && node.label() == Some(label.as_ref()))
    };

    visual.update(|window, app| {
        assert!(clear_button(window).is_none());
        navigation
            .read(app)
            .search_input
            .read(app)
            .focus_handle(app)
            .focus(window, app);
    });
    draw(visual);
    visual.simulate_input("unmatched");
    draw(visual);
    let target = visual.update(|window, app| {
        assert_eq!(navigation.read(app).search, "unmatched");
        assert!(gpui_kit::base::test_support::find(window, &[], &selector).is_none());
        let frame =
            gpui_kit::base::test_support::find(window, &[], &"host-navigation-search-frame".into())
                .expect("搜索外框应存在")
                .bounds();
        let icon =
            gpui_kit::base::test_support::find(window, &[], &"host-navigation-search-icon".into())
                .expect("搜索图标应存在")
                .bounds();
        let clear = clear_button(window).expect("有搜索内容时可清除").bounds();
        assert_eq!(icon.left() - frame.left(), frame.right() - clear.right());
        clear.center()
    });
    visual.simulate_click(target, Default::default());
    draw(visual);

    visual.update(|window, app| {
        let navigation = navigation.read(app);
        let input = navigation.search_input.read(app);
        assert!(input.value().is_empty());
        assert!(navigation.search.is_empty());
        assert!(input.focus_handle(app).is_focused(window));
        assert!(clear_button(window).is_none());
        assert!(gpui_kit::base::test_support::find(window, &[], &selector).is_some());
    });
}

/// For group-based testing, only IDs that can be matched from the actual directory will be used as grouping criteria. The display labels within the tree structure are not considered as part of the grouping identity.
fn group(id: &str) -> HostGroup {
    HostGroup {
        id: id.to_owned(),
        name: "Fixture group".to_owned(),
        sort_order: 0,
        created_at: "1".to_owned(),
        updated_at: "1".to_owned(),
    }
}

/// Right-clicking on a remote row will only open its own menu. If a new group is created within the same group, it may carry either a real group ID or an empty group ID. The move sub-menu will not be displayed if the destination list is empty.
#[gpui_kit::test]
fn remote_menu_new_connection_uses_clicked_group(app: &mut TestAppContext) {
    init(app);
    for (source_group, saved_groups, expected_group) in [
        (None, Vec::new(), None),
        (Some("group:deleted"), Vec::new(), None),
        (
            Some("group:valid"),
            vec![group("group:valid")],
            Some("group:valid"),
        ),
    ] {
        let row = super::host("fixture", "fixture.invalid", source_group, &[]);
        let selector = format!("host-navigation-host-{}", row.id.as_str());
        let events = Rc::new(RefCell::new(Vec::new()));
        let (_runtime, _navigation, _subscription, visual) = fixture(
            app,
            vec![row],
            saved_groups,
            ConfigurationMode::ReadWrite,
            events.clone(),
        );
        let labels = open_menu(visual, &selector);
        assert!(
            !labels.contains(&crate::locale::text("刷新主机列表", "Refresh hosts").to_string())
        );
        assert!(labels.contains(
            &crate::locale::text("添加同组连接…", "Add connection to this group…").to_string()
        ));
        if expected_group.is_none() {
            assert!(
                !labels.contains(&crate::locale::text("移动到分组", "Move to group").to_string())
            );
        }
        click_menu_item(
            visual,
            &crate::locale::text("添加同组连接…", "Add connection to this group…"),
        );
        assert_eq!(
            &*events.borrow(),
            &[HostNavigationEvent::CreateHostRequested {
                group_id: expected_group.map(str::to_owned),
                group_explicit: true,
            }],
        );
    }
}

/// The background option “Create new host…” does not carry any target groups. It is marked as
/// “implicit” so that the form can retain the settings from the previous selection. The top bar no
/// longer contains the SSH Config import button; instead, it retains space for search and browsing
/// tools. All rows and group entries are marked as “explicit”, meaning that ungrouped targets will
/// not be changed by default values.
/// @author kongweiguang
#[gpui_kit::test]
fn background_menu_marks_group_not_explicit(app: &mut TestAppContext) {
    init(app);
    let events = Rc::new(RefCell::new(Vec::new()));
    let row = super::host("fixture", "fixture.invalid", None, &[]);
    let (_runtime, _navigation, _subscription, visual) = fixture(
        app,
        vec![row],
        Vec::new(),
        ConfigurationMode::ReadWrite,
        events.clone(),
    );
    draw(visual);
    let import_button_id: gpui_kit::ElementId = "host-navigation-import-ssh-config".into();
    let header_has_import = visual.update(|window, _| {
        gpui_kit::base::test_support::snapshots(window)
            .into_iter()
            .any(|node| node.visible() && node.path().contains(&import_button_id))
    });
    assert!(
        !header_has_import,
        "顶部搜索栏不应再展示导入 SSH Config 按钮"
    );
    // The blank space at the bottom of the sidebar represents the background menu. The tree itself doesn’t have an independent ElementId, so it cannot be positioned based on directory elements.
    let target = visual.update(|window, _| {
        let viewport = window.visual_viewport_bounds();
        gpui_kit::point(
            viewport.origin.x + gpui_kit::px(80.),
            viewport.bottom() - gpui_kit::px(80.),
        )
    });
    visual.simulate_mouse_down(target, MouseButton::Right, Default::default());
    visual.simulate_mouse_up(target, MouseButton::Right, Default::default());
    draw(visual);
    let refresh = crate::locale::text("刷新主机列表", "Refresh hosts").to_string();
    let add = crate::locale::text("新建主机…", "New host…").to_string();
    let labels = visual.update(|window, _| {
        gpui_kit::base::test_support::snapshots(window)
            .into_iter()
            .filter(|node| node.visible() && node.role() == Some(Role::MenuItem))
            .filter_map(|node| node.label().map(str::to_owned))
            .collect::<Vec<_>>()
    });
    assert!(labels.contains(&refresh), "空白区右键应打开背景菜单");
    assert!(labels.contains(&add));
    click_menu_item(visual, &add);
    assert_eq!(
        &*events.borrow(),
        &[HostNavigationEvent::CreateHostRequested {
            group_id: None,
            group_explicit: false,
        }],
    );
}

/// The protocol menu no longer provides an entry for host containers. The “SFTP to SSH” option still retains the ability to display the exact host identity when right-clicked.
#[gpui_kit::test]
fn protocol_menu_omits_containers_and_routes_sftp_copy(app: &mut TestAppContext) {
    init(app);
    for protocol in [
        RemoteProtocol::Ssh,
        RemoteProtocol::Sftp,
        RemoteProtocol::Serial,
    ] {
        let mut row = super::host("fixture", "fixture.invalid", None, &[]);
        row.protocol = protocol;
        let id = row.id.clone();
        let selector = format!("host-navigation-host-{}", id.as_str());
        let events = Rc::new(RefCell::new(Vec::new()));
        let (_runtime, _navigation, _subscription, visual) = fixture(
            app,
            vec![row],
            Vec::new(),
            ConfigurationMode::ReadWrite,
            events.clone(),
        );
        let labels = open_menu(visual, &selector);
        assert!(
            !labels.contains(&crate::locale::text("容器", "Containers").to_string()),
            "主机右键不得提供容器入口"
        );
        let copy_ssh =
            crate::locale::text("复制为 SSH 主机…", "Duplicate as SSH host…").to_string();
        assert_eq!(labels.contains(&copy_ssh), protocol == RemoteProtocol::Sftp);
        if protocol == RemoteProtocol::Serial {
            assert!(!labels.contains(
                &crate::locale::text("复制主机 IP / 主机名", "Copy host IP / hostname").to_string()
            ));
        }
        if protocol == RemoteProtocol::Sftp {
            click_menu_item(visual, &copy_ssh);
            let events = events.borrow();
            assert_eq!(
                events.first(),
                Some(&HostNavigationEvent::HostSelected {
                    host_id: id.clone()
                }),
            );
            assert_eq!(
                events.last(),
                Some(&HostNavigationEvent::CopyHostAsSshRequested { host_id: id }),
            );
        }
    }
}

/// Quick navigation expands the group of hit items; invalid snapshots cannot be cleared. Select or trigger navigation events accordingly.
/// @author kongweiguang
#[gpui_kit::test]
fn external_host_selection_rejects_stale_snapshot(app: &mut TestAppContext) {
    init(app);
    let row = super::host("fixture", "fixture.invalid", Some("source"), &[]);
    let host_id = row.id.clone();
    let events = Rc::new(RefCell::new(Vec::new()));
    let (runtime, navigation, _subscription, visual) = fixture(
        app,
        vec![row],
        vec![group("source"), group("other")],
        ConfigurationMode::ReadWrite,
        events.clone(),
    );

    visual.update(|_, app| assert!(navigation.read(app).collapsed_groups.contains("source")));
    let selected = visual.update(|_, app| {
        navigation.update(app, |navigation, cx| {
            navigation.select_host_from_external(&host_id, cx)
        })
    });
    assert!(selected);
    visual.update(|_, app| assert!(!navigation.read(app).collapsed_groups.contains("source")));
    assert_eq!(
        &*events.borrow(),
        &[HostNavigationEvent::HostSelected {
            host_id: host_id.clone()
        }],
    );

    events.borrow_mut().clear();
    let stale_host_id = HostId::new();
    let selected = visual.update(|_, app| {
        navigation.update(app, |navigation, cx| {
            navigation.select_host_from_external(&stale_host_id, cx)
        })
    });
    assert!(!selected);
    assert!(events.borrow().is_empty());
    visual.update(|_, app| {
        let navigation = navigation.read(app);
        assert_eq!(navigation.selected_host.as_ref(), Some(&host_id));
        assert!(
            navigation
                .feedback
                .as_ref()
                .is_some_and(|feedback| feedback.is_error)
        );
    });
    for _ in 0..4 {
        visual.run_until_parked();
        runtime.block_on(tokio::task::yield_now());
    }
}

/// Read-only recovery of hidden configurations is also not supported. There is also no interface for accessing information related to removed connections.
#[gpui_kit::test]
fn readonly_host_menu_hides_configuration_writes(app: &mut TestAppContext) {
    init(app);
    let row = super::host("fixture", "fixture.invalid", None, &[]);
    let selector = format!("host-navigation-host-{}", row.id.as_str());
    let events = Rc::new(RefCell::new(Vec::new()));
    let (_runtime, _navigation, _subscription, visual) = fixture(
        app,
        vec![row],
        Vec::new(),
        ConfigurationMode::ReadOnlyRecovery,
        events,
    );
    let labels = open_menu(visual, &selector);
    for (zh, en) in [
        ("添加同组连接…", "Add connection to this group…"),
        ("编辑…", "Edit…"),
        ("复制主机配置…", "Copy host configuration…"),
        ("删除主机…", "Delete host…"),
        ("查看连接详情", "Connection details"),
    ] {
        assert!(!labels.contains(&crate::locale::text(zh, en).to_string()));
    }
}

/// For the local profile, it refers to the actual group it belongs to. Any empty references or groups without a defined group ID cannot reveal the group ID.
#[gpui_kit::test]
fn local_menu_new_connection_uses_its_displayed_group(app: &mut TestAppContext) {
    init(app);
    for (source_group, saved_groups, expected_group) in [
        (None, Vec::new(), None),
        (Some("group:deleted"), Vec::new(), None),
        (
            Some("group:valid"),
            vec![group("group:valid")],
            Some("group:valid"),
        ),
    ] {
        let profile = super::profile("fixture-local", source_group);
        let events = Rc::new(RefCell::new(Vec::new()));
        let (_runtime, navigation, _subscription, visual) = fixture(
            app,
            Vec::new(),
            saved_groups,
            ConfigurationMode::ReadWrite,
            events.clone(),
        );
        visual.update(|_, app| {
            navigation.update(app, |navigation, cx| {
                navigation.profile_rows = vec![profile];
                cx.notify();
            })
        });
        let labels = open_menu(visual, "host-navigation-profile-fixture-local");
        assert!(
            !labels.contains(&crate::locale::text("刷新主机列表", "Refresh hosts").to_string())
        );
        click_menu_item(
            visual,
            &crate::locale::text("添加同组连接…", "Add connection to this group…"),
        );
        assert_eq!(
            &*events.borrow(),
            &[HostNavigationEvent::CreateHostRequested {
                group_id: expected_group.map(str::to_owned),
                group_explicit: true,
            }],
        );
    }
}

/// The fixed container is nested below the host line; each action still needs to occupy the menu exclusively and carry the same complete identity.
/// @author kongweiguang
#[gpui_kit::test]
fn pinned_container_menu_keeps_details_files_and_remove_on_clicked_pin(app: &mut TestAppContext) {
    init(app);
    let row = super::host("fixture", "fixture.invalid", None, &[]);
    let pin = super::WorkspacePinnedContainer {
        target: super::ContainerTarget {
            host_id: Some(row.id.clone()),
            runtime: super::ContainerRuntime::Podman,
            container_id: "sidebar-container".into(),
        },
        name: "api".into(),
        description: "fixture".into(),
        group_id: None,
    };
    let stable_id = pin.stable_id();
    let events = Rc::new(RefCell::new(Vec::new()));
    let (_runtime, navigation, _subscription, visual) = fixture(
        app,
        vec![row],
        Vec::new(),
        ConfigurationMode::ReadWrite,
        events.clone(),
    );
    visual.update(|_, app| {
        navigation.update(app, |navigation, cx| {
            navigation.pinned_containers = vec![pin];
            cx.notify();
        })
    });
    for (zh, en, expected) in [
        (
            "查看容器详情",
            "Container details",
            HostNavigationEvent::PinnedContainerDetailsRequested {
                stable_id: stable_id.clone(),
            },
        ),
        (
            "打开文件",
            "Open files",
            HostNavigationEvent::PinnedContainerFilesRequested {
                stable_id: stable_id.clone(),
            },
        ),
        (
            "从侧栏移除",
            "Remove from sidebar",
            HostNavigationEvent::PinnedContainerRemoveRequested {
                stable_id: stable_id.clone(),
            },
        ),
    ] {
        let labels = open_menu(visual, &format!("host-navigation-container-{stable_id}"));
        let label = crate::locale::text(zh, en);
        assert!(labels.contains(&label.to_string()));
        assert!(
            !labels.contains(&crate::locale::text("刷新主机列表", "Refresh hosts").to_string())
        );
        events.borrow_mut().clear();
        click_menu_item(visual, &label);
        assert_eq!(&*events.borrow(), &[expected]);
    }
}

/// After SSH is disabled, fixed containers still retain their details and settings. However, opening files via SSH will fail, and these functions are hidden from the menu.
/// @author kongweiguang
#[gpui_kit::test]
fn pinned_container_menu_hides_files_when_ssh_disabled(app: &mut TestAppContext) {
    init(app);
    let row = super::host("fixture", "fixture.invalid", None, &[]);
    let pin = super::WorkspacePinnedContainer {
        target: super::ContainerTarget {
            host_id: Some(row.id.clone()),
            runtime: super::ContainerRuntime::Podman,
            container_id: "sidebar-container".into(),
        },
        name: "api".into(),
        description: "fixture".into(),
        group_id: None,
    };
    let stable_id = pin.stable_id();
    let events = Rc::new(RefCell::new(Vec::new()));
    let (_runtime, navigation, _subscription, visual) = fixture_with_plugins(
        app,
        vec![row],
        Vec::new(),
        Vec::new(),
        ConfigurationMode::ReadWrite,
        events,
        Some(registry_with_disabled(&["kerminal.ssh"])),
    );
    visual.update(|_, app| {
        navigation.update(app, |navigation, cx| {
            navigation.pinned_containers = vec![pin];
            cx.notify();
        })
    });
    let labels = open_menu(visual, &format!("host-navigation-container-{stable_id}"));
    assert!(labels.contains(&crate::locale::text("查看容器详情", "Container details").to_string()));
    assert!(
        !labels.contains(&crate::locale::text("打开文件", "Open files").to_string()),
        "SSH 禁用时不得保留必然失败的打开文件入口"
    );
    assert!(labels.contains(&crate::locale::text("从侧栏移除", "Remove from sidebar").to_string()));
}

/// After disabling SSH, the existing hosts are still listed completely, but they no longer appear as candidates in the split pane. Double-clicking on them also does not trigger any connection attempts.
///
/// @author kongweiguang
#[gpui_kit::test]
fn disabled_protocol_keeps_host_listed_but_rejects_connect_and_split(app: &mut TestAppContext) {
    init(app);
    let registry = registry_with_disabled(&["kerminal.ssh"]);
    let row = super::host("ssh-host", "ssh.invalid", None, &[]);
    let host_id = row.id.clone();
    let events = Rc::new(RefCell::new(Vec::new()));
    let (_runtime, navigation, _subscription, visual) = fixture_with_plugins(
        app,
        vec![row],
        Vec::new(),
        Vec::new(),
        ConfigurationMode::ReadWrite,
        events.clone(),
        Some(registry),
    );

    visual.update(|_, app| {
        let navigation = navigation.read(app);
        assert_eq!(navigation.rows.len(), 1, "禁用协议不能删除既有主机行");
        assert!(
            navigation
                .split_target_options("")
                .iter()
                .all(|option| option.target
                    != WorkspaceTargetRef::Ssh {
                        host_id: host_id.clone()
                    }),
            "禁用协议不能成为分屏目标"
        );
    });

    visual.update(|_, app| {
        navigation.update(app, |navigation, cx| {
            navigation.request_connect(host_id.clone(), cx)
        });
    });
    draw(visual);
    assert!(
        events.borrow().is_empty(),
        "禁用协议必须在导航层拒绝连接，不创建会话意图"
    );
    visual.update(|_, app| {
        let navigation = navigation.read(app);
        assert!(
            navigation
                .feedback
                .as_ref()
                .is_some_and(|feedback| feedback.is_error)
        );
        assert!(
            navigation.selected_host.is_none(),
            "被拒绝的连接不能改变选择"
        );
    });
}

/// When the SSH unit is disabled, all file and transmission operations related to the SSH host rely on the same connection. Therefore, these operations must be hidden together.
/// @author kongweiguang
#[gpui_kit::test]
fn disabled_ssh_hides_sftp_actions_on_ssh_host(app: &mut TestAppContext) {
    init(app);
    let registry = registry_with_disabled(&["kerminal.ssh"]);
    let row = super::host("ssh-host", "ssh.invalid", None, &[]);
    let selector = format!("host-navigation-host-{}", row.id.as_str());
    let events = Rc::new(RefCell::new(Vec::new()));
    let (_runtime, _navigation, _subscription, visual) = fixture_with_plugins(
        app,
        vec![row],
        Vec::new(),
        Vec::new(),
        ConfigurationMode::ReadWrite,
        events,
        Some(registry),
    );

    let labels = open_menu(visual, &selector);
    for (zh, en) in [
        ("打开文件", "Open files"),
        ("新建传输标签", "New transfer tab"),
        ("复制为 SSH 主机…", "Duplicate as SSH host…"),
    ] {
        assert!(
            !labels.contains(&crate::locale::text(zh, en).to_string()),
            "SSH 禁用时不应出现 {zh}"
        );
    }
}

/// Even after the plugin is disabled, the menu closures or previous frames may still trigger
/// certain actions. SFTP and other transmission requests must be rejected based on the current
/// settings, and no changes can be made to existing selections. File operations related to SSH
/// hosts rely on SSH protocols; even if SFTP is still enabled, it cannot bypass the security
/// connections.
/// @author kongweiguang
#[gpui_kit::test]
fn stale_sftp_requests_are_rejected_when_required_units_disabled(app: &mut TestAppContext) {
    init(app);
    for disabled in [&["kerminal.sftp"][..], &["kerminal.ssh"][..]] {
        let row = super::host("fixture", "fixture.invalid", None, &[]);
        let host_id = row.id.clone();
        let unchanged = HostId::new();
        let events = Rc::new(RefCell::new(Vec::new()));
        let (_runtime, navigation, _subscription, visual) = fixture_with_plugins(
            app,
            vec![row],
            Vec::new(),
            Vec::new(),
            ConfigurationMode::ReadWrite,
            events.clone(),
            Some(registry_with_disabled(disabled)),
        );
        for (action, label) in [("sftp", "打开文件"), ("transfer", "新建传输标签")] {
            visual.update(|_, app| {
                navigation.update(app, |navigation, cx| {
                    navigation.selected_host = Some(unchanged.clone());
                    match action {
                        "sftp" => navigation.request_open_sftp(host_id.clone(), cx),
                        _ => navigation.request_create_sftp_transfer_tab(host_id.clone(), cx),
                    }
                });
            });
            assert!(
                events.borrow().is_empty(),
                "disabled {disabled:?}: {label}不得派发事件"
            );
            visual.update(|_, app| {
                let navigation = navigation.read(app);
                assert!(
                    navigation
                        .feedback
                        .as_ref()
                        .is_some_and(|feedback| feedback.is_error),
                    "disabled {disabled:?}: {label}应给出错误状态"
                );
                assert_eq!(
                    navigation.selected_host.as_ref(),
                    Some(&unchanged),
                    "disabled {disabled:?}: {label}不得改变选择"
                );
            });
        }
    }
}

/// Pure SFTP hosts do not rely on SSH units. Even when SSH is disabled, these hosts can still maintain their own mechanisms for opening files and transmitting data.
/// @author kongweiguang
#[gpui_kit::test]
fn disabled_ssh_keeps_sftp_only_host_file_actions(app: &mut TestAppContext) {
    init(app);
    let registry = registry_with_disabled(&["kerminal.ssh"]);
    let mut row = super::host("sftp-host", "sftp.invalid", None, &[]);
    row.protocol = RemoteProtocol::Sftp;
    row.sftp_options.enabled = true;
    let host_id = row.id.clone();
    let selector = format!("host-navigation-host-{}", row.id.as_str());
    let events = Rc::new(RefCell::new(Vec::new()));
    let (_runtime, navigation, _subscription, visual) = fixture_with_plugins(
        app,
        vec![row],
        Vec::new(),
        Vec::new(),
        ConfigurationMode::ReadWrite,
        events.clone(),
        Some(registry),
    );

    let labels = open_menu(visual, &selector);
    assert!(
        labels.contains(&crate::locale::text("打开文件", "open files").to_string()),
        "纯 SFTP 主机的打开文件入口不应受 SSH 单元影响"
    );
    assert!(
        labels.contains(&crate::locale::text("新建传输标签", "New transfer tab").to_string()),
        "纯 SFTP 主机的传输标签入口不应受 SSH 单元影响"
    );
    assert!(
        !labels.contains(
            &crate::locale::text("复制为 SSH 主机…", "Duplicate as SSH host…").to_string()
        ),
        "SSH 禁用时复制为 SSH 入口应隐藏"
    );

    // The entry point of the old frames still requires actual confirmation before it can be used. It’s not sufficient to assume that the actions are still available just based on the menus.
    visual.update(|_, app| {
        navigation.update(app, |navigation, cx| {
            navigation.request_open_sftp(host_id.clone(), cx);
        });
    });
    assert!(
        events
            .borrow()
            .contains(&HostNavigationEvent::OpenSftpRequested {
                host_id: host_id.clone(),
            }),
        "纯 SFTP 主机在 SSH 禁用时仍应允许打开文件"
    );
    visual.update(|_, app| {
        navigation.update(app, |navigation, cx| {
            // Continuous actions require repeated double-clicking for protection purposes. Testing will involve explicitly clearing the data to verify both entry points separately.
            navigation.last_open_request = None;
            navigation.request_create_sftp_transfer_tab(host_id.clone(), cx);
        });
    });
    assert!(
        events
            .borrow()
            .contains(&HostNavigationEvent::CreateSftpTransferTabRequested {
                host_id: host_id.clone(),
            }),
        "纯 SFTP 主机在 SSH 禁用时仍应允许新建传输标签"
    );
}

/// Even after disabling the plugin, the extended host will still be displayed in the tree. However, opening or selecting it will not trigger any execution actions.
///
/// @author kongweiguang
#[gpui_kit::test]
fn disabled_plugin_host_remains_listed_but_cannot_open_or_select(app: &mut TestAppContext) {
    init(app);
    let registry = registry_with_disabled(&["kerminal.sftp"]);
    let host = plugin_host("kerminal", "sftp");
    let host_id = host.id.clone();
    let events = Rc::new(RefCell::new(Vec::new()));
    let (_runtime, navigation, _subscription, visual) = fixture_with_plugins(
        app,
        Vec::new(),
        vec![host],
        Vec::new(),
        ConfigurationMode::ReadWrite,
        events.clone(),
        Some(registry),
    );

    visual.update(|_, app| {
        let navigation = navigation.read(app);
        assert_eq!(navigation.plugin_rows.len(), 1, "禁用插件不能删除配置行");
    });
    visual.update(|_, app| {
        navigation.update(app, |navigation, cx| {
            navigation.request_plugin_host_open(host_id.clone(), cx);
            navigation.select_plugin_host(host_id.clone(), cx);
        });
    });
    draw(visual);
    assert!(events.borrow().is_empty(), "禁用插件不得发出打开或选择事件");
    visual.update(|_, app| {
        let navigation = navigation.read(app);
        assert!(
            navigation
                .feedback
                .as_ref()
                .is_some_and(|feedback| feedback.is_error)
        );
        assert!(navigation.selected_host.is_none());
    });
}

/// PluginHostService and the host management service share the same frozen view, thereby avoiding the need to maintain separate mappings for activation and deactivation processes.
///
/// @author kongweiguang
#[test]
fn plugin_host_service_reuses_the_same_frozen_gate() {
    let host = plugin_host("kerminal", "sftp");
    let registry = registry_with_disabled(&["kerminal.sftp"]);
    let hosts = HostManagementService::new(Arc::new(MenuDirectory {
        rows: Vec::new(),
        plugin_rows: vec![host.clone()],
        groups: Vec::new(),
    }))
    .with_plugins(registry);
    assert!(!hosts.plugin_host_enabled(&host));

    let plugin_service = PluginHostService::new(
        hosts,
        Arc::new(HostConfigurationCatalog::new(std::iter::empty()).expect("空目录应有效")),
    );
    assert!(!plugin_service.host_enabled(&host));
}

/// When the SFTP unit is disabled, the navigation header no longer renders at the workbench
/// entrance. The hidden button forms a double-layer protection with the Root event gate. Even
/// attempts to click on old frames or use other shortcut keys will still be rejected.
///
/// @author kongweiguang
#[gpui_kit::test]
fn disabled_sftp_hides_workbench_entry(app: &mut TestAppContext) {
    init(app);
    let registry = registry_with_disabled(&["kerminal.sftp"]);
    let events = Rc::new(RefCell::new(Vec::new()));
    let (_runtime, _navigation, _subscription, visual) = fixture_with_plugins(
        app,
        Vec::new(),
        Vec::new(),
        Vec::new(),
        ConfigurationMode::ReadWrite,
        events,
        Some(registry),
    );
    draw(visual);
    let selector: gpui_kit::ElementId = "host-navigation-sftp-workbench".into();
    let present = visual
        .update(|window, _| gpui_kit::base::test_support::find(window, &[], &selector).is_some());
    assert!(!present, "SFTP 禁用时不应渲染工作台入口");
}
