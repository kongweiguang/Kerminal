//! Isolation testing of the filtering behavior on the left-side host tree. No GPUI windows are created, and no access to the configuration repository is allowed.
//!
//! @author kongweiguang

use kerminal_application::connections::management::{
    HostAuthenticationMode, HostGroup, HostRouteSettings, ManagedHost,
};
use kerminal_domain::{
    connections::{HostEndpoint, RemoteProtocol},
    identity::HostId,
    operations::{ContainerRuntime, ContainerTarget},
    preferences::{ConfigRevision, TerminalProfile},
};

use kerminal_application::preferences::VersionedProfile;
use kerminal_application::workspace::WorkspacePinnedContainer;

use super::{
    GroupNavigationItem, HostContextMenuActions, HostNavigationEvent, HostPrimaryAction,
    SavedNavigationTarget, all_groups_are_collapsed, apply_saved_navigation_target, filtered_hosts,
    filtered_profiles, group_navigation_items, group_sort_order_after_pin,
    host_context_menu_actions, host_group_accessibility_label, host_navigation_layout_metrics,
    is_group_pinned, is_open_gesture, local_host_accessibility_label, merge_session_status,
    navigation_group_ids, pinned_container_matches_query, primary_host_action,
    should_render_saved_group_header, split_target_hosts, unique_default_profile_name,
};
use crate::features::connections::HostSessionStatus;

/// The selected remote/local targets are saved, and any previously assigned navigation identities are cleared.
/// @author kongweiguang
#[test]
fn saved_navigation_selection_switches_by_stable_id() {
    let host_id = HostId::new();
    let mut selected_host = None;
    let mut selected_profile = Some("old-profile".to_owned());

    apply_saved_navigation_target(
        &mut selected_host,
        &mut selected_profile,
        SavedNavigationTarget::Host(host_id.clone()),
    );
    assert_eq!(selected_host, Some(host_id));
    assert_eq!(selected_profile, None);

    apply_saved_navigation_target(
        &mut selected_host,
        &mut selected_profile,
        SavedNavigationTarget::LocalProfile("profile-2".to_owned()),
    );
    assert_eq!(selected_host, None);
    assert_eq!(selected_profile.as_deref(), Some("profile-2"));
}

/// During the render process, Kit occupies the hover slot. If it is detected that the slot is still
/// empty, it prevents the entire row of buttons from crashing only when the actual window is
/// activated. This check overrides construction constraints and does not replace Kit rendering or
/// native click acceptance.
/// @author kongweiguang
#[test]
fn navigation_rows_leave_hover_style_to_kit_render() {
    use gpui_kit::{InteractiveElement as _, WindowAppearance};

    for appearance in [WindowAppearance::Light, WindowAppearance::Dark] {
        let theme = crate::theme::ThemeTokens::for_appearance(appearance);
        for selected in [false, true] {
            let metrics = super::host_navigation_layout_metrics(
                kerminal_application::preferences::InterfaceDensity::Compact,
                gpui_kit::px(16.),
            );
            let _ =
                super::navigation_row_button("navigation-style-probe", selected, theme, metrics)
                    .hover(|style| style);
        }
    }
}

/// The third-level GPUI sidebar layout adapts to the height of the main controls, the rhythm of the lists, the line height, and the size of the host icons.
/// @author kongweiguang
#[test]
fn sidebar_density_matches_main_navigation_geometry() {
    use kerminal_application::preferences::InterfaceDensity;

    let compact = host_navigation_layout_metrics(InterfaceDensity::Compact, gpui_kit::px(16.));
    assert_eq!(
        (
            compact.control_height,
            compact.row_height,
            compact.group_header_height,
            compact.tree_gap,
            compact.row_gap,
            compact.icon_size,
        ),
        (32., 40., 32., 7., 8., 28.)
    );

    let comfortable =
        host_navigation_layout_metrics(InterfaceDensity::Comfortable, gpui_kit::px(16.));
    assert_eq!(
        (
            comfortable.control_height,
            comfortable.row_height,
            comfortable.group_header_height,
            comfortable.tree_gap,
            comfortable.row_gap,
            comfortable.icon_size,
        ),
        (36., 48., 32., 10., 10., 30.)
    );

    let spacious = host_navigation_layout_metrics(InterfaceDensity::Spacious, gpui_kit::px(16.));
    assert_eq!(
        (
            spacious.control_height,
            spacious.row_height,
            spacious.group_header_height,
            spacious.tree_gap,
            spacious.row_gap,
            spacious.icon_size,
        ),
        (40., 54., 32., 12., 12., 32.)
    );
}

