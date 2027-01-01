//! GPUI factory boundary for built-in plugins; data contributions are still defined in application.
//!
//! @author kongweiguang

pub mod actions;
pub(crate) mod builtin_content;
pub mod content;
pub mod external;
pub mod external_host_form;
pub mod external_settings;
pub(crate) mod host_api;
pub mod host_forms;
pub(crate) mod icon_names;
#[cfg(feature = "acceptance-metrics")]
#[path = "../../tests/acceptance/plugins/native_probe.rs"]
pub mod native_probe;
pub mod tools;
