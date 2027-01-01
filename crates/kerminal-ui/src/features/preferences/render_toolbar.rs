//! Preferable configuration for the “Toolbar” category: It allows for unified management of the positions, order, visibility, and opening direction of icons in the six different areas.
//!
//! @author kongweiguang

use gpui_kit::{
    AnyElement, AppContext as _, ClickEvent, Context, CursorStyle, FontWeight, IntoElement, Render,
    SharedString, Window,
    assets::IconName,
    component::{
        Disableable as _, Icon,
        button::{Button, ButtonVariants as _},
        menu::{DropdownMenu as _, PopupMenuItem},
        switch::Switch,
        tooltip::Tooltip,
    },
    div,
    prelude::*,
    px, rems,
};
use kerminal_application::preferences::{
    ToolRailPanelPlacement, ToolRailSettings, ToolRailToolId, ToolbarItemId, ToolbarZone,
};

use crate::{
    plugins::tools::{ToolPresentation, builtin_presentation},
    theme::ThemeTokens,
};

use super::super::{
    layout::{
        settings_block, settings_group, settings_group_inner_radius, settings_page_header,
        settings_scroll_page, settings_section_heading,
    },
    panel::PreferencesPanel,
    render_settings::settings_ghost_variant,
};

/// The icon’s position is set to a fixed width, ensuring that all seven groups of rows share the same column for alignment with the main axis.
const ZONE_CONTROL_WIDTH_REMS: f32 = 8.25;
/// The dropdown trigger for the panel direction has a fixed width. The action items are arranged in equally wide empty spaces, to prevent any need for subsequent buttons to be moved to the left.
const PLACEMENT_CONTROL_WIDTH_REMS: f32 = 6.25;
/// Adjust the minimum width of the drag-and-drop preview card to prevent the overlay from being too narrow when dragging short name items.
const DRAG_PREVIEW_MIN_WIDTH_REMS: f32 = 9.0;

/// For each toolbar item, the render specifications are grouped together. The position, sorting, and status of these items are also organized to avoid misalignment due to long parameter lists.
///
/// @author kongweiguang
struct ToolbarRowSpec<'a> {
    item: ToolbarItemId,
    bucket: ToolbarBucket,
    index: usize,
    bucket_len: usize,
    tool_rail: &'a ToolRailSettings,
    locked: bool,
    theme: ThemeTokens,
}

/// The toolbar editing page consists of seven sections: six visible workbench anchor points, and one hidden section.
///
/// @author kongweiguang
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ToolbarBucket {
    Zone(ToolbarZone),
    Hidden,
}

const ALL_BUCKETS: [ToolbarBucket; 7] = [
    ToolbarBucket::Zone(ToolbarZone::TopLeft),
    ToolbarBucket::Zone(ToolbarZone::TopRight),
    ToolbarBucket::Zone(ToolbarZone::LeftBottom),
    ToolbarBucket::Zone(ToolbarZone::LeftBottomRight),
    ToolbarBucket::Zone(ToolbarZone::RightMain),
    ToolbarBucket::Zone(ToolbarZone::RightBottom),
    ToolbarBucket::Hidden,
];

const ALL_ZONES: [ToolbarZone; 6] = [
    ToolbarZone::TopLeft,
    ToolbarZone::TopRight,
    ToolbarZone::LeftBottom,
    ToolbarZone::LeftBottomRight,
    ToolbarZone::RightMain,
    ToolbarZone::RightBottom,
];

const ALL_PLACEMENTS: [ToolRailPanelPlacement; 5] = [
    ToolRailPanelPlacement::Top,
    ToolRailPanelPlacement::Bottom,
    ToolRailPanelPlacement::Left,
    ToolRailPanelPlacement::Attached,
    ToolRailPanelPlacement::Center,
];

impl PreferencesPanel {
    /// On the render settings page, under the "Toolbar" category: All modifications will immediately enter the draft preview mode. The debounce function is also activated. CAS automatically saves the changes, and no separate save button is required.
    ///
    /// @author kongweiguang
    pub(super) fn render_toolbar(
        &mut self,
        theme: ThemeTokens,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let Some(settings) = self.settings.as_ref().map(|draft| draft.value().clone()) else {
            return self.render_settings_loading(theme);
        };
        let locked = self.settings_controls_locked();
        let tool_rail = settings.tool_rail;
        let editable = editable_toolbar_items(&self.registered_plugin_tools);
        let hidden_count = bucket_items(&tool_rail, &editable, ToolbarBucket::Hidden).len();
        let at_default = is_toolbar_at_default(&tool_rail, &editable);

        let overview_strip = render_zone_overview_strip(&tool_rail, &editable, theme);
        let bucket_sections = ALL_BUCKETS
            .into_iter()
            .map(|bucket| {
                let items = bucket_items(&tool_rail, &editable, bucket);
                self.render_toolbar_bucket(bucket, &items, &tool_rail, locked, theme, cx)
            })
            .collect::<Vec<_>>();

        settings_scroll_page("preferences-toolbar", &self.content_scroll, theme)
            .child(
                settings_block()
                    .gap(theme.metrics.section_gap)
                    .child(self.render_toolbar_header(
                        locked,
                        hidden_count == 0,
                        at_default,
                        theme,
                        cx,
                    ))
                    .child(overview_strip),
            )
            .children(
                bucket_sections
                    .into_iter()
                    .map(|bucket| settings_block().child(bucket)),
            )
            .child(settings_block().child(self.render_save_notice(theme)))
    }