/// When the interface font size is increased, both the main text area and the group lines should increase in size proportionally, so that the text doesn’t overflow the visible area.
///
/// @author kongweiguang
#[test]
fn sidebar_density_scales_geometry_with_interface_text() {
    use kerminal_application::preferences::InterfaceDensity;

    let normal = host_navigation_layout_metrics(InterfaceDensity::Compact, gpui_kit::px(16.));
    let enlarged = host_navigation_layout_metrics(InterfaceDensity::Compact, gpui_kit::px(24.));
    assert_eq!(enlarged.control_height, normal.control_height * 1.5);
    assert_eq!(enlarged.row_height, normal.row_height * 1.5);
    assert_eq!(
        enlarged.group_header_height,
        normal.group_header_height * 1.5
    );
    assert_eq!(enlarged.icon_size, normal.icon_size * 1.5);
    assert_eq!(enlarged.list_padding_x, normal.list_padding_x * 1.5);
}

/// Only the complete managed host snapshots required for navigation filtering are created. The remarks are left empty to ensure that the filtering examples do not contain any additional semantics.
fn host(name: &str, address: &str, group_id: Option<&str>, tags: &[&str]) -> ManagedHost {
    ManagedHost {
        id: HostId::new(),
        group_id: group_id.map(str::to_owned),
        name: name.to_owned(),
        note: None,
        protocol: RemoteProtocol::Ssh,
        endpoint: HostEndpoint {
            host: address.to_owned(),
            port: 22,
            username: "tester".to_owned(),
        },
        authentication: None,
        authentication_mode: HostAuthenticationMode::Agent,
        rdp_password: None,
        route: HostRouteSettings::default(),
        serial: None,
        tags: tags.iter().map(|tag| (*tag).to_owned()).collect(),
        sort_order: 0,
        connect_timeout_ms: 30_000,
        keepalive_interval_ms: Some(60_000),
        terminal_options: Default::default(),
        sftp_options: Default::default(),
        rdp_display: Default::default(),
        created_at: "1".to_owned(),
        updated_at: "1".to_owned(),
        revision: ConfigRevision::from_sha256("fixture-revision".to_owned()),
    }
}

/// For the left-side filter, create a stable local Profile snapshot for testing purposes. This snapshot does not depend on disk configuration or the status of GPUI.
/// @author kongweiguang
fn profile(id: &str, group_id: Option<&str>) -> VersionedProfile {
    VersionedProfile {
        profile: TerminalProfile {
            id: id.to_owned(),
            name: id.to_owned(),
            shell: "pwsh".to_owned(),
            args: Vec::new(),
            cwd: None,
            env: Default::default(),
            is_default: false,
            sidebar_group_id: group_id.map(str::to_owned),
            sort_order: 0,
            created_at: "1".to_owned(),
            updated_at: "1".to_owned(),
        },
        revision: ConfigRevision::from_sha256(format!("revision-{id}")),
    }
}

