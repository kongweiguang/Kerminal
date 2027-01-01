//! The session queue ensures sequential order for each session, concurrent processing across sessions, and semantics for closing/broadcasting operations.
//!
//! @author kongweiguang

use kerminal_core::model::{
    identity::{PaneId, SessionId, TabId},
    sessions::SessionOwner,
};
use kerminal_core::sessions::{UiInputProjection, UiSessionBinding, UiTerminalInputRequest};
use kerminal_terminal::input::{
    InputModifiers, KeyPhase, TerminalInputEvent, TerminalKey, TerminalKeyEvent,
    TerminalMouseAction, TerminalMouseButton, TerminalMouseEvent, WheelInput,
};

use crate::root::session_queue::{
    InputOrigin, SessionCommandQueues, SessionQueueError, SessionQueueLimits, SessionWork,
    SnapshotRequestGate, UiInputWork, WheelInputBatch, is_broadcastable_input,
};

fn limits(concurrent_sessions: usize) -> SessionQueueLimits {
    SessionQueueLimits {
        per_session_commands: 8,
        total_commands: 16,
        total_input_bytes: 128,
        concurrent_sessions,
    }
}

/// The test involves simulating verified visible UI components. The fixed owner and generation parameters are used to cover the behavior of the broadcast CAS mechanism.
fn ui_binding(session_id: SessionId) -> UiSessionBinding {
    UiSessionBinding {
        session_id,
        owner: SessionOwner::Ui {
            tab_id: TabId::new(),
            pane_id: PaneId::new(),
        },
        session_generation: 7,
    }
}

/// Create a protocol roller event with precise pane binding, so that queue testing directly covers the admission of input batches.
///
/// @author kongweiguang
fn wheel_work(binding: &UiSessionBinding, event: TerminalInputEvent) -> UiInputWork {
    UiInputWork::new_wheel(UiTerminalInputRequest {
        binding: binding.clone(),
        expected_context: None,
        projection: UiInputProjection::Invalidates,
        event,
    })
}

/// Each mouse step retains its own position and modifier keys, making it suitable for scrolling operations where the pointer position changes over time.
///
/// @author kongweiguang
fn wheel_mouse(column: u16, row: u16) -> TerminalInputEvent {
    TerminalInputEvent::Wheel {
        modes: Default::default(),
        event: WheelInput::Mouse(TerminalMouseEvent {
            button: TerminalMouseButton::WheelUp,
            action: TerminalMouseAction::Scroll,
            button_down: false,
            column,
            row,
            modifiers: InputModifiers::default(),
        }),
    }
}

/// This feature allows queue tests to independently generate real keyboard inputs, as well as submission texts that require separate acknowledgments.
///
/// @author kongweiguang
fn text_work(binding: &UiSessionBinding, text: &str, plain: bool) -> SessionWork {
    let mut work = UiInputWork::new(
        UiTerminalInputRequest {
            binding: binding.clone(),
            expected_context: None,
            projection: UiInputProjection::Invalidates,
            event: TerminalInputEvent::Text(text.into()),
        },
        None,
    );
    work.plain_text_origin = plain;
    SessionWork::UiInput(Box::new(work))
}

/// Only consecutive ordinary texts that are already in the queue and of the same generation will be selected for processing. Submissions through the Enter key or independently using the IME are not allowed.
///
/// @author kongweiguang
#[test]
fn plain_text_batch_preserves_fifo_and_input_boundaries() {
    for (text, plain, generation_change) in
        [("\r", true, false), ("c", false, false), ("c", true, true)]
    {
        let mut queue = SessionCommandQueues::with_limits(limits(1));
        let session = SessionId::new();
        let binding = ui_binding(session.clone());
        let mut boundary = binding.clone();
        boundary.session_generation += u64::from(generation_change);
        for work in [
            text_work(&binding, "a", true),
            text_work(&binding, " ", true),
            text_work(&boundary, text, plain),
            text_work(&binding, "z", true),
        ] {
            queue.enqueue(session.clone(), work).unwrap();
        }
        let SessionWork::UiInput(first) = queue.take_ready().unwrap().work else {
            panic!("expected a text input");
        };
        let batch = queue.take_plain_text_following(&first).unwrap();
        assert_eq!(batch.following.len(), 1);
        assert_eq!(
            batch.following[0].request.event,
            TerminalInputEvent::Text(" ".into())
        );
        assert!(queue.take_ready().is_none());
        assert!(queue.complete(&session));
        let next = queue.take_ready().unwrap();
        assert_eq!(next.work, text_work(&boundary, text, plain));
        let SessionWork::UiInput(next) = next.work else {
            unreachable!()
        };
        if !generation_change {
            assert!(queue.take_plain_text_following(&next).is_none());
        }
    }
}

/// When canceling and starting a competition, only the items that have already been started will be retained. All other characters within the batch and items to be sent will only be counted once in the cancellation result.
///
/// @author kongweiguang
#[test]
fn plain_text_batch_is_bounded_and_close_stops_remaining_writes() {
    let mut queue = SessionCommandQueues::default();
    let session = SessionId::new();
    let binding = ui_binding(session.clone());
    for _ in 0..35 {
        queue
            .enqueue(session.clone(), text_work(&binding, "x", true))
            .unwrap();
    }
    let SessionWork::UiInput(first) = queue.take_ready().unwrap().work else {
        panic!("expected a text input");
    };
    let batch = queue.take_plain_text_following(&first).unwrap();
    assert_eq!(batch.following.len(), 31);
    assert!(batch.dispatch.begin_next());
    let cancelled = queue.cancel_pending(&session);
    assert_eq!(cancelled.commands, 34);
    assert_eq!(cancelled.input_events, 34);
    assert_eq!(cancelled.input_bytes, 34);
    assert!(!batch.dispatch.begin_next());
    assert_eq!(queue.cancel_pending(&session).commands, 0);
    assert!(queue.complete(&session));
    assert!(queue.is_idle(&session));
}

