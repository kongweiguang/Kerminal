//! Pure operating-system shell discovery, AppImage host environment restoration, parent process exit monitoring, and external RDP binary detection.
//!
//! Kept in `kerminal-storage` (without desktop GUI/tray/notification/updater crates) so headless
//! `kerminal-mcp` and `kerminal-session` never depend on `kerminal-platform`.
//!
//! @author kongweiguang

pub mod appimage;
pub mod default_shell;
pub mod local_shells;
pub mod parent_exit;
pub mod rdp_client;
