//! Standalone regressions for compile-time update source config, not accessing network or real user directories.
//!
//! @author kongweiguang

use super::settings_for_build;

const PUBLIC_FIXTURE: &str = "dW50cnVzdGVkIGNvbW1lbnQ6IG1pbmlzaWduIHB1YmxpYyBrZXk6IDc5QjdDMkI5MTlDRDBBOUEKUldTYUNzMFp1Y0szZWJYTEN0Q0hyREpHMlc5T3FuVkJyUElrb3NrRVFvYThEMUI0QldMZ0E0Vm8K";

/// Unsigned builds must explicitly stay unavailable rather than disguising empty config as wired.
#[test]
fn missing_key_keeps_updater_unavailable() {
    assert!(
        settings_for_build("0.4.0-dev.0", None)
            .expect("missing key")
            .is_none()
    );
    assert!(
        settings_for_build("0.4.0-dev.0", Some(""))
            .expect("empty key")
            .is_none()
    );
}

/// Injected but invalid trust roots must be rejected, avoiding formal candidates exposing config errors only after download.
#[test]
fn malformed_key_is_rejected() {
    assert!(settings_for_build("0.4.0", Some("placeholder-key")).is_err());
}

/// A valid public key should connect to the real update adapter, avoiding config present but still unavailable.
#[test]
fn valid_key_enables_configured_feed() {
    assert!(
        settings_for_build("0.4.0-dev.0", Some(PUBLIC_FIXTURE))
            .expect("valid test public key")
            .is_some()
    );
}
