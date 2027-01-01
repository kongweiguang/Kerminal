//! Embedded IronRDP client, system RDP launcher, and RDP clipboard adapter.
//!
//! @author kongweiguang

pub mod rdp;
pub mod rdp_clipboard;
pub mod rdp_embedded;

pub use rdp::{RdpLaunchStatusHub, RdpLaunchStatusReporter, SystemRdpPlatformLauncher};
pub use rdp_clipboard::SystemRdpClipboard;
pub use rdp_embedded::IronRdpSessionFactory;