    /// The header of the render toolbar and the "Show All/Restore Default" button on the right side should use the same level as the settings page header.
    ///
    /// @author kongweiguang
    fn render_toolbar_header(
        &self,
        locked: bool,
        all_visible: bool,
        at_default: bool,
        theme: ThemeTokens,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        settings_page_header(
            crate::locale::text("工具栏", "Toolbar"),
            Some(crate::locale::text(
                "统一管理顶部导航栏左右、左边栏底部左右与右边栏的图标位置、顺序及工具面板打开方向；也支持直接在工作台工具栏拖拽换位，修改即时生效。",
                "Manage icon placement, order, visibility, and tool panel direction across the top bar, left sidebar footer (left/right), and right rail. You can also drag icons directly on the workbench toolbars.",
            )),
            Some(
                div()
                    .flex()
                    .items_center()
                    .gap(theme.metrics.gap / 2.)
                    .child(
                        Button::new("preferences-toolbar-show-all")
                            .compact()
                            .custom(settings_ghost_variant(theme, cx))
                            .icon(IconName::Eye)
                            .label(crate::locale::text("全部显示", "Show all"))
                            .disabled(locked || all_visible)
                            .on_click(cx.listener(|panel, _: &ClickEvent, _, cx| {
                                panel.show_all_toolbar_items(cx);
                            })),
                    )
                    .child(
                        Button::new("preferences-toolbar-reset")
                            .compact()
                            .custom(settings_ghost_variant(theme, cx))
                            .icon(IconName::RotateCcw)
                            .label(crate::locale::text("恢复默认", "Restore defaults"))
                            .disabled(locked || at_default)
                            .on_click(cx.listener(|panel, _: &ClickEvent, _, cx| {
                                panel.restore_default_toolbar(cx);
                            })),
                    )
                    .into_any_element(),
            ),
            theme,
        )
        .id("preferences-toolbar-header")
        .into_any_element()
    }

    /// Render a single group block (one of the six zones or hidden zones): The title row is outside the group container, and the rows within the container are separated by a 1px thin line to avoid overlapping cards.
    ///
    /// @author kongweiguang
    fn render_toolbar_bucket(
        &self,
        bucket: ToolbarBucket,
        items: &[ToolbarItemId],
        tool_rail: &ToolRailSettings,
        locked: bool,
        theme: ThemeTokens,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let count_badge = div()
            .px(theme.metrics.gap)
            .py_0p5()
            .rounded(theme.radius_sm)
            .bg(theme.muted_surface())
            .text_size(theme.text_xs)
            .text_color(theme.muted)
            .child(items.len().to_string())
            .into_any_element();

        let mut group = settings_group(theme)
            .id(format!("preferences-toolbar-bucket-{}", bucket.id()))
            .overflow_hidden()
            .can_drop(move |dragged, _, _| {
                !locked
                    && dragged
                        .downcast_ref::<ToolbarItemId>()
                        .is_some_and(|item| item_allows_bucket(*item, bucket))
            })
            .on_drop(cx.listener(move |panel, dragged: &ToolbarItemId, _, cx| {
                panel.drop_toolbar_item_at_end(*dragged, bucket, cx);
            }))
            .drag_over::<ToolbarItemId>(move |style, dragged, _, _| {
                if !locked && item_allows_bucket(*dragged, bucket) {
                    style.border_color(theme.accent)
                } else {
                    style
                }
            });

        if items.is_empty() {
            group = group.child(
                div()
                    .id(format!("preferences-toolbar-empty-{}", bucket.id()))
                    .w_full()
                    .min_h(theme.metrics.toolbar_height + theme.metrics.gap)
                    .px(theme.metrics.panel_padding)
                    .py(theme.metrics.gap)
                    .flex()
                    .items_center()
                    .justify_center()
                    .text_size(theme.text_xs)
                    .text_color(theme.muted)
                    .child(bucket.empty_hint()),
            );
        } else {
            let rows = items
                .iter()
                .copied()
                .enumerate()
                .map(|(index, item)| {
                    self.render_toolbar_row(
                        ToolbarRowSpec {
                            item,
                            bucket,
                            index,
                            bucket_len: items.len(),
                            tool_rail,
                            locked,
                            theme,
                        },
                        cx,
                    )
                })
                .collect::<Vec<_>>();
            group = group.children(rows);
        }

        div()
            .w_full()
            .min_w(px(0.))
            .flex()
            .flex_col()
            .gap(theme.metrics.gap)
            .child(settings_section_heading(
                bucket.title(),
                Some(count_badge),
                theme,
            ))
            .child(group)
            .into_any_element()
    }

