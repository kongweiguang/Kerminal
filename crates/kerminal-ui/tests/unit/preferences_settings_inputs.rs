//! Perform boundary testing for the settings related to unit conversion display.
//!
//! @author kongweiguang

use super::{parse_scaled_u32, parse_scaled_update};

/// Small seconds and MiB values are rounded to the nearest storage unit. SFTP supports input with steps of 32 KiB.
#[test]
fn scaled_settings_inputs_round_to_milliseconds_and_bytes() {
    assert_eq!(parse_scaled_u32("1.25", 1_000.), Ok(1_250));
    assert_eq!(parse_scaled_u32("0.03125", 1_048_576.), Ok(32_768));
    assert_eq!(parse_scaled_u32("0.1", 1_048_576.), Ok(104_858));
}

/// Inputs that are not finite numbers, negative numbers, or those exceeding the range of configured fields will not be accepted.
#[test]
fn scaled_settings_inputs_reject_invalid_or_overflowing_values() {
    assert!(parse_scaled_u32("NaN", 1_000.).is_err());
    assert!(parse_scaled_u32("inf", 1_000.).is_err());
    assert!(parse_scaled_u32("-0.5", 1_000.).is_err());
    assert!(parse_scaled_u32("5000", 1_048_576.).is_err());
}

/// The field boundaries are verified after the unit conversion is performed, thereby preventing the configuration layer from silently restricting the user’s input.
#[test]
fn scaled_settings_inputs_enforce_notification_and_packet_ranges() {
    let mut parsed = None;
    assert!(
        parse_scaled_update("0.5", "minimum", 1_000., 1_000, 120_000, |value| {
            parsed = Some(value)
        })
        .1
        .is_some()
    );
    assert!(
        parse_scaled_update("0.5", "packet", 1_048_576., 32_768, 262_144, |value| {
            parsed = Some(value)
        })
        .1
        .is_some()
    );
    assert!(
        parse_scaled_update("0.25", "packet", 1_048_576., 32_768, 262_144, |value| {
            parsed = Some(value)
        })
        .1
        .is_none()
    );
    assert_eq!(parsed, Some(262_144));
}

/// If the input format is incorrect, the typed values will not be replaced. After restoring to the current value, the parsing will succeed. At this point, the caller can proceed with clearing the errors and arranging for the file to be saved.
#[test]
fn restoring_an_invalid_input_to_its_existing_value_is_accepted() {
    let mut stored = 10_000;
    let (_, error) = parse_scaled_update("invalid", "minimum", 1_000., 1_000, 120_000, |value| {
        stored = value;
    });
    assert!(error.is_some());
    assert_eq!(stored, 10_000);

    let (_, error) = parse_scaled_update("10", "minimum", 1_000., 1_000, 120_000, |value| {
        stored = value;
    });
    assert!(error.is_none());
    assert_eq!(stored, 10_000);
}
