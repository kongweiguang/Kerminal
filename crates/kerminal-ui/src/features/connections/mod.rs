//! Native host directory, connection actions, and external credential confirmation UI.
//!
//! @author kongweiguang

mod editor_text;
mod external;
mod form;
mod form_layout;
mod form_render;
#[cfg(feature = "right-rail-acceptance")]
#[path = "../../../tests/acceptance/features/connections/host_editor_acceptance.rs"]
pub mod host_editor_acceptance;
pub(crate) mod host_icons;
pub(crate) mod host_key_dialog;
mod host_navigation;
mod keyboard;
mod local_hosts;
mod panel;
mod plugin_forms;
mod render;
#[cfg(feature = "right-rail-acceptance")]
#[path = "../../../tests/acceptance/features/connections/settings_acceptance.rs"]
mod settings_acceptance;
pub(crate) mod ssh_config_import_dialog;

pub(crate) use form_layout::host_editor_size;
pub use host_navigation::{
    HostNavigation, HostNavigationEvent, HostSessionProjection, HostSessionStatus,
};
pub(crate) use panel::HostFilePickerTarget;
pub use panel::{ConnectionsEvent, ConnectionsPanel};
