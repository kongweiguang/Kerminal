//! 远程连接基础设施适配器。
//!
//! @author kongweiguang

mod proxy;
mod ssh;
mod terminal;

pub(crate) mod exec;
pub mod external_runtime;
pub mod known_hosts;
pub mod management;
pub mod probe;
pub mod rdp;
pub mod rdp_embedded;
pub mod serial;
pub mod ssh_config_import;
pub mod telnet;

pub use external_runtime::ExternalRuntimeRegistry;
pub use known_hosts::KnownHostsStore;
pub use rdp::SystemRdpPlatformLauncher;
pub use rdp_embedded::IronRdpSessionFactory;
pub use ssh::{
    RusshConnectionCleanupStatus, RusshRemoteConnectionDependencies, RusshRemoteConnectionService,
};
pub use ssh_config_import::{
    FileSshConfigImportService, import_ssh_config_entries, preview_ssh_config_import,
};
pub use terminal::SshSessionTransportFactory;
