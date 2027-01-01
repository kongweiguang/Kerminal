// @author kongweiguang
//! Updater config and platform-capability boundary regression; never touches remote feeds or user install directories.

use std::time::Duration;

use cargo_packager_updater::url::Url;
use kerminal_application::AppError;
use kerminal_application::updates::{UpdateAvailability, UpdatePort};
use kerminal_infrastructure::platform::updater::{CargoPackagerUpdater, UpdaterSettings};

fn valid_settings() -> UpdaterSettings {
    // Tests only use reserved domains and non-production public key text, never touching production updater credentials.
    UpdaterSettings::new(
        "0.4.0-dev.0",
        vec![Url::parse("https://updates.invalid/kerminal/latest.json").expect("valid URL")],
        "test-only-public-key".to_owned(),
        Duration::from_secs(15),
        128 * 1024 * 1024,
    )
    .expect("valid updater settings")
}

#[test]
fn settings_reject_http_endpoint() {
    // Updater requests only allow TLS and must never degrade to plaintext networking for tests or local environments.
    let result = UpdaterSettings::new(
        "0.4.0",
        vec![Url::parse("http://updates.invalid/latest.json").expect("valid URL")],
        "test-only-public-key".to_owned(),
        Duration::from_secs(15),
        1024,
    );

    assert!(matches!(result, Err(AppError::Invalid { .. })));
}

/// Production and test configs uniformly reject loopback plaintext addresses; CA fixtures never change endpoint policy.
#[test]
fn settings_reject_loopback_http_endpoint() {
    let result = UpdaterSettings::new(
        "0.4.0",
        vec![Url::parse("http://127.0.0.1:34999/latest.json").expect("valid URL")],
        "test-only-public-key".to_owned(),
        Duration::from_secs(15),
        1024,
    );

    assert!(matches!(result, Err(AppError::Invalid { .. })));
}

#[test]
fn settings_reject_empty_key_and_invalid_version() {
    // A runtime updater must not be constructed when the signature trust root is missing or semver is invalid.
    let endpoint = Url::parse("https://updates.invalid/latest.json").expect("valid URL");
    let empty_key = UpdaterSettings::new(
        "0.4.0",
        vec![endpoint.clone()],
        "  ".to_owned(),
        Duration::from_secs(15),
        1024,
    );
    let invalid_version = UpdaterSettings::new(
        "0.4",
        vec![endpoint],
        "test-only-public-key".to_owned(),
        Duration::from_secs(15),
        1024,
    );

    assert!(matches!(empty_key, Err(AppError::Invalid { .. })));
    assert!(matches!(invalid_version, Err(AppError::Invalid { .. })));
}

/// Release assembly uses a trust root the SDK can actually parse; a non-empty placeholder is not a valid public key.
#[test]
fn release_config_checks_sdk_public_key_and_https() {
    let key = "dW50cnVzdGVkIGNvbW1lbnQ6IG1pbmlzaWduIHB1YmxpYyBrZXk6IDc5QjdDMkI5MTlDRDBBOUEKUldTYUNzMFp1Y0szZWJYTEN0Q0hyREpHMlc5T3FuVkJyUElrb3NrRVFvYThEMUI0QldMZ0E0Vm8K";
    assert!(
        UpdaterSettings::from_release_config(
            "0.4.0",
            "https://updates.invalid/kerminal-updater.json",
            key,
        )
        .is_ok()
    );
    assert!(
        UpdaterSettings::from_release_config(
            "0.4.0",
            "http://updates.invalid/kerminal-updater.json",
            key,
        )
        .is_err()
    );
    assert!(
        UpdaterSettings::from_release_config(
            "0.4.0",
            "https://updates.invalid/kerminal-updater.json",
            "placeholder",
        )
        .is_err()
    );
}

#[test]
fn settings_reject_unbounded_timeout_and_size() {
    // Request timeout and update size are product policy; zero or unbounded values are not accepted.
    let endpoint = Url::parse("https://updates.invalid/latest.json").expect("valid URL");
    let too_long = UpdaterSettings::new(
        "0.4.0",
        vec![endpoint.clone()],
        "test-only-public-key".to_owned(),
        Duration::from_secs(301),
        1024,
    );
    let too_large = UpdaterSettings::new(
        "0.4.0",
        vec![endpoint],
        "test-only-public-key".to_owned(),
        Duration::from_secs(15),
        2 * 1024 * 1024 * 1024,
    );

    assert!(matches!(too_long, Err(AppError::Invalid { .. })));
    assert!(matches!(too_large, Err(AppError::Invalid { .. })));
}

#[test]
fn update_runtime_requires_a_supported_installation_shape() {
    // Linux DEBs are handled by the system package manager; the test binary is neither a Windows installer nor a macOS app bundle.
    let supported = UpdaterSettings::supports_current_runtime();
    #[cfg(target_os = "linux")]
    assert_eq!(supported, std::env::var_os("APPIMAGE").is_some());
    #[cfg(any(target_os = "windows", target_os = "macos"))]
    assert!(!supported);
    #[cfg(not(any(target_os = "linux", target_os = "windows", target_os = "macos")))]
    assert!(!supported);

    if !supported {
        let recovery_root = tempfile::tempdir().expect("create isolated recovery root");
        let adapter = CargoPackagerUpdater::new(
            Some(valid_settings()),
            recovery_root.path().join("updates/recovery"),
        )
        .expect("recovery adapter remains constructible without update support");
        assert!(matches!(
            adapter.availability(),
            UpdateAvailability::Unavailable { .. }
        ));
    }
}