    /// The renderable toolbar items are arranged in a folded-line format. The leading control group
    /// includes the drag handle, icon slots, and title descriptions. The trailing control group
    /// contains the position menu, panel orientation, up/down movement controls, and visibility
    /// switches. When the window is narrow, the control groups automatically align to the right,
    /// ensuring that the title descriptions are not obscured or cut off by the window boundaries.
    /// The first and last lines use concentric inner rounded corners to ensure that the hidden
    /// background color and the highlighted elements during drag and hover strictly fit within the
    /// rounded corners of the outer frame.
    ///
    /// @author kongweiguang
    fn render_toolbar_row(&self, spec: ToolbarRowSpec<'_>, cx: &mut Context<Self>) -> AnyElement {
        let ToolbarRowSpec {
            item,
            bucket,
            index,
            bucket_len,
            tool_rail,
            locked,
            theme,
        } = spec;
        let presentation = toolbar_item_presentation(item, &self.registered_plugin_tools);
        let label = presentation.label();
        let description = presentation.description();
        let icon = presentation.icon();
        let hidden = tool_rail.is_hidden(item);
        let current_zone = tool_rail.effective_zone(item);
        let item_key = item.as_str().to_owned();
        let drag_label = label.clone();
        let drag_tooltip = crate::locale::text(
            format!("拖动排序或跨区移动 {label}"),
            format!("Drag to reorder or move {label}"),
        );
        let description_tooltip = description.clone();
        let can_move_up = index > 0;
        let can_move_down = index + 1 < bucket_len;
        let panel_entity = cx.entity();

        let drag_handle = div()
            .id(format!("preferences-toolbar-drag-{item_key}"))
            .w(theme.metrics.control_height)
            .h(theme.metrics.control_height)
            .flex_shrink_0()
            .flex()
            .items_center()
            .justify_center()
            .rounded(theme.control_radius)
            .text_color(theme.muted)
            .when(!locked, |handle| handle.cursor(CursorStyle::OpenHand))
            .tooltip(move |window, cx| Tooltip::new(drag_tooltip.clone()).build(window, cx))
            .child(
                Icon::new(IconName::GripVertical)
                    .size(theme.metrics.icon_size)
                    .text_color(theme.muted),
            )
            .when(!locked, move |handle| {
                handle.on_drag(item, move |_, _, _, app| {
                    app.new(|_| ToolbarDragPreview {
                        label: drag_label.clone(),
                        theme,
                    })
                })
            });

        let icon_slot = div()
            .id(format!("preferences-toolbar-icon-{item_key}"))
            .w(theme.metrics.control_height)
            .h(theme.metrics.control_height)
            .flex_shrink_0()
            .flex()
            .items_center()
            .justify_center()
            .rounded(theme.radius_sm)
            .bg(theme.subtle_background())
            .child(
                icon.component(if hidden {
                    theme.muted
                } else {
                    theme.foreground
                })
                .size(theme.metrics.icon_size),
            );

        let text_slot = div()
            .flex_1()
            .min_w(px(0.))
            .overflow_hidden()
            .flex()
            .flex_col()
            .child(
                div()
                    .truncate()
                    .text_size(theme.text_sm)
                    .font_weight(theme.settings_medium_font_weight())
                    .text_color(if hidden {
                        theme.muted
                    } else {
                        theme.foreground
                    })
                    .child(label.clone()),
            )
            .child(
                div()
                    .id(format!("preferences-toolbar-desc-{item_key}"))
                    .truncate()
                    .text_size(theme.text_xs)
                    .text_color(theme.muted)
                    .tooltip(move |window, cx| {
                        Tooltip::new(description_tooltip.clone()).build(window, cx)
                    })
                    .child(description),
            );

        let zone_menu_entity = panel_entity.clone();
        let current_zone_label = zone_short_label(current_zone);
        let zone_selector = Button::new(format!("preferences-toolbar-zone-{item_key}"))
            .compact()
            .outline()
            .disabled(locked)
            .w(rems(ZONE_CONTROL_WIDTH_REMS))
            .h(theme.metrics.control_height)
            .flex_shrink_0()
            .rounded(theme.control_radius)
            .bg(theme.field_surface())
            .border_color(theme.strong_border())
            .text_color(theme.foreground)
            .when(locked, |button| button.opacity(0.5))
            .dropdown_caret(true)
            .accessibility_label(crate::locale::text(
                format!("{label} 图标位置：{current_zone_label}"),
                format!("{label} icon zone: {current_zone_label}"),
            ))
            .tooltip(current_zone_label.clone())
            .child(
                div()
                    .min_w(px(0.))
                    .flex_1()
                    .truncate()
                    .text_left()
                    .text_size(theme.text_xs)
                    .child(current_zone_label),
            )
            .dropdown_menu(move |menu, _, _| {
                let mut menu = crate::ui_popup::dropdown_menu(menu, theme);
                for candidate_zone in ALL_ZONES {
                    let allowed = item.allows_zone(candidate_zone);
                    let menu_label = if allowed {
                        zone_short_label(candidate_zone)
                    } else {
                        let base = zone_short_label(candidate_zone);
                        crate::locale::text(
                            format!("{base}（主机栏收起后不可用）"),
                            format!("{base} (unavailable when sidebar is collapsed)"),
                        )
                    };
                    let mut entry = PopupMenuItem::new(menu_label)
                        .checked(allowed && candidate_zone == current_zone)
                        .disabled(!allowed);
                    if allowed {
                        let entity = zone_menu_entity.clone();
                        entry = entry.on_click(move |_, _, app| {
                            entity.update(app, |panel, cx| {
                                panel.set_toolbar_item_zone(item, candidate_zone, cx);
                            });
                        });
                    }
                    menu = menu.item(entry);
                }
                menu
            });

        let placement_slot: AnyElement = match item {
            ToolbarItemId::Tool(tool) => {
                let current_placement = tool_rail.effective_panel_placement(tool);
                let current_placement_label = placement_label(current_placement);
                let placement_entity = panel_entity.clone();
                Button::new(format!("preferences-toolbar-placement-{item_key}"))
                    .compact()
                    .outline()
                    .disabled(locked)
                    .w(rems(PLACEMENT_CONTROL_WIDTH_REMS))
                    .h(theme.metrics.control_height)
                    .flex_shrink_0()
                    .rounded(theme.control_radius)
                    .bg(theme.field_surface())
                    .border_color(theme.strong_border())
                    .text_color(theme.foreground)
                    .when(locked, |button| button.opacity(0.5))
                    .dropdown_caret(true)
                    .accessibility_label(crate::locale::text(
                        format!("{label} 面板方向：{current_placement_label}"),
                        format!("{label} panel direction: {current_placement_label}"),
                    ))
                    .tooltip(current_placement_label.clone())
                    .child(
                        div()
                            .min_w(px(0.))
                            .flex_1()
                            .truncate()
                            .text_left()
                            .text_size(theme.text_xs)
                            .child(current_placement_label),
                    )
                    .dropdown_menu(move |menu, _, _| {
                        let mut menu = crate::ui_popup::dropdown_menu(menu, theme);
                        for candidate in ALL_PLACEMENTS {
                            let entity = placement_entity.clone();
                            menu = menu.item(
                                PopupMenuItem::new(placement_label(candidate))
                                    .checked(candidate == current_placement)
                                    .on_click(move |_, _, app| {
                                        entity.update(app, |panel, cx| {
                                            panel.set_toolbar_tool_placement(tool, candidate, cx);
                                        });
                                    }),
                            );
                        }
                        menu
                    })
                    .into_any_element()
            }
            ToolbarItemId::Action(_) => div()
                .w(rems(PLACEMENT_CONTROL_WIDTH_REMS))
                .h(theme.metrics.control_height)
                .flex_shrink_0()
                .into_any_element(),
        };

        let move_up_button = Button::new(format!("preferences-toolbar-up-{item_key}"))
            .compact()
            .custom(settings_ghost_variant(theme, cx))
            .w(theme.metrics.control_height)
            .h(theme.metrics.control_height)
            .flex_shrink_0()
            .icon(IconName::ArrowUp)
            .disabled(locked || !can_move_up)
            .accessibility_label(crate::locale::text(
                format!("上移 {label}"),
                format!("Move up {label}"),
            ))
            .tooltip(crate::locale::text("上移", "Move up"))
            .on_click(cx.listener(move |panel, _: &ClickEvent, _, cx| {
                panel.move_toolbar_item_in_bucket(item, bucket, -1, cx);
            }));

        let move_down_button = Button::new(format!("preferences-toolbar-down-{item_key}"))
            .compact()
            .custom(settings_ghost_variant(theme, cx))
            .w(theme.metrics.control_height)
            .h(theme.metrics.control_height)
            .flex_shrink_0()
            .icon(IconName::ArrowDown)
            .disabled(locked || !can_move_down)
            .accessibility_label(crate::locale::text(
                format!("下移 {label}"),
                format!("Move down {label}"),
            ))
            .tooltip(crate::locale::text("下移", "Move down"))
            .on_click(cx.listener(move |panel, _: &ClickEvent, _, cx| {
                panel.move_toolbar_item_in_bucket(item, bucket, 1, cx);
            }));

        let visibility_switch = div()
            .id(format!("preferences-toolbar-visibility-slot-{item_key}"))
            .flex_shrink_0()
            .flex()
            .items_center()
            .child(
                Switch::new(format!("preferences-toolbar-visible-{item_key}"))
                    .checked(!hidden)
                    .disabled(locked)
                    .accessibility_label(crate::locale::text(
                        format!("{} {label}", if hidden { "显示" } else { "隐藏" }),
                        format!("{} {label}", if hidden { "Show" } else { "Hide" }),
                    ))
                    .on_change(cx.listener(move |panel, visible: &bool, _, cx| {
                        panel.set_toolbar_item_visible(item, *visible, cx);
                    })),
            );

        let inner_radius = settings_group_inner_radius(theme);
        let is_first = index == 0;
        let is_last = index + 1 == bucket_len;

        let leading_group = div()
            .flex_1()
            .min_w(rems(10.))
            .flex()
            .items_center()
            .gap(theme.metrics.gap)
            .child(drag_handle)
            .child(icon_slot)
            .child(text_slot);

        let controls_cluster = div()
            .flex_shrink_0()
            .max_w_full()
            .ml_auto()
            .flex()
            .flex_wrap()
            .items_center()
            .gap(theme.metrics.gap)
            .child(zone_selector)
            .child(placement_slot)
            .child(move_up_button)
            .child(move_down_button)
            .child(visibility_switch);

        div()
            .id(format!("preferences-toolbar-row-{item_key}"))
            .w_full()
            .min_w(px(0.))
            .min_h(theme.metrics.toolbar_height + theme.metrics.gap)
            .when(index > 0, |row| row.border_t_1().border_color(theme.border))
            .when(is_first, |row| row.rounded_t(inner_radius))
            .when(is_last, |row| row.rounded_b(inner_radius))
            .px(theme.metrics.panel_padding)
            .py(theme.metrics.gap)
            .flex()
            .flex_wrap()
            .items_center()
            .justify_between()
            .gap(theme.metrics.gap)
            .when(hidden, |row| row.bg(theme.subtle_background()))
            .can_drop(move |dragged, _, _| {
                !locked
                    && dragged
                        .downcast_ref::<ToolbarItemId>()
                        .is_some_and(|source| item_allows_bucket(*source, bucket))
            })
            .on_drop(cx.listener(move |panel, dragged: &ToolbarItemId, _, cx| {
                panel.drop_toolbar_item_onto(*dragged, item, bucket, cx);
            }))
            .drag_over::<ToolbarItemId>(move |style, dragged, _, _| {
                if !locked && *dragged != item && item_allows_bucket(*dragged, bucket) {
                    style.bg(theme.accent.opacity(0.14))
                } else {
                    style
                }
            })
            .child(leading_group)
            .child(controls_cluster)
            .into_any_element()
    }

