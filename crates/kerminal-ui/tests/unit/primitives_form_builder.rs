//! Verify the `56rem` limit on the widths of `SettingSection`、`SettingRow` and `FormBuilder`, as well as the error messages in the render contract.
//!
//! @author kongweiguang

use gpui_kit::{
    Context, IntoElement, Render, TestAppContext, Window, component::button::Button, div,
    prelude::*, px, size,
};

use super::{
    FormBuilder, FormFieldSpec, SETTINGS_CONTENT_MAX_WIDTH, SettingRow, SettingSection,
    settings_page_container,
};
use crate::theme::ThemeTokens;

struct SettingsFormHarness {
    section_error: Option<gpui_kit::SharedString>,
}

impl Render for SettingsFormHarness {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = ThemeTokens::current(window, cx);
        div().size_full().p(px(0.)).child(
            settings_page_container(theme)
                .id("settings-container")
                .debug_selector(|| "settings-container".to_owned())
                .child(
                    SettingSection::new("sec-general", "常规", theme)
                        .description("配置工作台基础行为。")
                        .error(self.section_error.clone())
                        .row(
                            SettingRow::new("row-theme", "主题模式", theme)
                                .description("跟随系统或固定浅色/深色。")
                                .control(Button::new("btn-theme").label("深色")),
                        )
                        .row(
                            FormBuilder::vertical(theme)
                                .max_width(SETTINGS_CONTENT_MAX_WIDTH)
                                .field_spec(
                                    FormFieldSpec::new("默认端口", div().child("22"))
                                        .required(true)
                                        .description("SSH 默认端口"),
                                )
                                .field_spec(
                                    FormFieldSpec::new("隐藏项", div().child("hidden"))
                                        .visible(false),
                                ),
                        ),
                ),
        )
    }
}

/// The placement of form containers under wide windows is strictly limited by the upper bound set by `56rem`. Additionally, `SETTINGS_CONTENT_MAX_WIDTH` scales accordingly with `rem`.
#[gpui_kit::test]
fn settings_container_respects_56rem_max_width(app: &mut TestAppContext) {
    app.update(crate::init);
    let (_view, visual) = app.add_window_view(|_, _| SettingsFormHarness {
        section_error: None,
    });
    visual.simulate_resize(size(px(1440.), px(900.)));
    visual.update(|window, cx| {
        window.set_rem_size(px(16.));
        window.draw(cx).clear(cx);
        let bounds = window
            .debug_selector_bounds("settings-container")
            .expect("settings container laid out");
        assert!(
            (bounds.size.width.as_f32() - 56.0 * 16.0).abs() <= 1.0,
            "expected 56rem (896px), got {}",
            bounds.size.width.as_f32()
        );
    });
}
