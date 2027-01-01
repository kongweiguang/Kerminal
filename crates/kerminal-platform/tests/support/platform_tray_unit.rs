//! Testing the tray menu mapping and embedded icon structure, without relying on logged-in desktop sessions.
//!
//! @author kongweiguang

use super::{
    HIDE_ID, MAX_EVENTS_PER_SOURCE_PER_TURN, QUIT_ID, SHOW_ID, TrayStopSignal, kerminal_tray_icon,
    run_event_bridge, tray_action_for_menu_id,
};
use kerminal_application::platform::TrayAction;
use std::{
    sync::{
        Arc, Barrier,
        atomic::{AtomicUsize, Ordering},
        mpsc as std_mpsc,
    },
    thread,
    time::Duration,
};

/// Construct a continuous non-empty event stream that does not require a desktop thread, and ensure that even failures can be handled independently through budgetary guarantees.
fn fake_continuous_events(event_budget: usize) -> impl FnMut() -> Option<()> {
    let mut remaining = event_budget;
    move || {
        if remaining == 0 {
            None
        } else {
            remaining -= 1;
            Some(())
        }
    }
}

/// Fixed IDs for the Show/Hide/Quit menu items are mapped to unique application actions. Unknown events will not be propagated.
#[test]
fn known_menu_ids_map_to_desktop_actions() {
    assert_eq!(tray_action_for_menu_id(SHOW_ID), Some(TrayAction::Show));
    assert_eq!(tray_action_for_menu_id(HIDE_ID), Some(TrayAction::Hide));
    assert_eq!(tray_action_for_menu_id(QUIT_ID), Some(TrayAction::Quit));
    assert_eq!(tray_action_for_menu_id("third-party.action"), None);
}

/// The RGBA buffer size for the tray icon is fixed at 32×32, to prevent resource corruption that could cause the native builder to crash.
#[test]
fn embedded_icon_has_valid_rgba_dimensions() {
    assert!(kerminal_tray_icon().is_ok());
}

/// When the queue is full, the event bridge must implement backpressure mechanisms. After releasing some capacity, the original action that caused the issue should still be executed, rather than silently discarding the messages.
#[test]
fn full_queue_backpressures_tray_action_until_capacity_is_available() {
    let (sender, mut receiver) = tokio::sync::mpsc::channel(1);
    sender
        .try_send(TrayAction::Hide)
        .expect("fill bounded tray queue");
    let start = std::sync::Arc::new(Barrier::new(2));
    let worker_start = std::sync::Arc::clone(&start);
    let stop = Arc::new(TrayStopSignal::default());
    let worker_stop = Arc::clone(&stop);
    let sender_finished = sender.clone();
    let (finished, completion) = std_mpsc::channel();
    let worker = thread::spawn(move || {
        worker_start.wait();
        super::dispatch_tray_action(&sender_finished, &worker_stop, TrayAction::Quit);
        let _ = finished.send(());
    });

    start.wait();
    assert!(matches!(
        completion.recv_timeout(Duration::from_millis(20)),
        Err(std_mpsc::RecvTimeoutError::Timeout)
    ));
    assert_eq!(receiver.try_recv(), Ok(TrayAction::Hide));
    completion
        .recv_timeout(Duration::from_secs(1))
        .expect("event bridge resumes after bounded capacity is released");
    worker.join().expect("tray event bridge worker");
    assert_eq!(receiver.try_recv(), Ok(TrayAction::Quit));
}

/// Continuous non-empty pseudo-tray queues must interrupt the current drain process upon receiving a stop command, and complete the exit of the bridge thread.
#[test]
fn continuous_event_source_observes_stop_and_exits() {
    let stop = Arc::new(TrayStopSignal::default());
    let worker_stop = Arc::clone(&stop);
    let (finished, completion) = std_mpsc::channel();
    let worker = thread::spawn(move || {
        let handled = AtomicUsize::new(0);
        run_event_bridge(
            &worker_stop,
            fake_continuous_events(4_096),
            |_| {
                if handled.fetch_add(1, Ordering::Relaxed) + 1 == 5 {
                    worker_stop.request_stop();
                }
            },
            fake_continuous_events(4_096),
            |_| panic!("stop raised during tray batch must skip the menu batch"),
        );
        let _ = finished.send(handled.load(Ordering::Relaxed));
    });

    assert_eq!(
        completion
            .recv_timeout(Duration::from_secs(1))
            .expect("continuous event bridge must observe stop promptly"),
        5
    );
    worker.join().expect("tray event bridge worker");
}

/// When tray events continue to arrive, it is still necessary to process menu events within a bounded batch, and respond to the stop triggered by the menu side.
#[test]
fn continuous_tray_events_do_not_starve_menu_events() {
    let stop = Arc::new(TrayStopSignal::default());
    let worker_stop = Arc::clone(&stop);
    let (finished, completion) = std_mpsc::channel();
    let worker = thread::spawn(move || {
        let tray_handled = AtomicUsize::new(0);
        let menu_handled = AtomicUsize::new(0);
        run_event_bridge(
            &worker_stop,
            fake_continuous_events(4_096),
            |_| {
                tray_handled.fetch_add(1, Ordering::Relaxed);
            },
            fake_continuous_events(4_096),
            |_| {
                let handled = menu_handled.fetch_add(1, Ordering::Relaxed) + 1;
                if handled == MAX_EVENTS_PER_SOURCE_PER_TURN {
                    worker_stop.request_stop();
                }
            },
        );
        let _ = finished.send((
            tray_handled.load(Ordering::Relaxed),
            menu_handled.load(Ordering::Relaxed),
        ));
    });

    assert_eq!(
        completion
            .recv_timeout(Duration::from_secs(1))
            .expect("both continuous event sources must make progress"),
        (
            MAX_EVENTS_PER_SOURCE_PER_TURN,
            MAX_EVENTS_PER_SOURCE_PER_TURN
        )
    );
    worker.join().expect("tray event bridge worker");
}