    /// Swap the order of adjacent items within the current group, skipping all other groups, unregistered plugins, and historical Context items.
    ///
    /// @author kongweiguang
    fn move_toolbar_item_in_bucket(
        &mut self,
        item: ToolbarItemId,
        bucket: ToolbarBucket,
        direction: isize,
        cx: &mut Context<Self>,
    ) {
        let editable = editable_toolbar_items(&self.registered_plugin_tools);
        self.apply_toolbar_mutation(
            move |tool_rail| {
                apply_move_item_in_bucket(tool_rail, &editable, item, bucket, direction)
            },
            cx,
        );
    }

    /// Drag the items onto the desired rows: When dragging an item backward within the same group, it will be inserted behind the target item, allowing for direct swapping of both items. In other cases, the item will be inserted in front of the target item.
    ///
    /// @author kongweiguang
    fn drop_toolbar_item_onto(
        &mut self,
        source: ToolbarItemId,
        target: ToolbarItemId,
        target_bucket: ToolbarBucket,
        cx: &mut Context<Self>,
    ) {
        let editable = editable_toolbar_items(&self.registered_plugin_tools);
        self.apply_toolbar_mutation(
            move |tool_rail| {
                apply_drop_item_onto(tool_rail, &editable, source, target, target_bucket)
            },
            cx,
        );
    }

