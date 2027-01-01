//! Plugin author tooling depends only on the public protocol, avoiding duplicating host manifest
//! rules.
//! @author kongweiguang

pub mod archive;
pub mod asset_url;
pub mod build;
pub mod conformance;
pub mod create;
pub mod dev;
pub mod windows_crt;

use std::error::Error;

use kerminal_plugin_protocol::Platform;

pub type Result<T> = std::result::Result<T, Box<dyn Error + Send + Sync>>;

/// Borrow the protocol enum's serialization rules, avoiding maintaining platform spellings that
/// diverge from the manifest.
pub fn parse_platform(value: &str) -> Result<Platform> {
    Ok(serde_json::from_value(serde_json::Value::String(
        value.to_owned(),
    ))?)
}

/// The platform token always uses the protocol serialization name, ensuring asset names match the
/// installer.
pub fn platform_name(platform: Platform) -> Result<String> {
    serde_json::to_value(platform)?
        .as_str()
        .map(str::to_owned)
        .ok_or_else(|| "无法编码目标平台".into())
}
