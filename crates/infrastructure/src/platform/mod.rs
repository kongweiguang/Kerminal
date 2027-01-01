//! Compatibility re-exports to `kerminal-platform` while remaining `infrastructure` adapters migrate out.
//!
//! @author kongweiguang

pub use kerminal_platform::{
    appimage, color_sampler, configuration_directory, default_shell, dropfiles, external_launch,
    file_clipboard, local_shells, notification, parent_exit, tray, updater, window_state,
};