/// The title projection only accepts a unique and readable default profile. This prevents the first-ranked item from being mistakenly identified as the actual target for execution.
///
/// @author kongweiguang
#[test]
fn default_profile_title_requires_one_named_default() {
    let mut default = profile("PowerShell 7", None);
    default.profile.is_default = true;
    assert_eq!(
        unique_default_profile_name(&[default.clone()]).map(|name| name.to_string()),
        Some("PowerShell 7".to_owned())
    );
    assert!(unique_default_profile_name(&[]).is_none());

    let mut second = profile("Another", None);
    second.profile.is_default = true;
    assert!(unique_default_profile_name(&[default, second]).is_none());

    let mut unnamed = profile("blank", None);
    unnamed.profile.is_default = true;
    unnamed.profile.name = "  ".to_owned();
    assert!(unique_default_profile_name(&[unnamed]).is_none());
}

/// Saved empty groups can be managed in the regular list. During searching, not all empty groups will be displayed.
/// @author kongweiguang
#[test]
fn saved_empty_group_visibility_respects_search() {
    assert!(should_render_saved_group_header("Servers", "", false));
    assert!(should_render_saved_group_header("Servers", "serv", false));
    assert!(!should_render_saved_group_header(
        "Servers", "database", false
    ));
    assert!(should_render_saved_group_header(
        "Servers", "database", true
    ));
}

/// The “Group by Row” button exposes the number of items, expansion status, and keyboard actions. The full text in both English and Chinese should be provided to avoid relying on the global language used in parallel testing.
/// @author kongweiguang
#[test]
fn group_row_accessibility_label_exposes_state_and_keyboard_action() {
    let collapsed = host_group_accessibility_label("生产", 3, true, false).to_string();
    assert!(matches!(
        collapsed.as_str(),
        "分组：生产，3 项，已折叠，按 Enter 或空格展开"
            | "Group: 生产, 3 items, collapsed. Press Enter or Space to expand."
    ));

    let expanded = host_group_accessibility_label("Production", 0, false, true).to_string();
    assert!(matches!(
        expanded.as_str(),
        "分组：Production，已置顶，0 项，已展开，按 Enter 或空格折叠"
            | "Group: Production, pinned, 0 items, expanded. Press Enter or Space to collapse."
    ));
}

/// Keep using the old persistence convention for sort_order<0. Entries will be pushed to the end of the sequence every 10 entries.
/// @author kongweiguang
#[test]
fn group_pin_order_uses_legacy_negative_sort_order_without_extra_schema() {
    let groups = vec![
        HostGroup {
            id: "pinned:first".to_owned(),
            name: "Pinned first".to_owned(),
            sort_order: -20,
            created_at: "1".to_owned(),
            updated_at: "1".to_owned(),
        },
        HostGroup {
            id: "pinned:second".to_owned(),
            name: "Pinned second".to_owned(),
            sort_order: -10,
            created_at: "1".to_owned(),
            updated_at: "1".to_owned(),
        },
        HostGroup {
            id: "group:prod".to_owned(),
            name: "Production".to_owned(),
            sort_order: 0,
            created_at: "1".to_owned(),
            updated_at: "1".to_owned(),
        },
        HostGroup {
            id: "group:dev".to_owned(),
            name: "Development".to_owned(),
            sort_order: 30,
            created_at: "1".to_owned(),
            updated_at: "1".to_owned(),
        },
    ];

    assert!(is_group_pinned(-1));
    assert!(!is_group_pinned(0));
    assert_eq!(
        group_sort_order_after_pin(&groups, "group:prod", true),
        Some(-30)
    );
    assert_eq!(
        group_sort_order_after_pin(&groups, "pinned:second", false),
        Some(40)
    );
    assert_eq!(
        group_sort_order_after_pin(&groups, "pinned:first", true),
        Some(-20)
    );
    assert_eq!(group_sort_order_after_pin(&groups, "missing", true), None);
}

