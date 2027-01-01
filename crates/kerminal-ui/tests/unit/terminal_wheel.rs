//! GPUI: The cumulative count and direction of decimal inputs using the scroll wheel.
//!
//! @author kongweiguang

use gpui_kit::{ScrollDelta, TouchPhase, point, px};

use super::{TerminalWheelAccumulator, TerminalWheelSteps};

/// The pixel delta values need to be accumulated over multiple events, so that even slight movements of the touchpad don’t result in individual values being rounded to zero.
#[test]
fn pixel_deltas_accumulate_independently_by_axis() {
    let mut accumulator = TerminalWheelAccumulator::default();
    let first = ScrollDelta::Pixels(point(px(5.0), px(4.0)));
    let second = ScrollDelta::Pixels(point(px(5.0), px(4.0)));

    assert_eq!(
        accumulator.push(&first, TouchPhase::Moved, px(10.0)),
        TerminalWheelSteps::default()
    );
    assert_eq!(
        accumulator.push(&second, TouchPhase::Moved, px(10.0)),
        TerminalWheelSteps {
            vertical: 0,
            horizontal: 1,
        }
    );
    assert_eq!(
        accumulator.push(
            &ScrollDelta::Pixels(point(px(0.0), px(2.0))),
            TouchPhase::Moved,
            px(10.0)
        ),
        TerminalWheelSteps {
            vertical: 1,
            horizontal: 0,
        }
    );
}

/// The line delta maintains the positive and negative directions of GPUI, and ensures that fractional values during reverse scrolling are retained by crossing zero.
#[test]
fn line_deltas_preserve_direction_and_fractional_remainder() {
    let mut accumulator = TerminalWheelAccumulator::default();

    assert_eq!(
        accumulator.push(
            &ScrollDelta::Lines(point(0.0, -0.4)),
            TouchPhase::Moved,
            px(16.0),
        ),
        TerminalWheelSteps::default()
    );
    assert_eq!(
        accumulator.push(
            &ScrollDelta::Lines(point(0.0, -0.7)),
            TouchPhase::Moved,
            px(16.0),
        ),
        TerminalWheelSteps {
            vertical: -1,
            horizontal: 0,
        }
    );
}

/// After starting the process of clearing old gesture remnants, the first “delta” is still consumed. Subsequent movements only continue to accumulate points for that “delta”.
#[test]
fn started_resets_old_remainder_and_consumes_its_delta_once() {
    let mut accumulator = TerminalWheelAccumulator::default();
    accumulator.push(
        &ScrollDelta::Lines(point(0.75, 0.75)),
        TouchPhase::Moved,
        px(16.0),
    );

    assert_eq!(
        accumulator.push(
            &ScrollDelta::Lines(point(-1.25, 2.25)),
            TouchPhase::Started,
            px(16.0),
        ),
        TerminalWheelSteps {
            vertical: 2,
            horizontal: -1,
        }
    );
    assert_eq!(
        accumulator.push(
            &ScrollDelta::Lines(point(-0.75, 0.75)),
            TouchPhase::Moved,
            px(16.0),
        ),
        TerminalWheelSteps {
            vertical: 1,
            horizontal: -1,
        }
    );
    assert_eq!(
        accumulator.push(
            &ScrollDelta::Lines(point(0.0, 0.0)),
            TouchPhase::Moved,
            px(16.0),
        ),
        TerminalWheelSteps::default()
    );
}