/// The sessions are stored in a FIFO queue. After releasing the concurrency quota, the lanes that
/// have been waiting for a long time will be served according to the ready queue. Two sessions can
/// run concurrently. When the quota is full, they will be blocked. After completion, the scheduling
/// identity, text, and queue byte budget will be checked one by one.
///
/// @author kongweiguang
#[test]
fn queues_are_fifo_per_session_and_parallel_between_sessions() {
    let mut queues = SessionCommandQueues::with_limits(limits(2));
    let first = SessionId::new();
    let second = SessionId::new();
    queues
        .enqueue(
            first.clone(),
            SessionWork::Input {
                event: TerminalInputEvent::Text("a".to_owned()),
                origin: InputOrigin::Direct,
            },
        )
        .unwrap();
    queues
        .enqueue(
            first.clone(),
            SessionWork::Input {
                event: TerminalInputEvent::Text("b".to_owned()),
                origin: InputOrigin::Direct,
            },
        )
        .unwrap();
    queues
        .enqueue(
            second.clone(),
            SessionWork::Input {
                event: TerminalInputEvent::Text("other".to_owned()),
                origin: InputOrigin::Direct,
            },
        )
        .unwrap();
    assert_eq!((queues.queued_commands, queues.queued_input_bytes), (3, 7));

    let first_work = queues.take_ready().unwrap();
    assert_eq!(first_work.session_id, first);
    assert!(matches!(
        &first_work.work,
        SessionWork::Input {
            event: TerminalInputEvent::Text(text),
            ..
        } if text == "a"
    ));
    assert_eq!((queues.queued_commands, queues.queued_input_bytes), (2, 6));
    let second_work = queues.take_ready().unwrap();
    assert_eq!(second_work.session_id, second);
    assert!(matches!(
        &second_work.work,
        SessionWork::Input {
            event: TerminalInputEvent::Text(text),
            ..
        } if text == "other"
    ));
    assert_eq!((queues.queued_commands, queues.queued_input_bytes), (1, 1));

    let third = SessionId::new();
    let fourth = SessionId::new();
    let fifth = SessionId::new();
    for session_id in [&third, &fourth, &fifth] {
        queues
            .enqueue(
                session_id.clone(),
                SessionWork::Input {
                    event: TerminalInputEvent::Text("capacity".to_owned()),
                    origin: InputOrigin::Direct,
                },
            )
            .unwrap();
    }
    assert_eq!((queues.queued_commands, queues.queued_input_bytes), (4, 25));
    assert!(queues.take_ready().is_none());
    assert_eq!((queues.queued_commands, queues.queued_input_bytes), (4, 25));

    assert!(queues.complete(&first_work.session_id));
    let third_work = queues.take_ready().unwrap();
    assert_eq!(third_work.session_id, third);
    assert!(matches!(
        &third_work.work,
        SessionWork::Input {
            event: TerminalInputEvent::Text(text),
            ..
        } if text == "capacity"
    ));
    assert_eq!((queues.queued_commands, queues.queued_input_bytes), (3, 17));
    assert!(queues.take_ready().is_none());

    assert!(queues.complete(&second_work.session_id));
    let fourth_work = queues.take_ready().unwrap();
    assert_eq!(fourth_work.session_id, fourth);
    assert!(matches!(
        &fourth_work.work,
        SessionWork::Input {
            event: TerminalInputEvent::Text(text),
            ..
        } if text == "capacity"
    ));
    assert_eq!((queues.queued_commands, queues.queued_input_bytes), (2, 9));

    assert!(queues.complete(&third_work.session_id));
    let fifth_work = queues.take_ready().unwrap();
    assert_eq!(fifth_work.session_id, fifth);
    assert!(matches!(
        &fifth_work.work,
        SessionWork::Input {
            event: TerminalInputEvent::Text(text),
            ..
        } if text == "capacity"
    ));
    assert_eq!((queues.queued_commands, queues.queued_input_bytes), (1, 1));

    assert!(queues.complete(&fourth_work.session_id));
    let next_first = queues.take_ready().unwrap();
    assert_eq!(next_first.session_id, first_work.session_id);
    assert!(matches!(
        &next_first.work,
        SessionWork::Input {
            event: TerminalInputEvent::Text(text),
            ..
        } if text == "b"
    ));
    assert_eq!((queues.queued_commands, queues.queued_input_bytes), (0, 0));

    assert!(queues.complete(&fifth_work.session_id));
    assert!(queues.complete(&next_first.session_id));
    assert!(queues.take_ready().is_none());
    assert_eq!((queues.queued_commands, queues.queued_input_bytes), (0, 0));
}

