//! 统一工作台工具栏渲染内核：六区条目投影、分区按钮样式、直接拖拽换位、新建/导入菜单与 `···` 溢出菜单。
//!
//! 顶栏左右、主机栏底栏左右与右工具轨共享同一套展示元数据、直接拖拽重排与交互路由，确保用户将动作或工具
//! 移动到任意锚点分区后仍保持一致的选中态、焦点恢复、模态门禁与溢出降级体验。
//!
//! @author kongweiguang

use std::collections::BTreeSet;

use gpui_kit::{
    Anchor, AnyElement, App, AppContext as _, ClickEvent, Context, DismissEvent, Div, Entity,
    Focusable as _, IntoElement, Render, SharedString, Stateful, Window,
    assets::IconName,
    base::Selectable as _,
    component::{
        Disableable as _, Icon, WindowExt as _,
        button::{Button, ButtonVariants as _},
        menu::{DropdownMenu as _, PopupMenu, PopupMenuItem},
        popover::Popover,
    },
    div,
    prelude::*,
    px,
};
use kerminal_application::preferences::{
    ToolRailSettings, ToolRailToolId, ToolbarItemId, ToolbarZone, WorkbenchActionItemId,
};
use kerminal_domain::preferences::ConfigurationMode;

use crate::{
    features::{
        connections::HostNavigationEvent,
        updates::{TitlebarUpdateIndicator, TitlebarUpdateTone},
    },
    plugins::tools::{PluginTools, ToolIcon, ToolPresentation},
    theme::ThemeTokens,
};

use super::RootView;

/// 顶栏左右分区按钮的紧凑尺寸（逻辑像素），与 36px 窗口标题栏保持视觉留白。
pub(super) const TOP_BAR_TOOLBAR_BUTTON_SIZE: f32 = 26.0;
/// 顶栏按需更新按钮右上角状态圆点含 1px 表面描边的外径尺寸（逻辑像素），内芯维持 5px 语义色。
const TITLEBAR_UPDATE_DOT_SIZE: f32 = 7.0;
/// 顶栏按需更新按钮右上角状态圆点内缩边距（逻辑像素）。
const TITLEBAR_UPDATE_DOT_INSET: f32 = 2.0;
/// 新建/导入下拉菜单在 14px 正文字号下的基准最小宽度。
const CREATE_HOST_MENU_BASE_WIDTH: f32 = 184.0;
/// 溢出菜单在 14px 正文字号下的基准最小宽度，兼顾中英文工具标题与右侧勾选列。
const OVERFLOW_MENU_BASE_WIDTH: f32 = 200.0;
/// 菜单宽度随正文字号同比缩放时使用的基准字号。
const MENU_FONT_BASE_SIZE: f32 = 14.0;

/// 工作台实景工具栏拖拽载荷；独立于设置页行拖拽类型，避免两套拖放上下文互相干扰。
///
/// @author kongweiguang
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct ToolbarChromeDrag {
    pub(super) item: ToolbarItemId,
}

/// 六个工具栏锚点分区的可见条目投影；按用户全局顺序分组，不回写持久化设置。
///
/// @author kongweiguang
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct ToolbarZoneEntries {
    pub(super) top_left: Vec<ToolbarItemId>,
    pub(super) top_right: Vec<ToolbarItemId>,
    pub(super) left_bottom: Vec<ToolbarItemId>,
    pub(super) left_bottom_right: Vec<ToolbarItemId>,
    pub(super) right_main: Vec<ToolbarItemId>,
    pub(super) right_bottom: Vec<ToolbarItemId>,
}

impl ToolbarZoneEntries {
    /// 判断右侧工具轨是否已无任何可见条目；为空时工作台隐藏右轨并将 44px 宽度归还中央工作区。
    ///
    /// @author kongweiguang
    pub(super) fn right_rail_is_empty(&self) -> bool {
        self.right_main.is_empty() && self.right_bottom.is_empty()
    }
}

/// 渲染各分区工具栏按钮与溢出菜单时共享的帧内只读上下文，避免每个分区重复计算状态。
///
/// @author kongweiguang
#[derive(Clone)]
pub(super) struct ToolbarRenderContext {
    pub(super) compact_width: bool,
    pub(super) compact_panels: bool,
    pub(super) compact_active_tool: Option<ToolRailToolId>,
    pub(super) panels: super::workbench::ToolRailPanelSlots,
    pub(super) preferences_selected: bool,
    pub(super) sftp_workbench_selected: bool,
    pub(super) command_palette_tooltip: SharedString,
    pub(super) sidebar_toggle_label: SharedString,
    pub(super) rail_button_height: f32,
    pub(super) toolbar_locked: bool,
    pub(super) theme: ThemeTokens,
}