/// All entries are only displayed for those groups that have been saved. Hosts that aren’t part of any group are listed directly at the root level of the directory, with no additional columns for sorting.
/// @author kongweiguang
#[test]
fn global_group_toggle_projects_saved_groups_only() {
    let groups = vec![
        HostGroup {
            id: "group:prod".to_owned(),
            name: "Production".to_owned(),
            sort_order: 0,
            created_at: "1".to_owned(),
            updated_at: "1".to_owned(),
        },
        HostGroup {
            id: "group:dev".to_owned(),
            name: "Development".to_owned(),
            sort_order: 10,
            created_at: "1".to_owned(),
            updated_at: "1".to_owned(),
        },
    ];
    let ids = navigation_group_ids(&groups);

    assert_eq!(
        ids.iter().map(String::as_str).collect::<Vec<_>>(),
        vec!["group:prod", "group:dev"]
    );
    assert!(navigation_group_ids(&[]).is_empty());
    assert!(!all_groups_are_collapsed(&[], &Default::default()));
    assert!(!all_groups_are_collapsed(&ids, &Default::default()));
    assert!(all_groups_are_collapsed(
        &ids,
        &ids.iter().cloned().collect()
    ));
}

/// The rows containing the “main” elements maintain a fixed and compact height. The density is adjusted only between the main elements and their spacing. No additional invisible height is added when multiple elements are displayed in a row.
/// @author kongweiguang
#[test]
fn group_row_hit_area_does_not_increase_navigation_density() {
    for (density, expected_group_height) in [
        (
            kerminal_application::preferences::InterfaceDensity::Compact,
            32.0,
        ),
        (
            kerminal_application::preferences::InterfaceDensity::Comfortable,
            32.0,
        ),
        (
            kerminal_application::preferences::InterfaceDensity::Spacious,
            32.0,
        ),
    ] {
        let metrics = super::host_navigation_layout_metrics(density, gpui_kit::px(16.));
        assert_eq!(metrics.group_header_height, expected_group_height);
        assert!(metrics.group_header_height < metrics.row_height);
    }
}

/// Searching operates without distinguishing between uppercase and lowercase letters in names, addresses, and tags. Spacing between characters is also ignored.
#[test]
fn search_matches_name_address_and_tags() {
    let hosts = vec![
        host("Database", "db.internal", None, &[]),
        host("Build", "ci.internal", None, &["Staging"]),
    ];

    assert_eq!(filtered_hosts(&hosts, &[], "  DATABASE ").len(), 1);
    assert_eq!(filtered_hosts(&hosts, &[], "DB.INTERNAL").len(), 1);
    assert_eq!(filtered_hosts(&hosts, &[], "staging").len(), 1);
}

/// When the search field is empty, all hosts with both groups and different tags will be retained. No additional filtering steps will be performed.
#[test]
fn unfiltered_navigation_keeps_all_hosts_in_the_group_tree() {
    let hosts = vec![
        host("Favorite", "fav.internal", Some("group:prod"), &[]),
        host("Production", "prod.internal", Some("group:prod"), &[]),
        host("Local", "local.internal", None, &[]),
        host("Stale", "stale.internal", Some("group:deleted"), &[]),
    ];
    let groups = vec![HostGroup {
        id: "group:prod".to_owned(),
        name: "Production group".to_owned(),
        sort_order: 0,
        created_at: "1".to_owned(),
        updated_at: "1".to_owned(),
    }];

    assert_eq!(filtered_hosts(&hosts, &groups, "").len(), 4);
    assert_eq!(filtered_hosts(&hosts, &groups, "production group").len(), 2);
}

fn profile_group_is_ungrouped(group_id: Option<&str>, groups: &[HostGroup]) -> bool {
    group_id.is_none_or(|id| !groups.iter().any(|group| group.id == id))
}