/// The sudden click on the scroll wheel triggers a bounded batch reuse of the FIFO slot. The event bytes are still charged item by item. The cancel summary reflects all unprocessed inputs.
///
/// @author kongweiguang
#[test]
fn wheel_bursts_are_batched_without_exceeding_count_or_byte_budgets() {
    let binding = ui_binding(SessionId::new());
    let mut queues = SessionCommandQueues::with_limits(SessionQueueLimits {
        per_session_commands: 2,
        total_commands: 2,
        total_input_bytes: 16 * 1024,
        concurrent_sessions: 1,
    });

    for index in 0..512_u16 {
        queues
            .enqueue_wheel_input(
                binding.session_id.clone(),
                wheel_work(&binding, wheel_mouse(index, index / 2)),
            )
            .unwrap();
    }

    assert_eq!(queues.queued_commands, 2);
    assert_eq!(queues.queued_input_bytes, 16 * 1024);
    let pending = &queues.lanes[&binding.session_id].pending;
    assert_eq!(pending.len(), 2);
    for (batch, start) in pending.iter().zip([0, 256]) {
        let SessionWork::WheelInputBatch(batch) = batch else {
            panic!("wheel input must use a bounded batch");
        };
        assert_eq!(batch.events.len(), 256);
        assert_eq!(batch.binding, binding);
        assert_eq!(batch.events.first(), Some(&wheel_mouse(start, start / 2)));
        let last = start + 255;
        assert_eq!(batch.events.last(), Some(&wheel_mouse(last, last / 2)));
    }
    assert_eq!(
        queues.enqueue_wheel_input(
            binding.session_id.clone(),
            wheel_work(&binding, wheel_mouse(512, 256)),
        ),
        Err(SessionQueueError::QueueFull)
    );

    let dropped = queues.cancel_pending(&binding.session_id);
    assert_eq!(dropped.commands, 2);
    assert_eq!(dropped.input_events, 512);
    assert_eq!(dropped.input_bytes, 16 * 1024);
    assert_eq!((queues.queued_commands, queues.queued_input_bytes), (0, 0));
}

/// Only those markers associated with the scroll wheel can be combined into a single batch. Normal direction keys will interrupt this process, causing data to be written in the original FIFO order again.
///
/// @author kongweiguang
#[test]
fn wheel_batches_keep_order_around_an_ordinary_arrow_key() {
    let binding = ui_binding(SessionId::new());
    let mut queues = SessionCommandQueues::with_limits(limits(1));
    queues
        .enqueue_wheel_input(
            binding.session_id.clone(),
            wheel_work(&binding, wheel_mouse(2, 3)),
        )
        .unwrap();
    queues
        .enqueue_wheel_input(
            binding.session_id.clone(),
            wheel_work(&binding, wheel_mouse(4, 5)),
        )
        .unwrap();
    let ordinary_up = TerminalInputEvent::Key(TerminalKeyEvent {
        key: TerminalKey::Up,
        phase: KeyPhase::Press,
        modifiers: InputModifiers::default(),
    });
    assert_eq!(
        queues.enqueue_wheel_input(
            binding.session_id.clone(),
            wheel_work(&binding, ordinary_up.clone())
        ),
        Err(SessionQueueError::SessionUnavailable),
        "普通方向键不能冒充已验证的滚轮"
    );
    queues
        .enqueue(
            binding.session_id.clone(),
            SessionWork::UiInput(Box::new(UiInputWork::new(
                UiTerminalInputRequest {
                    binding: binding.clone(),
                    expected_context: None,
                    projection: UiInputProjection::Invalidates,
                    event: ordinary_up.clone(),
                },
                None,
            ))),
        )
        .unwrap();
    queues
        .enqueue_wheel_input(
            binding.session_id.clone(),
            wheel_work(&binding, wheel_mouse(6, 7)),
        )
        .unwrap();

    let first = queues.take_ready().expect("first wheel batch is ready");
    let SessionWork::WheelInputBatch(WheelInputBatch {
        binding: first_binding,
        events,
    }) = first.work
    else {
        panic!("first item should be a wheel batch");
    };
    assert_eq!(first_binding, binding);
    assert_eq!(events, [wheel_mouse(2, 3), wheel_mouse(4, 5)]);
    assert!(queues.complete(&binding.session_id));

    let second = queues
        .take_ready()
        .expect("ordinary key stays between wheel batches");
    let SessionWork::UiInput(work) = second.work else {
        panic!("ordinary key must keep its original UI input item");
    };
    assert_eq!(work.request.binding, binding);
    assert_eq!(work.request.event, ordinary_up);
    assert!(!work.wheel_input);
    assert!(queues.complete(&binding.session_id));

    let third = queues
        .take_ready()
        .expect("second wheel batch remains last");
    let SessionWork::WheelInputBatch(WheelInputBatch {
        binding: last_binding,
        events,
    }) = third.work
    else {
        panic!("last item should be a wheel batch");
    };
    assert_eq!(last_binding, binding);
    assert_eq!(events, [wheel_mouse(6, 7)]);
    assert!(queues.complete(&binding.session_id));
    assert!(queues.take_ready().is_none());
}

/// When the session IDs are the same but the generation changes, a new batch must be initiated. Late inputs cannot be cross-reconnected and bound together.
///
/// @author kongweiguang
#[test]
fn wheel_batches_do_not_cross_session_generations() {
    let original = ui_binding(SessionId::new());
    let reconnected = UiSessionBinding {
        session_id: original.session_id.clone(),
        owner: original.owner.clone(),
        session_generation: original.session_generation + 1,
    };
    let mut queues = SessionCommandQueues::with_limits(limits(1));
    queues
        .enqueue_wheel_input(
            original.session_id.clone(),
            wheel_work(&original, wheel_mouse(1, 1)),
        )
        .unwrap();
    queues
        .enqueue_wheel_input(
            reconnected.session_id.clone(),
            wheel_work(&reconnected, wheel_mouse(2, 2)),
        )
        .unwrap();

    let pending = &queues.lanes[&original.session_id].pending;
    assert_eq!(pending.len(), 2);
    for (work, expected_binding) in pending.iter().zip([&original, &reconnected]) {
        let SessionWork::WheelInputBatch(batch) = work else {
            panic!("each generation should own its wheel batch");
        };
        assert_eq!(&batch.binding, expected_binding);
        assert_eq!(batch.events.len(), 1);
    }
}

