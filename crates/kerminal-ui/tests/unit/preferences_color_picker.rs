//! Set the HSV mapping for the color selector, input events, and retained states to regression.
//!
//! @author kongweiguang

use std::{cell::RefCell, rc::Rc};

use gpui_kit::{
    AppContext as _, Entity, Focusable as _, Hsla, Rgba, TestAppContext, VisualTestContext,
    component::{
        Colorize as _,
        color_picker::{ColorPickerEvent, ColorPickerState},
    },
    hsla,
};

use super::{ColorPickerView, PickerFormat, hsla_to_hsv, hsv_to_hsla, numeric_values};

/// The colors are processed through HSLA before being written back to the configuration. These samples ensure that the stability of byte rounding and semi-transparent alpha values is maintained throughout the entire process.
///
/// @author kongweiguang
#[test]
fn hex_roundtrip_preserves_rgb_bytes_and_alpha() {
    for hex in ["#123456", "#A0B1C280", "#0102037F"] {
        let roundtrip = Hsla::parse_hex(hex).expect("valid HEX parses").to_hex();
        assert_eq!(roundtrip, hex);
    }
}

/// Chinese characters and emojis can be used as intermediate states during input processing. Users can reject input using ASCII/HEX format, and should avoid panicking at byte boundaries within UTF-8 encoding.
///
/// @author kongweiguang
#[test]
fn hex_parser_rejects_unicode_at_six_and_eight_byte_lengths() {
    assert!(Hsla::parse_hex("###123456").is_err());
    for invalid in ["#中ab", "#😀abc"] {
        assert!(Hsla::parse_hex(invalid).is_err(), "input={invalid}");
    }
}

/// Use the produced retained view to mount the shared picker, and open the actual Popover for entering event details.
fn mount_picker(
    app: &mut TestAppContext,
) -> (
    Entity<ColorPickerState>,
    Entity<ColorPickerView>,
    &mut VisualTestContext,
) {
    app.update(crate::init);
    let mounted_picker = Rc::new(RefCell::new(None));
    let mounted_view = Rc::new(RefCell::new(None));
    let picker_output = mounted_picker.clone();
    let view_output = mounted_view.clone();
    let (_, visual) = app.add_window_view(move |window, cx| {
        let picker =
            cx.new(|cx| ColorPickerState::new(window, cx).default_value(hsla(0., 1., 0.5, 1.)));
        let view = cx.new(|cx| ColorPickerView::new(picker.clone(), None, window, cx));
        picker.update(cx, |picker, cx| picker.set_open(true, cx));
        *picker_output.borrow_mut() = Some(picker);
        *view_output.borrow_mut() = Some(view.clone());
        gpui_kit::base::Root::new(view, window, cx)
    });
    let picker = mounted_picker
        .borrow_mut()
        .take()
        .expect("ColorPickerState mounted");
    let view = mounted_view
        .borrow_mut()
        .take()
        .expect("ColorPickerView mounted");
    draw(visual);
    (picker, view, visual)
}

/// Wait for the retained state to be updated, and draw two frames to ensure that the entity’s observations are synchronized with the input focus.
fn draw(visual: &mut VisualTestContext) {
    visual.run_until_parked();
    for _ in 0..2 {
        visual.update(|window, app| window.draw(app).clear(app));
    }
}

/// The content of the controlled fields is updated through actual keyboard input, rather than directly invoking the business-related color update mechanism.
fn type_into_input(
    visual: &mut VisualTestContext,
    input: &Entity<gpui_kit::component::input::InputState>,
    text: &str,
) {
    visual.update(|window, app| {
        let focus = input.read(app).focus_handle(app);
        window.focus(&focus, app);
        window.draw(app).clear(app);
    });
    visual.simulate_keystrokes("secondary-a backspace");
    visual.simulate_input(text);
    draw(visual);
}

/// Read the current text of the “retained value” field. This text is used for comparing the projection after mode switching or changes in external colors.
fn numeric_input_texts(
    visual: &mut VisualTestContext,
    view: &Entity<ColorPickerView>,
) -> Vec<String> {
    visual.update(|_, app| {
        view.read(app)
            .numeric_inputs
            .iter()
            .map(|input| input.read(app).value().to_string())
            .collect()
    })
}

/// Let it focus on a control format state, and wait for the ColorPickerView entity to observe and refresh the unfocused fields.
fn set_format(
    visual: &mut VisualTestContext,
    picker: &Entity<ColorPickerState>,
    format: PickerFormat,
) {
    visual.update(|window, app| {
        window.blur(app);
        picker.update(app, |picker, cx| picker.set_active_tab(format.tab(), cx));
    });
    draw(visual);
}

