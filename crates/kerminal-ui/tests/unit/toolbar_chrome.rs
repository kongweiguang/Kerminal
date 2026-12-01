//! 统一工作台工具栏六区投影、溢出切分与空右栏判定的单元测试。
//!
//! @author kongweiguang

use kerminal_application::preferences::{
    ToolRailSettings, ToolRailToolId, ToolbarItemId, ToolbarZone, WorkbenchActionItemId,
};

use super::{builtin_action_presentation, project_toolbar_zones, toolbar_item_presentation};
use crate::{plugins::tools::PluginTools, root::workbench_layout::partition_toolbar_overflow};

/// 六区投影严格按全局 order 分组，过滤隐藏项与历史 Context，并自动去重且遵守可见性门禁。
///
/// @author kongweiguang
#[test]
fn project_toolbar_zones_respects_order_visibility_hidden_and_deduplication() {
    let mut settings = ToolRailSettings {
        order: vec![
            ToolbarItemId::Action(WorkbenchActionItemId::ToggleHostSidebar),
            ToolbarItemId::Action(WorkbenchActionItemId::ToggleHostSidebar),
            ToolbarItemId::Tool(ToolRailToolId::Context),
            ToolbarItemId::Tool(ToolRailToolId::Logs),
            ToolbarItemId::Action(WorkbenchActionItemId::CommandPalette),
            ToolbarItemId::Action(WorkbenchActionItemId::Settings),
            ToolbarItemId::Action(WorkbenchActionItemId::SftpWorkbench),
            ToolbarItemId::Tool(ToolRailToolId::AgentLauncher),
            ToolbarItemId::Tool(ToolRailToolId::Ports),
        ],
        ..ToolRailSettings::default()
    };
    settings.zones.insert(
        ToolbarItemId::Tool(ToolRailToolId::Logs),
        ToolbarZone::TopLeft,
    );
    settings.zones.insert(
        ToolbarItemId::Tool(ToolRailToolId::Ports),
        ToolbarZone::RightBottom,
    );
    settings
        .hidden
        .push(ToolbarItemId::Action(WorkbenchActionItemId::Settings));

    let entries = project_toolbar_zones(
        &settings,
        |_| false,
        |item| item != ToolbarItemId::Action(WorkbenchActionItemId::SftpWorkbench),
    );

    assert_eq!(
        entries.top_left,
        [
            ToolbarItemId::Action(WorkbenchActionItemId::ToggleHostSidebar),
            ToolbarItemId::Tool(ToolRailToolId::Logs),
        ]
    );
    assert_eq!(
        entries.top_right,
        [ToolbarItemId::Action(WorkbenchActionItemId::CommandPalette)]
    );
    assert!(entries.left_bottom.is_empty());
    assert_eq!(
        entries.right_main,
        [ToolbarItemId::Tool(ToolRailToolId::AgentLauncher)]
    );
    assert_eq!(
        entries.right_bottom,
        [ToolbarItemId::Tool(ToolRailToolId::Ports)]
    );
    assert!(!entries.right_rail_is_empty());
}

/// 默认六区投影：传输工作台与命令面板位于顶栏右侧，设置位于左底左侧，新建位于左底右侧。
///
/// @author kongweiguang
#[test]
fn default_toolbar_projection_places_sftp_top_right_and_splits_left_bottom() {
    let settings = ToolRailSettings::default();
    let entries = project_toolbar_zones(&settings, |_| false, |_| true);
    assert_eq!(
        entries.top_left,
        [ToolbarItemId::Action(
            WorkbenchActionItemId::ToggleHostSidebar
        )]
    );
    assert_eq!(
        entries.top_right,
        [
            ToolbarItemId::Action(WorkbenchActionItemId::SftpWorkbench),
            ToolbarItemId::Action(WorkbenchActionItemId::CommandPalette),
        ]
    );
    assert_eq!(
        entries.left_bottom,
        [ToolbarItemId::Action(WorkbenchActionItemId::Settings)]
    );
    assert_eq!(
        entries.left_bottom_right,
        [ToolbarItemId::Action(WorkbenchActionItemId::CreateHost)]
    );
}

