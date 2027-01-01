//! Native operating-system capability adapters, desktop lifecycle helpers, and updater runtime.
//!
//! @author kongweiguang

pub mod color_sampler;
pub mod configuration_directory;
pub mod dropfiles;
pub mod external_launch;
pub mod file_clipboard;
pub mod notification;
pub mod parent_exit;
pub mod tray;
pub mod updater;
pub mod window_state;

pub use kerminal_storage::os_env::{appimage, default_shell, local_shells, rdp_client};