    /// Drag the items to the end of the target group (including any empty slots available). Any attempts to place the items elsewhere will be rejected.
    ///
    /// @author kongweiguang
    fn drop_toolbar_item_at_end(
        &mut self,
        source: ToolbarItemId,
        target_bucket: ToolbarBucket,
        cx: &mut Context<Self>,
    ) {
        let editable = editable_toolbar_items(&self.registered_plugin_tools);
        self.apply_toolbar_mutation(
            move |tool_rail| apply_drop_item_at_end(tool_rail, &editable, source, target_bucket),
            cx,
        );
    }

    /// Modify the partition to which the icon belongs through the drop-down menu; apply a secondary fallback rejection for prohibited partitions.
    ///
    /// @author kongweiguang
    fn set_toolbar_item_zone(
        &mut self,
        item: ToolbarItemId,
        zone: ToolbarZone,
        cx: &mut Context<Self>,
    ) {
        let editable = editable_toolbar_items(&self.registered_plugin_tools);
        self.apply_toolbar_mutation(
            move |tool_rail| apply_set_item_zone(tool_rail, &editable, item, zone),
            cx,
        );
    }

    /// You can switch the visibility of any toolbar item. All items can be hidden, and there is no longer any requirement to keep at least one item visible.
    ///
    /// @author kongweiguang
    fn set_toolbar_item_visible(
        &mut self,
        item: ToolbarItemId,
        visible: bool,
        cx: &mut Context<Self>,
    ) {
        let editable = editable_toolbar_items(&self.registered_plugin_tools);
        self.apply_toolbar_mutation(
            move |tool_rail| apply_set_item_visible(tool_rail, &editable, item, visible),
            cx,
        );
    }

    /// The panel for modifying the direction of tool items is open in a certain direction. As for action items, they don’t have any panels, so they don’t go through this entry point.
    ///
    /// @author kongweiguang
    fn set_toolbar_tool_placement(
        &mut self,
        tool: ToolRailToolId,
        placement: ToolRailPanelPlacement,
        cx: &mut Context<Self>,
    ) {
        let editable = editable_toolbar_items(&self.registered_plugin_tools);
        self.apply_toolbar_mutation(
            move |tool_rail| apply_set_tool_placement(tool_rail, &editable, tool, placement),
            cx,
        );
    }

    /// Cancel hiding all currently editable toolbar items, while keeping unregistered plugins and historical context items in their original state.
    ///
    /// @author kongweiguang
    fn show_all_toolbar_items(&mut self, cx: &mut Context<Self>) {
        let editable = editable_toolbar_items(&self.registered_plugin_tools);
        self.apply_toolbar_mutation(
            move |tool_rail| apply_show_all_editable(tool_rail, &editable),
            cx,
        );
    }

    /// Resets all editable toolbar items to their default order, partition settings, display mode, and panel orientation. All unregistered plugins and Context data are preserved without any loss.
    ///
    /// @author kongweiguang
    fn restore_default_toolbar(&mut self, cx: &mut Context<Self>) {
        let editable = editable_toolbar_items(&self.registered_plugin_tools);
        self.apply_toolbar_mutation(
            move |tool_rail| apply_restore_default_editable(tool_rail, &editable),
            cx,
        );
    }

    /// The unified `edit_toolbar_settings` preview and debounce automatic saving pipeline will only be activated when there are changes in the toolbar configuration.
    ///
    /// @author kongweiguang
    fn apply_toolbar_mutation(
        &mut self,
        mutate: impl FnOnce(&mut ToolRailSettings) -> bool,
        cx: &mut Context<Self>,
    ) {
        let _ = self.edit_toolbar_settings(mutate, cx);
    }
}

/// Render area overview statistics, displaying the number of six zones and hidden items in a quiet manner. No colored logos or shadows are stacked.
///
/// @author kongweiguang
fn render_zone_overview_strip(
    tool_rail: &ToolRailSettings,
    editable: &[ToolbarItemId],
    theme: ThemeTokens,
) -> AnyElement {
    let cells = ALL_BUCKETS
        .into_iter()
        .map(|bucket| {
            let count = bucket_items(tool_rail, editable, bucket).len();
            div()
                .flex()
                .items_center()
                .gap(theme.metrics.gap / 2.)
                .text_size(theme.text_xs)
                .child(div().text_color(theme.muted).child(bucket.short_label()))
                .child(
                    div()
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(theme.foreground)
                        .child(count.to_string()),
                )
        })
        .collect::<Vec<_>>();

    settings_group(theme)
        .id("preferences-toolbar-overview")
        .px(theme.metrics.panel_padding)
        .py(theme.metrics.gap)
        .flex_row()
        .flex_wrap()
        .items_center()
        .gap_x(theme.metrics.section_gap)
        .gap_y(theme.metrics.gap / 2.)
        .children(cells)
        .into_any_element()
}

