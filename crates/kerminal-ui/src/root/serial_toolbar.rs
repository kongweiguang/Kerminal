//! The serial port toolbar binds the real device handle by generation. Only those states that have been confirmed are displayed on the interface.
//!
//! @author kongweiguang

use std::{collections::HashMap, sync::Arc};

use gpui_kit::{
    AnyElement, AppContext as _, Context, Entity, IntoElement as _, ParentElement as _,
    Styled as _, Subscription, Window, component::button::Button, div, prelude::FluentBuilder as _,
};
use kerminal_application::sessions::{SerialDebugControl, SerialDebugSnapshot, UiSessionBinding};
use kerminal_domain::identity::SessionId;

use super::RootView;
use crate::features::serial_toolbar::{SerialDebugToolbar, SerialToolbarEvent};
use crate::theme::ThemeTokens;

/// Controls and asynchronous operations always belong to the same device instance. When the control is closed or reconnection occurs, the entire record becomes invalid due to the binding issue.
pub(super) struct BoundSerialToolbar {
    binding: UiSessionBinding,
    control: Arc<dyn SerialDebugControl>,
    toolbar: Entity<SerialDebugToolbar>,
    visible: bool,
    pending: Option<u64>,
    _subscription: Subscription,
}

/// Serial transmission of devices of the same generation. The unmount control only cancels the display eligibility; real device receipts will be settled separately.
#[derive(Default)]
pub(super) struct SerialRequests {
    next_id: u64,
    pending: HashMap<(SessionId, u64), u64>,
}

impl SerialRequests {
    /// Each generation can have at most one ongoing operation. This prevents duplicate transmissions when different generations attempt to connect simultaneously after a disconnection occurs.
    fn begin(&mut self, binding: &UiSessionBinding) -> Option<u64> {
        let slot = self
            .pending
            .entry((binding.session_id.clone(), binding.session_generation));
        let std::collections::hash_map::Entry::Vacant(slot) = slot else {
            return None;
        };
        self.next_id = self.next_id.wrapping_add(1).max(1);
        slot.insert(self.next_id);
        Some(self.next_id)
    }

    /// Only precise requests are consumed, and it’s possible to distinguish between those toolbars that can still be updated and those historical operations that can only generate warnings.
    fn finish(
        &mut self,
        binding: &UiSessionBinding,
        request_id: u64,
        toolbar_request: Option<u64>,
    ) -> Option<bool> {
        let key = (binding.session_id.clone(), binding.session_generation);
        if self.pending.get(&key) != Some(&request_id) {
            return None;
        }
        self.pending.remove(&key);
        Some(toolbar_request == Some(request_id))
    }
}

/// Device write errors can be accurately attributed to the original generation, as well as warnings after reconnects.
fn serial_write_failure(
    binding: &UiSessionBinding,
    error: &kerminal_application::AppError,
) -> gpui_kit::SharedString {
    let id = binding.session_id.as_str();
    let generation = binding.session_generation;
    let detail = error.public_message();
    crate::locale::text(
        format!("串口 {id}（代次 {generation}）可能已部分发送，请核对设备状态。{detail}"),
        format!(
            "Serial {id} (generation {generation}) may have been partially written. Check the device state. {detail}"
        ),
    )
}

impl RootView {
    /// The first time a device is mounted, only those registration handles whose session ID and generation match are accepted. No search will be performed based on the serial port name.
    ///
    /// @author kongweiguang
    pub(super) fn render_serial_debug_toolbar(
        &mut self,
        binding: &UiSessionBinding,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let stale = self
            .serial_toolbars
            .get(&binding.session_id)
            .is_some_and(|entry| entry.binding != *binding);
        if stale {
            self.serial_toolbars.remove(&binding.session_id);
        }
        if !self.serial_toolbars.contains_key(&binding.session_id) {
            let control = self
                .services
                .serial_debug
                .as_ref()?
                .for_session(&binding.session_id, binding.session_generation)?;
            let snapshot = control.snapshot().ok()?;
            let toolbar = cx.new(|cx| {
                let mut toolbar = SerialDebugToolbar::new(window, cx);
                toolbar.set_snapshot(snapshot.display, snapshot.dtr, snapshot.rts, false, cx);
                toolbar
            });
            let callback_binding = binding.clone();
            let subscription =
                cx.subscribe(&toolbar, move |root, _, event: &SerialToolbarEvent, cx| {
                    root.handle_serial_debug_event(&callback_binding, event.clone(), cx);
                });
            self.serial_toolbars.insert(
                binding.session_id.clone(),
                BoundSerialToolbar {
                    binding: binding.clone(),
                    control,
                    toolbar,
                    visible: false,
                    pending: None,
                    _subscription: subscription,
                },
            );
        }
        let entry = self.serial_toolbars.get(&binding.session_id)?;
        let visible = entry.visible;
        let toolbar = entry.toolbar.clone();
        let session_id = binding.session_id.clone();
        let expected_binding = binding.clone();
        let toggle = Button::new(format!("serial-debug-toggle-{}", session_id.as_str()))
            .compact()
            .outline()
            .label(if visible {
                crate::locale::text("收起串口调试", "Hide serial controls")
            } else {
                crate::locale::text("串口调试", "Serial controls")
            })
            .on_click(cx.listener(move |root, _, _, cx| {
                if let Some(entry) = root
                    .serial_toolbars
                    .get_mut(&session_id)
                    .filter(|entry| entry.binding == expected_binding)
                {
                    entry.visible = !entry.visible;
                    root.refresh_transient_terminal(cx);
                }
            }));
        let theme = ThemeTokens::current(window, cx);
        Some(
            div()
                .w_full()
                .flex()
                .flex_col()
                .px_2()
                .py_1()
                .gap_1()
                .bg(theme.panel)
                .border_b_1()
                .border_color(theme.border)
                .child(div().flex().justify_end().child(toggle))
                .when(visible, |row| row.child(toolbar))
                .into_any_element(),
        )
    }

