//! Regression tests for fixed-height multiline input layout bounds, internal scrolling, and constructors.
//!
//! Prevents combining `auto_grow` with a fixed `.h(...)` from causing `TextElement::min_size.height`
//! to break the outer frame and overlap sibling fields below.
//!
//! @author kongweiguang

use std::path::Path;

use gpui_kit as gpui;
use gpui_kit::{
    AppContext as _, Context, Entity, FocusHandle, Focusable as _, IntoElement, Render,
    TestAppContext, VisualTestContext, Window,
    component::input::{Textarea, TextareaState},
    div,
    prelude::*,
    px,
};

const FIXED_TEXTAREA_HEIGHT: f32 = 120.0;
const ROUNDING_TOLERANCE: f32 = 0.5;
const WRAPPER_SELECTOR: &str = "fixed-textarea-wrapper";
const SIBLING_SELECTOR: &str = "fixed-textarea-sibling";

struct FixedHeightTextareaHarness {
    textarea: Entity<TextareaState>,
    sibling_focus: FocusHandle,
}

impl Render for FixedHeightTextareaHarness {
    /// Simulates a fixed-height `Textarea` in a form with a focusable sibling field right below, verifying no vertical overlap and preserved Tab navigation.
    ///
    /// @author kongweiguang
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        div()
            .size_full()
            .flex()
            .flex_col()
            .gap(px(8.))
            .child(
                div()
                    .w(px(360.))
                    .debug_selector(|| WRAPPER_SELECTOR.into())
                    .child(
                        Textarea::new(&self.textarea)
                            .w_full()
                            .h(px(FIXED_TEXTAREA_HEIGHT)),
                    ),
            )
            .child(
                div()
                    .w(px(360.))
                    .h(px(32.))
                    .track_focus(&self.sibling_focus)
                    .debug_selector(|| SIBLING_SELECTOR.into())
                    .child("Sibling"),
            )
    }
}