/// Even if there is no difference between the initial state and the final state, it’s still necessary to clear any old remnants, to prevent any potential issues during the combination of gestures.
#[test]
fn started_with_zero_delta_clears_old_remainder() {
    let mut accumulator = TerminalWheelAccumulator::default();
    accumulator.push(
        &ScrollDelta::Lines(point(0.0, 0.75)),
        TouchPhase::Moved,
        px(16.0),
    );

    assert_eq!(
        accumulator.push(
            &ScrollDelta::Lines(point(0.0, 0.0)),
            TouchPhase::Started,
            px(16.0),
        ),
        TerminalWheelSteps::default()
    );
    assert_eq!(
        accumulator.push(
            &ScrollDelta::Lines(point(0.0, 0.3)),
            TouchPhase::Moved,
            px(16.0),
        ),
        TerminalWheelSteps::default()
    );
    assert_eq!(
        accumulator.push(
            &ScrollDelta::Lines(point(0.0, 0.7)),
            TouchPhase::Moved,
            px(16.0),
        ),
        TerminalWheelSteps {
            vertical: 1,
            horizontal: 0,
        }
    );
}

/// Ending or canceling will only clear the remaining gesture data, without sending any delta information from the termination event to the terminal.
#[test]
fn ended_and_cancelled_events_clear_remainder_without_applying_their_delta() {
    for phase in [TouchPhase::Ended, TouchPhase::Cancelled] {
        let mut accumulator = TerminalWheelAccumulator::default();
        accumulator.push(
            &ScrollDelta::Lines(point(0.0, 0.5)),
            TouchPhase::Moved,
            px(16.0),
        );
        assert_eq!(
            accumulator.push(&ScrollDelta::Lines(point(0.0, 3.0)), phase, px(16.0)),
            TerminalWheelSteps::default()
        );
        assert_eq!(
            accumulator.push(
                &ScrollDelta::Lines(point(0.0, 0.5)),
                TouchPhase::Moved,
                px(16.0),
            ),
            TerminalWheelSteps::default()
        );
        assert_eq!(
            accumulator.push(
                &ScrollDelta::Lines(point(0.0, 0.5)),
                TouchPhase::Moved,
                px(16.0),
            ),
            TerminalWheelSteps {
                vertical: 1,
                horizontal: 0,
            }
        );
    }
}

/// Pure horizontal scrolling only produces horizontal movements. This prevents the calling party from misunderstanding y=0 as an upward movement.
#[test]
fn horizontal_delta_never_creates_vertical_scroll() {
    let mut accumulator = TerminalWheelAccumulator::default();
    let steps = accumulator.push(
        &ScrollDelta::Lines(point(-1.0, 0.0)),
        TouchPhase::Moved,
        px(16.0),
    );

    assert_eq!(
        steps,
        TerminalWheelSteps {
            vertical: 0,
            horizontal: -1,
        }
    );
}

/// Neither illegal operations nor unlimited increments should contaminate the state of subsequent, legitimate inputs.
#[test]
fn invalid_geometry_and_non_finite_delta_do_not_emit_or_corrupt_state() {
    let mut accumulator = TerminalWheelAccumulator::default();
    assert_eq!(
        accumulator.push(
            &ScrollDelta::Lines(point(0.0, 1.0)),
            TouchPhase::Moved,
            px(0.0),
        ),
        TerminalWheelSteps::default()
    );
    assert_eq!(
        accumulator.push(
            &ScrollDelta::Lines(point(f32::NAN, 1.0)),
            TouchPhase::Moved,
            px(16.0),
        ),
        TerminalWheelSteps {
            vertical: 1,
            horizontal: 0,
        }
    );
}

/// The input is padded to a maximum size, and any excess values are discarded. This prevents issues caused by excessive amounts of data during normal scrolling.
#[test]
fn oversized_delta_saturates_without_retaining_unbounded_remainder() {
    let mut accumulator = TerminalWheelAccumulator::default();

    assert_eq!(
        accumulator.push(
            &ScrollDelta::Lines(point(0.0, f32::MAX)),
            TouchPhase::Moved,
            px(16.0),
        ),
        TerminalWheelSteps {
            vertical: i32::MAX,
            horizontal: 0,
        }
    );
    assert_eq!(
        accumulator.push(
            &ScrollDelta::Lines(point(0.0, 1.0)),
            TouchPhase::Moved,
            px(16.0),
        ),
        TerminalWheelSteps {
            vertical: 1,
            horizontal: 0,
        }
    );
}
