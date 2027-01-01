//! Encrypted credentials vault and key lifecycle adapter.
//!
//! @author kongweiguang

mod error;
mod format;
mod key_management;
mod mcp_token;
mod plugin_credentials;
mod store;
pub(crate) mod sync_bridge;
mod transaction;

pub use error::VaultError;

use crate::storage::StorageCoordinator;

/// Limit the users who can access user data or the recovery directory. Use Vault’s “owner-only” permission policy for directories.
pub(crate) fn secure_directory(path: &std::path::Path) -> Result<(), VaultError> {
    transaction::set_private_directory_permissions(path)
}

/// A vault adapter holding the shared storage coordinator, implementing both the credential and key repository ports.<CR>
#[derive(Clone)]
pub struct VaultStore {
    pub(super) storage: StorageCoordinator,
}

impl VaultStore {
    /// Only the shared coordinator can be bound. Bad pairs must be explicitly restored in a typed state; they cannot prevent the desktop from starting up.
    pub fn open(storage: StorageCoordinator) -> Self {
        Self { storage }
    }

    /// Return to the root directory, which is shared by the combination root verification components, allowing them to use the same user data scope.
    pub fn root(&self) -> &std::path::Path {
        self.storage.root()
    }

    /// Hold the same storage lock as during Git sync, and restore the incomplete key/vault pair journal first.
    pub fn lock_for_sync(&self) -> Result<crate::storage::StorageLock<'_>, VaultError> {
        transaction::lock_for_sync(&self.storage)
    }
}