/// The Profiles of deleted groups are incorporated into the ungrouped projections. The new menus continue to use the same normalization method, and no empty group IDs can be generated.
/// @author kongweiguang
#[test]
fn profiles_with_missing_group_remain_in_ungrouped_navigation() {
    let profiles = vec![
        profile("kept", Some("group:dev")),
        profile("orphaned", Some("group:deleted")),
        profile("plain", None),
    ];
    let groups = vec![HostGroup {
        id: "group:dev".to_owned(),
        name: "Development".to_owned(),
        sort_order: 0,
        created_at: "1".to_owned(),
        updated_at: "1".to_owned(),
    }];

    let all_profiles = filtered_profiles(&profiles, &groups, "");
    assert_eq!(all_profiles.len(), 3);
    let ungrouped = all_profiles
        .iter()
        .filter(|row| profile_group_is_ungrouped(row.profile.sidebar_group_id.as_deref(), &groups))
        .collect::<Vec<_>>();
    assert_eq!(ungrouped.len(), 2);
    assert_eq!(
        filtered_profiles(&profiles, &groups, "orphaned")
            .first()
            .map(|row| row.profile.id.as_str()),
        Some("orphaned")
    );
    assert!(profile_group_is_ungrouped(Some("group:deleted"), &groups));
    assert_eq!(
        super::effective_navigation_group(Some("group:deleted"), &groups),
        None
    );
    assert_eq!(super::effective_navigation_group(None, &groups), None);
    assert_eq!(
        super::effective_navigation_group(Some("group:dev"), &groups).as_deref(),
        Some("group:dev")
    );
}

/// Both the local host and the remote connection use the same sorting method. Devices with identical names are ordered by their stability levels, while each still retains its own unique identity.
/// @author kongweiguang
#[test]
fn local_and_remote_hosts_interleave_by_order_and_name() {
    let mut remote_charlie = host("Charlie", "charlie.internal", Some("group"), &[]);
    remote_charlie.sort_order = 1;
    let mut remote_equal = host("Equal", "equal.internal", Some("group"), &[]);
    remote_equal.sort_order = 2;

    let mut local_alpha = profile("local-alpha", Some("group"));
    local_alpha.profile.name = "Alpha".to_owned();
    local_alpha.profile.sort_order = 1;
    let mut local_bravo = profile("local-bravo", Some("group"));
    local_bravo.profile.name = "Bravo".to_owned();
    local_bravo.profile.sort_order = 1;
    let mut local_equal = profile("local-equal", Some("group"));
    local_equal.profile.name = "Equal".to_owned();
    local_equal.profile.sort_order = 2;

    let items = group_navigation_items(
        &[remote_charlie, remote_equal],
        &[local_alpha, local_bravo, local_equal],
        &[],
        &[],
        "",
    );
    let displayed = items
        .iter()
        .map(|item| match item {
            GroupNavigationItem::RemoteHost(host) => host.name.as_str(),
            GroupNavigationItem::LocalHost(profile) => profile.profile.name.as_str(),
            GroupNavigationItem::PluginHost(_) => panic!("no plugin hosts were projected"),
            GroupNavigationItem::PinnedContainer(_) => panic!("no pins were projected"),
        })
        .collect::<Vec<_>>();
    assert_eq!(
        displayed,
        vec!["Alpha", "Bravo", "Charlie", "Equal", "Equal"]
    );
    assert!(matches!(&items[0], &GroupNavigationItem::LocalHost(_)));
    assert!(matches!(&items[2], &GroupNavigationItem::RemoteHost(_)));
    assert!(matches!(&items[3], &GroupNavigationItem::LocalHost(_)));
    assert!(matches!(&items[4], &GroupNavigationItem::RemoteHost(_)));
}

/// Fixed containers are placed after the parent SSH host. If a container or name matches the search criteria, the parent entry will still be retained.
/// @author kongweiguang
#[test]
fn pinned_container_is_nested_after_its_parent_and_searchable() {
    let parent = host("Production", "prod.internal", Some("group"), &[]);
    let pin = WorkspacePinnedContainer {
        target: ContainerTarget {
            host_id: Some(parent.id.clone()),
            runtime: ContainerRuntime::Podman,
            container_id: "long-container-id-123".to_owned(),
        },
        name: "api-worker".to_owned(),
        description: "registry/api · running".to_owned(),
        group_id: Some("group".to_owned()),
    };

    let items = group_navigation_items(
        std::slice::from_ref(&parent),
        &[],
        &[],
        std::slice::from_ref(&pin),
        "",
    );
    assert!(matches!(
        items.as_slice(),
        [
            GroupNavigationItem::RemoteHost(_),
            GroupNavigationItem::PinnedContainer(_)
        ]
    ));
    assert!(pinned_container_matches_query(&pin, "api-worker"));
    assert!(pinned_container_matches_query(&pin, "long-container-id"));
    assert!(!pinned_container_matches_query(&pin, "unrelated"));
}