impl ToolbarBucket {
    /// Returns a stable DOM/ElementId suffix, making it easier to identify elements during accessibility and testing processes.
    ///
    /// @author kongweiguang
    const fn id(self) -> &'static str {
        match self {
            Self::Zone(ToolbarZone::TopLeft) => "top-left",
            Self::Zone(ToolbarZone::TopRight) => "top-right",
            Self::Zone(ToolbarZone::LeftBottom) => "left-bottom",
            Self::Zone(ToolbarZone::LeftBottomRight) => "left-bottom-right",
            Self::Zone(ToolbarZone::RightMain) => "right-main",
            Self::Zone(ToolbarZone::RightBottom) => "right-bottom",
            Self::Hidden => "hidden",
        }
    }

    /// Returns the title of each group card, which corresponds to one of the six designated areas on the dashboard.
    ///
    /// @author kongweiguang
    fn title(self) -> SharedString {
        match self {
            Self::Zone(ToolbarZone::TopLeft) => {
                crate::locale::text("顶部导航栏左侧", "Top bar · Left")
            }
            Self::Zone(ToolbarZone::TopRight) => {
                crate::locale::text("顶部导航栏右侧", "Top bar · Right")
            }
            Self::Zone(ToolbarZone::LeftBottom) => {
                crate::locale::text("左边栏底部 · 左侧", "Left sidebar · Bottom left")
            }
            Self::Zone(ToolbarZone::LeftBottomRight) => {
                crate::locale::text("左边栏底部 · 右侧", "Left sidebar · Bottom right")
            }
            Self::Zone(ToolbarZone::RightMain) => {
                crate::locale::text("右边栏 · 上部", "Right rail · Main")
            }
            Self::Zone(ToolbarZone::RightBottom) => {
                crate::locale::text("右边栏 · 底部", "Right rail · Bottom")
            }
            Self::Hidden => crate::locale::text("已隐藏", "Hidden"),
        }
    }

    /// Return the compact name used in the area overview bar. This prevents excessive line wrapping when the window width is limited.
    ///
    /// @author kongweiguang
    fn short_label(self) -> SharedString {
        match self {
            Self::Zone(zone) => zone_short_label(zone),
            Self::Hidden => crate::locale::text("已隐藏", "Hidden"),
        }
    }

    /// Returns the quiet drag-and-drop notification text for an empty partition.
    ///
    /// @author kongweiguang
    fn empty_hint(self) -> SharedString {
        match self {
            Self::Hidden => crate::locale::text(
                "暂无已隐藏图标，拖放到此处或关闭右侧开关即可隐藏",
                "No hidden items. Drag here or switch an item off to hide it.",
            ),
            Self::Zone(_) => crate::locale::text(
                "暂无图标，拖动其它区域的项到此处即可移入",
                "No items in this zone. Drag an item here to place it.",
            ),
        }
    }
}

/// Returns the short name used for Region 6, which is shared among the dropdown menu items, options, and overview bar.
///
/// @author kongweiguang
fn zone_short_label(zone: ToolbarZone) -> SharedString {
    match zone {
        ToolbarZone::TopLeft => crate::locale::text("左上角", "Top left"),
        ToolbarZone::TopRight => crate::locale::text("顶栏右侧", "Top right"),
        ToolbarZone::LeftBottom => crate::locale::text("左底 · 左侧", "Bottom left"),
        ToolbarZone::LeftBottomRight => crate::locale::text("左底 · 右侧", "Bottom right"),
        ToolbarZone::RightMain => crate::locale::text("右边栏上部", "Right main"),
        ToolbarZone::RightBottom => crate::locale::text("右边栏底部", "Right bottom"),
    }
}

/// Returns the unified dual-language description of the five possible opening directions in the tool panel.
///
/// @author kongweiguang
fn placement_label(placement: ToolRailPanelPlacement) -> SharedString {
    match placement {
        ToolRailPanelPlacement::Top => crate::locale::text("上边", "Top"),
        ToolRailPanelPlacement::Bottom => crate::locale::text("下边", "Bottom"),
        ToolRailPanelPlacement::Left => crate::locale::text("左边", "Left"),
        ToolRailPanelPlacement::Attached => crate::locale::text("右边", "Right"),
        ToolRailPanelPlacement::Center => crate::locale::text("悬浮框", "Floating"),
    }
}

/// Returns the metadata for five built-in actions and all available tools (both built-in actions
/// and registered external plugins). The built-in actions use
/// `toolbar_chrome::builtin_action_presentation` to ensure that their titles, descriptions, and
/// icons come from a single source.
///
/// @author kongweiguang
fn toolbar_item_presentation(
    item: ToolbarItemId,
    registered_plugin_tools: &[(ToolRailToolId, ToolPresentation)],
) -> ToolPresentation {
    match item {
        ToolbarItemId::Action(action) => {
            crate::root::toolbar_chrome::builtin_action_presentation(action)
        }
        ToolbarItemId::Tool(tool) => builtin_presentation(tool)
            .or_else(|| {
                registered_plugin_tools
                    .iter()
                    .find(|(candidate, _)| *candidate == tool)
                    .map(|(_, presentation)| presentation.clone())
            })
            .unwrap_or_else(|| {
                ToolPresentation::new(
                    tool.as_str().to_owned(),
                    crate::locale::text("外部插件工具", "External plugin tool"),
                    IconName::Puzzle,
                )
            }),
    }
}

/// All editable toolbar items for the current window have been constructed: 13 built-in items + registered external plugins (excluding historical data).
///
/// @author kongweiguang
fn editable_toolbar_items(
    registered_plugin_tools: &[(ToolRailToolId, ToolPresentation)],
) -> Vec<ToolbarItemId> {
    let mut items = ToolbarItemId::default_toolbar_order();
    for (tool, _) in registered_plugin_tools {
        if *tool == ToolRailToolId::Context {
            continue;
        }
        let item = ToolbarItemId::Tool(*tool);
        if !items.contains(&item) {
            items.push(item);
        }
    }
    items
}

/// All editable items are projected according to the current setting order. Any missing newly registered plugins will be appended at the end, without affecting the original order.
///
/// @author kongweiguang
fn ordered_editable_items(
    settings: &ToolRailSettings,
    editable: &[ToolbarItemId],
) -> Vec<ToolbarItemId> {
    let mut ordered = Vec::with_capacity(editable.len());
    for &item in &settings.order {
        if editable.contains(&item) && !ordered.contains(&item) {
            ordered.push(item);
        }
    }
    for &item in editable {
        if !ordered.contains(&item) {
            ordered.push(item);
        }
    }
    ordered
}

/// Determines the editing group to which a certain toolbar item currently belongs. If the group is hidden, it will be considered as belonging to the default editing group; otherwise, the setting of the effective editing group will apply.
///
/// @author kongweiguang
fn effective_bucket(settings: &ToolRailSettings, item: ToolbarItemId) -> ToolbarBucket {
    if settings.is_hidden(item) {
        ToolbarBucket::Hidden
    } else {
        ToolbarBucket::Zone(settings.effective_zone(item))
    }
}