/// Instead of using the scroll direction keys, it’s possible to write out multiple items in serial order. However, the original order of each item remains intact, even when writing in the opposite direction.
///
/// @author kongweiguang
#[test]
fn alternate_scroll_batches_preserve_each_arrow_direction() {
    let binding = ui_binding(SessionId::new());
    let mut queues = SessionCommandQueues::with_limits(limits(1));
    let key = |key| TerminalInputEvent::Wheel {
        modes: Default::default(),
        event: WheelInput::Alternate(key),
    };
    for event in [key(TerminalKey::Up), key(TerminalKey::Down)] {
        queues
            .enqueue_wheel_input(binding.session_id.clone(), wheel_work(&binding, event))
            .unwrap();
    }

    let ready = queues.take_ready().expect("alternate wheel batch is ready");
    let SessionWork::WheelInputBatch(batch) = ready.work else {
        panic!("alternate scroll uses the wheel batch path");
    };
    assert_eq!(batch.binding, binding);
    assert_eq!(batch.events, [key(TerminalKey::Up), key(TerminalKey::Down)]);
    assert!(queues.complete(&ready.session_id));
}

/// The CAS that accepts the plan will be processed before any subsequent requests in the queue. However, it still needs to wait for the current write to be acknowledged before proceeding.
#[test]
fn enqueue_front_preserves_lane_ownership_and_idle_gate() {
    let mut queues = SessionCommandQueues::with_limits(limits(1));
    let session = SessionId::new();
    assert!(queues.is_idle(&session));

    queues
        .enqueue(
            session.clone(),
            SessionWork::Input {
                event: TerminalInputEvent::Text("first".to_owned()),
                origin: InputOrigin::Direct,
            },
        )
        .unwrap();
    let in_flight = queues.take_ready().unwrap();
    assert!(!queues.is_idle(&session));

    queues
        .enqueue(
            session.clone(),
            SessionWork::Input {
                event: TerminalInputEvent::Text("typed later".to_owned()),
                origin: InputOrigin::Direct,
            },
        )
        .unwrap();
    queues
        .enqueue_front(
            session.clone(),
            SessionWork::Input {
                event: TerminalInputEvent::Text("accepted edit".to_owned()),
                origin: InputOrigin::Direct,
            },
        )
        .unwrap();

    assert!(queues.complete(&in_flight.session_id));
    let accepted_edit = queues.take_ready().unwrap();
    assert!(matches!(
        accepted_edit.work,
        SessionWork::Input {
            event: TerminalInputEvent::Text(ref text),
            ..
        } if text == "accepted edit"
    ));
    assert!(queues.complete(&accepted_edit.session_id));
    let typed_later = queues.take_ready().unwrap();
    assert!(matches!(
        typed_later.work,
        SessionWork::Input {
            event: TerminalInputEvent::Text(ref text),
            ..
        } if text == "typed later"
    ));
    assert!(queues.complete(&typed_later.session_id));
    assert!(queues.is_idle(&session));
}

/// The ACKs that are currently being processed will not be used as subsequent inputs. Only those edits that are currently in the queue may cause the new candidates to become invalid immediately.
#[test]
fn pending_edit_detection_ignores_in_flight_and_non_edit_work() {
    let mut queues = SessionCommandQueues::with_limits(limits(1));
    let session = SessionId::new();
    let binding = ui_binding(session.clone());
    let size = kerminal_core::model::sessions::TerminalSize::new(80, 24, 800, 480).unwrap();

    queues
        .enqueue(
            session.clone(),
            SessionWork::Input {
                event: TerminalInputEvent::Text("first".to_owned()),
                origin: InputOrigin::Direct,
            },
        )
        .unwrap();
    let in_flight = queues.take_ready().unwrap();
    queues
        .enqueue(
            session.clone(),
            SessionWork::Resize {
                binding: binding.clone(),
                size,
            },
        )
        .unwrap();
    queues
        .enqueue(
            session.clone(),
            SessionWork::Input {
                event: TerminalInputEvent::Focus(true),
                origin: InputOrigin::Direct,
            },
        )
        .unwrap();
    assert!(!queues.has_pending_edit_input(&session));

    queues
        .enqueue(
            session.clone(),
            SessionWork::Input {
                event: TerminalInputEvent::Text("next".to_owned()),
                origin: InputOrigin::Direct,
            },
        )
        .unwrap();
    assert!(queues.has_pending_edit_input(&session));
    assert!(queues.complete(&in_flight.session_id));
}

/// Cancel the pending items without pretending that they have been canceled, and verify the cleanup using the actual exit status.
///
/// @author kongweiguang
#[test]
fn cancel_pending_reports_drops_without_claiming_in_flight_work_was_cancelled() {
    let mut queues = SessionCommandQueues::with_limits(SessionQueueLimits {
        per_session_commands: 1,
        total_commands: 1,
        total_input_bytes: 32,
        concurrent_sessions: 1,
    });
    let session = SessionId::new();
    queues
        .enqueue(
            session.clone(),
            SessionWork::Input {
                event: TerminalInputEvent::Text("in-flight".to_owned()),
                origin: InputOrigin::Direct,
            },
        )
        .unwrap();
    let in_flight = queues.take_ready().unwrap();
    queues
        .enqueue(
            session.clone(),
            SessionWork::Input {
                event: TerminalInputEvent::Text("pending".to_owned()),
                origin: InputOrigin::Direct,
            },
        )
        .unwrap();
    assert_eq!(
        queues.enqueue(
            session.clone(),
            SessionWork::Input {
                event: TerminalInputEvent::Text("overflow".to_owned()),
                origin: InputOrigin::Direct,
            },
        ),
        Err(SessionQueueError::QueueFull)
    );
    let dropped = queues.cancel_pending(&session);
    assert_eq!(dropped.commands, 1);
    assert_eq!(dropped.input_events, 1);
    assert_eq!(dropped.input_bytes, "pending".len());
    assert_eq!((queues.queued_commands, queues.queued_input_bytes), (0, 0));
    assert!(queues.take_ready().is_none());
    assert!(queues.complete(&in_flight.session_id));
    assert!(queues.take_ready().is_none());
}

