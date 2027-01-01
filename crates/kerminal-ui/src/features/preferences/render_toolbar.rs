//! 偏好设置“工具栏”分类：统一管理六区图标位置、顺序、显隐与工具面板打开方向。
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

/// 图标位置下拉触发器固定宽度，确保七组所有行共享同一列对齐主轴。
const ZONE_CONTROL_WIDTH_REMS: f32 = 8.25;
/// 面板方向下拉触发器固定宽度；动作项保留等宽空槽避免后续按钮左移。
const PLACEMENT_CONTROL_WIDTH_REMS: f32 = 6.25;
/// 拖放预览卡片最小宽度，防止拖动短名称项时浮层过窄抖动。
const DRAG_PREVIEW_MIN_WIDTH_REMS: f32 = 9.0;

/// 单条工具栏项渲染规格，成组传递位置、排序与状态以避免长参数列表错位。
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

/// 工具栏编辑页的七个分区容器：六个可见工作台锚点区 + 一个已隐藏区。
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
    /// 渲染设置页“工具栏”分类：全部修改即时进入草稿预览并防抖 CAS 自动保存，不另设保存按钮。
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

    /// 渲染工具栏页头与右侧“全部显示 / 恢复默认”轻量动作，统一使用设置页页头层级。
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

    /// 渲染单个分组区块（六区之一或已隐藏区）：标题行在分组容器外，容器内以 1px 细线分隔行，避免卡片套卡片。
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

    /// 渲染可折行工具栏项：前导组承载拖拽手柄、图标槽与标题说明，尾随控件组承载位置菜单、
    /// 面板方向、上下移与显隐开关；窄窗时控件组自动折行右对齐，避免压碎标题说明或裁切出界。
    /// 首尾行应用同心内圆角，保证隐藏底色与拖拽悬停高亮严格贴合外框圆角。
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

    /// 在当前分组内交换相邻项顺序，跳过其它分组、未注册插件与历史 Context 项。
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

    /// 将拖拽项投放到目标行上：同组向后拖时插到目标后以支持两项直接互换，其余情况插到目标前。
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

    /// 将拖拽项投放到目标分组尾部（含空区落点），拒绝禁止落点。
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

    /// 通过下拉菜单修改图标所属分区；对禁止分区做二次兜底拒绝。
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

    /// 切换任意工具栏项的显隐状态；允许全部隐藏，不再强制保留至少一项。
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

    /// 修改工具项的面板打开方向，动作项无面板方向因此不经过此入口。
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

    /// 取消隐藏所有当前可编辑工具栏项，同时保留未注册插件与历史 Context 项原状。
    ///
    /// @author kongweiguang
    fn show_all_toolbar_items(&mut self, cx: &mut Context<Self>) {
        let editable = editable_toolbar_items(&self.registered_plugin_tools);
        self.apply_toolbar_mutation(
            move |tool_rail| apply_show_all_editable(tool_rail, &editable),
            cx,
        );
    }

    /// 将所有可编辑工具栏项恢复默认顺序、默认分区、全显与默认面板方向，无损保留未注册插件与 Context。
    ///
    /// @author kongweiguang
    fn restore_default_toolbar(&mut self, cx: &mut Context<Self>) {
        let editable = editable_toolbar_items(&self.registered_plugin_tools);
        self.apply_toolbar_mutation(
            move |tool_rail| apply_restore_default_editable(tool_rail, &editable),
            cx,
        );
    }

    /// 仅在工具栏配置确有变化时进入统一的 `edit_toolbar_settings` 预览与防抖自动保存管线。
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

/// 渲染区域概览统计条，安静展示六区与已隐藏数量，不堆叠彩色徽标或阴影。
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
    /// 返回稳定的 DOM/ElementId 后缀，便于无障碍与测试定位。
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

    /// 返回分组卡片标题，与工作台六个真实锚点区域一一对应。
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

    /// 返回区域概览条使用的紧凑名称，避免窄窗时频繁折行。
    ///
    /// @author kongweiguang
    fn short_label(self) -> SharedString {
        match self {
            Self::Zone(zone) => zone_short_label(zone),
            Self::Hidden => crate::locale::text("已隐藏", "Hidden"),
        }
    }

    /// 返回空分区的安静拖放提示文案。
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