/// Projections of editable toolbar items within the specified group, arranged in chronological order.
///
/// @author kongweiguang
fn bucket_items(
    settings: &ToolRailSettings,
    editable: &[ToolbarItemId],
    bucket: ToolbarBucket,
) -> Vec<ToolbarItemId> {
    ordered_editable_items(settings, editable)
        .into_iter()
        .filter(|&item| effective_bucket(settings, item) == bucket)
        .collect()
}

/// Determine whether the toolbar items are allowed to be placed in the target group. `ToggleHostSidebar` prohibits their placement at the bottom of the left sidebar.
///
/// @author kongweiguang
fn item_allows_bucket(item: ToolbarItemId, bucket: ToolbarBucket) -> bool {
    match bucket {
        ToolbarBucket::Zone(zone) => item.allows_zone(zone),
        ToolbarBucket::Hidden => true,
    }
}

/// Only those editable items whose order of execution, visibility, partitioning, and panel orientation differ will be considered. Based on these differences, the “Restore to Default” button will be enabled or disabled accordingly.
///
/// @author kongweiguang
fn is_toolbar_at_default(settings: &ToolRailSettings, editable: &[ToolbarItemId]) -> bool {
    if ordered_editable_items(settings, editable) != editable {
        return false;
    }
    for &item in editable {
        if settings.is_hidden(item) || settings.effective_zone(item) != item.default_zone() {
            return false;
        }
        if let ToolbarItemId::Tool(tool) = item
            && settings.effective_panel_placement(tool) != ToolRailPanelPlacement::default()
        {
            return false;
        }
    }
    true
}

/// Please fill in any missing editable items before changing the order, to avoid losing the positions of certain elements when those plugins have not yet been written into `order`.
///
/// @author kongweiguang
fn ensure_editable_in_order(settings: &mut ToolRailSettings, editable: &[ToolbarItemId]) {
    for &item in editable {
        if !settings.order.contains(&item) {
            settings.order.push(item);
        }
    }
}

/// Within the target group, the global indices of specified items and adjacent items are exchanged. This process does not interfere with other groups, unregistered plugins, or the Context.
///
/// @author kongweiguang
fn apply_move_item_in_bucket(
    settings: &mut ToolRailSettings,
    editable: &[ToolbarItemId],
    item: ToolbarItemId,
    bucket: ToolbarBucket,
    direction: isize,
) -> bool {
    if !matches!(direction, -1 | 1) || !editable.contains(&item) {
        return false;
    }
    ensure_editable_in_order(settings, editable);
    let indices = settings
        .order
        .iter()
        .enumerate()
        .filter_map(|(index, &candidate)| {
            (editable.contains(&candidate) && effective_bucket(settings, candidate) == bucket)
                .then_some(index)
        })
        .collect::<Vec<_>>();
    let Some(position) = indices
        .iter()
        .position(|&order_index| settings.order[order_index] == item)
    else {
        return false;
    };
    let target_position = position as isize + direction;
    let Some(target_order_index) = usize::try_from(target_position)
        .ok()
        .and_then(|pos| indices.get(pos).copied())
    else {
        return false;
    };
    settings.order.swap(indices[position], target_order_index);
    true
}

/// Deploy `source` to the `target` in the target group. During cross-regional or cross-hidden/visible operations, the ownership will be updated accordingly.
///
/// When items within the same group are originally arranged before `target`, by placing `source`
/// after `target`, it ensures that these two items can be easily swapped in order when dragged
/// backward. This maintains the same sorting semantics as when dragging directly on the workbench.
///
/// @author kongweiguang
fn apply_drop_item_onto(
    settings: &mut ToolRailSettings,
    editable: &[ToolbarItemId],
    source: ToolbarItemId,
    target: ToolbarItemId,
    target_bucket: ToolbarBucket,
) -> bool {
    if source == target
        || !editable.contains(&source)
        || !editable.contains(&target)
        || !item_allows_bucket(source, target_bucket)
    {
        return false;
    }
    let before = settings.clone();
    ensure_editable_in_order(settings, editable);
    match target_bucket {
        ToolbarBucket::Zone(zone) => {
            let _ = settings.reorder_drop_onto(source, target, zone);
        }
        ToolbarBucket::Hidden => {
            let same_bucket = effective_bucket(settings, source) == ToolbarBucket::Hidden;
            let source_was_before_target = match (
                settings
                    .order
                    .iter()
                    .position(|&candidate| candidate == source),
                settings
                    .order
                    .iter()
                    .position(|&candidate| candidate == target),
            ) {
                (Some(source_idx), Some(target_idx)) => source_idx < target_idx,
                _ => false,
            };
            apply_bucket_membership(settings, source, ToolbarBucket::Hidden);
            settings.order.retain(|&candidate| candidate != source);
            if let Some(target_index) = settings
                .order
                .iter()
                .position(|&candidate| candidate == target)
            {
                let insert_index = if same_bucket && source_was_before_target {
                    target_index + 1
                } else {
                    target_index
                };
                settings.order.insert(insert_index, source);
            } else {
                settings.order.push(source);
            }
        }
    }
    *settings != before
}

/// Append `source` at the end of the target group (empty placeholders are also supported). Any attempts to place items in prohibited areas will be rejected.
///
/// @author kongweiguang
fn apply_drop_item_at_end(
    settings: &mut ToolRailSettings,
    editable: &[ToolbarItemId],
    source: ToolbarItemId,
    target_bucket: ToolbarBucket,
) -> bool {
    if !editable.contains(&source) || !item_allows_bucket(source, target_bucket) {
        return false;
    }
    if effective_bucket(settings, source) == target_bucket
        && bucket_items(settings, editable, target_bucket).last() == Some(&source)
    {
        return false;
    }
    let before = settings.clone();
    ensure_editable_in_order(settings, editable);
    apply_bucket_membership(settings, source, target_bucket);
    settings.order.retain(|&candidate| candidate != source);
    let insert_index = settings
        .order
        .iter()
        .enumerate()
        .rev()
        .find_map(|(index, &candidate)| {
            (editable.contains(&candidate)
                && effective_bucket(settings, candidate) == target_bucket)
                .then_some(index + 1)
        })
        .unwrap_or(settings.order.len());
    settings.order.insert(insert_index, source);
    *settings != before
}