/// During retirement, any pending historical data updates are cleared. The precise count is maintained during the resizing process, and grid-related tasks that are still ongoing are kept active until the receipt message is received.
///
/// @author kongweiguang
#[test]
fn history_resize_cancellation_preserves_only_the_in_flight_target() {
    let mut queues = SessionCommandQueues::with_limits(limits(1));
    let session_id = SessionId::new();
    let binding = ui_binding(session_id.clone());
    let in_flight_size =
        kerminal_core::model::sessions::TerminalSize::new(80, 24, 800, 480).unwrap();
    let pending_size =
        kerminal_core::model::sessions::TerminalSize::new(100, 30, 1000, 600).unwrap();

    queues
        .enqueue(
            session_id.clone(),
            SessionWork::HistoryResize {
                binding: binding.clone(),
                size: in_flight_size,
            },
        )
        .unwrap();
    let in_flight = queues.take_ready().unwrap();
    queues
        .enqueue(
            session_id.clone(),
            SessionWork::HistoryResize {
                binding,
                size: pending_size,
            },
        )
        .unwrap();

    let dropped = queues.cancel_pending(&session_id);
    assert_eq!(dropped.history_resize_commands, 1);
    assert_eq!(dropped.commands, 1);
    assert_eq!(
        queues.in_flight_history_resize_size(&session_id),
        Some(in_flight_size)
    );
    assert!(queues.complete(&in_flight.session_id));
    assert_eq!(queues.in_flight_history_resize_size(&session_id), None);
}

/// The session exits without sending viewport work, but after releasing the old in-flight state, the same session can continue to perform read-only scrolling.
///
/// @author kongweiguang
#[test]
fn pending_viewport_work_is_cancelled_without_retiring_the_history_lane() {
    let mut queues = SessionCommandQueues::with_limits(limits(1));
    let session = SessionId::new();
    let binding = ui_binding(session.clone());
    queues
        .enqueue(
            session.clone(),
            SessionWork::Scroll {
                binding: binding.clone(),
                lines: -2,
            },
        )
        .unwrap();
    let _in_flight = queues.take_ready().expect("first viewport update starts");
    queues
        .enqueue(
            session.clone(),
            SessionWork::ScrollTo {
                binding: binding.clone(),
                offset: 23,
            },
        )
        .unwrap();

    let dropped = queues.cancel_pending(&session);
    assert_eq!(dropped.commands, 1);
    assert_eq!((dropped.input_events, dropped.input_bytes), (0, 0));
    assert!(queues.take_ready().is_none());
    assert!(queues.complete(&session));

    queues
        .enqueue(
            session.clone(),
            SessionWork::ScrollTo {
                binding: binding.clone(),
                offset: 7,
            },
        )
        .expect("read-only history keeps an enqueueable FIFO after cleanup");
    assert!(matches!(
        queues.take_ready().unwrap().work,
        SessionWork::ScrollTo { offset: 7, .. }
    ));
    assert!(queues.complete(&session));
}

/// After canceling the work that has not been sent in a certain session, the other session can still continue to be scheduled.
#[test]
fn pending_cancellation_preserves_other_session_scheduling() {
    let mut queues = SessionCommandQueues::with_limits(limits(2));
    let closing = SessionId::new();
    let other = SessionId::new();
    queues
        .enqueue(
            closing.clone(),
            SessionWork::Input {
                event: TerminalInputEvent::Text("write".to_owned()),
                origin: InputOrigin::Direct,
            },
        )
        .unwrap();
    let in_flight = queues.take_ready().unwrap();
    queues
        .enqueue(
            closing.clone(),
            SessionWork::Input {
                event: TerminalInputEvent::Text("must drop".to_owned()),
                origin: InputOrigin::Direct,
            },
        )
        .unwrap();
    let dropped = queues.cancel_pending(&closing);
    assert_eq!(dropped.input_events, 1);

    queues
        .enqueue(
            other.clone(),
            SessionWork::Scroll {
                binding: ui_binding(other.clone()),
                lines: 1,
            },
        )
        .unwrap();
    let other_work = queues.take_ready().unwrap();
    assert_eq!(other_work.session_id, other);
    assert!(queues.take_ready().is_none());

    assert!(queues.take_ready().is_none());
    queues.complete(&in_flight.session_id);
    queues
        .enqueue(
            closing.clone(),
            SessionWork::Scroll {
                binding: ui_binding(closing.clone()),
                lines: 1,
            },
        )
        .unwrap();
    let next = queues.take_ready().unwrap();
    assert_eq!(next.session_id, closing);
    queues.complete(&next.session_id);
    queues.complete(&other_work.session_id);
}

/// Adjacent instances of the same generation can be merged. After reconnection, the binding must remain as independent FIFO items.
///
/// @author kongweiguang
#[test]
fn scrolls_only_coalesce_for_the_same_complete_binding() {
    let mut queues = SessionCommandQueues::with_limits(limits(1));
    let session_id = SessionId::new();
    let binding = ui_binding(session_id.clone());
    let next_generation = UiSessionBinding {
        session_id: session_id.clone(),
        owner: binding.owner.clone(),
        session_generation: binding.session_generation + 1,
    };

    for (binding, lines) in [
        (binding.clone(), 1),
        (binding.clone(), 2),
        (next_generation.clone(), 4),
    ] {
        queues
            .enqueue(session_id.clone(), SessionWork::Scroll { binding, lines })
            .unwrap();
    }

    let first = queues.take_ready().unwrap();
    assert_eq!(
        first.work,
        SessionWork::Scroll {
            binding: binding.clone(),
            lines: 3,
        }
    );
    assert!(queues.complete(&session_id));
    let second = queues.take_ready().unwrap();
    assert_eq!(
        second.work,
        SessionWork::Scroll {
            binding: next_generation,
            lines: 4,
        }
    );
    assert!(queues.complete(&session_id));
}

