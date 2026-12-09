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

/// 顶栏右上角更新图标在空闲时完全隐藏；检测到新版本后按需出现（含状态圆点），点击直达「设置 → 关于」。
///
/// @author kongweiguang
#[gpui_kit::test]
fn titlebar_update_indicator_appears_on_update_and_click_opens_about_settings(
    app: &mut gpui_kit::TestAppContext,
) {
    use std::sync::Arc;

    use async_trait::async_trait;
    use gpui_kit::{Modifiers, px, size};
    use kerminal_application::{
        AppError, AppResult, DownloadedUpdate, DownloadedUpdateId, UpdateCandidate,
        UpdateCandidateId, UpdateInstallResult, UpdatePort, UpdateProgress, UpdateService,
    };
    use tokio::sync::watch;
    use tokio_util::sync::CancellationToken;

    struct AvailableOncePort;

    #[async_trait]
    impl UpdatePort for AvailableOncePort {
        async fn check(&self, _: CancellationToken) -> AppResult<Option<UpdateCandidate>> {
            Ok(Some(UpdateCandidate {
                id: UpdateCandidateId::new(),
                version: "0.4.18".to_owned(),
                notes: None,
                published_at: None,
            }))
        }

        async fn download(
            &self,
            _: UpdateCandidateId,
            _: CancellationToken,
            _: watch::Sender<UpdateProgress>,
        ) -> AppResult<DownloadedUpdate> {
            Err(AppError::unsupported("UI 顶栏测试不执行下载"))
        }

        async fn install(&self, _: DownloadedUpdateId) -> UpdateInstallResult {
            UpdateInstallResult::NotStarted(AppError::unsupported("UI 顶栏测试不执行安装"))
        }

        async fn discard(&self, _: DownloadedUpdateId) -> AppResult<()> {
            Ok(())
        }
    }

    let update_service = UpdateService::new(Arc::new(AvailableOncePort));
    let (runtime, root, visual) =
        crate::root::external_auth::tests::host_file_workspace_fixture(app, move |services| {
            services.with_update_service(Some(update_service))
        });

    visual.simulate_resize(size(px(1200.0), px(760.0)));
    visual.run_until_parked();
    visual.update(|window, cx| window.draw(cx).clear(cx));

    assert!(
        visual.debug_bounds("workbench-titlebar-updates").is_none(),
        "空闲未发现新版本时顶栏不常驻显示更新图标"
    );
    let command_palette_bounds_before = visual
        .debug_bounds("workbench-command-palette")
        .expect("顶栏右侧默认应展示命令面板图标");

    visual.update(|_, cx| {
        root.read(cx)
            .updates_panel
            .clone()
            .update(cx, |panel, cx| panel.check_for_updates(cx));
    });
    for _ in 0..6 {
        visual.run_until_parked();
        runtime.block_on(tokio::task::yield_now());
    }
    visual.run_until_parked();
    visual.update(|window, cx| window.draw(cx).clear(cx));

    let top_right_bounds = visual
        .debug_bounds("workbench-title-top-right")
        .expect("顶栏右上工具区应可见");
    let command_palette_bounds_after = visual
        .debug_bounds("workbench-command-palette")
        .expect("发现新版本后顶栏右侧命令面板图标仍应可见");
    let button_bounds = visual
        .debug_bounds("workbench-titlebar-updates")
        .expect("发现新版本后顶栏右上角应显示按需更新按钮");
    assert!(
        visual
            .debug_bounds("workbench-titlebar-updates-dot")
            .is_some(),
        "按需更新按钮应携带状态语义圆点"
    );
    assert!(
        (top_right_bounds.origin.x.as_f32() - button_bounds.right().as_f32() - 4.0).abs() <= 1.0,
        "按需更新按钮应位于顶栏右上工具区左侧并与首个按钮保持标准 4px 间距"
    );
    assert!(
        (command_palette_bounds_after.origin.x.as_f32()
            - command_palette_bounds_before.origin.x.as_f32())
        .abs()
            <= 1.0,
        "按需更新按钮出现时不应挤动既有右侧工具区按钮位置"
    );

    // 先打开设置页并停留在其他分类且残留搜索词，验证点击顶栏更新图标会清空过滤并直达「关于」。
    visual.update(|window, cx| {
        root.update(cx, |root, cx| {
            root.open_preferences_tab(window, cx);
            root.preferences_panel.update(cx, |panel, cx| {
                panel.show_toolbar(cx);
                panel.update_navigation_search_query("font".to_owned(), cx);
            });
        });
        window.draw(cx).clear(cx);
    });

    visual.simulate_click(button_bounds.center(), Modifiers::none());
    visual.run_until_parked();
    visual.update(|window, cx| window.draw(cx).clear(cx));

    visual.update(|_, cx| {
        let root_ref = root.read(cx);
        assert!(
            root_ref.preferences_tab_is_selected(),
            "点击顶栏更新图标应打开或激活单例设置标签"
        );
        let panel_ref = root_ref.preferences_panel.read(cx);
        assert!(
            panel_ref.is_about_selected(),
            "点击顶栏更新图标应直接切到「关于」分区"
        );
    });
}
