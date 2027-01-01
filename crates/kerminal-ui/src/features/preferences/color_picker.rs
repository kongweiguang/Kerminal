//! Native color well appearance in settings; color values and commit events are still owned by the shared ColorPickerState.
//!
//! @author kongweiguang

#[cfg(test)]
#[path = "../../../tests/unit/preferences_color_picker.rs"]
mod tests;

use std::{cell::Cell, rc::Rc};

use gpui_kit::{
    App, AppContext as _, Bounds, Context, Entity, Focusable as _, Hsla, IntoElement, MouseButton,
    MouseDownEvent, MouseMoveEvent, MouseUpEvent, Pixels, Point, Render, Rgba, Subscription,
    Window,
    base::ColorPicker as BaseColorPicker,
    canvas,
    component::{
        ActiveTheme as _, Sizable as _,
        button::{Button, ButtonVariants as _},
        color_picker::ColorPickerState,
        input::{Input, InputEvent, InputState},
        menu::{DropdownMenu as _, PopupMenuItem},
        popover::Popover,
    },
    div, hsla, linear_color_stop, linear_gradient,
    prelude::*,
    px, relative, rgb,
};

const POPUP_WIDTH: f32 = 234.;
const POPUP_HEIGHT: f32 = 252.;
const PLANE_HEIGHT: f32 = 138.;

/// Root injects the platform color picker as a capability; the view itself does not depend on infrastructure implementations.
pub(super) type ScreenColorPickerCallback =
    Rc<dyn Fn(Entity<ColorPickerState>, &mut Window, &mut App)>;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum PickerFormat {
    Rgb,
    Hsl,
    Hex,
}

impl PickerFormat {
    /// Fix the three numeric representations identical to Main's native color well, converging unknown indexes to a safe default.
    fn from_tab(tab: usize) -> Self {
        match tab {
            1 => Self::Hsl,
            2 => Self::Hex,
            _ => Self::Rgb,
        }
    }

    /// Return the stable index used by the format menu, letting display mode keep reusing the original picker's lightweight state bits.
    fn tab(self) -> usize {
        match self {
            Self::Rgb => 0,
            Self::Hsl => 1,
            Self::Hex => 2,
        }
    }

