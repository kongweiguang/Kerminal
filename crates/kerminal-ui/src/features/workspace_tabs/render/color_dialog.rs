//! Custom color dialog for tab groups; reuses the shared HSV color wheel and provides a live group-header preview for the current theme.
//!
//! @author kongweiguang

use gpui_kit::{
    App, AppContext as _, Context, Entity, Hsla, IntoElement, Render, SharedString, Subscription,
    Window,
    base::StyledExt as _,
    component::{
        WindowExt as _,
        button::{Button, ButtonVariants as _},
        color_picker::ColorPickerState,
        dialog::DialogEntrance,
    },
    div,
    prelude::*,
    px,
};
use kerminal_application::workspace::WorkspaceTabGroupColor;

use super::super::{WorkspaceTabEvent, WorkspaceTabs, hsla_to_custom_hex, tab_group_color_tint};
use crate::{features::preferences::color_picker::ColorPickerView, theme::ThemeTokens};

/// Body of the custom color dialog: holds only temporary wheel state and never modifies the workspace snapshot until the user explicitly clicks "Apply".
///
/// @author kongweiguang
struct GroupCustomColorDialogContent {
    group_title: SharedString,
    picker_state: Entity<ColorPickerState>,
    picker_view: Entity<ColorPickerView>,
    fallback_color: Hsla,
    _subscription: Subscription,
}

impl GroupCustomColorDialogContent {
    /// Initializes the wheel from the group's actual current color, shows the HEX field by default, and still lets the user switch to RGB/HSL.
    ///
    /// @author kongweiguang
    fn new(
        group_title: SharedString,
        initial_color: Hsla,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let picker_state = cx.new(|cx| {
            let mut state = ColorPickerState::new(window, cx).default_value(initial_color);
            state.set_active_tab(2, cx);
            state
        });
        let picker_view =
            cx.new(|cx| ColorPickerView::new_inline(picker_state.clone(), window, cx));
        let subscription = cx.observe(&picker_state, |_, _, cx| cx.notify());
        Self {
            group_title,
            picker_state,
            picker_view,
            fallback_color: initial_color,
            _subscription: subscription,
        }
    }

    /// Returns the current wheel preview value, falling back to the color captured at open so submission always yields a valid `#rrggbb`.
    ///
    /// @author kongweiguang
    fn current_color(&self, cx: &App) -> Hsla {
        self.picker_state
            .read(cx)
            .displayed_color()
            .unwrap_or(self.fallback_color)
    }
}

impl Render for GroupCustomColorDialogContent {
    /// Shows a live badge preview matching the top tab bar above, and reuses the shared native HSV color wheel below.
    ///
    /// @author kongweiguang
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = ThemeTokens::current(window, cx).for_workbench();
        let color = self.current_color(cx);
        let hex_label = hsla_to_custom_hex(color).to_ascii_uppercase();

        div()
            .w_full()
            .flex()
            .flex_col()
            .gap(theme.metrics.gap)
            .child(
                div()
                    .w_full()
                    .px(theme.metrics.gap)
                    .py(theme.metrics.gap / 2.)
                    .rounded(theme.control_radius)
                    .border_1()
                    .border_color(theme.border)
                    .bg(theme.sidebar)
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(theme.metrics.gap)
                    .child(
                        div()
                            .relative()
                            .h(px(36.))
                            .flex()
                            .items_center()
                            .child(
                                div()
                                    .h(px(28.))
                                    .px_2()
                                    .flex()
                                    .items_center()
                                    .gap_1p5()
                                    .rounded(theme.control_radius)
                                    .bg(color.opacity(0.14))
                                    .child(div().w(px(3.)).h(px(14.)).rounded_full().bg(color))
                                    .child(
                                        div()
                                            .max_w(px(150.))
                                            .overflow_hidden()
                                            .whitespace_nowrap()
                                            .text_ellipsis()
                                            .text_size(theme.text_sm)
                                            .font_medium()
                                            .text_color(theme.foreground)
                                            .child(self.group_title.clone()),
                                    ),
                            )
                            .child(
                                div()
                                    .absolute()
                                    .left_0()
                                    .right_0()
                                    .bottom_0()
                                    .h(px(2.))
                                    .rounded_full()
                                    .bg(color),
                            ),
                    )
                    .child(
                        div()
                            .flex_none()
                            .text_size(theme.text_xs)
                            .text_color(theme.muted)
                            .child(hex_label),
                    ),
            )
            .child(self.picker_view.clone())
    }
}

/// Opens the custom color dialog for the specified tab group; captures a stable group ID and emits `SetGroupColor` once on confirmation.
/// Cancel or Escape closes directly without modifying any workspace state.
///
/// @author kongweiguang
pub(super) fn open_custom_group_color_dialog(
    entity: Entity<WorkspaceTabs>,
    group_id: String,
    window: &mut Window,
    app: &mut App,
) {
    let theme = ThemeTokens::current(window, app).for_workbench();
    let Some((group_title, initial_color)) = entity.read(app).groups.iter().find_map(|group| {
        (group.id == group_id).then(|| {
            (
                group.title.clone(),
                tab_group_color_tint(group.color.as_ref(), theme),
            )
        })
    }) else {
        return;
    };

    let content = app.new(|cx| {
        GroupCustomColorDialogContent::new(group_title.clone(), initial_color, window, cx)
    });
    let apply_content = content.clone();
    let apply_entity = entity.clone();
    let apply_group_id = group_id.clone();
    let commit = move |app: &mut App| {
        let color = apply_content.read(app).current_color(app);
        let hex = hsla_to_custom_hex(color);
        if let Some(parsed) = WorkspaceTabGroupColor::parse_custom_hex(&hex) {
            apply_entity.update(app, |_, cx| {
                cx.emit(WorkspaceTabEvent::SetGroupColor {
                    group_id: apply_group_id.clone(),
                    color: Some(parsed),
                });
            });
        }
    };

    let ok_commit = commit.clone();
    window.open_dialog(app, move |dialog, window, app| {
        let theme = ThemeTokens::current(window, app).for_workbench();
        let button_commit = commit.clone();
        let ok_action_commit = ok_commit.clone();
        let footer = crate::ui_surface::dialog_actions(theme)
            .child(
                Button::new("workspace-group-custom-color-cancel")
                    .compact()
                    .label(crate::locale::text("取消", "Cancel"))
                    .on_click(|_, window, app| {
                        window.close_dialog(app);
                    }),
            )
            .child(
                Button::new("workspace-group-custom-color-apply")
                    .compact()
                    .primary()
                    .label(crate::locale::text("应用", "Apply"))
                    .on_click(move |_, window, app| {
                        button_commit(app);
                        window.close_dialog(app);
                    }),
            );
        dialog
            .centered()
            .entrance(DialogEntrance::Fade)
            .width(px(308.))
            .title(crate::locale::text("自定义分组颜色", "Custom group color"))
            .child(content.clone())
            .footer(footer)
            .on_ok(move |_, _, app| {
                ok_action_commit(app);
                true
            })
            .on_cancel(|_, _, _| true)
    });
}