    /// Sending, routing, and displaying operations share a single request for the gate; the reply is only sent to the same instance and the actual status is read back.
    ///
    /// @author kongweiguang
    fn handle_serial_debug_event(
        &mut self,
        binding: &UiSessionBinding,
        event: SerialToolbarEvent,
        cx: &mut Context<Self>,
    ) {
        if self.terminal_view_bindings.get(&binding.session_id) != Some(binding)
            || self
                .services
                .serial_debug
                .as_ref()
                .and_then(|registry| {
                    registry.for_session(&binding.session_id, binding.session_generation)
                })
                .is_none()
        {
            return;
        }
        let Some(entry) = self
            .serial_toolbars
            .get_mut(&binding.session_id)
            .filter(|entry| entry.binding == *binding && entry.pending.is_none())
        else {
            return;
        };
        let Some(request_id) = self.serial_requests.begin(binding) else {
            return;
        };
        entry.pending = Some(request_id);
        let control = entry.control.clone();
        let toolbar = entry.toolbar.clone();
        if let Ok(snapshot) = control.snapshot() {
            set_toolbar_snapshot(&toolbar, snapshot, true, cx);
        }
        let executor = self.services.executor.clone();
        let binding = binding.clone();
        let device_write = !matches!(event, SerialToolbarEvent::UpdateDisplayOptions(_));
        cx.spawn(async move |root, cx| {
            let result = executor
                .run(move |cancel| async move {
                    if cancel.is_cancelled() {
                        return Err(kerminal_application::AppError::cancelled(
                            "串口调试操作已取消",
                        ));
                    }
                    let action = match event {
                        SerialToolbarEvent::UpdateDisplayOptions(options) => {
                            control.update_display(options)
                        }
                        SerialToolbarEvent::SendHex(text) => {
                            control.send_hex(&text).await.map(|_| ())
                        }
                        SerialToolbarEvent::ToggleLineControl(lines) => {
                            control.set_line_control(lines).await.map(|_| ())
                        }
                    };
                    Ok((action, control.snapshot()))
                })
                .await;
            let _ = root.update(cx, |root, cx| {
                let entry = root
                    .serial_toolbars
                    .get_mut(&binding.session_id)
                    .filter(|entry| {
                        entry.binding == binding
                            && root.terminal_view_bindings.get(&binding.session_id)
                                == Some(&binding)
                    });
                let Some(attached) = root.serial_requests.finish(
                    &binding,
                    request_id,
                    entry.as_ref().and_then(|entry| entry.pending),
                ) else {
                    return;
                };
                let mut entry = entry.filter(|_| attached);
                let (action, snapshot) = match result {
                    Ok((action, snapshot)) => (action, Some(snapshot)),
                    Err(error) => (
                        Err(error),
                        entry.as_ref().map(|entry| entry.control.snapshot()),
                    ),
                };
                if let Some(entry) = entry.as_mut() {
                    entry.pending = None;
                    match snapshot {
                        Some(Ok(snapshot)) => {
                            set_toolbar_snapshot(&entry.toolbar, snapshot, false, cx)
                        }
                        Some(Err(error)) => {
                            root.status = Some(error.public_message().to_owned().into())
                        }
                        None => {}
                    }
                }
                if let Err(error) = action {
                    use kerminal_application::PublicErrorCode;
                    if device_write
                        && !matches!(
                            error.public_code(),
                            PublicErrorCode::Invalid
                                | PublicErrorCode::CapabilityNotSupported
                                | PublicErrorCode::Unsupported
                                | PublicErrorCode::Cancelled
                        )
                    {
                        root.status = Some(serial_write_failure(&binding, &error));
                    } else if attached {
                        root.status = Some(error.public_message().to_owned().into());
                    }
                }
                root.refresh_transient_terminal(cx);
            });
        })
        .detach();
    }

    /// When the input binding becomes invalid, the view and subscriptions are released. Late device receipts cannot update new sessions.
    ///
    /// @author kongweiguang
    pub(super) fn invalidate_serial_toolbar(&mut self, session_id: &SessionId) {
        self.serial_toolbars.remove(session_id);
    }
}

#[cfg(test)]
#[path = "../../tests/unit/root_serial_toolbar.rs"]
mod tests;

/// Only those projections that have been confirmed by the device will be displayed. All devices in the busy state will avoid duplicate submissions.
///
/// @author kongweiguang
fn set_toolbar_snapshot(
    toolbar: &Entity<SerialDebugToolbar>,
    snapshot: SerialDebugSnapshot,
    pending: bool,
    cx: &mut Context<RootView>,
) {
    toolbar.update(cx, |toolbar, cx| {
        toolbar.set_snapshot(snapshot.display, snapshot.dtr, snapshot.rts, pending, cx)
    });
}