/// Absolute scrolling only combines targets that are adjacent to each other and have the same binding. The FIFO order of replacement requests is maintained.
///
/// @author kongweiguang
#[test]
fn absolute_scrolls_keep_the_latest_offset_without_crossing_binding_generations() {
    let mut queues = SessionCommandQueues::with_limits(limits(1));
    let session_id = SessionId::new();
    let binding = ui_binding(session_id.clone());
    let next_generation = UiSessionBinding {
        session_id: session_id.clone(),
        owner: binding.owner.clone(),
        session_generation: binding.session_generation + 1,
    };

    for (binding, offset) in [
        (binding.clone(), 5),
        (binding.clone(), 12),
        (next_generation.clone(), 2),
    ] {
        queues
            .enqueue(
                session_id.clone(),
                SessionWork::ScrollTo { binding, offset },
            )
            .unwrap();
    }

    let first = queues.take_ready().unwrap();
    assert_eq!(
        first.work,
        SessionWork::ScrollTo {
            binding: binding.clone(),
            offset: 12,
        }
    );
    assert!(queues.complete(&session_id));
    let second = queues.take_ready().unwrap();
    assert_eq!(
        second.work,
        SessionWork::ScrollTo {
            binding: next_generation,
            offset: 2,
        }
    );
    assert!(queues.complete(&session_id));
}

/// SelectionScroll only combines those bindings and gestures that are identical to each other. The offset/request_id information from the last submission is also retained.
///
/// @author kongweiguang
#[test]
fn selection_scroll_coalesces_by_binding_and_gesture_with_latest_request_id() {
    let mut queues = SessionCommandQueues::with_limits(limits(1));
    let session_id = SessionId::new();
    let binding = ui_binding(session_id.clone());
    let next_generation = UiSessionBinding {
        session_id: session_id.clone(),
        owner: binding.owner.clone(),
        session_generation: binding.session_generation + 1,
    };

    for (binding, offset, gesture_id, request_id) in [
        (binding.clone(), 5, 11, 1),
        (binding.clone(), 12, 11, 2),
        (binding.clone(), 17, 12, 3),
        (next_generation.clone(), 2, 11, 4),
    ] {
        queues
            .enqueue(
                session_id.clone(),
                SessionWork::SelectionScroll {
                    binding,
                    offset,
                    gesture_id,
                    request_id,
                },
            )
            .unwrap();
    }
    assert_eq!(queues.queued_commands, 3);

    let first = queues.take_ready().unwrap();
    assert_eq!(
        first.work,
        SessionWork::SelectionScroll {
            binding: binding.clone(),
            offset: 12,
            gesture_id: 11,
            request_id: 2,
        }
    );
    assert!(queues.complete(&session_id));
    let second = queues.take_ready().unwrap();
    assert_eq!(
        second.work,
        SessionWork::SelectionScroll {
            binding: binding.clone(),
            offset: 17,
            gesture_id: 12,
            request_id: 3,
        }
    );
    assert!(queues.complete(&session_id));
    let third = queues.take_ready().unwrap();
    assert_eq!(
        third.work,
        SessionWork::SelectionScroll {
            binding: next_generation,
            offset: 2,
            gesture_id: 11,
            request_id: 4,
        }
    );
    assert!(queues.complete(&session_id));
}

/// Adjacent resizes are only merged when both the type and complete binding match. Historical grid data does not overwrite changes made during PTY resizing processes.
///
/// @author kongweiguang
#[test]
fn resize_work_coalesces_only_for_the_same_kind_and_binding() {
    let mut queues = SessionCommandQueues::with_limits(limits(1));
    let session_id = SessionId::new();
    let binding = ui_binding(session_id.clone());
    let next_generation = UiSessionBinding {
        session_id: session_id.clone(),
        owner: binding.owner.clone(),
        session_generation: binding.session_generation + 1,
    };
    let size_a = kerminal_core::model::sessions::TerminalSize::new(80, 24, 800, 480).unwrap();
    let size_b = kerminal_core::model::sessions::TerminalSize::new(100, 30, 1000, 600).unwrap();
    let size_c = kerminal_core::model::sessions::TerminalSize::new(120, 36, 1200, 720).unwrap();

    for work in [
        SessionWork::Resize {
            binding: binding.clone(),
            size: size_a,
        },
        SessionWork::Resize {
            binding: binding.clone(),
            size: size_b,
        },
        SessionWork::HistoryResize {
            binding: binding.clone(),
            size: size_a,
        },
        SessionWork::HistoryResize {
            binding: binding.clone(),
            size: size_c,
        },
        SessionWork::HistoryResize {
            binding: next_generation.clone(),
            size: size_b,
        },
    ] {
        queues.enqueue(session_id.clone(), work).unwrap();
    }
    assert_eq!(queues.queued_commands, 3);

    let live = queues.take_ready().unwrap();
    assert_eq!(
        live.work,
        SessionWork::Resize {
            binding: binding.clone(),
            size: size_b,
        }
    );
    assert!(queues.complete(&session_id));
    let history = queues.take_ready().unwrap();
    assert_eq!(
        history.work,
        SessionWork::HistoryResize {
            binding: binding.clone(),
            size: size_c,
        }
    );
    assert!(queues.complete(&session_id));
    let next_generation_work = queues.take_ready().unwrap();
    assert_eq!(
        next_generation_work.work,
        SessionWork::HistoryResize {
            binding: next_generation,
            size: size_b,
        }
    );
    assert!(queues.complete(&session_id));
}

