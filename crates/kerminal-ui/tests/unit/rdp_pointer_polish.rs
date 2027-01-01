//! RDP pointer throttling and window-event-order regression.
//!
//! @author kongweiguang

use super::*;

/// Continuous movement keeps only the latest point; mouse down/up and wheel each send the event at its own coordinates.
#[gpui_kit::test]
fn rdp_pointer_coalesces_and_flushes_before_mouse_actions(app: &mut TestAppContext) {
    use gpui_kit::{Modifiers, MouseButton, MouseMoveEvent, ScrollDelta, ScrollEvent, point, px};
    let (_runtime, view, visual, _) = mount(app, false);
    let commands = Arc::new(Mutex::new(Vec::new()));
    visual.update(|_, app| {
        view.update(app, |view, cx| {
            view.session = Some(Arc::new(RecordingHandle {
                commands: commands.clone(),
                closed: Arc::new(AtomicUsize::new(0)),
            }));
            view.phase = RdpViewPhase::Session(RdpSessionPhase::Connected);
            view.saved.scale_mode = RdpScaleMode::Native;
            view.metadata.resolution = (3000, 2000);
            cx.notify();
        })
    });
    visual.update(|window, app| window.draw(app).clear(app));
    visual.run_until_parked();
    let bounds = visual.update(|_, app| view.read(app).canvas_bounds.unwrap());
    let at = |x: f32| point(bounds.origin.x + px(x), bounds.origin.y + px(100.0));
    for x in [100.0, 100.2] {
        visual.simulate_event(MouseMoveEvent {
            position: at(x),
            ..Default::default()
        });
    }
    visual.update(|_, app| {
        view.update(app, |view, _| {
            view.pointer_throttle.last_sent_at = Some(Instant::now() + Duration::from_secs(1));
        })
    });
    for x in [101.0, 102.0, 103.0] {
        visual.simulate_event(MouseMoveEvent {
            position: at(x),
            ..Default::default()
        });
    }
    assert_eq!(
        commands
            .lock()
            .unwrap()
            .iter()
            .filter(|cmd| matches!(cmd, RdpInputCommand::MouseMove { .. }))
            .count(),
        1
    );
    visual.simulate_mouse_down(at(104.0), MouseButton::Left, Modifiers::none());
    visual.update(|_, app| {
        view.update(app, |view, _| {
            view.pointer_throttle.last_sent_at = Some(Instant::now() + Duration::from_secs(1));
        })
    });
    visual.simulate_event(MouseMoveEvent {
        position: at(105.0),
        ..Default::default()
    });
    visual.simulate_mouse_up(at(106.0), MouseButton::Left, Modifiers::none());
    visual.update(|_, app| {
        view.update(app, |view, _| {
            view.pointer_throttle.last_sent_at = Some(Instant::now() + Duration::from_secs(1));
        })
    });
    visual.simulate_event(MouseMoveEvent {
        position: at(107.0),
        ..Default::default()
    });
    visual.simulate_event(ScrollEvent {
        position: at(108.0),
        delta: ScrollDelta::Lines(point(0.0, 1.0)),
        modifiers: Modifiers::none(),
        ..Default::default()
    });
    let relevant: Vec<_> = commands
        .lock()
        .unwrap()
        .iter()
        .filter(|cmd| {
            matches!(
                cmd,
                RdpInputCommand::MouseMove { .. }
                    | RdpInputCommand::MouseButton { .. }
                    | RdpInputCommand::MouseWheel { .. }
            )
        })
        .cloned()
        .collect();
    assert_eq!(
        relevant,
        vec![
            RdpInputCommand::MouseMove { x: 100, y: 100 },
            RdpInputCommand::MouseMove { x: 104, y: 100 },
            RdpInputCommand::MouseButton {
                button: kerminal_application::connections::rdp_session::RdpMouseButton::Left,
                pressed: true,
                x: 104,
                y: 100
            },
            RdpInputCommand::MouseMove { x: 106, y: 100 },
            RdpInputCommand::MouseButton {
                button: kerminal_application::connections::rdp_session::RdpMouseButton::Left,
                pressed: false,
                x: 106,
                y: 100
            },
            RdpInputCommand::MouseMove { x: 108, y: 100 },
            RdpInputCommand::MouseWheel {
                horizontal: false,
                delta_units: 120,
                x: 108,
                y: 100
            },
        ]
    );
    visual.run_until_parked();
    visual.executor().advance_clock(Duration::from_millis(8));
    visual.run_until_parked();
    assert_eq!(
        commands
            .lock()
            .unwrap()
            .iter()
            .filter(|cmd| matches!(cmd, RdpInputCommand::MouseMove { .. }))
            .count(),
        4,
        "旧定时器不能回退指针"
    );
}

/// Without further input the timer still delivers the last position; reconnecting invalidates old session timers.
#[gpui_kit::test]
fn rdp_pointer_sends_trailing_position_and_cancels_on_reconnect(app: &mut TestAppContext) {
    use gpui_kit::{MouseMoveEvent, point, px};
    let (_runtime, view, visual, _) = mount(app, false);
    let commands = Arc::new(Mutex::new(Vec::new()));
    visual.update(|_, app| {
        view.update(app, |view, cx| {
            view.session = Some(Arc::new(RecordingHandle {
                commands: commands.clone(),
                closed: Arc::new(AtomicUsize::new(0)),
            }));
            view.phase = RdpViewPhase::Session(RdpSessionPhase::Connected);
            view.saved.scale_mode = RdpScaleMode::Native;
            view.metadata.resolution = (3000, 2000);
            cx.notify();
        })
    });
    visual.update(|window, app| window.draw(app).clear(app));
    visual.run_until_parked();
    let bounds = visual.update(|_, app| view.read(app).canvas_bounds.unwrap());
    let at = |x: f32| point(bounds.origin.x + px(x), bounds.origin.y + px(100.0));
    visual.simulate_event(MouseMoveEvent {
        position: at(100.0),
        ..Default::default()
    });
    visual.update(|_, app| {
        view.update(app, |view, _| {
            view.pointer_throttle.last_sent_at = Some(Instant::now() + Duration::from_secs(1))
        })
    });
    for x in [101.0, 102.0] {
        visual.simulate_event(MouseMoveEvent {
            position: at(x),
            ..Default::default()
        });
    }
    visual.run_until_parked();
    visual.executor().advance_clock(Duration::from_millis(8));
    visual.run_until_parked();
    assert_eq!(
        *commands.lock().unwrap(),
        vec![
            RdpInputCommand::MouseMove { x: 100, y: 100 },
            RdpInputCommand::MouseMove { x: 102, y: 100 }
        ]
    );
    visual.update(|_, app| {
        view.update(app, |view, _| {
            view.pointer_throttle.last_sent_at = Some(Instant::now() + Duration::from_secs(1))
        })
    });
    visual.simulate_event(MouseMoveEvent {
        position: at(103.0),
        ..Default::default()
    });
    visual.update(|_, app| {
        view.update(app, |view, cx| {
            view.apply_event(
                RdpSessionEvent::PhaseChanged {
                    phase: RdpSessionPhase::Reconnecting,
                    detail: None,
                },
                cx,
            )
        })
    });
    visual.run_until_parked();
    visual.executor().advance_clock(Duration::from_millis(8));
    visual.run_until_parked();
    assert_eq!(commands.lock().unwrap().len(), 2);
}
