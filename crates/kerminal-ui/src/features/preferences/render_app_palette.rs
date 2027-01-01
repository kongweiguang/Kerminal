//! Application palette selection and lightweight preview; the terminal palette is handled by its own settings page.
//!
//! @author kongweiguang

use gpui_kit::{
    Context, InteractiveElement as _, IntoElement, ParentElement as _, Styled as _,
    WindowAppearance,
    component::{
        FocusableExt as _,
        radio::{Radio, RadioGroup},
    },
    div,
    prelude::FluentBuilder as _,
    relative, rems,
};
use kerminal_application::preferences::{AppColorScheme, ThemeMode};

use crate::theme::ThemeTokens;

use super::panel::PreferencesPanel;

/// At regular widths each column baseline takes 30% (stable three columns in two rows); very narrow viewports relax to 46% (two columns in three rows) so names are not squeezed.
///
/// @author kongweiguang
const PALETTE_COLUMN_BASIS_THREE: f32 = 0.30;
const PALETTE_COLUMN_BASIS_TWO: f32 = 0.46;

/// Use the stable built-in palette order and Kit radio semantics; every selection enters the existing draft and save flow.
/// After wrapping by column baselines, the horizontal group evenly distributes the remaining row width; the three columns align with the appearance tab and the last column no longer leaves whitespace.
///
/// @author kongweiguang
pub(super) fn app_color_scheme_choices(
    selected: AppColorScheme,
    mode: ThemeMode,
    appearance: WindowAppearance,
    disabled: bool,
    narrow_two_column: bool,
    theme: ThemeTokens,
    cx: &mut Context<PreferencesPanel>,
) -> RadioGroup {
    let column_basis = if narrow_two_column {
        PALETTE_COLUMN_BASIS_TWO
    } else {
        PALETTE_COLUMN_BASIS_THREE
    };
    let radios = AppColorScheme::ALL
        .into_iter()
        .map(|scheme| {
            let name = color_scheme_name(scheme);
            let preview = ThemeTokens::for_scheme(appearance, mode, scheme);
            let selected_here = scheme == selected;
            Radio::new(scheme.as_str())
                .debug_selector(move || format!("app-color-{}", scheme.as_str()))
                // The baseline width guarantees stable three columns at regular viewports and stable two columns at very narrow ones; the remaining row width is then evenly distributed per column,
                // so the rightmost column shares one right edge with the full-row controls in the same form.
                .flex_basis(relative(column_basis))
                .flex_grow(1.)
                .max_w(relative(1.))
                .min_w(rems(0.))
                .p_2()
                .rounded(theme.control_radius)
                .border_1()
                .border_color(if selected_here {
                    theme.accent.opacity(0.45)
                } else {
                    theme.border
                })
                .bg(if selected_here {
                    theme.surface_selected()
                } else {
                    theme.muted_surface()
                })
                .when(!disabled, |radio| {
                    radio.hover(move |style| {
                        style.bg(if selected_here {
                            theme.surface_selected()
                        } else {
                            theme.surface_hover()
                        })
                    })
                })
                .when(disabled, |radio| radio.opacity(0.6))
                .label(name)
                .accessibility_label(crate::locale::text(
                    format!("应用配色：{name}"),
                    format!("App color scheme: {name}"),
                ))
                .focus_ring(true)
                .child(palette_preview(preview))
        })
        .collect::<Vec<_>>();

    RadioGroup::horizontal("app-color-schemes")
        .w_full()
        .min_w(rems(0.))
        .disabled(disabled)
        .selected_index(
            AppColorScheme::ALL
                .iter()
                .position(|scheme| *scheme == selected),
        )
        .children(radios)
        .on_change(cx.listener(|panel, index: &usize, _, cx| {
            if let Some(next) = AppColorScheme::ALL.get(*index).copied() {
                panel.edit_settings(|settings| settings.app_color_scheme = next, cx);
            }
        }))
}

/// The name is display-only; stable identity and configuration storage are both provided by the enum itself.
///
/// @author kongweiguang
fn color_scheme_name(scheme: AppColorScheme) -> &'static str {
    match scheme {
        AppColorScheme::Kerminal => "Kerminal",
        AppColorScheme::JetBrains => "JetBrains",
        AppColorScheme::Fleet => "Fleet",
        AppColorScheme::Xcode => "Xcode",
        AppColorScheme::Claude => "Claude",
        AppColorScheme::VsCode => "VS Code",
    }
}

/// Thumbnails only project real semantic colors; they do not read images, open new windows, or change the current global theme.
/// Add a light border so pure-white panel previews do not blend into the white settings card in light mode.
///
/// @author kongweiguang
fn palette_preview(theme: ThemeTokens) -> impl IntoElement {
    div()
        .w_full()
        .h_8()
        .overflow_hidden()
        .rounded(theme.radius_sm)
        .border_1()
        .border_color(theme.border.opacity(0.65))
        .bg(theme.background)
        .flex()
        .child(div().w_3().h_full().bg(theme.sidebar))
        .child(
            div()
                .flex_1()
                .min_w(rems(0.))
                .h_full()
                .p_1()
                .flex()
                .flex_col()
                .gap_1()
                .bg(theme.panel)
                .child(
                    div()
                        .w_6()
                        .h_1()
                        .rounded(theme.radius_sm)
                        .bg(theme.foreground),
                )
                .child(div().w_8().h_1().rounded(theme.radius_sm).bg(theme.muted))
                .child(div().w_4().h_1().rounded(theme.radius_sm).bg(theme.accent)),
        )
}

#[cfg(test)]
#[path = "../../../tests/unit/preferences_app_palette.rs"]
mod tests;
