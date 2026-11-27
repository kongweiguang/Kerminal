//! 合并远端指针移动并维护鼠标事件顺序。
//!
//! @author kongweiguang

use std::time::{Duration, Instant};

use gpui_kit::Context;
use kerminal_application::connections::rdp_session::RdpInputCommand;

use super::view::RdpSessionView;

/// 远端指针只保留最新待发位置；代次使失焦或会话关闭后的定时器失效。
#[derive(Default)]
pub(super) struct PointerThrottle {
    last_sent: Option<(u16, u16)>,
    pub(super) last_sent_at: Option<Instant>,
    pending: Option<(u16, u16)>,
    timer_scheduled: bool,
    timer_generation: u64,
}

impl PointerThrottle {
    /// 清空跨焦点或跨会话的坐标并撤销旧定时器，调用方可先处理最后一个待发位置。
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

/// 发出最新位置并撤销旧定时器，避免点击后的迟到移动回退远端指针。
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

/// 合并短间隔移动并安排一次尾随发送，使停止移动时远端指针仍到达最新位置。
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

/// 鼠标按键和滚轮优先发送当前命中坐标，避免节流或事件坐标差异造成点击错位。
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
