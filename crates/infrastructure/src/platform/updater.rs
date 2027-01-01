//! It serves as the platform adaptation entry point for Cargo-Packer Updater.
//!
//! @author kongweiguang

mod download;
mod metadata;
mod recovery;
mod runtime;
mod settings;
#[cfg(windows)]
mod windows_install;

// Multiple updater units can share the same private TLS configuration, thereby avoiding the need to load the same file multiple times along different paths.
#[cfg(test)]
#[path = "../../tests/support/updater_tls_unit.rs"]
mod tls_test_support;

pub use runtime::CargoPackagerUpdater;
pub use settings::UpdaterSettings;

/// Cleared the `.stale/*.old` files that were released during the cleanup of Windows hot replacement auxiliary binaries; for systems other than Windows, this step is optional.
///
/// @author kongweiguang
pub fn cleanup_stale_helper_binaries() {
    #[cfg(windows)]
    windows_install::cleanup_stale_helper_binaries();
}