/// 严格按 `settings.order` 顺序与 `settings.effective_zone` 将工具栏项投影到六个分区。
///
/// 自动过滤用户显式隐藏项、历史退役的 `Context` 工具以及调用方判定当前不可见（如未启用协议或未注册插件）的项；
/// 同时保留既有产品不变量：对于当前已打开的工具（`is_open_tool(tool)` 为真），即使已被隐藏也临时在其
/// `effective_zone` 中投影显示，保证五向停靠面板随时可点击关闭；关闭后立刻消失，空右栏自动收起至 `0px`。
/// 对输入顺序去重，防止未归一化配置导致同一按钮在单帧内重复挂载。
///
/// @author kongweiguang
pub(super) fn project_toolbar_zones(
    settings: &ToolRailSettings,
    mut is_open_tool: impl FnMut(ToolRailToolId) -> bool,
    mut is_visible: impl FnMut(ToolbarItemId) -> bool,
) -> ToolbarZoneEntries {
    let mut entries = ToolbarZoneEntries::default();
    let mut seen = BTreeSet::new();
    for item in settings.order.iter().copied() {
        if !seen.insert(item) {
            continue;
        }
        if matches!(item, ToolbarItemId::Tool(ToolRailToolId::Context)) {
            continue;
        }
        let open_hidden_tool = matches!(item, ToolbarItemId::Tool(tool) if is_open_tool(tool));
        if (settings.is_hidden(item) && !open_hidden_tool) || !is_visible(item) {
            continue;
        }
        match settings.effective_zone(item) {
            ToolbarZone::TopLeft => entries.top_left.push(item),
            ToolbarZone::TopRight => entries.top_right.push(item),
            ToolbarZone::LeftBottom => entries.left_bottom.push(item),
            ToolbarZone::LeftBottomRight => entries.left_bottom_right.push(item),
            ToolbarZone::RightMain => entries.right_main.push(item),
            ToolbarZone::RightBottom => entries.right_bottom.push(item),
        }
    }
    entries
}

/// 返回五个工作台内置动作的统一标题、说明与 Lucide 图标，供工具栏、溢出菜单与自定义器共用。
///
/// @author kongweiguang
pub(crate) fn builtin_action_presentation(action: WorkbenchActionItemId) -> ToolPresentation {
    match action {
        WorkbenchActionItemId::ToggleHostSidebar => ToolPresentation::new(
            crate::locale::text("切换主机侧栏", "Toggle host sidebar"),
            crate::locale::text(
                "展开或收起左侧主机导航栏",
                "Show or hide the left host sidebar",
            ),
            IconName::PanelLeft,
        ),
        WorkbenchActionItemId::CommandPalette => ToolPresentation::new(
            crate::locale::text("命令面板", "Command Palette"),
            crate::locale::text(
                "快速搜索主机、标签页、命令与工作流",
                "Quickly search hosts, tabs, commands, and workflows",
            ),
            IconName::Search,
        ),
        WorkbenchActionItemId::Settings => ToolPresentation::new(
            crate::locale::text("设置", "Settings"),
            crate::locale::text(
                "打开应用设置与偏好配置标签页",
                "Open the application settings and preferences tab",
            ),
            IconName::Settings,
        ),
        WorkbenchActionItemId::CreateHost => ToolPresentation::new(
            crate::locale::text("新建或导入", "New or import"),
            crate::locale::text(
                "新建主机、本地主机、分组或导入 SSH Config",
                "Create a host, local host, group, or import SSH Config",
            ),
            IconName::Plus,
        ),
        WorkbenchActionItemId::SftpWorkbench => ToolPresentation::new(
            crate::locale::text("SFTP 工作台", "SFTP workbench"),
            crate::locale::text(
                "打开双栏文件浏览与 SFTP 传输工作台",
                "Open the dual-pane file browser and SFTP transfer workbench",
            ),
            IconName::ArrowLeftRight,
        ),
    }
}

/// 统一读取工具栏条目（内置动作、内置工具或外部插件工具）的界面描述；退役或未注册工具返回 `None`。
///
/// @author kongweiguang
#[allow(dead_code)]
pub(super) fn toolbar_item_presentation(
    item: ToolbarItemId,
    plugin_tools: &PluginTools,
) -> Option<ToolPresentation> {
    match item {
        ToolbarItemId::Action(action) => Some(builtin_action_presentation(action)),
        ToolbarItemId::Tool(tool) => plugin_tools.presentation(tool),
    }
}

/// 按分区槽位预算渲染完整的一组工具栏元素；超出预算的条目自动收纳进末尾的 `···` 溢出菜单。
///
/// @author kongweiguang
pub(super) fn render_toolbar_zone_elements(
    root: &RootView,
    zone: ToolbarZone,
    items: &[ToolbarItemId],
    max_slots: usize,
    ctx: &ToolbarRenderContext,
    cx: &mut Context<RootView>,
) -> Vec<AnyElement> {
    let (visible, overflow) = super::workbench_layout::partition_toolbar_overflow(items, max_slots);
    let mut elements = Vec::with_capacity(visible.len() + usize::from(!overflow.is_empty()));
    for item in visible.iter().copied() {
        if let Some(element) = render_toolbar_item_button(root, item, zone, ctx, cx) {
            elements.push(element);
        }
    }
    if !overflow.is_empty() {
        elements.push(render_toolbar_overflow_button(
            root, zone, overflow, ctx, cx,
        ));
    }
    elements
}

