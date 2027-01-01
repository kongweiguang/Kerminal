//! The serial pane toolbar emits typed operation intents; Root verifies the session generation and writes back device state.
//!
//! @author kongweiguang

use gpui_kit::{
    AppContext as _, ClickEvent, Context, Entity, EventEmitter, IntoElement, Render, Subscription,
    Window,
    base::TestSupportExt as _,
    component::{
        Disableable, Selectable as _,
        button::Button,
        input::{Input, InputEvent, InputState},
        menu::{DropdownMenu as _, PopupMenuItem},
    },
    div,
    prelude::*,
    rems,
};
use kerminal_core::model::sessions::{SerialDisplayOptions, SerialLineControl, SerialLineEnding};

use crate::theme::ThemeTokens;

/// The mounting side must bind events to the serial transport the component was created with, never inferring the target from the current tab.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum SerialToolbarEvent {
    UpdateDisplayOptions(SerialDisplayOptions),
    SendHex(String),
    ToggleLineControl(SerialLineControl),
}

/// Only device-confirmed state is displayed; the first click of an unknown line explicitly requests enabling and is never pre-shown as enabled.
pub(crate) struct SerialDebugToolbar {
    options: SerialDisplayOptions,
    dtr: Option<bool>,
    rts: Option<bool>,
    disabled: bool,
    hex_input: Entity<InputState>,
    hex_error: bool,
    _input_subscription: Subscription,
}

impl EventEmitter<SerialToolbarEvent> for SerialDebugToolbar {}

impl SerialDebugToolbar {
    /// Control input is independent of the serial service; editing clears old validation feedback but never sends or modifies the device.
    /// @author kongweiguang
    pub(crate) fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let input = cx.new(|cx| InputState::new(window, cx).placeholder("00 FF"));
        let subscription = cx.subscribe(&input, |toolbar, _, event: &InputEvent, cx| {
            if matches!(event, InputEvent::Change) && toolbar.hex_error {
                toolbar.hex_error = false;
                cx.notify();
            }
        });
        Self {
            options: SerialDisplayOptions::default(),
            dtr: None,
            rts: None,
            disabled: true,
            hex_input: input,
            hex_error: false,
            _input_subscription: subscription,
        }
    }

    /// The mounting side only updates the projection after verifying the original session generation and receiving a real acknowledgement; operations are uniformly disabled while busy or disconnected.
    /// @author kongweiguang
    pub(crate) fn set_snapshot(
        &mut self,
        options: SerialDisplayOptions,
        dtr: Option<bool>,
        rts: Option<bool>,
        disabled: bool,
        cx: &mut Context<Self>,
    ) {
        self.options = options;
        self.dtr = dtr;
        self.rts = rts;
        self.disabled = disabled;
        cx.notify();
    }

    /// Validates the entire input first, then submits the original string for the device service to re-verify capacity and write result.
    /// @author kongweiguang
    fn send_hex(&mut self, cx: &mut Context<Self>) {
        if self.disabled {
            return;
        }
        let text = self.hex_input.read(cx).value().to_string();
        if !valid_hex_payload(&text) {
            self.hex_error = true;
            cx.notify();
            return;
        }
        if self.hex_error {
            self.hex_error = false;
            cx.notify();
        }
        cx.emit(SerialToolbarEvent::SendHex(text));
    }
}

/// Validation rules match the serial service: empty input, odd nibble counts, and non-ASCII characters are rejected.
/// @author kongweiguang
fn valid_hex_payload(input: &str) -> bool {
    let mut any = false;
    for token in input
        .as_bytes()
        .split(|byte| matches!(*byte, b' ' | b'\t' | b'\r' | b'\n' | b','))
    {
        if token.is_empty() {
            continue;
        }
        let digits = token
            .strip_prefix(b"0x")
            .or_else(|| token.strip_prefix(b"0X"))
            .unwrap_or(token);
        if digits.is_empty()
            || !digits.len().is_multiple_of(2)
            || !digits.iter().all(u8::is_ascii_hexdigit)
        {
            return false;
        }
        any = true;
    }
    any
}

/// Line-ending labels come directly from the domain enum, never reverse-parsed through translated text.
/// @author kongweiguang
fn line_ending_label(value: SerialLineEnding) -> &'static str {
    match value {
        SerialLineEnding::Lf => "LF",
        SerialLineEnding::Cr => "CR",
        SerialLineEnding::CrLf => "CRLF",
    }
}

/// Confirmed lines toggle by state; unknown lines are first explicitly set to enabled and only show selected after the device acknowledgement.
/// @author kongweiguang
fn line_control_request(is_dtr: bool, current: Option<bool>) -> SerialLineControl {
    let next = !current.unwrap_or(false);
    if is_dtr {
        SerialLineControl {
            dtr: Some(next),
            rts: None,
        }
    } else {
        SerialLineControl {
            dtr: None,
            rts: Some(next),
        }
    }
}