/// Synchronizes the display and hiding of items in the target group, as well as their assignment to specific partitions. Items marked as “Hidden” will remain in their original memory partitions.
///
/// @author kongweiguang
fn apply_bucket_membership(
    settings: &mut ToolRailSettings,
    item: ToolbarItemId,
    bucket: ToolbarBucket,
) {
    match bucket {
        ToolbarBucket::Hidden => {
            if !settings.hidden.contains(&item) {
                settings.hidden.push(item);
            }
        }
        ToolbarBucket::Zone(zone) => {
            settings.hidden.retain(|&candidate| candidate != item);
            settings.zones.insert(item, zone);
        }
    }
}

/// Update the partition to which the icon belongs through a location dropdown menu; retain the visibility status, and implement fallback interception for prohibited areas.
///
/// @author kongweiguang
fn apply_set_item_zone(
    settings: &mut ToolRailSettings,
    editable: &[ToolbarItemId],
    item: ToolbarItemId,
    zone: ToolbarZone,
) -> bool {
    if !editable.contains(&item) || !item.allows_zone(zone) {
        return false;
    }
    if settings.effective_zone(item) == zone && settings.zones.get(&item) == Some(&zone) {
        return false;
    }
    settings.zones.insert(item, zone);
    true
}

/// You can switch the visibility of toolbar items using the switches. All items can be hidden at the same time.
///
/// @author kongweiguang
fn apply_set_item_visible(
    settings: &mut ToolRailSettings,
    editable: &[ToolbarItemId],
    item: ToolbarItemId,
    visible: bool,
) -> bool {
    if !editable.contains(&item) {
        return false;
    }
    if visible {
        let before = settings.hidden.len();
        settings.hidden.retain(|&candidate| candidate != item);
        settings.hidden.len() != before
    } else if !settings.hidden.contains(&item) {
        settings.hidden.push(item);
        true
    } else {
        false
    }
}

/// The direction in which the panel for updating tool items is opened.
///
/// @author kongweiguang
fn apply_set_tool_placement(
    settings: &mut ToolRailSettings,
    editable: &[ToolbarItemId],
    tool: ToolRailToolId,
    placement: ToolRailPanelPlacement,
) -> bool {
    if !editable.contains(&ToolbarItemId::Tool(tool)) {
        return false;
    }
    if settings.effective_panel_placement(tool) == placement
        && settings.panel_placements.get(&tool) == Some(&placement)
    {
        return false;
    }
    settings.panel_placements.insert(tool, placement);
    true
}

/// Cancel hiding all editable items, without affecting the hiding settings of unregistered plugins and historical contexts.
///
/// @author kongweiguang
fn apply_show_all_editable(settings: &mut ToolRailSettings, editable: &[ToolbarItemId]) -> bool {
    let before = settings.hidden.len();
    settings.hidden.retain(|item| !editable.contains(item));
    settings.hidden.len() != before
}

/// The editable items will be restored to their default settings. Meanwhile, the order and configurations of unregistered plugins and historical contexts will be preserved without any loss.
///
/// @author kongweiguang
fn apply_restore_default_editable(
    settings: &mut ToolRailSettings,
    editable: &[ToolbarItemId],
) -> bool {
    if is_toolbar_at_default(settings, editable) {
        return false;
    }
    settings.order = merge_editable_order(&settings.order, editable, editable);
    settings.hidden.retain(|item| !editable.contains(item));
    settings.bottom.clear();
    for &item in editable {
        settings.zones.insert(item, item.default_zone());
        if let ToolbarItemId::Tool(tool) = item {
            settings
                .panel_placements
                .insert(tool, ToolRailPanelPlacement::default());
        }
    }
    true
}

/// Only the slots where editable items are located are replaced in the overall sequence. The relative positions of unregistered plugins and historical contexts remain unchanged.
///
/// @author kongweiguang
fn merge_editable_order(
    existing: &[ToolbarItemId],
    ordered_editable: &[ToolbarItemId],
    editable: &[ToolbarItemId],
) -> Vec<ToolbarItemId> {
    let mut replacement = ordered_editable.iter().copied();
    let mut result = Vec::with_capacity(existing.len().max(ordered_editable.len()));
    for &item in existing {
        if editable.contains(&item) {
            if let Some(next) = replacement.next() {
                result.push(next);
            }
        } else {
            result.push(item);
        }
    }
    result.extend(replacement);
    result
}

/// The drag-and-drop preview overlay continues to use application-specific tokens for semantic identification, without any additional hard-coded colors or shadows.
///
/// @author kongweiguang
struct ToolbarDragPreview {
    label: SharedString,
    theme: ThemeTokens,
}

impl Render for ToolbarDragPreview {
    /// The preview only shows the name of the item being dragged. A fixed minimum width is maintained to prevent changes in the item’s size during dragging.
    ///
    /// @author kongweiguang
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        div()
            .min_w(rems(DRAG_PREVIEW_MIN_WIDTH_REMS))
            .px(self.theme.metrics.panel_padding)
            .py(self.theme.metrics.gap)
            .rounded(self.theme.control_radius)
            .border_1()
            .border_color(self.theme.border)
            .bg(self.theme.floating_surface)
            .text_color(self.theme.foreground)
            .text_size(self.theme.text_sm)
            .child(self.label.clone())
    }
}

#[cfg(test)]
#[path = "../../../tests/unit/preferences_toolbar.rs"]
mod tests;
