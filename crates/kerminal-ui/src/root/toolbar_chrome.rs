//! Unified workbench toolbar render kernel: six-zone item projection, zone button styling, direct drag-and-drop repositioning, new/import menu, and `···` overflow menu.
//!
//! The left and right sides of the top bar, as well as the left and right sides of the bottom bar
//! of the main panel, share the same set of display metadata. Actions or tools can be directly
//! dragged and rearranged, along with interactive routing. This ensures that users maintain
//! consistent selection states, focus restoration, and a smooth experience when moving actions or
//! tools to any anchor point partition.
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

/// The compact size of the buttons located on the left and right sides of the top bar (in logical pixels) ensures that there is sufficient visual space around the 36px window title bar.
pub(super) const TOP_BAR_TOOLBAR_BUTTON_SIZE: f32 = 26.0;
/// In the top bar, the status dot in the upper right corner updates accordingly. The outer diameter is indicated in logical pixels, with a 1px border around it. The inner core remains at 5px, representing the semantic color.
const TITLEBAR_UPDATE_DOT_SIZE: f32 = 7.0;
/// The margin around the status dot in the upper right corner of the top bar updates dynamically, based on actual needs. The value is measured in logical pixels.
const TITLEBAR_UPDATE_DOT_INSET: f32 = 2.0;
/// The minimum width for the “Create/Import” dropdown menu is 14px.
const CREATE_HOST_MENU_BASE_WIDTH: f32 = 184.0;
/// The overflow menu should have a minimum width of 14px, sufficient to accommodate both Chinese and English tool titles, as well as the checkbox column on the right side.
const OVERFLOW_MENU_BASE_WIDTH: f32 = 200.0;
/// The base font size used when the menu width is scaled according to the font size of the text.
const MENU_FONT_BASE_SIZE: f32 = 14.0;

/// The workbench’s real-world toolbar allows for dragging of loads. This functionality is independent of the drag-and-drop types defined in the settings page, ensuring that both systems do not interfere with each other.
///
/// @author kongweiguang
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct ToolbarChromeDrag {
    pub(super) item: ToolbarItemId,
}

/// Projections of the visible items for six toolbar anchor points. Items are grouped according to user-defined order, with no need to write any persistent settings back to the system.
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
    /// Determine whether there are any visible entries on the right-hand tool rail. If none exist, hide the right rail and restore the width of 44px to the central workspace.
    ///
    /// @author kongweiguang
    pub(super) fn right_rail_is_empty(&self) -> bool {
        self.right_main.is_empty() && self.right_bottom.is_empty()
    }
}

/// When rendering the toolbar buttons and overflow menu for each partition, the in-frame read-only context is shared to avoid redundant state calculations for each partition.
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

/// The toolbar items are projected onto the six partitions in strict order, following the sequence `settings.order` to `settings.effective_zone`.
///
/// Automatically filter out items that are explicitly hidden by users, `Context` tools that have
/// been retired in the past, as well as items that are not visible due to the caller's decision
/// (e.g., if the protocol is not enabled or the plugin is not registered). At the same time, retain
/// the invariants of existing products: for tools that are currently open (when
/// `is_open_tool(tool)` is true), they will still be temporarily displayed in their
/// `effective_zone` even if they are hidden, ensuring that the five-way docking panel can be closed
/// at any time. Once closed, the empty right rail will automatically collapse to `0px`. Remove
/// duplicates from the input order to prevent the same button from being mounted repeatedly in the
/// same frame due to non-normalized configurations.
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

/// Returns a unified title, description, and Lucide icon for the five built-in actions of the workspace. This information can be used by the toolbar, overflow menu, and customizers.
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

/// Unifies the interface descriptions for toolbar items (including built-in actions, tools, or external plugins). Tools that have been retired or not registered will return `None`.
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

/// Render a complete set of toolbar elements according to the budget allocated for each partition slot. Items that exceed the budget will be automatically included in the `···` overflow menu at the end.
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

/// Render a single draggable toolbar button according to the size of the partition where it is located and its variants; return `None` if the tool lacks a valid description.
///
/// All buttons have a common layer for real-world dragging and target placement monitoring. They
/// can be moved directly within the same area or across six different areas. `CreateHost` uses a
/// controlled popover based on native `Popup`, to avoid accidentally popping up menus when
/// dragging. `Settings` and `SftpWorkbench` use `selected` to indicate whether the corresponding
/// tab is active. `Tool` utilizes a unified drawer/dock mechanism to activate routes.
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

/// Attach a drag source and single target placement container to the real-world toolbar items on the workbench. Use a light background with highlighting instead of a widening border, to avoid jitter during dragging and hovering.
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
            // During the capture phase, it’s necessary to record whether the menu is already open. This helps prevent situations where the PopupMenu is closed due to external interactions, and then reopens immediately after the user releases the button.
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

/// Blank/end placement targets have been assigned to the six toolbar areas on the workbench. It’s possible to drag icons directly into empty spaces or place them at the end of each area.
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

/// Render an `···` overflow button in IDEA style, and organize the tools and built-in actions that exceed the limit of the current partition in order.
///
/// If there are currently activated/turned on tools or tabs in the overflow section, the button
/// will display in `selected(true)` state to make it easier for users to identify them. When
/// encountering `CreateHost`, a nested submenu will be displayed, providing access to options such
/// as creating new hosts, local hosts, grouping, and importing SSH Config settings.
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