/// 切换主机侧栏动作禁止放入主机侧栏底栏左右任一侧（否则收起侧栏后将无法找回展开按钮），投影时自动回退顶栏左区。
///
/// @author kongweiguang
#[test]
fn toggle_host_sidebar_is_forbidden_in_left_bottom_zones() {
    let toggle_item = ToolbarItemId::Action(WorkbenchActionItemId::ToggleHostSidebar);
    for forbidden in [ToolbarZone::LeftBottom, ToolbarZone::LeftBottomRight] {
        let mut settings = ToolRailSettings::default();
        settings.zones.insert(toggle_item, forbidden);

        let entries = project_toolbar_zones(&settings, |_| false, |_| true);
        assert!(!entries.left_bottom.contains(&toggle_item));
        assert!(!entries.left_bottom_right.contains(&toggle_item));
        assert!(entries.top_left.contains(&toggle_item));
    }
}

/// 右侧主区与贴底区全部移出或隐藏时，`right_rail_is_empty` 返回真以便隐藏右栏并归还 44px。
///
/// @author kongweiguang
#[test]
fn empty_right_rail_is_detected_when_all_right_items_are_hidden_or_moved() {
    let mut settings = ToolRailSettings::default();
    for item in settings.order.clone() {
        if matches!(
            settings.effective_zone(item),
            ToolbarZone::RightMain | ToolbarZone::RightBottom
        ) {
            settings.zones.insert(item, ToolbarZone::TopRight);
        }
    }
    let moved = project_toolbar_zones(&settings, |_| false, |_| true);
    assert!(moved.right_rail_is_empty());
    assert!(!moved.top_right.is_empty());

    let (visible, overflow) = partition_toolbar_overflow(&moved.top_right, 3);
    assert_eq!(visible.len(), 2);
    assert_eq!(visible.len() + overflow.len(), moved.top_right.len());

    let mut all_hidden = ToolRailSettings::default();
    all_hidden.hidden = all_hidden.order.clone();
    assert!(project_toolbar_zones(&all_hidden, |_| false, |_| true).right_rail_is_empty());
}

/// 隐藏的已打开工具仍在其目标分区临时可见以便用户点击关闭，关闭后立即消失并允许空右栏收起。
///
/// @author kongweiguang
#[test]
fn hidden_open_tool_remains_projected_in_its_zone_until_closed() {
    let mut settings = ToolRailSettings::default();
    settings.hidden = settings.order.clone();

    let while_open =
        project_toolbar_zones(&settings, |tool| tool == ToolRailToolId::Sftp, |_| true);
    assert_eq!(
        while_open.right_main,
        [ToolbarItemId::Tool(ToolRailToolId::Sftp)]
    );
    assert!(!while_open.right_rail_is_empty());

    let after_close = project_toolbar_zones(&settings, |_| false, |_| true);
    assert!(after_close.right_main.is_empty());
    assert!(after_close.right_rail_is_empty());
}

/// 统一元数据查询覆盖全部内置动作和内建工具，并对已退役 Context 返回 None。
///
/// @author kongweiguang
#[test]
fn toolbar_item_presentation_covers_actions_and_tools() {
    let plugin_tools = PluginTools::default();
    for action in [
        WorkbenchActionItemId::ToggleHostSidebar,
        WorkbenchActionItemId::CommandPalette,
        WorkbenchActionItemId::Settings,
        WorkbenchActionItemId::CreateHost,
        WorkbenchActionItemId::SftpWorkbench,
    ] {
        let presentation = toolbar_item_presentation(ToolbarItemId::Action(action), &plugin_tools)
            .expect("builtin action must have presentation");
        assert_eq!(
            presentation.label(),
            builtin_action_presentation(action).label()
        );
    }
    assert!(
        toolbar_item_presentation(
            ToolbarItemId::Tool(ToolRailToolId::AgentLauncher),
            &plugin_tools
        )
        .is_some()
    );
    assert!(
        toolbar_item_presentation(ToolbarItemId::Tool(ToolRailToolId::Context), &plugin_tools)
            .is_none()
    );
}
