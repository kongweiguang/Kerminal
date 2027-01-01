//! GitHub update source and compile-time trust root for production builds.
//!
//! @author kongweiguang

use kerminal_application::AppResult;
use kerminal_infrastructure::platform::updater::UpdaterSettings;

/// The update URL is fixed to this project's standalone GPUI manifest, avoiding mistaking the old Tauri feed for the new format.
const RELEASE_ENDPOINT: &str =
    "https://github.com/kongweiguang/Kerminal/releases/latest/download/kerminal-updater.json";

/// Accept only the public key injected at build time; dev builds without a public key do not contact the update source.
///
/// @author kongweiguang
pub(crate) fn production_updater_settings() -> AppResult<Option<UpdaterSettings>> {
    settings_for_build(
        env!("CARGO_PKG_VERSION"),
        option_env!("KERMINAL_GPUI_UPDATER_PUBLIC_KEY"),
    )
}

/// Distinguish missing from invalid trust roots so the signed release pipeline can reject invalid config before build.
///
/// @author kongweiguang
fn settings_for_build(
    current_version: &str,
    public_key: Option<&str>,
) -> AppResult<Option<UpdaterSettings>> {
    match public_key {
        None | Some("") => Ok(None),
        Some(key) => {
            UpdaterSettings::from_release_config(current_version, RELEASE_ENDPOINT, key).map(Some)
        }
    }
}

#[cfg(test)]
#[path = "../tests/unit/update_configuration.rs"]
mod tests;
