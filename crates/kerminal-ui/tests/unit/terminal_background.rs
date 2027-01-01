//! Boundary testing for terminal background projection and tiling budgets.
//!
//! @author kongweiguang

use std::{
    path::PathBuf,
    time::{Duration, Instant},
};

use kerminal_application::preferences::{BackgroundFit, SettingsSnapshot};

use super::{
    MAX_TILE_PAINTS, TerminalBackgroundSettings, TileAnimationState, advance_tile_animation,
    tile_plan,
};

/// During construction, it is necessary to fix the blank paths and those that exceed the boundary limits. This helps prevent issues related to path projection detecting the current directory. The value of alpha is still handled uniformly by the theme material.
///
/// @author kongweiguang
#[test]
fn settings_projection_preserves_empty_path_and_clamps_opacity() {
    let snapshot = SettingsSnapshot {
        background_enabled: true,
        background_image_path: "  ".to_owned(),
        background_opacity: 255,
        ..SettingsSnapshot::default()
    };
    let projected = TerminalBackgroundSettings::from_snapshot(&snapshot);

    assert!(projected.enabled);
    assert_eq!(projected.image_path, None);
    assert_eq!(projected.fit, BackgroundFit::Cover);
}

/// When the small image is stretched to its original size, the aspect ratio of the image remains unchanged. Additionally, the small image can cover the edges of the viewport.
#[test]
fn normal_tile_plan_covers_viewport_without_resizing_source_tiles() {
    let plan = tile_plan(10.0, 6.0, 3.0, 2.0).expect("positive dimensions should be drawable");

    assert_eq!(plan.tile_width, 3.0);
    assert_eq!(plan.tile_height, 2.0);
    assert_eq!(plan.columns, 4);
    assert_eq!(plan.rows, 3);
    assert!(plan.tile_width * plan.columns as f32 >= 10.0);
    assert!(plan.tile_height * plan.rows as f32 >= 6.0);
}

/// For extremely small images, the size will be enlarged to a larger dimension while maintaining the same ratio. Additionally, the number of times each image is drawn per frame is limited.
#[test]
fn tiny_tile_plan_bounds_draw_calls_and_preserves_aspect_ratio() {
    let plan = tile_plan(1920.0, 1080.0, 1.0, 1.0).expect("positive dimensions should be drawable");

    assert!(plan.tile_width > 1.0);
    assert_eq!(plan.tile_width / plan.tile_height, 1.0);
    assert!(plan.columns.saturating_mul(plan.rows) <= MAX_TILE_PAINTS);
}

/// Invalid dimensions will not result in the creation of infinite loops or any illegal GPUI rendering of rectangles.
#[test]
fn tile_plan_rejects_non_positive_or_non_finite_dimensions() {
    assert_eq!(tile_plan(100.0, 100.0, 0.0, 10.0), None);
    assert_eq!(tile_plan(f32::INFINITY, 100.0, 10.0, 10.0), None);
}

/// Animated tiling uses a shared frame clock. It does not repaint before the timeout occurs, but advances at frame intervals after the timeout and loops accordingly.
#[test]
fn tile_animation_advances_and_wraps_at_frame_delay() {
    let path = PathBuf::from("C:/Pictures/animated.gif");
    let start = Instant::now();
    let mut state = TileAnimationState::default();

    let first = advance_tile_animation(
        &mut state,
        &path,
        2,
        Duration::from_millis(100),
        start,
        true,
        false,
    );
    let second = advance_tile_animation(
        &mut state,
        &path,
        2,
        Duration::from_millis(100),
        start + Duration::from_millis(99),
        true,
        false,
    );
    let third = advance_tile_animation(
        &mut state,
        &path,
        2,
        Duration::from_millis(100),
        start + Duration::from_millis(100),
        true,
        false,
    );
    let fourth = advance_tile_animation(
        &mut state,
        &path,
        2,
        Duration::from_millis(100),
        start + Duration::from_millis(200),
        true,
        false,
    );

    assert_eq!(first.frame_index, 0);
    assert_eq!(second.frame_index, 0);
    assert_eq!(third.frame_index, 1);
    assert_eq!(fourth.frame_index, 0);
    assert!(first.request_frame && third.request_frame);
}