/// The navigation system reads out the terminology related to the local host. The internal profile names are not disclosed in any auxiliary technical descriptions that can be seen by users.
/// @author kongweiguang
#[test]
fn local_host_accessible_name_uses_product_language() {
    let label = local_host_accessibility_label("PowerShell").to_string();
    assert!(label.contains("PowerShell"));
    assert!(!label.to_lowercase().contains("profile"));
    assert!(label.starts_with("本地主机：") || label.starts_with("Local host:"));
}

/// The actions in the right-click menu are only reflected as corresponding events on the local host, and do not implicitly select that row or switch to the central workspace.
/// @author kongweiguang
#[test]
fn local_host_context_actions_preserve_identity_without_selecting_row() {
    let id = "local-profile-17".to_owned();
    let edit = super::local_profile_action_event(id.clone(), super::LocalProfileAction::Edit);
    assert_eq!(
        edit,
        HostNavigationEvent::EditLocalProfileRequested {
            profile_id: id.clone()
        }
    );
    assert!(!matches!(
        edit,
        HostNavigationEvent::LocalProfileSelected { .. }
    ));
    let copy = super::local_profile_action_event(id.clone(), super::LocalProfileAction::Copy);
    assert_eq!(
        copy,
        HostNavigationEvent::CopyLocalProfileRequested {
            profile_id: id.clone()
        }
    );
    assert!(!matches!(
        copy,
        HostNavigationEvent::LocalProfileSelected { .. }
    ));
    let delete = super::local_profile_action_event(id.clone(), super::LocalProfileAction::Delete);
    assert_eq!(
        delete,
        HostNavigationEvent::DeleteLocalProfileRequested {
            profile_id: id.clone()
        }
    );
    assert!(!matches!(
        delete,
        HostNavigationEvent::LocalProfileSelected { .. }
    ));
}

/// Clicking the mouse selects only one item; double-clicking connects the item only once. The Enter/Space key used in Kit’s interface cannot be considered as a valid selection action when click_count is set to 1.
/// @author kongweiguang
#[test]
fn only_second_click_in_a_click_sequence_opens_the_target() {
    use gpui_kit::{ClickEvent, KeyboardButton, KeyboardClickEvent, MouseClickEvent, MouseUpEvent};

    for (click_count, opens) in [(1, false), (2, true), (3, false)] {
        let event = ClickEvent::Mouse(MouseClickEvent {
            up: MouseUpEvent {
                click_count,
                ..Default::default()
            },
            ..Default::default()
        });
        assert_eq!(is_open_gesture(&event), opens);
    }
    for button in [KeyboardButton::Enter, KeyboardButton::Space] {
        let event = ClickEvent::Keyboard(KeyboardClickEvent {
            button,
            ..Default::default()
        });
        assert_eq!(event.click_count(), 1);
        assert!(is_open_gesture(&event));
    }
}

/// For SFTP-only hosts, you can double-click to access the file workspace. For other protocols, the original connection mapping remains unchanged.
#[test]
fn primary_action_respects_sftp_only_protocol() {
    assert_eq!(
        primary_host_action(RemoteProtocol::Sftp),
        HostPrimaryAction::OpenSftp
    );
    assert_eq!(
        primary_host_action(RemoteProtocol::Ssh),
        HostPrimaryAction::Connect
    );
    assert_eq!(
        primary_host_action(RemoteProtocol::Rdp),
        HostPrimaryAction::Connect
    );
}