/// 按所在分区尺寸与变体渲染单个可拖拽工具栏按钮；工具缺少有效描述时返回 `None`。
///
/// 所有按钮外层统一附加实景拖拽与目标投放监听，允许在同区直接换位或跨六区移动；
/// `CreateHost` 使用 `trigger_on_mouse_down(false)` 的受控 `Popover`，避免按下拖动时误弹菜单；
/// `Settings` 与 `SftpWorkbench` 以 `selected` 反映对应标签页是否激活；`Tool` 复用统一抽屉/停靠激活路由。
///
/// @author kongweiguang
pub(super) fn render_toolbar_item_button(
    root: &RootView,
    item: ToolbarItemId,
    zone: ToolbarZone,
    ctx: &ToolbarRenderContext,
    cx: &mut Context<RootView>,
) -> Option<AnyElement> {
    let (button, preview_icon, preview_label) = match item {
        ToolbarItemId::Action(WorkbenchActionItemId::ToggleHostSidebar) => {
            let presentation =
                builtin_action_presentation(WorkbenchActionItemId::ToggleHostSidebar);
            let label = ctx.sidebar_toggle_label.clone();
            let compact_width = ctx.compact_width;
            let button = apply_zone_button_style(
                Button::new("workbench-toggle-host-sidebar")
                    .debug_selector(|| "workbench-toggle-host-sidebar".into())
                    .icon(IconName::PanelLeft)
                    .accessibility_label(label.clone())
                    .tooltip(label)
                    .tab_stop(true),
                zone,
                false,
                ctx,
                cx,
            )
            .on_click(cx.listener(move |root, _: &ClickEvent, window, cx| {
                cx.stop_propagation();
                root.toggle_host_sidebar_from_toolbar(compact_width, window, cx);
            }))
            .into_any_element();
            (button, presentation.icon(), presentation.label())
        }
        ToolbarItemId::Action(WorkbenchActionItemId::CommandPalette) => {
            let presentation = builtin_action_presentation(WorkbenchActionItemId::CommandPalette);
            let tooltip = ctx.command_palette_tooltip.clone();
            let button = apply_zone_button_style(
                Button::new("workbench-command-palette")
                    .debug_selector(|| "workbench-command-palette".into())
                    .icon(IconName::Search)
                    .accessibility_label(tooltip.clone())
                    .tooltip(tooltip)
                    .tab_stop(true),
                zone,
                false,
                ctx,
                cx,
            )
            .on_click(cx.listener(|root, _: &ClickEvent, window, cx| {
                cx.stop_propagation();
                trigger_command_palette(root, window, cx);
            }))
            .into_any_element();
            (button, presentation.icon(), presentation.label())
        }
        ToolbarItemId::Action(WorkbenchActionItemId::Settings) => {
            let presentation = builtin_action_presentation(WorkbenchActionItemId::Settings);
            let label = presentation.label();
            let button = apply_zone_button_style(
                Button::new("workbench-open-preferences")
                    .debug_selector(|| "workbench-open-preferences".into())
                    .icon(IconName::Settings)
                    .accessibility_label(label.clone())
                    .tooltip(label.clone())
                    .tab_stop(true),
                zone,
                ctx.preferences_selected,
                ctx,
                cx,
            )
            .on_click(cx.listener(|root, _: &ClickEvent, window, cx| {
                cx.stop_propagation();
                open_preferences_from_toolbar(root, window, cx);
            }))
            .into_any_element();
            (button, presentation.icon(), label)
        }
        ToolbarItemId::Action(WorkbenchActionItemId::SftpWorkbench) => {
            let presentation = builtin_action_presentation(WorkbenchActionItemId::SftpWorkbench);
            let label = presentation.label();
            let button = apply_zone_button_style(
                Button::new("workbench-sftp-workbench")
                    .debug_selector(|| "workbench-sftp-workbench".into())
                    .icon(IconName::ArrowLeftRight)
                    .accessibility_label(label.clone())
                    .tooltip(label.clone())
                    .tab_stop(true),
                zone,
                ctx.sftp_workbench_selected,
                ctx,
                cx,
            )
            .on_click(cx.listener(|root, _: &ClickEvent, window, cx| {
                cx.stop_propagation();
                root.open_shared_sftp_workbench(window, cx);
            }))
            .into_any_element();
            (button, presentation.icon(), label)
        }
        ToolbarItemId::Action(WorkbenchActionItemId::CreateHost) => {
            let presentation = builtin_action_presentation(WorkbenchActionItemId::CreateHost);
            (
                render_create_host_button(root, zone, ctx, cx),
                presentation.icon(),
                presentation.label(),
            )
        }
        ToolbarItemId::Tool(tool) => {
            let presentation = root.plugin_tools.presentation(tool)?;
            let selected = toolbar_item_is_active(root, ToolbarItemId::Tool(tool), ctx);
            let toggled = if ctx.compact_panels {
                root.tool_rail_state.contains_open_tool(tool)
            } else {
                selected
            };
            let label = presentation.label();
            let compact_active_tool = ctx.compact_active_tool;
            let compact_panels = ctx.compact_panels;
            let button = apply_zone_button_style(
                Button::new(super::workbench::tool_rail_button_id(tool))
                    .icon(presentation.icon().to_icon())
                    .accessibility_label(label.clone())
                    .tooltip(label.clone())
                    .tab_stop(true)
                    .toggled(toggled),
                zone,
                selected,
                ctx,
                cx,
            )
            .on_click(cx.listener(move |root, _: &ClickEvent, window, cx| {
                cx.stop_propagation();
                root.activate_compact_tool_rail_panel(
                    tool,
                    compact_active_tool,
                    compact_panels,
                    window,
                    cx,
                );
            }))
            .into_any_element();
            (button, presentation.icon(), label)
        }
    };

    Some(wrap_draggable_toolbar_item(
        button,
        item,
        zone,
        preview_icon,
        preview_label,
        ctx,
        cx,
    ))
}