/// Add individual overflow items to the overflow menu. Normal actions and tools are selected for display; new/imported items are presented in a sub-menu.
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

/// The toolbar buttons are designed with uniform sizes and styles, whether they are active or not. This prevents different, hard-coded sizes from being used in various regions.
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

/// Click on the drop-down menu option corresponding to the toolbar section. Use `auto_flip()` to prevent the element from being cut off by the window boundaries when it is positioned along the edges of the window.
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

/// Generate stable and mutually exclusive identifiers for the overflow buttons within each toolbar section.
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

/// Determine whether the toolbar items are active/open in the current frame. This information is used for both highlighting buttons and displaying overflow indicators.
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

/// Before opening the Settings tab, close the compact host drawer that may cover the main content and create a new menu. This will ensure that the focus of navigation remains on a single entity within the narrow window.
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

/// Respond to updates in the top bar as needed. Click to open/activate the singleton settings tab and directly access the "About" section (keep the confirmation dialog for leaving the gate and the unsaved drafts).
///
/// It is necessary to complete the session initialization during the first opening through
/// `open_preferences_tab` (default is to navigate to the appearance page). Then, switch the target
/// partition to “About” to prevent the initialization from resetting the target category.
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

/// On the right side of the top bar, at the very left corner of the ribbon, there is a "Update"
/// reminder button that can be activated as needed (with a status semantic dot; does not
/// participate in toolbar custom dragging). This prevents interference with the existing right-side
/// tool icons when they need to be displayed or hidden.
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

/// Unified execution of the command panel to open the gate: Silently ignores cases where there is a modal dialog box, exit process, or system confirmation box.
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

/// Render and create/import `+` toolbar buttons; use click-triggered controlled popover functions compatible with real-world dragging and drop menus, based on native `Popup`.
///
/// If the read-only recovery or connection service is unavailable, the trigger should be disabled
/// to prevent the display of an empty menu. When the service is available, the button `on_click`
/// acts as the control switch. Ensure that when the `+` button is pressed and dragged, the menu
/// will smoothly switch without causing any accidental menu displays. Clicking on the button will
/// reliably toggle between creating a new menu and importing an existing one.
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

    let button = button
        .open(root.create_host_menu_open)
        .on_click(cx.listener(|root, event: &ClickEvent, window, cx| {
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
            let suppressed = std::mem::take(&mut root.suppress_next_create_host_click);
            if matches!(event, ClickEvent::Mouse(_)) && suppressed {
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
    let dismiss_root = root_entity.clone();
    let theme = ctx.theme;
    crate::ui_popup::ControlledPopup::new("workbench-create-host-popover", button)
        .appearance(false)
        .overlay_closable(false)
        .anchor(toolbar_menu_anchor(zone))
        .offset(px(4.))
        .auto_flip()
        .open(root.create_host_menu_open)
        .on_dismiss(move |_, app| {
            dismiss_root.update(app, |root, cx| {
                if root.create_host_menu_open || root.create_host_menu.is_some() {
                    root.dismiss_create_host_menu();
                    cx.notify();
                }
            });
        })
        .content(move |popup_state, window, cx| {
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

            let popup_state = popup_state.downgrade();
            let dismiss_root = root_entity.downgrade();
            window
                .subscribe(&menu, cx, move |_, _: &DismissEvent, window, cx| {
                    if let Some(popup_state) = popup_state.upgrade() {
                        popup_state.update(cx, |state, cx| {
                            state.dismiss(window, cx);
                        });
                    } else if let Some(root_entity) = dismiss_root.upgrade() {
                        root_entity.update(cx, |root, cx| {
                            root.dismiss_create_host_menu();
                            cx.notify();
                        });
                    }
                })
                .detach();

            menu
        })
        .into_any_element()
}

/// Fill in options for creating new hosts, local hosts, groups, and conditional SSH Config imports. Independent drop-down menus and overflow sub-menus are used together.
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

/// The menu selection action is delayed until `RootView`. It waits for the pop-up menu to close and regain focus before proceeding.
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

/// Delayed distribution of newly created/imported navigation events: Wait until the dropdown menu is closed and the focus has been restored before proceeding to the unified routing process.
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

/// The width of the drop-down menu is adjusted proportionally to the current text size. This ensures that the menu text remains visible even when the font size is increased significantly.
///
/// @author kongweiguang
fn scaled_menu_width(base_width: f32, theme: ThemeTokens) -> gpui_kit::Pixels {
    px(base_width * theme.text_body.as_f32() / MENU_FONT_BASE_SIZE)
}

/// When the toolbar icons on the workbench are dragged by the pointer, a compact floating preview appears to follow the pointer. This preview uses only theme-related semantic tokens for representation.
///
/// @author kongweiguang
pub(super) struct ToolbarChromeDragPreview {
    icon: ToolIcon,
    label: SharedString,
    theme: ThemeTokens,
}

impl ToolbarChromeDragPreview {
    /// Create a toolbar icon for drag-and-drop preview views, which can be used for real-world dragging and regression testing during the lifecycle.
    ///
    /// @author kongweiguang
    pub(super) fn new(icon: ToolIcon, label: SharedString, theme: ThemeTokens) -> Self {
        Self { icon, label, theme }
    }
}

impl Render for ToolbarChromeDragPreview {
    /// Displays the icon and abbreviation of the button being dragged, afin to avoid obstructing the target placement area due to the crowded toolbar.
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
