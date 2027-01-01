//! Local and SFTP filesystem adapters, the transfer executor, and path bookmark storage.
//!
//! @author kongweiguang

mod bookmarks;
mod local;
mod sftp;
mod transfer;
mod transfer_recovery;

pub use bookmarks::JsonFileBookmarkRepository;
pub use local::LocalFileProvider;
pub use sftp::SftpFileProvider;
pub use transfer::SftpTransferBackend;
pub use transfer_recovery::{JsonTransferRecoveryRepository, validate_transfer_recovery_document};