/// Use RGB data to check the four corners of the HSV plane, and arrange the colors in ascending hue order. Also, ensure that the coordinate axes are aligned correctly, and there are no mirror reflections during the conversion process.
#[test]
fn hsv_plane_corners_and_hue_order_match_color_wheel() {
    let corners = [
        (0., 1., [1., 1., 1.]),
        (1., 1., [1., 0., 0.]),
        (0., 0., [0., 0., 0.]),
        (1., 0., [0., 0., 0.]),
    ];
    for (saturation, value, expected) in corners {
        let color = hsv_to_hsla(0., saturation, value, 1.);
        let rgba = Rgba::from(color);
        for (actual, expected) in [rgba.r, rgba.g, rgba.b].into_iter().zip(expected) {
            assert!((actual - expected).abs() < 0.002);
        }
        let (_, _, actual_value) = hsla_to_hsv(color);
        assert!((actual_value - value).abs() < 0.002);
    }

    let wheel = [
        (0., [1., 0., 0.]),
        (1. / 6., [1., 1., 0.]),
        (2. / 6., [0., 1., 0.]),
        (3. / 6., [0., 1., 1.]),
        (4. / 6., [0., 0., 1.]),
        (5. / 6., [1., 0., 1.]),
    ];
    for (hue, expected) in wheel {
        let rgba = Rgba::from(hsv_to_hsla(hue, 1., 1., 1.));
        for (actual, expected) in [rgba.r, rgba.g, rgba.b].into_iter().zip(expected) {
            assert!((actual - expected).abs() < 0.002, "hue={hue}");
        }
    }
}

/// The actual RGB, HSL, and HEX values are written back into the original ColorPickerState, and the submitted colors are sent along with the shared events.
#[gpui_kit::test]
fn real_rgb_hsl_and_hex_input_update_shared_picker_and_emit_change(app: &mut TestAppContext) {
    let (picker, view, visual) = mount_picker(app);
    let changes = Rc::new(RefCell::new(Vec::<Option<Hsla>>::new()));
    let change_output = changes.clone();
    let _subscription = visual.update(|_, app| {
        app.subscribe(&picker, move |_, event: &ColorPickerEvent, _| {
            let ColorPickerEvent::Change(color) = event;
            change_output.borrow_mut().push(*color);
        })
    });

    let red_input = visual.update(|_, app| view.read(app).numeric_inputs[0].clone());
    type_into_input(visual, &red_input, "17");
    let rgb_color =
        visual.update(|_, app| picker.read(app).value().expect("RGB input commits a color"));
    let rgb = Rgba::from(rgb_color);
    assert!((rgb.r - 17. / 255.).abs() < 0.002);
    assert!(rgb.g.abs() < 0.002);
    assert!(rgb.b.abs() < 0.002);
    assert_eq!(changes.borrow().last().copied(), Some(Some(rgb_color)));

    set_format(visual, &picker, PickerFormat::Hsl);
    let saturation_input = visual.update(|_, app| view.read(app).numeric_inputs[1].clone());
    type_into_input(visual, &saturation_input, "50");
    let hsl_color =
        visual.update(|_, app| picker.read(app).value().expect("HSL input commits a color"));
    assert!((hsl_color.s - 0.5).abs() < 0.002);
    assert_eq!(changes.borrow().last().copied(), Some(Some(hsl_color)));

    set_format(visual, &picker, PickerFormat::Hex);
    let hex_input = visual.update(|_, app| picker.read(app).hex_input().clone());
    type_into_input(visual, &hex_input, "#123456");
    visual.simulate_keystrokes("enter");
    draw(visual);
    let hex_color = visual.update(|_, app| {
        picker
            .read(app)
            .value()
            .expect("Enter commits a valid HEX input")
    });
    assert_eq!(hex_color.to_hex(), "#123456");
    assert_eq!(changes.borrow().last().copied(), Some(Some(hex_color)));
    assert!(!visual.update(|_, app| picker.read(app).is_open()));
}

/// When switching between RGB/HSL and updating the colors from outside the picker, all unfocused fields will be updated accordingly.
#[gpui_kit::test]
fn format_changes_and_external_color_updates_refresh_unfocused_inputs(app: &mut TestAppContext) {
    let (picker, view, visual) = mount_picker(app);
    let initial_hex =
        visual.update(|_, app| picker.read(app).hex_input().read(app).value().to_string());
    assert_eq!(initial_hex, "#FF0000");

    set_format(visual, &picker, PickerFormat::Hsl);
    let hsl_color = visual.update(|_, app| picker.read(app).value().unwrap());
    assert_eq!(
        numeric_input_texts(visual, &view),
        numeric_values(hsl_color, PickerFormat::Hsl)
            .map(|value| value.map_or_else(String::new, |value| value.to_string()))
            .to_vec()
    );

    let external_color = hsla(0.5, 0.6, 0.4, 1.);
    visual.update(|window, app| {
        picker.update(app, |picker, cx| {
            picker.update_color(external_color, window, cx)
        });
    });
    draw(visual);
    assert_eq!(
        numeric_input_texts(visual, &view),
        numeric_values(external_color, PickerFormat::Hsl)
            .map(|value| value.map_or_else(String::new, |value| value.to_string()))
            .to_vec()
    );

    set_format(visual, &picker, PickerFormat::Rgb);
    assert_eq!(
        numeric_input_texts(visual, &view),
        numeric_values(external_color, PickerFormat::Rgb)
            .map(|value| value.map_or_else(String::new, |value| value.to_string()))
            .to_vec()
    );
}