/// 为工作台实景工具栏项附加拖拽源与单目标投放容器；使用轻背景高亮而非变宽边框，避免拖拽悬停抖动。
///
/// @author kongweiguang
fn wrap_draggable_toolbar_item(
    button: AnyElement,
    item: ToolbarItemId,
    zone: ToolbarZone,
    preview_icon: ToolIcon,
    preview_label: SharedString,
    ctx: &ToolbarRenderContext,
    cx: &mut Context<RootView>,
) -> AnyElement {
    let locked = ctx.toolbar_locked;
    let theme = ctx.theme;
    let root_entity = cx.entity();
    let is_create_host = matches!(
        item,
        ToolbarItemId::Action(WorkbenchActionItemId::CreateHost)
    );

    div()
        .id(format!("workbench-toolbar-slot-{}", item.as_str()))
        .flex_shrink_0()
        .flex()
        .items_center()
        .justify_center()
        .rounded(theme.control_radius)
        .when(is_create_host, |slot| {
            // 在捕获阶段先记录菜单是否已打开，避免按下按钮时 PopupMenu 外部点击先关闭、抬起 click 又瞬间重开。
            slot.capture_any_mouse_down(cx.listener(|root, _, _, _| {
                root.suppress_next_create_host_click = root.create_host_menu_open;
            }))
        })
        .when(!locked, move |slot| {
            let drag_root = root_entity.clone();
            let drag_icon = preview_icon.clone();
            let drag_label = preview_label.clone();
            slot.on_drag(ToolbarChromeDrag { item }, move |_, _, _, app| {
                let preview = app.new(|_| {
                    ToolbarChromeDragPreview::new(drag_icon.clone(), drag_label.clone(), theme)
                });
                drag_root.update(app, |root, cx| {
                    root.begin_toolbar_drag(item, &preview, cx);
                });
                preview
            })
        })
        .can_drop(move |dragged, _, _| {
            !locked
                && dragged
                    .downcast_ref::<ToolbarChromeDrag>()
                    .is_some_and(|drag| drag.item.allows_zone(zone))
        })
        .drag_over::<ToolbarChromeDrag>(move |style, dragged, _, _| {
            if !locked && dragged.item != item && dragged.item.allows_zone(zone) {
                style.bg(theme.accent.opacity(0.22))
            } else {
                style
            }
        })
        .on_drop(
            cx.listener(move |root, dragged: &ToolbarChromeDrag, _, cx| {
                root.reorder_toolbar_item_onto(dragged.item, item, zone, cx);
            }),
        )
        .child(button)
        .into_any_element()
}

/// 为工作台六个工具栏分区容器绑定空白/末尾投放目标，支持把图标直接拖入空区或排至分区末尾。
///
/// @author kongweiguang
pub(super) fn attach_toolbar_zone_drop_target(
    container: Stateful<Div>,
    zone: ToolbarZone,
    locked: bool,
    theme: ThemeTokens,
    cx: &mut Context<RootView>,
) -> Stateful<Div> {
    container
        .can_drop(move |dragged, _, _| {
            !locked
                && dragged
                    .downcast_ref::<ToolbarChromeDrag>()
                    .is_some_and(|drag| drag.item.allows_zone(zone))
        })
        .drag_over::<ToolbarChromeDrag>(move |style, dragged, _, _| {
            if !locked && dragged.item.allows_zone(zone) {
                style
                    .rounded(theme.control_radius)
                    .bg(theme.accent.opacity(0.12))
            } else {
                style
            }
        })
        .on_drop(
            cx.listener(move |root, dragged: &ToolbarChromeDrag, _, cx| {
                root.reorder_toolbar_item_to_zone_end(dragged.item, zone, cx);
            }),
        )
}

/// 渲染 IDEA 风格的 `···` 溢出按钮，按顺序收纳当前分区超限的工具与内置动作。
///
/// 若溢出项中存在当前已激活/打开的工具或标签页，按钮本身呈现 `selected(true)` 状态以便用户感知；
/// 遇到 `CreateHost` 时使用嵌套子菜单完整展开新建主机、本地主机、分组及 SSH Config 导入入口。
///
/// @author kongweiguang
pub(super) fn render_toolbar_overflow_button(
    root: &RootView,
    zone: ToolbarZone,
    overflow_items: &[ToolbarItemId],
    ctx: &ToolbarRenderContext,
    cx: &mut Context<RootView>,
) -> AnyElement {
    let has_active = overflow_items
        .iter()
        .copied()
        .any(|item| toolbar_item_is_active(root, item, ctx));
    let label = crate::locale::text("更多工具与操作", "More tools and actions");
    let button_id = toolbar_overflow_button_id(zone);
    let button = apply_zone_button_style(
        Button::new(button_id)
            .debug_selector(move || button_id.into())
            .icon(IconName::Ellipsis)
            .accessibility_label(label.clone())
            .tooltip(label)
            .tab_stop(true),
        zone,
        has_active,
        ctx,
        cx,
    );

    let root_entity = cx.entity();
    let overflow_items = overflow_items.to_vec();
    let menu_ctx = ctx.clone();
    let menu_min_width = scaled_menu_width(OVERFLOW_MENU_BASE_WIDTH, ctx.theme);

    button
        .dropdown_menu_with_anchor(toolbar_menu_anchor(zone), move |menu, window, app| {
            let mut menu =
                crate::ui_popup::dropdown_menu(menu, menu_ctx.theme).min_w(menu_min_width);
            for item in overflow_items.iter().copied() {
                menu = append_overflow_menu_item(menu, item, &root_entity, &menu_ctx, window, app);
            }
            menu
        })
        .auto_flip()
        .into_any_element()
}

