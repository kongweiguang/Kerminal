//! Native window multi-monitor restoration geometry test.
//!
//! @author kongweiguang

use kerminal_application::platform::window_state::WindowRect;
use kerminal_ui::window_state::restore_rect_for_displays;

/// When restoring from a removed screen, the window size will be adjusted to fit on the main screen, and the window will be centered within the operable area.
#[test]
fn offscreen_window_is_centered_on_primary_display() {
    let primary = WindowRect {
        x: 0,
        y: 0,
        width: 1920,
        height: 1080,
    };
    let restored = restore_rect_for_displays(
        WindowRect {
            x: 4200,
            y: 900,
            width: 1440,
            height: 900,
        },
        &[primary],
    );

    assert_eq!(
        restored,
        WindowRect {
            x: 240,
            y: 90,
            width: 1440,
            height: 900,
        }
    );
}

/// The draggable title bar on the secondary screen remains intact, ensuring that the current window isn’t accidentally moved to the top of the list due to the primary screen being at the top.
#[test]
fn visible_secondary_display_keeps_its_window_position() {
    let primary = WindowRect {
        x: 0,
        y: 0,
        width: 1920,
        height: 1080,
    };
    let secondary = WindowRect {
        x: -1600,
        y: 0,
        width: 1600,
        height: 900,
    };
    let rect = WindowRect {
        x: -1500,
        y: 120,
        width: 1280,
        height: 800,
    };

    assert_eq!(restore_rect_for_displays(rect, &[primary, secondary]), rect);
}

/// The duration of these elements must not exceed the maximum allowed range on all monitors. This ensures that the window remains functional even after resizing.
#[test]
fn restored_window_is_bounded_by_available_display_area() {
    let display = WindowRect {
        x: 0,
        y: 0,
        width: 800,
        height: 600,
    };
    let restored = restore_rect_for_displays(
        WindowRect {
            x: 9000,
            y: 9000,
            width: 4000,
            height: 2400,
        },
        &[display],
    );

    assert_eq!(
        restored,
        WindowRect {
            x: 0,
            y: 0,
            width: 800,
            height: 600,
        }
    );
}