/// 返回六区在下拉触发器、下拉选项与概览条共用的短名称。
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

/// 返回工具面板五种打开方向的统一双语文案。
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

/// 返回五个内置动作与所有工具项（内置 + 已注册外部插件）的展示元数据；
/// 内置动作直接复用 `toolbar_chrome::builtin_action_presentation` 保证标题、说明与图标单一真相源。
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

/// 构造当前窗口可编辑的全部工具栏项集合：13 个内置项 + 已注册外部插件工具（不含历史 Context）。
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

/// 按当前设置顺序投影全部可编辑项，缺失的新注册插件追加到末尾而不改动原顺序。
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

/// 判断某工具栏项当前归属的编辑分组（已隐藏优先，否则取生效分区）。
///
/// @author kongweiguang
fn effective_bucket(settings: &ToolRailSettings, item: ToolbarItemId) -> ToolbarBucket {
    if settings.is_hidden(item) {
        ToolbarBucket::Hidden
    } else {
        ToolbarBucket::Zone(settings.effective_zone(item))
    }
}

/// 投影指定分组内按当前顺序排列的可编辑工具栏项。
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

/// 判断工具栏项是否允许落入目标分组；`ToggleHostSidebar` 禁止进入左边栏底部。
///
/// @author kongweiguang
fn item_allows_bucket(item: ToolbarItemId, bucket: ToolbarBucket) -> bool {
    match bucket {
        ToolbarBucket::Zone(zone) => item.allows_zone(zone),
        ToolbarBucket::Hidden => true,
    }
}

/// 仅比较可编辑项的生效顺序、显隐、分区与面板方向，决定“恢复默认”按钮是否禁用。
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

/// 在变更顺序前补齐缺失的可编辑项，避免已注册插件尚未写入 `order` 时丢失位置。
///
/// @author kongweiguang
fn ensure_editable_in_order(settings: &mut ToolRailSettings, editable: &[ToolbarItemId]) {
    for &item in editable {
        if !settings.order.contains(&item) {
            settings.order.push(item);
        }
    }
}

/// 在目标分组内交换指定项与相邻项的全局索引，不干扰其它分组、未注册插件与 Context。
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

/// 将 `source` 投放到目标分组中的 `target` 上；跨区或跨显隐时同步更新归属。
///
/// 同分组内且 `source` 原先位于 `target` 之前时，将 `source` 插到 `target` 之后，
/// 保证两项同组向后拖拽可直接互换顺序，与工作台直接拖拽共享同一重排语义。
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

/// 将 `source` 追加到目标分组末尾（支持空区落点），拒绝禁止区域投放。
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

/// 同步拖拽项在目标分组中的显隐与分区归属；拖入“已隐藏”保留其原记忆分区。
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

/// 通过位置下拉更新图标所属分区；保留显隐状态，并对禁止区域做兜底拦截。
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

/// 通过开关切换工具栏项显隐，允许全部隐藏。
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

/// 更新工具项的面板打开方向。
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

/// 取消隐藏所有可编辑项，不触碰未注册插件与历史 Context 的隐藏记录。
///
/// @author kongweiguang
fn apply_show_all_editable(settings: &mut ToolRailSettings, editable: &[ToolbarItemId]) -> bool {
    let before = settings.hidden.len();
    settings.hidden.retain(|item| !editable.contains(item));
    settings.hidden.len() != before
}

/// 将可编辑项恢复默认配置，同时无损保留未注册插件工具与历史 Context 的顺序与配置。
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

/// 仅替换可编辑项在全局顺序中的槽位，保持未注册插件与历史 Context 的相对位置不变。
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

/// 拖放预览浮层沿用应用语义令牌，不引入额外硬编码颜色或阴影。
///
/// @author kongweiguang
struct ToolbarDragPreview {
    label: SharedString,
    theme: ThemeTokens,
}

impl Render for ToolbarDragPreview {
    /// 预览只展示当前拖拽项名称，固定最小宽度防止拖动过程中尺寸跳动。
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
