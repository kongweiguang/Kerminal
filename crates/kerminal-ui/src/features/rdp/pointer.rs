//! Coalesces remote pointer moves and preserves mouse event ordering.
//!
//! @author kongweiguang

use std::time::{Duration, Instant};

use gpui_kit::Context;
use kerminal_application::connections::rdp_session::RdpInputCommand;

use super::view::RdpSessionView;

/// The remote pointer keeps only the latest pending position; the generation invalidates timers after focus loss or session close.
#[derive(Default)]
pub(super) struct PointerThrottle {
    last_sent: Option<(u16, u16)>,
    pub(super) last_sent_at: Option<Instant>,
    pending: Option<(u16, u16)>,
    timer_scheduled: bool,
    timer_generation: u64,
}

impl PointerThrottle {
    /// Clears cross-focus or cross-session coordinates and revokes the old timer; the caller may flush the last pending position first.
    pub(super) fn reset(&mut self) -> Option<(u16, u16)> {
        let pending = self.pending.take();
        self.last_sent = None;
        self.last_sent_at = None;
        self.timer_scheduled = false;
        self.timer_generation = self.timer_generation.wrapping_add(1);
        pending
    }
}

const POINTER_INTERVAL: Duration = Duration::from_millis(8);

/// Emits the latest position and revokes the old timer, so a late move after a click never rewinds the remote pointer.
fn send_pointer(view: &mut RdpSessionView, position: (u16, u16), cx: &mut Context<RdpSessionView>) {
    view.pointer_throttle.pending = None;
    view.pointer_throttle.timer_scheduled = false;
    view.pointer_throttle.timer_generation = view.pointer_throttle.timer_generation.wrapping_add(1);
    view.pointer_throttle.last_sent = Some(position);
    view.pointer_throttle.last_sent_at = Some(Instant::now());
    view.send_input(
        RdpInputCommand::MouseMove {
            x: position.0,
            y: position.1,
        },
        cx,
    );
}

/// Coalesces short-interval moves and schedules one trailing send, so the remote pointer still reaches the latest position when movement stops.
pub(super) fn move_pointer(
    view: &mut RdpSessionView,
    position: (u16, u16),
    cx: &mut Context<RdpSessionView>,
) {
    if view.last_pointer == Some(position)
        && (view.pointer_throttle.last_sent == Some(position)
            || view.pointer_throttle.pending == Some(position))
    {
        return;
    }
    view.last_pointer = Some(position);
    if view.pointer_throttle.last_sent == Some(position) {
        view.pointer_throttle.pending = None;
        return;
    }
    let delay = view
        .pointer_throttle
        .last_sent_at
        .map(|at| POINTER_INTERVAL.saturating_sub(at.elapsed()))
        .unwrap_or_default();
    if delay.is_zero() {
        send_pointer(view, position, cx);
        return;
    }
    view.pointer_throttle.pending = Some(position);
    if view.pointer_throttle.timer_scheduled {
        return;
    }
    view.pointer_throttle.timer_scheduled = true;
    let generation = view.pointer_throttle.timer_generation;
    cx.spawn(async move |this, cx| {
        cx.background_executor().timer(delay).await;
        let _ = this.update(cx, |view, cx| {
            if view.pointer_throttle.timer_generation != generation {
                return;
            }
            view.pointer_throttle.timer_scheduled = false;
            if view.is_connected()
                && let Some(position) = view.pointer_throttle.pending
            {
                send_pointer(view, position, cx);
            }
        });
    })
    .detach();
}

/// Mouse buttons and the wheel prefer the current hit-test coordinates, avoiding click misalignment from throttling or event coordinate differences.
pub(super) fn flush_pointer(
    view: &mut RdpSessionView,
    position: Option<(u16, u16)>,
    cx: &mut Context<RdpSessionView>,
) {
    let position = position.or(view.pointer_throttle.pending);
    if let Some(position) = position {
        view.last_pointer = Some(position);
        if view.pointer_throttle.last_sent != Some(position) {
            send_pointer(view, position, cx);
            return;
        }
    }
    view.pointer_throttle.pending = None;
    view.pointer_throttle.timer_scheduled = false;
    view.pointer_throttle.timer_generation = view.pointer_throttle.timer_generation.wrapping_add(1);
}
