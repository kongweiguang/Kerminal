//! Local and SFTP file access providers, bookmarks, drag-out staging, and transfer queue/recovery adapters.
//!
//! @author kongweiguang

pub mod bookmarks;
pub mod local;
pub mod sftp;
pub mod transfer;
pub mod transfer_recovery;

pub use bookmarks::JsonFileBookmarkRepository;
pub use local::LocalFileProvider;
pub use sftp::SftpFileProvider;
pub use transfer::SftpTransferBackend;
pub use transfer_recovery::{JsonTransferRecoveryRepository, validate_transfer_recovery_document};