impl Render for SerialDebugToolbar {
    /// Single-line controls only publish the selected value; the active state is driven by the confirmed snapshot, avoiding fake states from async failures.
    /// @author kongweiguang
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = ThemeTokens::current(window, cx);
        let disabled = self.disabled;
        let owner = cx.entity();
        let line_ending = self.options.line_ending;
        let toggles = [
            (
                "serial-hex-view",
                crate::locale::text("Hex 接收", "Hex receive"),
                self.options.hex_view,
                0,
            ),
            (
                "serial-timestamps",
                crate::locale::text("时间戳", "Timestamps"),
                self.options.show_timestamps,
                1,
            ),
            (
                "serial-local-echo",
                crate::locale::text("本地回显", "Local echo"),
                self.options.local_echo,
                2,
            ),
        ];
        div()
            .id("serial-debug-toolbar")
            .w_full()
            .min_w_0()
            .overflow_x_scroll()
            .flex()
            .items_center()
            .gap(theme.metrics.gap)
            .children(toggles.into_iter().map(|(id, label, selected, field)| {
                Button::new(id)
                    .compact()
                    .outline()
                    .label(label)
                    .selected(selected)
                    .toggled(selected)
                    .disabled(disabled)
                    .on_click(cx.listener(move |toolbar, _: &ClickEvent, _, cx| {
                        if toolbar.disabled {
                            return;
                        }
                        let mut next = toolbar.options.clone();
                        match field {
                            0 => next.hex_view = !next.hex_view,
                            1 => next.show_timestamps = !next.show_timestamps,
                            _ => next.local_echo = !next.local_echo,
                        }
                        cx.emit(SerialToolbarEvent::UpdateDisplayOptions(next));
                    }))
            }))
            .child(
                div()
                    .id("serial-hex-input-group")
                    .flex_shrink_0()
                    .role(gpui_kit::Role::Group)
                    .aria_label(crate::locale::text("十六进制发送内容", "Hex data to send"))
                    .child(
                        Input::new(&self.hex_input)
                            .w(rems(9.))
                            .disabled(disabled)
                            .accessibility_id("serial-hex-input")
                            .border_color(if self.hex_error {
                                theme.error
                            } else {
                                theme.strong_border()
                            }),
                    ),
            )
            .child(
                Button::new("serial-send-hex")
                    .compact()
                    .outline()
                    .label(crate::locale::text("发送", "Send"))
                    .disabled(disabled)
                    .on_click(cx.listener(|toolbar, _: &ClickEvent, _, cx| toolbar.send_hex(cx))),
            )
            .child(
                Button::new("serial-line-ending")
                    .compact()
                    .outline()
                    .dropdown_caret(true)
                    .label(line_ending_label(line_ending))
                    .disabled(disabled)
                    .accessibility_label(crate::locale::text("发送行尾", "Send line ending"))
                    .dropdown_menu(move |mut menu, _, _| {
                        for ending in [
                            SerialLineEnding::Lf,
                            SerialLineEnding::Cr,
                            SerialLineEnding::CrLf,
                        ] {
                            let owner = owner.clone();
                            menu = menu.item(
                                PopupMenuItem::new(line_ending_label(ending))
                                    .checked(ending == line_ending)
                                    .on_click(move |_, _, app| {
                                        owner.update(app, |toolbar, cx| {
                                            if !toolbar.disabled {
                                                let mut next = toolbar.options.clone();
                                                next.line_ending = ending;
                                                cx.emit(SerialToolbarEvent::UpdateDisplayOptions(
                                                    next,
                                                ));
                                            }
                                        })
                                    }),
                            );
                        }
                        menu
                    }),
            )
            .children(
                [(true, "DTR", self.dtr), (false, "RTS", self.rts)]
                    .into_iter()
                    .map(|(is_dtr, label, state)| {
                        Button::new(if is_dtr { "serial-dtr" } else { "serial-rts" })
                            .compact()
                            .outline()
                            .label(label)
                            .selected(state == Some(true))
                            .toggled(state == Some(true))
                            .disabled(disabled)
                            .on_click(cx.listener(move |toolbar, _: &ClickEvent, _, cx| {
                                if toolbar.disabled {
                                    return;
                                }
                                let current = if is_dtr { toolbar.dtr } else { toolbar.rts };
                                let control = line_control_request(is_dtr, current);
                                cx.emit(SerialToolbarEvent::ToggleLineControl(control));
                            }))
                    }),
            )
            .when(self.hex_error, |row| {
                row.child(
                    div()
                        .id("serial-hex-error")
                        .role(gpui_kit::Role::Status)
                        .test_support()
                        .flex_shrink_0()
                        .whitespace_nowrap()
                        .text_size(theme.text_xs)
                        .text_color(theme.error)
                        .child(crate::locale::text("Hex 格式无效", "Invalid hex")),
                )
            })
    }
}

#[cfg(test)]
#[path = "../../tests/unit/serial_toolbar.rs"]
mod tests;