    /// Return the channel labels below the input fields, keeping different representations consistent with value order.
    fn labels(self) -> [&'static str; 3] {
        match self {
            Self::Rgb => ["R", "G", "B"],
            Self::Hsl => ["H", "S", "L"],
            Self::Hex => ["HEX", "", ""],
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum DragTarget {
    Plane,
    Hue,
}

/// Shared native HSV color well view; business colors are still written solely by the caller-owned ColorPickerState.
/// The settings page uses the trigger popover mode, while the tag-group custom color dialog reuses its inline mode, avoiding duplicated color well logic.
///
/// @author kongweiguang
pub(crate) struct ColorPickerView {
    picker: Entity<ColorPickerState>,
    on_pick_screen_color: Option<ScreenColorPickerCallback>,
    inline: bool,
    numeric_inputs: Vec<Entity<InputState>>,
    focused_input: Option<usize>,
    drag_target: Rc<Cell<Option<DragTarget>>>,
    _subscriptions: Vec<Subscription>,
}

impl ColorPickerView {
    /// Fix the numeric input entities and observation subscriptions, avoiding input focus loss during color drags or format switches.
    pub(super) fn new(
        picker: Entity<ColorPickerState>,
        on_pick_screen_color: Option<ScreenColorPickerCallback>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        Self::new_with_mode(picker, on_pick_screen_color, false, window, cx)
    }

    /// Inline mode directly renders the color field, hue bar, and numeric inputs, letting standalone decision dialogs reuse it without an extra Popover layer.
    ///
    /// @author kongweiguang
    pub(crate) fn new_inline(
        picker: Entity<ColorPickerState>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        Self::new_with_mode(picker, None, true, window, cx)
    }

    /// Popover and inline modes share the same input subscriptions and channel sync, avoiding the two branches drifting on focus or format switching.
    ///
    /// @author kongweiguang
    fn new_with_mode(
        picker: Entity<ColorPickerState>,
        on_pick_screen_color: Option<ScreenColorPickerCallback>,
        inline: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        // Compile the fixed numeric regex only once, avoiding rebuilding it on every color-picker open or relying on `expect`.
        static NUMERIC_PATTERN: std::sync::LazyLock<Option<regex::Regex>> =
            std::sync::LazyLock::new(|| regex::Regex::new(r"^[0-9]{0,3}$").ok());
        let numeric_inputs = (0..3)
            .map(|_| {
                let pattern = NUMERIC_PATTERN.clone();
                cx.new(|cx| {
                    let input = InputState::new(window, cx);
                    match pattern {
                        Some(pattern) => input.pattern(pattern),
                        None => input,
                    }
                })
            })
            .collect::<Vec<_>>();
        let mut subscriptions = Vec::with_capacity(numeric_inputs.len() + 1);

        for (index, input) in numeric_inputs.iter().enumerate() {
            subscriptions.push(cx.subscribe_in(
                input,
                window,
                move |this, input, event: &InputEvent, window, cx| match event {
                    InputEvent::Focus => this.focused_input = Some(index),
                    InputEvent::Blur => {
                        if this.focused_input == Some(index) {
                            this.focused_input = None;
                            this.sync_numeric_inputs(window, cx);
                        }
                    }
                    InputEvent::Change => {
                        this.focused_input = Some(index);
                        this.apply_numeric_input(
                            index,
                            input.read(cx).value().as_ref(),
                            window,
                            cx,
                        );
                    }
                    InputEvent::PressEnter { .. } => {}
                },
            ));
        }

        subscriptions.push(cx.observe_in(&picker, window, |this, _, window, cx| {
            this.sync_numeric_inputs(window, cx);
            cx.notify();
        }));

        let mut view = Self {
            picker,
            on_pick_screen_color,
            inline,
            numeric_inputs,
            focused_input: None,
            drag_target: Rc::new(Cell::new(None)),
            _subscriptions: subscriptions,
        };
        view.sync_numeric_inputs(window, cx);
        view
    }

    /// Refresh non-focused fields per the current representation; the focused field keeps its intermediate editing state and is normalized after losing focus.
    fn sync_numeric_inputs(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let color = self.current_color(cx);
        let format = self.format(cx);
        let values = numeric_values(color, format);

        for (index, value) in values.into_iter().enumerate() {
            if self.focused_input == Some(index) {
                continue;
            }
            let text = value.map_or_else(String::new, |value| value.to_string());
            let input = &self.numeric_inputs[index];
            if input.read(cx).value().as_ref() == text {
                continue;
            }
            input.update(cx, |input, cx| input.set_value(text, window, cx));
        }
    }

    /// Parse one complete and in-range channel value, ignoring IME input, deletion-in-progress, and out-of-range intermediate states.
    fn apply_numeric_input(
        &mut self,
        index: usize,
        text: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Ok(value) = text.parse::<u16>() else {
            return;
        };
        let format = self.format(cx);
        let current = self.current_color(cx);
        let next = match format {
            PickerFormat::Rgb if value <= 255 => {
                let mut rgba = Rgba::from(current);
                let channel = value as f32 / 255.;
                match index {
                    0 => rgba.r = channel,
                    1 => rgba.g = channel,
                    2 => rgba.b = channel,
                    _ => return,
                }
                Hsla::from(rgba)
            }
            PickerFormat::Hsl => {
                let mut hue = current.h;
                let mut saturation = current.s;
                let mut lightness = current.l;
                match index {
                    0 if value <= 360 => hue = value as f32 / 360.,
                    1 if value <= 100 => saturation = value as f32 / 100.,
                    2 if value <= 100 => lightness = value as f32 / 100.,
                    _ => return,
                }
                hsla(hue, saturation, lightness, current.a)
            }
            _ => return,
        };
        self.update_color(next, window, cx);
    }

    /// Read the external picker's current preview value; when unset, use opaque red so the color well and fields stay operable.
    fn current_color(&self, cx: &App) -> Hsla {
        self.picker
            .read(cx)
            .displayed_color()
            .unwrap_or_else(|| hsla(0., 1., 0.5, 1.))
    }

    /// Read the representation mode held by the same ColorPickerState, avoiding the renderer maintaining a second source of truth.
    fn format(&self, cx: &App) -> PickerFormat {
        PickerFormat::from_tab(self.picker.read(cx).active_tab())
    }

    /// Write interaction results back into the original picker, keeping existing color event subscriptions and the draft save chain unchanged.
    fn update_color(&mut self, color: Hsla, window: &mut Window, cx: &mut Context<Self>) {
        if self.picker.read(cx).displayed_color() == Some(color) {
            return;
        }
        self.picker
            .update(cx, |picker, cx| picker.update_color(color, window, cx));
    }

    /// Update the color by HSV plane position, converting back to the HSLA representation used by the shared model.
    fn update_plane(
        &mut self,
        bounds: Bounds<Pixels>,
        position: Point<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let current = self.current_color(cx);
        let hsv = hsla_to_hsv(current);
        let saturation = normalized(position.x, bounds.left(), bounds.right());
        let value = 1. - normalized(position.y, bounds.top(), bounds.bottom());
        self.update_color(hsv_to_hsla(hsv.0, saturation, value, 1.), window, cx);
    }

    /// Update the hue by hue-bar position while preserving the current HSV saturation and brightness.
    fn update_hue(
        &mut self,
        bounds: Bounds<Pixels>,
        position: Point<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let current = self.current_color(cx);
        let hsv = hsla_to_hsv(current);
        let hue = normalized(position.x, bounds.left(), bounds.right());
        self.update_color(hsv_to_hsla(hue, hsv.1, hsv.2, 1.), window, cx);
    }

    /// Paint the fixed-size color well popover matching Main dimensions; color, mode, and external close state all come from shared state.
    /// The system color well surface is independent of workbench material transparency, keeping the pick preview stable across light and dark themes.
    fn render_popup(&self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let popup_background =
            crate::theme::ThemeTokens::current(window, cx).settings_native_color_picker_surface();
        let popup_border = cx.theme().border;
        let popup_foreground = cx.theme().foreground;
        let color = self.current_color(cx);
        let hsv = hsla_to_hsv(color);
        let hue_color = hsv_to_hsla(hsv.0, 1., 1., 1.);
        let plane_marker = div()
            .absolute()
            .left(relative(hsv.1))
            .top(relative(1. - hsv.2))
            .ml(px(-6.5))
            .mt(px(-6.5))
            .size(px(13.))
            .rounded_full()
            .border_2()
            .border_color(rgb(0xffffff))
            .shadow_sm();
        let plane_view = self.pointer_layer(DragTarget::Plane, cx);
        let plane = div()
            .id("settings-color-picker-plane")
            .relative()
            .w_full()
            .h(px(PLANE_HEIGHT))
            .flex_none()
            .overflow_hidden()
            .bg(hue_color)
            .child(div().absolute().inset_0().bg(linear_gradient(
                90.,
                linear_color_stop(rgb(0xffffff), 0.),
                linear_color_stop(rgb(0xffffff).opacity(0.), 1.),
            )))
            .child(div().absolute().inset_0().bg(linear_gradient(
                180.,
                linear_color_stop(rgb(0x000000).opacity(0.), 0.),
                linear_color_stop(rgb(0x000000), 1.),
            )))
            .child(plane_marker)
            .child(plane_view);

        let container = div()
            .id("settings-color-picker-popup")
            .h(px(POPUP_HEIGHT))
            .flex()
            .flex_col()
            .overflow_hidden()
            .rounded_sm()
            .border_1()
            .border_color(popup_border)
            .bg(popup_background)
            .text_color(popup_foreground);
        let container = if self.inline {
            container.w_full()
        } else {
            container.w(px(POPUP_WIDTH)).shadow_lg()
        };
        container
            .child(plane)
            .child(self.render_controls_row(color, window, cx))
            .child(self.render_value_fields(cx.entity().downgrade(), cx))
    }

    /// Register window-level mouse events for the plane or hue bar, so press-and-drag past the indicator still updates continuously.
    fn pointer_layer(&self, target: DragTarget, cx: &mut Context<Self>) -> impl IntoElement {
        let view = cx.entity().downgrade();
        let drag_target = self.drag_target.clone();

        canvas(
            |bounds, window, _| window.insert_hitbox(bounds, gpui_kit::HitboxBehavior::Normal),
            move |bounds, _, window, _| {
                let view_down = view.clone();
                let drag_target_down = drag_target.clone();
                window.on_mouse_event(move |event: &MouseDownEvent, phase, window, app| {
                    if !phase.bubble()
                        || event.button != MouseButton::Left
                        || !bounds_contains(bounds, event.position)
                    {
                        return;
                    }
                    drag_target_down.set(Some(target));
                    let _ = view_down.update(app, |this, cx| match target {
                        DragTarget::Plane => this.update_plane(bounds, event.position, window, cx),
                        DragTarget::Hue => this.update_hue(bounds, event.position, window, cx),
                    });
                });

                let view_move = view.clone();
                let drag_target_move = drag_target.clone();
                window.on_mouse_event(move |event: &MouseMoveEvent, phase, window, app| {
                    if !phase.bubble()
                        || !event.dragging()
                        || drag_target_move.get() != Some(target)
                    {
                        return;
                    }
                    let _ = view_move.update(app, |this, cx| match target {
                        DragTarget::Plane => this.update_plane(bounds, event.position, window, cx),
                        DragTarget::Hue => this.update_hue(bounds, event.position, window, cx),
                    });
                });

                let drag_target_up = drag_target.clone();
                window.on_mouse_event(move |event: &MouseUpEvent, phase, _, _| {
                    if phase.bubble()
                        && event.button == MouseButton::Left
                        && drag_target_up.get() == Some(target)
                    {
                        drag_target_up.set(None);
                    }
                });
            },
        )
        .absolute()
        .inset_0()
    }

    /// Arrange the hue gradient, preview color, and optional platform eyedropper; without sampling capability, keep the native slot but paint no fake button.
    fn render_controls_row(
        &self,
        color: Hsla,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let hsv = hsla_to_hsv(color);
        let hue_stops = [
            hsla(0., 1., 0.5, 1.),
            hsla(1. / 6., 1., 0.5, 1.),
            hsla(2. / 6., 1., 0.5, 1.),
            hsla(3. / 6., 1., 0.5, 1.),
            hsla(4. / 6., 1., 0.5, 1.),
            hsla(5. / 6., 1., 0.5, 1.),
            hsla(1., 1., 0.5, 1.),
        ];
        let hue_track = div()
            .id("settings-color-picker-hue")
            .relative()
            .flex()
            .flex_1()
            .h(px(12.))
            .rounded_sm()
            .overflow_hidden()
            .children(hue_stops.windows(2).map(|pair| {
                div().flex_1().h_full().bg(linear_gradient(
                    90.,
                    linear_color_stop(pair[0], 0.),
                    linear_color_stop(pair[1], 1.),
                ))
            }))
            .child(
                div()
                    .absolute()
                    .left(relative(hsv.0))
                    .top(px(-0.5))
                    .ml(px(-6.))
                    .size(px(13.))
                    .rounded_full()
                    .border_1()
                    .border_color(rgb(0x333333))
                    .bg(rgb(0xffffff)),
            )
            .child(self.pointer_layer(DragTarget::Hue, cx));
        let eyedropper = self
            .on_pick_screen_color
            .as_ref()
            .map(|callback| {
                let callback = callback.clone();
                let picker = self.picker.clone();
                Button::new(("settings-color-picker-eyedropper", self.picker.entity_id()))
                    .compact()
                    .ghost()
                    .icon(gpui_kit::assets::IconName::Pipette)
                    .w(px(18.))
                    .h(px(20.))
                    .flex_none()
                    .accessibility_label(crate::locale::text("屏幕取色", "Pick screen color"))
                    .on_click(move |_, window, app| {
                        callback(picker.clone(), window, app);
                    })
                    .into_any_element()
            })
            .unwrap_or_else(|| div().w(px(18.)).h(px(20.)).into_any_element());

        let controls = div()
            .w_full()
            .h(px(46.))
            .flex_none()
            .flex()
            .items_center()
            .gap(px(10.))
            .px(px(12.));
        if self.inline && self.on_pick_screen_color.is_none() {
            controls
                .child(
                    div()
                        .size(px(30.))
                        .flex_none()
                        .rounded_full()
                        .border_1()
                        .border_color(cx.theme().border)
                        .bg(color),
                )
                .child(hue_track)
        } else {
            controls
                .child(eyedropper)
                .child(
                    div()
                        .size(px(32.))
                        .flex_none()
                        .rounded_full()
                        .border_1()
                        .border_color(cx.theme().border)
                        .bg(color),
                )
                .child(hue_track)
                .child(div().w(px(8.)).flex_none())
        }
    }

    /// Render Main's native color well three numeric boxes or single HEX box, keeping the original format dropdown; inline mode uses symmetric padding adapting to dialog width.
    ///
    /// @author kongweiguang
    fn render_value_fields(
        &self,
        view: gpui_kit::WeakEntity<Self>,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let format = self.format(cx);
        let labels = format.labels();
        let inline = self.inline;
        let fields = if format == PickerFormat::Hex {
            div()
                .id("settings-color-picker-hex-field")
                .flex_1()
                .min_w(px(0.))
                .child(gpui_kit::Styled::h(
                    Input::new(self.picker.read(cx).hex_input()).small(),
                    px(32.),
                ))
                .into_any_element()
        } else {
            div()
                .when(inline, |row| row.flex_1().min_w(px(0.)))
                .flex()
                .gap(px(6.))
                .children(self.numeric_inputs.iter().map(|input| {
                    let field = Input::new(input)
                        .small()
                        .text_align(gpui_kit::TextAlign::Center);
                    let field = if inline {
                        field.flex_1().min_w(px(0.))
                    } else {
                        field.w(px(52.))
                    };
                    gpui_kit::Styled::h(field, px(32.))
                }))
                .into_any_element()
        };
        let menu = self.render_format_menu(format, view);
        let (pad_left, pad_right) = if inline {
            (px(12.), px(12.))
        } else {
            (px(24.), px(16.))
        };

        div()
            .w_full()
            .flex_1()
            .min_h(px(0.))
            .flex()
            .flex_col()
            .justify_start()
            .pt(px(0.))
            .child(
                div()
                    .w_full()
                    .h(px(38.))
                    .flex_none()
                    .flex()
                    .items_center()
                    .gap(px(6.))
                    .pl(pad_left)
                    .pr(pad_right)
                    .child(fields)
                    .child(menu),
            )
            .child(
                div()
                    .w_full()
                    .h(px(25.))
                    .flex_none()
                    .flex()
                    .gap(px(6.))
                    .pl(pad_left)
                    .pr(pad_right)
                    .children(
                        labels
                            .into_iter()
                            .filter(|label| !label.is_empty())
                            .map(|label| {
                                let cell = div().text_size(px(12.)).text_center().child(label);
                                if format == PickerFormat::Hex || inline {
                                    cell.flex_1().min_w(px(0.))
                                } else {
                                    cell.w(px(52.))
                                }
                            }),
                    )
                    .child(div().w(px(18.)).flex_none()),
            )
    }

    /// Use a separate small dropdown button to select RGB, HSL, or HEX, adding no format entries absent from Main.
    fn render_format_menu(
        &self,
        format: PickerFormat,
        view: gpui_kit::WeakEntity<Self>,
    ) -> impl IntoElement {
        let picker = self.picker.clone();
        Button::new(("settings-color-picker-format", self.picker.entity_id()))
            .compact()
            .ghost()
            .icon(gpui_kit::assets::IconName::ChevronsUpDown)
            .w(px(18.))
            .h(px(28.))
            .flex_none()
            .accessibility_label(crate::locale::text("颜色格式", "Color format"))
            .dropdown_menu(move |mut menu, _, _| {
                for (value, label) in [
                    (PickerFormat::Rgb, "RGB"),
                    (PickerFormat::Hsl, "HSL"),
                    (PickerFormat::Hex, "HEX"),
                ]
                .into_iter()
                {
                    let tab = value.tab();
                    let picker = picker.clone();
                    let view = view.clone();
                    menu = menu.item(PopupMenuItem::new(label).checked(value == format).on_click(
                        move |_, window, app| {
                            picker.update(app, |picker, cx| {
                                picker.set_active_tab(tab, cx);
                            });
                            let _ = view.update(app, |this, cx| {
                                this.focused_input = None;
                                this.sync_numeric_inputs(window, cx);
                            });
                        },
                    ));
                }
                menu
            })
    }
}

impl Render for ColorPickerView {
    /// Keep the shared picker's keyboard, focus, and open state, so the custom-painted UI creates no separate popover behavior; inline mode renders the color well surface directly.
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.picker
            .update(cx, |picker, cx| picker.sync_pending_value(window, cx));
        if self.inline {
            return self.render_popup(window, cx).into_any_element();
        }
        let picker_state = self.picker.read(cx);
        let open = picker_state.is_open();
        let color = picker_state.value();
        let focus_handle = self.picker.focus_handle(cx);
        let picker_for_root = self.picker.clone();
        let picker_for_popover = self.picker.clone();
        let id = self.picker.entity_id();

        BaseColorPicker::new(("settings-color-picker", id))
            .open(open)
            .track_focus(&focus_handle)
            .accessibility_label(crate::locale::text("颜色选择器", "Color picker"))
            .on_open_change(move |open, _, cx| {
                picker_for_root.update(cx, |picker, cx| picker.set_open(open, cx));
            })
            .child(
                Popover::new(("settings-color-picker-popover", id))
                    .open(open)
                    .appearance(false)
                    .overlay_closable(true)
                    .on_open_change(move |open, _, cx| {
                        picker_for_popover.update(cx, |picker, cx| picker.set_open(*open, cx));
                    })
                    .trigger(
                        Button::new(("settings-color-picker-trigger", id))
                            .compact()
                            .outline()
                            .w(px(32.))
                            .h(px(32.))
                            .accessibility_label(crate::locale::text("选择颜色", "Choose color"))
                            .child(
                                div()
                                    .size(px(20.))
                                    .rounded_sm()
                                    .bg(color.unwrap_or_else(|| hsla(0., 0., 0.5, 1.))),
                            ),
                    )
                    .when(open, |popover| popover.child(self.render_popup(window, cx))),
            )
            .into_any_element()
    }
}

/// Clamp screen-axis coordinates into the rectangle and normalize, keeping colors finite and predictable when dragging out of bounds.
fn normalized(value: Pixels, start: Pixels, end: Pixels) -> f32 {
    let extent = (end - start).as_f32();
    if extent <= f32::EPSILON {
        return 0.;
    }
    ((value - start).as_f32() / extent).clamp(0., 1.)
}

/// Decide whether the desktop pointer is inside the current hitbox of the given color well plane or hue bar.
fn bounds_contains(bounds: Bounds<Pixels>, position: Point<Pixels>) -> bool {
    position.x >= bounds.left()
        && position.x <= bounds.right()
        && position.y >= bounds.top()
        && position.y <= bounds.bottom()
}

/// Convert the UI's HSLA into HSV plane coordinates, preserving grayscale colors' existing hue.
fn hsla_to_hsv(color: Hsla) -> (f32, f32, f32) {
    let rgba = Rgba::from(color);
    let max = rgba.r.max(rgba.g).max(rgba.b);
    let min = rgba.r.min(rgba.g).min(rgba.b);
    let delta = max - min;
    let hue = if delta <= f32::EPSILON {
        color.h.rem_euclid(1.)
    } else if max == rgba.r {
        ((rgba.g - rgba.b) / delta).rem_euclid(6.) / 6.
    } else if max == rgba.g {
        ((rgba.b - rgba.r) / delta + 2.) / 6.
    } else {
        ((rgba.r - rgba.g) / delta + 4.) / 6.
    };
    let saturation = if max <= f32::EPSILON { 0. } else { delta / max };
    (hue, saturation, max)
}

/// Convert HSV plane values into the shared HSLA value, shared by plane, hue bar, and RGB inputs.
fn hsv_to_hsla(hue: f32, saturation: f32, value: f32, alpha: f32) -> Hsla {
    let value = value.clamp(0., 1.);
    let saturation = saturation.clamp(0., 1.);
    let lightness = value * (1. - saturation / 2.);
    let hsl_saturation = if lightness <= f32::EPSILON || lightness >= 1. - f32::EPSILON {
        0.
    } else {
        (value - lightness) / lightness.min(1. - lightness)
    };
    hsla(hue, hsl_saturation, lightness, alpha)
}

/// Return the integer values for the three text boxes; HEX uses the shared picker's own full-precision input entity.
fn numeric_values(color: Hsla, format: PickerFormat) -> [Option<u16>; 3] {
    match format {
        PickerFormat::Rgb => {
            let rgba = Rgba::from(color);
            [
                Some((rgba.r * 255.).round() as u16),
                Some((rgba.g * 255.).round() as u16),
                Some((rgba.b * 255.).round() as u16),
            ]
        }
        PickerFormat::Hsl => [
            Some((color.h.rem_euclid(1.) * 360.).round() as u16),
            Some((color.s * 100.).round() as u16),
            Some((color.l * 100.).round() as u16),
        ],
        PickerFormat::Hex => [None, None, None],
    }
}