/// 将单个溢出条目追加到溢出菜单中；普通动作与工具呈现勾选状态，新建/导入以子菜单完整展开。
///
/// @author kongweiguang
fn append_overflow_menu_item(
    menu: PopupMenu,
    item: ToolbarItemId,
    root_entity: &Entity<RootView>,
    ctx: &ToolbarRenderContext,
    window: &mut Window,
    app: &mut Context<PopupMenu>,
) -> PopupMenu {
    match item {
        ToolbarItemId::Action(WorkbenchActionItemId::CreateHost) => {
            let live_can_edit = {
                let live_root = root_entity.read(app);
                live_root.connections_panel.is_some()
                    && live_root.configuration_recovery.mode != ConfigurationMode::ReadOnlyRecovery
            };
            let create_label =
                builtin_action_presentation(WorkbenchActionItemId::CreateHost).label();
            if !live_can_edit {
                menu.item(
                    PopupMenuItem::new(create_label)
                        .icon(IconName::Plus)
                        .disabled(true),
                )
            } else {
                let submenu_root = root_entity.clone();
                let theme = ctx.theme;
                menu.submenu_with_icon(
                    Some(Icon::new(IconName::Plus)),
                    create_label,
                    window,
                    app,
                    move |submenu, _, submenu_app| {
                        populate_create_host_menu(submenu, submenu_root.clone(), theme, submenu_app)
                    },
                )
            }
        }
        ToolbarItemId::Action(WorkbenchActionItemId::ToggleHostSidebar) => {
            let click_root = root_entity.clone();
            let compact_width = ctx.compact_width;
            menu.item(
                PopupMenuItem::new(ctx.sidebar_toggle_label.clone())
                    .icon(IconName::PanelLeft)
                    .checked(false)
                    .on_click(move |_, window, app| {
                        defer_root_action(
                            click_root.clone(),
                            window,
                            app,
                            move |root, window, cx| {
                                root.toggle_host_sidebar_from_toolbar(compact_width, window, cx);
                            },
                        );
                    }),
            )
        }
        ToolbarItemId::Action(WorkbenchActionItemId::CommandPalette) => {
            let click_root = root_entity.clone();
            menu.item(
                PopupMenuItem::new(ctx.command_palette_tooltip.clone())
                    .icon(IconName::Search)
                    .checked(false)
                    .on_click(move |_, window, app| {
                        defer_root_action(click_root.clone(), window, app, trigger_command_palette);
                    }),
            )
        }
        ToolbarItemId::Action(WorkbenchActionItemId::Settings) => {
            let click_root = root_entity.clone();
            let settings_label =
                builtin_action_presentation(WorkbenchActionItemId::Settings).label();
            menu.item(
                PopupMenuItem::new(settings_label)
                    .icon(IconName::Settings)
                    .checked(ctx.preferences_selected)
                    .on_click(move |_, window, app| {
                        defer_root_action(
                            click_root.clone(),
                            window,
                            app,
                            open_preferences_from_toolbar,
                        );
                    }),
            )
        }
        ToolbarItemId::Action(WorkbenchActionItemId::SftpWorkbench) => {
            let click_root = root_entity.clone();
            let sftp_label =
                builtin_action_presentation(WorkbenchActionItemId::SftpWorkbench).label();
            menu.item(
                PopupMenuItem::new(sftp_label)
                    .icon(IconName::ArrowLeftRight)
                    .checked(ctx.sftp_workbench_selected)
                    .on_click(move |_, window, app| {
                        defer_root_action(click_root.clone(), window, app, |root, window, cx| {
                            root.open_shared_sftp_workbench(window, cx);
                        });
                    }),
            )
        }
        ToolbarItemId::Tool(tool) => {
            let Some((presentation, is_active)) = ({
                let live_root = root_entity.read(app);
                live_root
                    .plugin_tools
                    .presentation(tool)
                    .map(|presentation| {
                        let active =
                            toolbar_item_is_active(live_root, ToolbarItemId::Tool(tool), ctx);
                        (presentation, active)
                    })
            }) else {
                return menu;
            };
            let click_root = root_entity.clone();
            let compact_active_tool = ctx.compact_active_tool;
            let compact_panels = ctx.compact_panels;
            menu.item(
                PopupMenuItem::new(presentation.label())
                    .icon(presentation.icon().to_icon())
                    .checked(is_active)
                    .on_click(move |_, window, app| {
                        defer_root_action(
                            click_root.clone(),
                            window,
                            app,
                            move |root, window, cx| {
                                root.activate_compact_tool_rail_panel(
                                    tool,
                                    compact_active_tool,
                                    compact_panels,
                                    window,
                                    cx,
                                );
                            },
                        );
                    }),
            )
        }
    }
}

/// 按工具栏分区应用统一的按钮尺寸、变体与选中态样式，避免各区域散落不同硬编码尺寸。
///
/// @author kongweiguang
fn apply_zone_button_style(
    button: Button,
    zone: ToolbarZone,
    selected: bool,
    ctx: &ToolbarRenderContext,
    cx: &App,
) -> Button {
    match zone {
        ToolbarZone::TopLeft | ToolbarZone::TopRight => button
            .compact()
            .ghost()
            .w(px(TOP_BAR_TOOLBAR_BUTTON_SIZE))
            .h(px(TOP_BAR_TOOLBAR_BUTTON_SIZE))
            .flex_none()
            .selected(selected),
        ToolbarZone::LeftBottom | ToolbarZone::LeftBottomRight => button
            .compact()
            .ghost()
            .w(ctx.theme.metrics.control_height)
            .h(ctx.theme.metrics.control_height)
            .flex_none()
            .selected(selected),
        ToolbarZone::RightMain | ToolbarZone::RightBottom => button
            .compact()
            .ghost()
            .w(px(ctx.rail_button_height))
            .h(px(ctx.rail_button_height))
            .flex_none()
            .selected(selected)
            .custom(ctx.theme.rail_button_variant(selected, cx)),
    }
}