/// Stop only cancels the broadcast inputs of fixed generations, while retaining and properly scheduling the direct inputs related to the same session.
///
/// @author kongweiguang
#[test]
fn broadcast_generation_invalidates_stale_validation_and_preserves_direct_work() {
    let mut queues = SessionCommandQueues::with_limits(limits(1));
    let session = SessionId::new();
    let binding = ui_binding(session.clone());
    let (first_generation, _) = queues.begin_broadcast_start();
    assert!(queues.broadcast_start_is_current(first_generation));
    let (generation, _) = queues.begin_broadcast_start();
    assert!(!queues.activate_broadcast(first_generation, vec![binding.clone()]));
    assert!(queues.activate_broadcast(generation, vec![binding.clone()]));
    queues
        .enqueue_broadcast_event(generation, TerminalInputEvent::Text("broadcast".to_owned()))
        .unwrap();
    queues
        .enqueue(
            session.clone(),
            SessionWork::Input {
                event: TerminalInputEvent::Text("direct".to_owned()),
                origin: InputOrigin::Direct,
            },
        )
        .unwrap();

    let dropped = queues.stop_broadcast();
    assert_eq!(dropped.broadcast_events, 1);
    assert_eq!(dropped.input_events, 1);
    assert_eq!(dropped.input_bytes, "broadcast".len());
    assert_eq!(
        (queues.queued_commands, queues.queued_input_bytes),
        (1, "direct".len())
    );
    assert!(!queues.broadcast_start_is_current(generation));
    let direct = queues.take_ready().expect("direct input remains scheduled");
    assert_eq!(
        direct.work,
        SessionWork::Input {
            event: TerminalInputEvent::Text("direct".to_owned()),
            origin: InputOrigin::Direct,
        }
    );
    assert!(queues.complete(&session));
    assert!(queues.take_ready().is_none());
    assert_eq!((queues.queued_commands, queues.queued_input_bytes), (0, 0));
    assert_eq!(
        queues.enqueue_broadcast_event(generation, TerminalInputEvent::Text("stale".to_owned())),
        Err(SessionQueueError::BroadcastInactive)
    );
}

/// When the capacity is insufficient, verifying through the real-time broadcasting interface reveals that no targets are receiving any updates at all.
///
/// @author kongweiguang
#[test]
fn broadcast_event_is_admitted_atomically_for_all_targets() {
    let mut queues = SessionCommandQueues::with_limits(SessionQueueLimits {
        per_session_commands: 4,
        total_commands: 1,
        total_input_bytes: 64,
        concurrent_sessions: 2,
    });
    let first = SessionId::new();
    let second = SessionId::new();
    let (generation, _) = queues.begin_broadcast_start();
    assert!(queues.activate_broadcast(generation, vec![ui_binding(first), ui_binding(second)]));

    assert_eq!(
        queues.enqueue_broadcast_event(generation, TerminalInputEvent::Text("x".to_owned())),
        Err(SessionQueueError::QueueFull)
    );
    assert!(queues.take_ready().is_none());
    assert_eq!((queues.queued_commands, queues.queued_input_bytes), (0, 0));
    let dropped = queues.stop_broadcast();
    assert_eq!(dropped.broadcast_events, 0);
    assert_eq!(dropped.input_events, 0);
    assert_eq!(dropped.input_bytes, 0);
}

/// The Real Broadcasting Team item retains the ownership information, generation data, and CAS projection strategies captured during activation.
///
/// @author kongweiguang
#[test]
fn broadcast_event_keeps_fixed_ui_binding_in_ui_input_request() {
    let mut queues = SessionCommandQueues::with_limits(limits(2));
    let binding = ui_binding(SessionId::new());
    let (generation, _) = queues.begin_broadcast_start();
    assert!(queues.activate_broadcast(generation, vec![binding.clone()]));

    assert_eq!(
        queues.enqueue_broadcast_event(generation, TerminalInputEvent::Text("go".to_owned())),
        Ok(1)
    );
    let ready = queues.take_ready().expect("broadcast request is queued");
    let SessionWork::UiInput(work) = ready.work else {
        panic!("broadcast work must use the owner-bound UI CAS path");
    };

    assert_eq!(work.origin, InputOrigin::Broadcast(generation));
    assert_eq!(work.acceptance, None);
    assert_eq!(work.command_line_ticket, None);
    assert_eq!(work.request.binding, binding);
    assert_eq!(work.request.expected_context, None);
    assert_eq!(
        work.request.projection,
        kerminal_core::sessions::UiInputProjection::Invalidates
    );
    assert_eq!(
        work.request.event,
        TerminalInputEvent::Text("go".to_owned())
    );
}