/// The menu shares protocol capabilities with the runtime; disabling additional file capabilities
/// only affects SSH. Independent SFTP always retains access to files. The same policy is also
/// verified by the menu callback using the latest host snapshot, covering situations where
/// capabilities are disabled after the menu is opened.
///
/// @author kongweiguang
#[test]
fn host_context_menu_actions_follow_enabled_sftp_capability() {
    let enabled_ssh = host("SSH", "ssh.example", None, &[]);
    assert_eq!(
        host_context_menu_actions(&enabled_ssh),
        HostContextMenuActions {
            show_primary: true,
            show_open_files: true,
            show_transfer_tab: true,
        }
    );

    let mut disabled_ssh = enabled_ssh;
    disabled_ssh.sftp_options.enabled = false;
    assert_eq!(
        host_context_menu_actions(&disabled_ssh),
        HostContextMenuActions {
            show_primary: true,
            show_open_files: false,
            show_transfer_tab: false,
        }
    );

    let mut enabled_sftp_only = host("SFTP", "sftp.example", None, &[]);
    enabled_sftp_only.protocol = RemoteProtocol::Sftp;
    assert_eq!(
        host_context_menu_actions(&enabled_sftp_only),
        HostContextMenuActions {
            show_primary: true,
            show_open_files: false,
            show_transfer_tab: true,
        }
    );

    enabled_sftp_only.sftp_options.enabled = false;
    assert_eq!(
        host_context_menu_actions(&enabled_sftp_only),
        HostContextMenuActions {
            show_primary: true,
            show_open_files: false,
            show_transfer_tab: true,
        }
    );

    let mut rdp = host("RDP", "rdp.example", None, &[]);
    rdp.protocol = RemoteProtocol::Rdp;
    assert_eq!(
        host_context_menu_actions(&rdp),
        HostContextMenuActions {
            show_primary: true,
            show_open_files: false,
            show_transfer_tab: false,
        }
    );
}

/// The split pane target only allows host protocols that can start terminals; pure SFTP and RDP cannot be disguised as shells.
#[test]
fn split_target_filter_excludes_file_and_remote_desktop_hosts() {
    let mut hosts = vec![
        host("SSH", "ssh.example", None, &[]),
        host("Telnet", "telnet.example", None, &[]),
        host("Serial", "serial.example", None, &[]),
        host("SFTP", "sftp.example", None, &[]),
        host("RDP", "rdp.example", None, &[]),
    ];
    hosts[1].protocol = RemoteProtocol::Telnet;
    hosts[2].protocol = RemoteProtocol::Serial;
    hosts[3].protocol = RemoteProtocol::Sftp;
    hosts[4].protocol = RemoteProtocol::Rdp;

    let candidates = split_target_hosts(&hosts, &[], "");

    assert_eq!(candidates.len(), 3);
    assert!(candidates.iter().all(|host| matches!(
        host.protocol,
        RemoteProtocol::Ssh | RemoteProtocol::Telnet | RemoteProtocol::Serial
    )));
}

/// When summarizing multiple sessions with the same host, prioritize sessions that are already ready to connect. Next, keep track of those that are in the process of opening connections. This helps prevent failed sessions from blocking available connections.
#[test]
fn live_session_projection_prefers_ready_then_opening() {
    assert_eq!(
        merge_session_status(HostSessionStatus::Failed, HostSessionStatus::Ready),
        HostSessionStatus::Ready
    );
    assert_eq!(
        merge_session_status(HostSessionStatus::Failed, HostSessionStatus::Opening),
        HostSessionStatus::Opening
    );
    assert_eq!(
        merge_session_status(HostSessionStatus::Failed, HostSessionStatus::Failed),
        HostSessionStatus::Failed
    );
}

#[path = "host_navigation_menus.rs"]
mod host_navigation_menus;