/// 按工具栏分区确定弹出菜单首选锚点，配合 `auto_flip()` 避免贴边时被窗口边界裁切。
///
/// @author kongweiguang
fn toolbar_menu_anchor(zone: ToolbarZone) -> Anchor {
    match zone {
        ToolbarZone::TopLeft => Anchor::TopLeft,
        ToolbarZone::TopRight | ToolbarZone::RightMain => Anchor::TopRight,
        ToolbarZone::LeftBottom => Anchor::BottomLeft,
        ToolbarZone::LeftBottomRight | ToolbarZone::RightBottom => Anchor::BottomRight,
    }
}

/// 为每个工具栏分区的溢出按钮生成稳定且互斥的元素标识。
///
/// @author kongweiguang
fn toolbar_overflow_button_id(zone: ToolbarZone) -> &'static str {
    match zone {
        ToolbarZone::TopLeft => "workbench-toolbar-overflow-top-left",
        ToolbarZone::TopRight => "workbench-toolbar-overflow-top-right",
        ToolbarZone::LeftBottom => "workbench-toolbar-overflow-left-bottom",
        ToolbarZone::LeftBottomRight => "workbench-toolbar-overflow-left-bottom-right",
        ToolbarZone::RightMain => "workbench-toolbar-overflow-right-main",
        ToolbarZone::RightBottom => "workbench-toolbar-overflow-right-bottom",
    }
}

/// 判断工具栏项在当前帧是否处于激活/打开态，供按钮高亮与溢出指示器共用。
///
/// @author kongweiguang
fn toolbar_item_is_active(
    root: &RootView,
    item: ToolbarItemId,
    ctx: &ToolbarRenderContext,
) -> bool {
    match item {
        ToolbarItemId::Action(WorkbenchActionItemId::Settings) => ctx.preferences_selected,
        ToolbarItemId::Action(WorkbenchActionItemId::SftpWorkbench) => ctx.sftp_workbench_selected,
        ToolbarItemId::Action(
            WorkbenchActionItemId::ToggleHostSidebar
            | WorkbenchActionItemId::CommandPalette
            | WorkbenchActionItemId::CreateHost,
        ) => false,
        ToolbarItemId::Tool(tool) => {
            if ctx.compact_panels {
                root.compact_tool_drawer_open && ctx.compact_active_tool == Some(tool)
            } else {
                super::workbench::tool_is_in_panel_slots(tool, ctx.panels)
            }
        }
    }
}

/// 打开设置标签页前先收起可能覆盖正文的紧凑主机抽屉与新建菜单，保持窄窗导航焦点的单一归属。
///
/// @author kongweiguang
fn open_preferences_from_toolbar(
    root: &mut RootView,
    window: &mut Window,
    cx: &mut Context<RootView>,
) {
    root.close_create_host_menu();
    if root.compact_host_drawer_open {
        root.close_compact_drawer(window, cx);
    }
    root.open_preferences_tab(window, cx);
}

/// 响应顶栏按需更新图标点击：打开/激活单例设置标签并直达「关于」分区（保留离开确认门禁与未保存草稿）。
///
/// 必须先通过 `open_preferences_tab` 完成首次打开时的会话初始化（其默认定位到外观页），
/// 再将目标分区切换到「关于」，避免初始化重置目标分类。
///
/// @author kongweiguang
pub(super) fn open_preferences_about_from_toolbar(
    root: &mut RootView,
    window: &mut Window,
    cx: &mut Context<RootView>,
) {
    if root.connections_modal_is_active() {
        return;
    }
    root.close_create_host_menu();
    if root.compact_host_drawer_open {
        root.close_compact_drawer(window, cx);
    }
    root.open_preferences_tab(window, cx);
    root.preferences_panel.update(cx, |panel, cx| {
        if !panel.has_leave_confirmation() {
            panel.show_about(window, cx);
        }
    });
}

/// 渲染顶栏右侧功能区最左侧的按需「更新」提醒按钮（带状态语义圆点，不参与工具栏自定义拖拽），
/// 避免按需显示或隐藏时挤动紧邻窗口控制区的既有右侧工具图标。
///
/// @author kongweiguang
pub(super) fn render_titlebar_update_button(
    root: &RootView,
    indicator: &TitlebarUpdateIndicator,
    ctx: &ToolbarRenderContext,
    cx: &mut Context<RootView>,
) -> AnyElement {
    let selected = ctx.preferences_selected && root.preferences_panel.read(cx).is_about_selected();
    let tooltip: SharedString = indicator.tooltip.clone().into();
    let accessibility_label: SharedString = indicator.accessibility_label.clone().into();
    let dot_color = match indicator.tone {
        TitlebarUpdateTone::Accent => ctx.theme.accent,
        TitlebarUpdateTone::Error => ctx.theme.error,
    };
    let button = apply_zone_button_style(
        Button::new("workbench-titlebar-updates")
            .debug_selector(|| "workbench-titlebar-updates".into())
            .icon(IconName::CircleArrowUp)
            .accessibility_label(accessibility_label)
            .tooltip(tooltip)
            .tab_stop(true),
        ToolbarZone::TopRight,
        selected,
        ctx,
        cx,
    )
    .on_click(cx.listener(|root, _: &ClickEvent, window, cx| {
        cx.stop_propagation();
        open_preferences_about_from_toolbar(root, window, cx);
    }))
    .into_any_element();

    div()
        .id("workbench-titlebar-updates-slot")
        .relative()
        .flex_shrink_0()
        .w(px(TOP_BAR_TOOLBAR_BUTTON_SIZE))
        .h(px(TOP_BAR_TOOLBAR_BUTTON_SIZE))
        .child(button)
        .child(
            div()
                .id("workbench-titlebar-updates-dot")
                .debug_selector(|| "workbench-titlebar-updates-dot".into())
                .absolute()
                .top(px(TITLEBAR_UPDATE_DOT_INSET))
                .right(px(TITLEBAR_UPDATE_DOT_INSET))
                .w(px(TITLEBAR_UPDATE_DOT_SIZE))
                .h(px(TITLEBAR_UPDATE_DOT_SIZE))
                .rounded_full()
                .border_1()
                .border_color(ctx.theme.materials.chrome)
                .bg(dot_color),
        )
        .into_any_element()
}

