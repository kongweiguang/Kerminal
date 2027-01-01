//! Applies semantic color projections to the controls and basic themes in the GPUI Kit.
//!
//! @author kongweiguang

use std::sync::Arc;

use gpui_kit::component::Theme as KitTheme;

use super::{ThemeTokens, UI_TRANSITION_DURATION};

/// The Kit control inherits the button states from the product semantic color palette, preventing
/// any residual colors from the default buttons in the new theme. The Windows standard interface
/// continues to use the Segoe UI font with the same priority as in the old CSS, while the terminal
/// font is still controlled independently. By default, the Kit uses a font size of 16px rem. The
/// application only syncs the geometric roles and does not override user text scaling when changing
/// color schemes. The terminal font size is still controlled independently. The standard floating
/// layer uses the same short transition as the workbench, ensuring that dynamic effects are still
/// determined by the Kit and system capabilities. The external focus glow is turned off, covering
/// all input types such as text, passwords, multi-line inputs, numbers, and combinations. The Kit’s
/// focused thin border is retained, allowing for both compact layout and easy identification of
/// keyboard focus. The editor retains syntax highlighting, only syncing the reading face and line
/// numbers, to avoid any remnants of the old palette’s black slots.
///
/// @author kongweiguang
pub(super) fn apply_kit_palette(theme: &mut KitTheme, tokens: ThemeTokens) {
    let dark = theme.mode.is_dark();
    let primary = tokens.primary;
    let primary_hover = tokens.primary_hover;
    let primary_active = primary_hover;
    let primary_foreground = tokens.primary_foreground;
    let sidebar_primary_foreground = primary_foreground;
    let colors = &mut theme.colors;
    colors.background = tokens.background;
    colors.foreground = tokens.foreground;
    colors.muted_foreground = tokens.muted;
    colors.border = tokens.border;
    colors.input = tokens.border;
    colors.sidebar = tokens.sidebar;
    colors.sidebar_foreground = tokens.foreground;
    colors.sidebar_border = tokens.border;
    colors.sidebar_accent = tokens.selected;
    colors.sidebar_accent_foreground = tokens.selected_foreground;
    colors.sidebar_primary = primary;
    colors.sidebar_primary_foreground = sidebar_primary_foreground;
    colors.popover = tokens.panel;
    colors.popover_foreground = tokens.foreground;
    colors.accent = tokens.selected;
    colors.accent_foreground = tokens.selected_foreground;
    colors.primary = primary;
    colors.primary_hover = primary_hover;
    colors.primary_active = primary_active;
    colors.primary_foreground = primary_foreground;
    colors.button = tokens.secondary;
    colors.button_hover = tokens.hover;
    colors.button_active = tokens.selected;
    colors.button_foreground = tokens.foreground;
    colors.button_primary = primary;
    colors.button_primary_hover = primary_hover;
    colors.button_primary_active = primary_active;
    colors.button_primary_foreground = colors.primary_foreground;
    colors.button_secondary = tokens.secondary;
    colors.button_secondary_hover = tokens.hover;
    colors.button_secondary_active = tokens.selected;
    colors.button_secondary_foreground = tokens.foreground;
    colors.description_list_label = tokens.secondary;
    colors.description_list_label_foreground = tokens.muted;
    colors.caret = tokens.accent;
    colors.progress_bar = tokens.primary;
    colors.slider_bar = tokens.primary;
    colors.slider_thumb = tokens.primary_foreground;
    colors.secondary = tokens.secondary;
    colors.secondary_hover = tokens.hover;
    colors.secondary_active = tokens.selected;
    colors.secondary_foreground = tokens.foreground;
    colors.list = tokens.panel;
    colors.list_even = tokens.panel;
    colors.list_head = tokens.sidebar;
    colors.list_hover = tokens.hover;
    colors.list_active = tokens.selected;
    colors.list_active_border = tokens.accent;
    colors.tab = tokens.panel;
    colors.tab_bar = tokens.background;
    colors.tab_bar_segmented = tokens.secondary;
    colors.tab_active = tokens.selected;
    colors.tab_active_foreground = tokens.selected_foreground;
    colors.tab_foreground = tokens.muted;
    colors.table = tokens.panel;
    colors.table_even = tokens.panel;
    colors.table_hover = tokens.hover;
    colors.table_active = tokens.selected;
    colors.table_active_border = tokens.accent;
    colors.table_head = tokens.sidebar;
    colors.table_head_foreground = tokens.muted;
    colors.table_foot = tokens.sidebar;
    colors.table_foot_foreground = tokens.muted;
    colors.table_row_border = tokens.border;
    // The text selection area is derived directly from the accent layer, with controllable transparency settings. This prevents any further dilution of the already subtle selected area, ensuring that the input/editor areas remain clearly visible.
    colors.selection = tokens.accent.alpha(if dark { 0.28 } else { 0.24 });
    colors.ring = tokens.accent;
    colors.drag_border = tokens.accent;
    colors.drop_target = tokens.selected;
    colors.group_box = tokens.panel;
    colors.group_box_foreground = tokens.foreground;
    colors.muted = tokens.secondary;
    colors.skeleton = tokens.secondary;
    // Kit’s switch features a borderless design, with the round button being pure white in color.
    // If the light-colored, nearly-white secondary element is reused, the switch will blend
    // seamlessly into the white panel. All elements are mapped as “border” characters, ensuring
    // that both the closed track, the panel, and the white button remain clearly visible regardless
    // of the color scheme used.
    colors.switch = tokens.border;
    // The foreground of the switch thumb button and the emphasis button is consistent. The regular text color is not used.
    colors.switch_thumb = tokens.primary_foreground;
    colors.overlay = tokens.dialog_scrim;
    // The scroll bar track should be transparent so as not to obstruct the panel or wallpaper. When
    // the mouse pointer is over the scroll bar, the opacity should be increased for clear feedback.
    // This prevents any confusion caused by similar colors between “s subtle” and “muted” states,
    // which could lead to no change when the scroll bar is hovered over.
    colors.scrollbar = tokens.background.opacity(0.);
    colors.scrollbar_thumb = tokens.muted.opacity(if dark { 0.42 } else { 0.36 });
    colors.scrollbar_thumb_hover = tokens.muted.opacity(if dark { 0.72 } else { 0.64 });
    colors.title_bar = tokens.background;
    colors.title_bar_border = tokens.border;
    colors.status_bar = tokens.panel;
    colors.status_bar_border = tokens.border;
    colors.window_border = tokens.border;
    colors.success = tokens.success;
    colors.success_hover = tokens.success.opacity(0.95);
    colors.success_active = tokens.success.opacity(0.9);
    colors.success_foreground = tokens.foreground_on(tokens.success);
    colors.button_success = colors.success;
    colors.button_success_hover = colors.success_hover;
    colors.button_success_active = colors.success_active;
    colors.button_success_foreground = colors.success_foreground;
    colors.warning = tokens.warning;
    colors.warning_hover = tokens.warning.opacity(0.95);
    colors.warning_active = tokens.warning.opacity(0.9);
    colors.warning_foreground = tokens.foreground_on(tokens.warning);
    colors.button_warning = colors.warning;
    colors.button_warning_hover = colors.warning_hover;
    colors.button_warning_active = colors.warning_active;
    colors.button_warning_foreground = colors.warning_foreground;
    colors.danger = tokens.error;
    colors.danger_hover = tokens.error.opacity(0.95);
    colors.danger_active = tokens.error.opacity(0.9);
    colors.danger_foreground = tokens.foreground_on(tokens.error);
    colors.button_danger = colors.danger;
    colors.button_danger_hover = colors.danger_hover;
    colors.button_danger_active = colors.danger_active;
    colors.button_danger_foreground = colors.danger_foreground;
    colors.info = tokens.primary;
    colors.info_hover = tokens.primary_hover;
    colors.info_active = tokens.primary_hover;
    colors.info_foreground = tokens.primary_foreground;
    colors.button_info = colors.info;
    colors.button_info_hover = colors.info_hover;
    colors.button_info_active = colors.info_active;
    colors.button_info_foreground = colors.info_foreground;
    colors.link = tokens.accent;
    colors.link_hover = tokens.accent;
    colors.link_active = tokens.accent;
    let editor_style = &mut Arc::make_mut(&mut theme.highlight_theme).style;
    editor_style.editor_background = Some(tokens.code_surface());
    editor_style.editor_gutter_background = Some(tokens.code_surface());
    editor_style.editor_active_line = Some(tokens.surface_hover());
    editor_style.editor_line_number = Some(tokens.muted);
    editor_style.editor_active_line_number = Some(tokens.foreground);
    theme.radius = tokens.control_radius;
    theme.radius_lg = tokens.radius_dialog;
    theme.motion.duration_normal = UI_TRANSITION_DURATION;
    #[cfg(target_os = "windows")]
    if theme.font_family != "Segoe UI" {
        // Windows continues the old practice of giving priority to Latin-based fonts in CSS. Additionally, DirectWrite is used to match Chinese characters with appropriate glyphs. This setting only takes effect when the settings are reset to the system default values.
        theme.font_family = "Segoe UI".into();
    }
    theme.focus_ring = false;
}