/// The "Stop" command only removes those continuous broadcasts that involve generation processes. Regular Direct inputs remain in their original state, and continue to be processed in the queue.
///
/// @author kongweiguang
#[test]
fn stop_broadcast_preserves_direct_ui_input() {
    let mut queues = SessionCommandQueues::with_limits(limits(1));
    let binding = ui_binding(SessionId::new());
    let (generation, _) = queues.begin_broadcast_start();
    assert!(queues.activate_broadcast(generation, vec![binding.clone()]));
    assert_eq!(
        queues.enqueue_broadcast_event(
            generation,
            TerminalInputEvent::Text("continuous".to_owned())
        ),
        Ok(1)
    );
    queues
        .enqueue(
            binding.session_id.clone(),
            SessionWork::UiInput(Box::new(UiInputWork::new(
                UiTerminalInputRequest {
                    binding: binding.clone(),
                    expected_context: None,
                    projection: UiInputProjection::Invalidates,
                    event: TerminalInputEvent::Text("once".to_owned()),
                },
                None,
            ))),
        )
        .expect("direct UI input is admitted through the existing FIFO");

    let dropped = queues.stop_broadcast();
    assert_eq!(dropped.broadcast_events, 1);
    assert_eq!(dropped.input_events, 1);
    assert_eq!(dropped.input_bytes, "continuous".len());
    assert_eq!((queues.queued_commands, queues.queued_input_bytes), (1, 4));

    let ready = queues.take_ready().expect("direct UI input survives Stop");
    assert_eq!(ready.session_id, binding.session_id);
    let SessionWork::UiInput(work) = ready.work else {
        panic!("direct input must remain an owner-bound UI request");
    };
    assert_eq!(work.origin, InputOrigin::Direct);
    assert_eq!(work.request.binding, binding);
    assert_eq!(
        work.request.event,
        TerminalInputEvent::Text("once".to_owned())
    );
    assert!(queues.complete(&ready.session_id));
    assert_eq!((queues.queued_commands, queues.queued_input_bytes), (0, 0));
}

/// The actual broadcast entry rejection is limited to cases where the focus and mouse are on a single pane. Additionally, pairing with a keyboard is allowed during this process.
///
/// @author kongweiguang
#[test]
fn broadcast_accepts_keyboard_text_paste_but_rejects_focus_and_mouse() {
    let mut queues = SessionCommandQueues::with_limits(limits(2));
    let binding = ui_binding(SessionId::new());
    let (generation, _) = queues.begin_broadcast_start();
    assert!(queues.activate_broadcast(generation, vec![binding.clone()]));

    let key_release = TerminalInputEvent::Key(TerminalKeyEvent {
        key: TerminalKey::Enter,
        phase: KeyPhase::Release,
        modifiers: InputModifiers::default(),
    });
    let mouse = TerminalInputEvent::Mouse(TerminalMouseEvent {
        button: TerminalMouseButton::Left,
        action: TerminalMouseAction::Press,
        button_down: true,
        column: 3,
        row: 2,
        modifiers: InputModifiers::default(),
    });
    let focus = TerminalInputEvent::Focus(true);

    assert!(is_broadcastable_input(&key_release));
    assert!(!is_broadcastable_input(&mouse));
    assert!(!is_broadcastable_input(&focus));
    assert_eq!(
        queues.enqueue_broadcast_event(generation, key_release),
        Ok(1)
    );
    assert_eq!(
        queues.enqueue_broadcast_event(generation, mouse),
        Err(SessionQueueError::BroadcastInputNotSupported)
    );
    assert_eq!(
        queues.enqueue_broadcast_event(generation, focus),
        Err(SessionQueueError::BroadcastInputNotSupported)
    );
}

/// Quickly and continuously input data into the same FIFO through the real CAS queue. Do not capture any prompt versions that may be advanced forward.
///
/// @author kongweiguang
#[test]
fn tracked_inputs_typed_before_ack_remain_ordered_under_binding_cas() {
    let mut queues = SessionCommandQueues::with_limits(limits(1));
    let binding = ui_binding(SessionId::new());
    let make_work = |text: &str| {
        SessionWork::UiInput(Box::new(super::UiInputWork::new(
            UiTerminalInputRequest {
                binding: binding.clone(),
                expected_context: None,
                projection: UiInputProjection::Tracked,
                event: TerminalInputEvent::Text(text.to_owned()),
            },
            None,
        )))
    };

    queues
        .enqueue(binding.session_id.clone(), make_work("a"))
        .unwrap();
    let first = queues.take_ready().expect("first write starts");
    queues
        .enqueue(binding.session_id.clone(), make_work("b"))
        .unwrap();
    queues
        .enqueue(binding.session_id.clone(), make_work("c"))
        .unwrap();
    assert!(queues.take_ready().is_none());

    for expected in ["a", "b", "c"] {
        let work = match if expected == "a" {
            first.clone()
        } else {
            queues.complete(&binding.session_id);
            queues.take_ready().expect("next FIFO write starts")
        }
        .work
        {
            SessionWork::UiInput(work) => {
                let super::UiInputWork { request, .. } = *work;
                request
            }
            other => panic!("expected UI CAS input, got {other:?}"),
        };
        assert_eq!(work.binding, binding);
        assert_eq!(work.expected_context, None);
        assert_eq!(work.projection, UiInputProjection::Tracked);
        assert_eq!(work.event, TerminalInputEvent::Text(expected.to_owned()));
    }
    queues.complete(&binding.session_id);
}

/// The snapshot request does not contain viewport control fields; the generation and revision fields are sufficient to reject late-falling requests and generate fallback responses.
///
/// @author kongweiguang
#[test]
fn snapshot_gate_rejects_stale_generation_and_revision_without_viewport_input() {
    let mut gate = SnapshotRequestGate::default();
    let (old, _) = gate.begin();
    let (current, request) = gate.begin();
    assert_eq!(request.since_revision, None);
    assert!(!gate.accept(old, 5));
    assert!(gate.accept(current, 8));

    gate.invalidate();
    let (scrolled, request) = gate.begin();
    assert_eq!(request.since_revision, Some(8));
    assert!(!gate.accept(current, 9));
    assert!(!gate.accept(scrolled, 7));
    assert!(gate.accept(scrolled, 9));
}