/// 统一执行命令面板打开门禁：存在模态弹框、退出流程或系统确认框时静默忽略。
///
/// @author kongweiguang
fn trigger_command_palette(root: &mut RootView, window: &mut Window, cx: &mut Context<RootView>) {
    root.close_create_host_menu();
    if root.workspace_modal_active(window, cx)
        || root.quit_ready_intent.is_some()
        || window.has_active_dialog(cx)
        || window.has_active_prompt()
    {
        return;
    }
    root.open_quick_open(
        crate::features::quick_open::QuickOpenMode::CommandPalette,
        window,
        cx,
    );
}

/// 渲染新建/导入 `+` 工具栏按钮；使用点击触发的受控 `Popover` 兼容实景拖拽与下拉菜单。
///
/// 只读恢复或连接服务不可用时直接禁用触发器避免展示空菜单；可用时改为 `trigger_on_mouse_down(false)`，
/// 确保按下并拖动 `+` 按钮时平滑进入图标重排而不误弹菜单，单击则稳定切换新建/导入菜单。
///
/// @author kongweiguang
fn render_create_host_button(
    root: &RootView,
    zone: ToolbarZone,
    ctx: &ToolbarRenderContext,
    cx: &mut Context<RootView>,
) -> AnyElement {
    let readonly = root.configuration_recovery.mode == ConfigurationMode::ReadOnlyRecovery;
    let has_connections = root.connections_panel.is_some();
    let can_edit = has_connections && !readonly;
    let label = if readonly {
        crate::locale::text(
            "配置只读恢复中，暂不能新建或导入",
            "Configuration is read-only",
        )
    } else if !has_connections {
        crate::locale::text(
            "主机连接服务尚未配置",
            "Host connection services are unavailable",
        )
    } else {
        builtin_action_presentation(WorkbenchActionItemId::CreateHost).label()
    };
    let button = apply_zone_button_style(
        Button::new("workbench-create-host")
            .debug_selector(|| "workbench-create-host".into())
            .icon(IconName::Plus)
            .accessibility_label(label.clone())
            .tooltip(label)
            .tab_stop(true),
        zone,
        false,
        ctx,
        cx,
    );
    if !can_edit {
        return button.disabled(true).into_any_element();
    }

    let button = button.on_click(cx.listener(|root, _: &ClickEvent, window, cx| {
        cx.stop_propagation();
        if root.workspace_modal_active(window, cx)
            || root.quit_ready_intent.is_some()
            || window.has_active_dialog(cx)
            || window.has_active_prompt()
        {
            root.close_create_host_menu();
            cx.notify();
            return;
        }
        if root.suppress_next_create_host_click {
            root.suppress_next_create_host_click = false;
            return;
        }
        if root.create_host_menu_open {
            root.close_create_host_menu();
        } else {
            root.create_host_menu_open = true;
        }
        cx.notify();
    }));

    let root_entity = cx.entity();
    let on_open_root = root_entity.clone();
    let theme = ctx.theme;
    Popover::new("workbench-create-host-popover")
        .appearance(false)
        .overlay_closable(false)
        .anchor(toolbar_menu_anchor(zone))
        .auto_flip()
        .trigger_on_mouse_down(false)
        .open(root.create_host_menu_open)
        .on_open_change(move |open, _, app| {
            on_open_root.update(app, |root, cx| {
                if root.create_host_menu_open != *open {
                    if *open {
                        root.create_host_menu_open = true;
                    } else {
                        root.close_create_host_menu();
                    }
                    cx.notify();
                }
            });
        })
        .trigger(button)
        .content(move |_, window, cx| {
            if let Some(menu) = root_entity.read(cx).create_host_menu.clone() {
                return menu;
            }
            let menu_root = root_entity.clone();
            let menu = PopupMenu::build(window, cx, move |menu, _, app| {
                populate_create_host_menu(menu, menu_root.clone(), theme, app)
            });
            root_entity.update(cx, |root, _| {
                root.create_host_menu = Some(menu.clone());
            });
            menu.focus_handle(cx).focus(window, cx);

            let popover_state = cx.entity().downgrade();
            let dismiss_root = root_entity.downgrade();
            window
                .subscribe(&menu, cx, move |_, _: &DismissEvent, window, cx| {
                    if let Some(popover_state) = popover_state.upgrade() {
                        popover_state.update(cx, |state, cx| {
                            state.dismiss(window, cx);
                        });
                    }
                    if let Some(root_entity) = dismiss_root.upgrade() {
                        root_entity.update(cx, |root, cx| {
                            root.close_create_host_menu();
                            cx.notify();
                        });
                    }
                })
                .detach();

            menu
        })
        .into_any_element()
}