/// Builds 15 lines of private-key-style text so the content height clearly exceeds the 120px fixed viewport.
///
/// @author kongweiguang
fn sample_multiline_block() -> String {
    (1..=15)
        .map(|index| match index {
            1 => "-----BEGIN OPENSSH PRIVATE KEY-----".to_owned(),
            15 => "-----END OPENSSH PRIVATE KEY-----".to_owned(),
            _ => format!("b3BlbnNoLXByaXZhdGUta2V5LWxpbmUt{index:02}"),
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Paints two consecutive frames, waiting for `display_map`, `last_bounds`, `scroll_height_f64`, and `debug_bounds` to settle.
///
/// @author kongweiguang
fn settle_frames(visual: &mut VisualTestContext) {
    for _ in 0..2 {
        visual.update(|window, cx| {
            window.refresh();
            window.draw(cx).clear(cx);
        });
    }
}

/// A fixed-height `Textarea` (without `auto_grow`) must keep its frame height with 15 lines of content, not cover the sibling control below, and support internal scrolling.
///
/// @author kongweiguang
#[gpui::test]
fn fixed_height_textarea_stays_bounded_and_scrolls_internally(cx: &mut TestAppContext) {
    cx.update(gpui::init);
    let content = sample_multiline_block();
    let content_for_assert = content.clone();
    let (window, visual) = cx.add_window_view(move |window, cx| {
        let textarea = cx.new(|cx| {
            TextareaState::new(window, cx)
                .default_value(content)
                .tab_indent(false)
        });
        let sibling_focus = cx.focus_handle().tab_stop(true);
        let harness = cx.new(|_| FixedHeightTextareaHarness {
            textarea,
            sibling_focus,
        });
        gpui_kit::base::Root::new(harness, window, cx)
    });
    visual.update(|window, _| window.activate_window());
    visual.run_until_parked();
    settle_frames(visual);

    let wrapper = visual
        .debug_bounds(WRAPPER_SELECTOR)
        .expect("fixed textarea wrapper bounds must be recorded");
    let sibling = visual
        .debug_bounds(SIBLING_SELECTOR)
        .expect("sibling bounds must be recorded");
    let (textarea, textarea_focus, sibling_focus) = visual.update(|_, app| {
        let harness = window.read(app).view().clone();
        let harness = harness
            .downcast::<FixedHeightTextareaHarness>()
            .expect("root view must be FixedHeightTextareaHarness");
        let h = harness.read(app);
        (
            h.textarea.clone(),
            h.textarea.read(app).focus_handle(app),
            h.sibling_focus.clone(),
        )
    });
    let (text_bounds, content_height) = visual.update(|_, app| {
        textarea.read_with(app, |state, _| {
            (
                state
                    .text_bounds()
                    .expect("textarea text bounds must be measured"),
                state.content_height_f64(),
            )
        })
    });

    assert!(
        wrapper.size.height <= px(FIXED_TEXTAREA_HEIGHT + ROUNDING_TOLERANCE),
        "wrapper expanded beyond fixed height: {:?}",
        wrapper.size.height
    );
    assert!(
        text_bounds.size.height <= px(FIXED_TEXTAREA_HEIGHT + ROUNDING_TOLERANCE),
        "textarea viewport expanded beyond fixed height: {:?}",
        text_bounds.size.height
    );
    assert!(
        text_bounds.bottom() <= wrapper.bottom() + px(ROUNDING_TOLERANCE),
        "textarea viewport overflowed wrapper bottom: text={:?}, wrapper={:?}",
        text_bounds,
        wrapper
    );
    assert!(
        wrapper.bottom() <= sibling.top() + px(ROUNDING_TOLERANCE),
        "textarea wrapper overlapped sibling below: wrapper={:?}, sibling={:?}",
        wrapper,
        sibling
    );
    assert!(
        content_height > f64::from(f32::from(text_bounds.size.height)),
        "15 lines must exceed fixed viewport height to remain scrollable: content={content_height}, viewport={:?}",
        text_bounds.size.height
    );

    visual.update(|_, app| {
        textarea.update(app, |state, cx| state.set_scroll_y_f64(-1000.0, cx));
    });
    settle_frames(visual);
    let scrolled_y =
        visual.update(|_, app| textarea.read_with(app, |state, _| state.scroll_y_f64()));
    assert!(
        scrolled_y < 0.0,
        "fixed-height textarea must scroll internally when offset is requested, got {scrolled_y}"
    );

    visual.update(|window, app| window.focus(&textarea_focus, app));
    settle_frames(visual);
    visual.simulate_keystrokes("tab");
    settle_frames(visual);
    assert!(
        visual.update(|window, _| sibling_focus.is_focused(window)),
        "Tab must advance focus from fixed-height form textarea to the next control"
    );
    let value_after_tab =
        visual.update(|_, app| textarea.read_with(app, |state, _| state.value().to_string()));
    assert_eq!(
        value_after_tab, content_for_assert,
        "Tab must not insert indentation into fixed-height form textarea"
    );

    visual.update(|window, app| window.focus(&textarea_focus, app));
    settle_frames(visual);
    visual.simulate_keystrokes("shift-tab");
    settle_frames(visual);
    assert!(
        visual.update(|window, _| sibling_focus.is_focused(window)),
        "Shift-Tab must move focus backward from fixed-height form textarea"
    );
    let value_after_shift_tab =
        visual.update(|_, app| textarea.read_with(app, |state, _| state.value().to_string()));
    assert_eq!(
        value_after_shift_tab, content_for_assert,
        "Shift-Tab must not outdent or alter fixed-height form textarea text"
    );
}

/// Static regression guard: `TextareaState` construction files already converted to fixed height must not reintroduce `.auto_grow(`.
///
/// @author kongweiguang
#[test]
fn fixed_height_textarea_constructors_omit_auto_grow() {
    let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    let fixed_height_sources = [
        "src/features/commands.rs",
        "src/features/commands/workflow_editor.rs",
        "src/features/agents/custom_launcher_manager.rs",
        "src/features/preferences/panel/terminal.rs",
        "src/features/connections/form.rs",
        "src/features/connections/local_hosts.rs",
    ];
    for rel in fixed_height_sources {
        let content = std::fs::read_to_string(manifest_dir.join(rel))
            .unwrap_or_else(|error| panic!("failed to read {rel}: {error}"));
        let offending: Vec<(usize, &str)> = content
            .lines()
            .enumerate()
            .filter_map(|(index, line)| {
                let code = line.split("//").next().unwrap_or("");
                code.contains(".auto_grow(")
                    .then_some((index + 1, line.trim()))
            })
            .collect();
        assert!(
            offending.is_empty(),
            "fixed-height textarea source {rel} must not call `.auto_grow(`: {offending:?}"
        );
    }
}