/// Animated effects are paused when inactive windows or system-related animations are disabled. After resuming, the first frame resets the clock, and the animation proceeds after waiting for a full frame interval.
#[test]
fn tile_animation_pauses_without_losing_frame_position() {
    let path = PathBuf::from("C:/Pictures/animated.webp");
    let start = Instant::now();
    let mut state = TileAnimationState::default();
    advance_tile_animation(
        &mut state,
        &path,
        3,
        Duration::from_millis(50),
        start,
        true,
        false,
    );
    let paused = advance_tile_animation(
        &mut state,
        &path,
        3,
        Duration::from_millis(50),
        start + Duration::from_millis(250),
        false,
        false,
    );
    let resumed = advance_tile_animation(
        &mut state,
        &path,
        3,
        Duration::from_millis(50),
        start + Duration::from_millis(500),
        true,
        true,
    );
    let active_after_resume = advance_tile_animation(
        &mut state,
        &path,
        3,
        Duration::from_millis(50),
        start + Duration::from_millis(550),
        true,
        false,
    );
    let scheduled = advance_tile_animation(
        &mut state,
        &path,
        3,
        Duration::from_millis(50),
        start + Duration::from_millis(600),
        true,
        false,
    );

    assert_eq!(paused.frame_index, 0);
    assert_eq!(resumed.frame_index, 0);
    assert!(!paused.request_frame && !resumed.request_frame);
    assert_eq!(active_after_resume.frame_index, 0);
    assert!(active_after_resume.request_frame);
    assert_eq!(scheduled.frame_index, 1);
    assert!(scheduled.request_frame);
}

/// When switching between animation files, the frame index is reset. Static or empty images do not require animation frame scheduling.
#[test]
fn tile_animation_resets_for_new_resource_and_skips_static_images() {
    let first_path = PathBuf::from("C:/Pictures/first.gif");
    let next_path = PathBuf::from("C:/Pictures/second.gif");
    let start = Instant::now();
    let mut state = TileAnimationState::default();
    advance_tile_animation(
        &mut state,
        &first_path,
        4,
        Duration::from_millis(10),
        start,
        true,
        false,
    );
    advance_tile_animation(
        &mut state,
        &first_path,
        4,
        Duration::from_millis(10),
        start + Duration::from_millis(10),
        true,
        false,
    );

    let switched = advance_tile_animation(
        &mut state,
        &next_path,
        1,
        Duration::from_millis(10),
        start + Duration::from_millis(20),
        true,
        false,
    );
    let empty = advance_tile_animation(
        &mut state,
        &next_path,
        0,
        Duration::from_millis(10),
        start + Duration::from_millis(30),
        true,
        false,
    );

    assert_eq!(switched.frame_index, 0);
    assert!(!switched.request_frame);
    assert_eq!(empty.frame_index, 0);
    assert!(!empty.request_frame);
}

/// Fix the image path and tiling preferences; all other settings will use default values. Data projection should not be detected during UI initialization.
///
/// @author kongweiguang
#[test]
fn settings_projection_preserves_selected_path_without_io() {
    let snapshot = SettingsSnapshot {
        background_enabled: true,
        background_image_path: "C:/Pictures/terminal.png".to_owned(),
        background_fit: BackgroundFit::Tile,
        ..SettingsSnapshot::default()
    };
    let projected = TerminalBackgroundSettings::from_snapshot(&snapshot);

    assert_eq!(
        projected.image_path,
        Some(PathBuf::from("C:/Pictures/terminal.png"))
    );
    assert_eq!(projected.fit, BackgroundFit::Tile);
}