/// 填充新建主机、本地主机、分组与条件性 SSH Config 导入菜单项；独立下拉与溢出子菜单共用。
///
/// @author kongweiguang
fn populate_create_host_menu(
    menu: PopupMenu,
    root_entity: Entity<RootView>,
    theme: ThemeTokens,
    app: &App,
) -> PopupMenu {
    let live_root = root_entity.read(app);
    let live_can_edit = live_root.connections_panel.is_some()
        && live_root.configuration_recovery.mode != ConfigurationMode::ReadOnlyRecovery;
    let live_import_available = live_can_edit
        && live_root
            .connections_panel
            .as_ref()
            .is_some_and(|panel| panel.read(app).ssh_config_import_available());

    let create_host_root = root_entity.clone();
    let create_local_root = root_entity.clone();
    let create_group_root = root_entity.clone();
    let menu_min_width = scaled_menu_width(CREATE_HOST_MENU_BASE_WIDTH, theme);
    let mut menu = crate::ui_popup::dropdown_menu(menu, theme)
        .min_w(menu_min_width)
        .item(
            PopupMenuItem::new(crate::locale::text("新建主机…", "New host…"))
                .icon(IconName::Plus)
                .disabled(!live_can_edit)
                .on_click(move |_, window, app| {
                    dispatch_create_host_navigation_event(
                        create_host_root.clone(),
                        HostNavigationEvent::CreateHostRequested {
                            group_id: None,
                            group_explicit: false,
                        },
                        window,
                        app,
                    );
                }),
        )
        .item(
            PopupMenuItem::new(crate::locale::text("新建本地主机…", "New local host…"))
                .icon(crate::features::connections::host_icons::local_host_icon_name())
                .disabled(!live_can_edit)
                .on_click(move |_, window, app| {
                    dispatch_create_host_navigation_event(
                        create_local_root.clone(),
                        HostNavigationEvent::CreateLocalProfileRequested { group_id: None },
                        window,
                        app,
                    );
                }),
        )
        .item(
            PopupMenuItem::new(crate::locale::text("新建分组…", "New group…"))
                .icon(IconName::FolderPlus)
                .disabled(!live_can_edit)
                .on_click(move |_, window, app| {
                    dispatch_create_host_navigation_event(
                        create_group_root.clone(),
                        HostNavigationEvent::CreateGroupRequested,
                        window,
                        app,
                    );
                }),
        );

    if live_import_available {
        let import_root = root_entity;
        menu = menu.separator().item(
            PopupMenuItem::new(crate::locale::text(
                "导入 SSH Config…",
                "Import SSH Config…",
            ))
            .icon(IconName::Download)
            .on_click(move |_, window, app| {
                dispatch_create_host_navigation_event(
                    import_root.clone(),
                    HostNavigationEvent::ImportSshConfigRequested,
                    window,
                    app,
                );
            }),
        );
    }
    menu
}

/// 延迟在 `RootView` 上执行菜单点击动作：等待弹出菜单先关闭并归还前置焦点后再路由。
///
/// @author kongweiguang
fn defer_root_action(
    root_entity: Entity<RootView>,
    window: &mut Window,
    app: &mut App,
    action: impl FnOnce(&mut RootView, &mut Window, &mut Context<RootView>) + 'static,
) {
    window.defer(app, move |window, app| {
        root_entity.update(app, |root, cx| action(root, window, cx));
    });
}

/// 延迟派发新建/导入导航事件：等待下拉菜单先关闭并恢复前置焦点后再进入统一路由。
///
/// @author kongweiguang
fn dispatch_create_host_navigation_event(
    root_entity: Entity<RootView>,
    event: HostNavigationEvent,
    window: &mut Window,
    app: &mut App,
) {
    defer_root_action(root_entity, window, app, move |root, window, cx| {
        super::connections::handle_host_navigation_event(root, &event, window, cx);
    });
}

/// 按当前正文字号同比缩放下拉菜单最小宽度，确保放大字号后菜单文案不被意外截断。
///
/// @author kongweiguang
fn scaled_menu_width(base_width: f32, theme: ThemeTokens) -> gpui_kit::Pixels {
    px(base_width * theme.text_body.as_f32() / MENU_FONT_BASE_SIZE)
}

/// 工作台实景拖拽工具栏图标时跟随指针的紧凑浮层预览，仅使用主题语义令牌。
///
/// @author kongweiguang
pub(super) struct ToolbarChromeDragPreview {
    icon: ToolIcon,
    label: SharedString,
    theme: ThemeTokens,
}

impl ToolbarChromeDragPreview {
    /// 构造工具栏图标拖拽预览视图，供实景拖拽与生命周期回归测试共用。
    ///
    /// @author kongweiguang
    pub(super) fn new(icon: ToolIcon, label: SharedString, theme: ThemeTokens) -> Self {
        Self { icon, label, theme }
    }
}

impl Render for ToolbarChromeDragPreview {
    /// 展示被拖拽按钮的图标与简称，避免在密集工具栏区域遮挡目标投放位。
    ///
    /// @author kongweiguang
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        div()
            .px(self.theme.metrics.gap)
            .py(self.theme.metrics.gap / 2.)
            .flex()
            .items_center()
            .gap(self.theme.metrics.gap / 2.)
            .rounded(self.theme.control_radius)
            .border_1()
            .border_color(self.theme.accent)
            .bg(self.theme.panel)
            .text_color(self.theme.foreground)
            .text_size(self.theme.text_xs)
            .child(
                self.icon
                    .component(self.theme.foreground)
                    .size(self.theme.metrics.icon_size),
            )
            .child(self.label.clone())
    }
}

#[cfg(test)]
#[path = "../../tests/unit/toolbar_chrome.rs"]
mod tests;
