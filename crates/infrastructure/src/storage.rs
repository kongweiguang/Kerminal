//! Mutual exclusion between processes that share the same user data root, as well as across different processes.
//!
//! @author kongweiguang

use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io::{self, ErrorKind, Read, Seek, SeekFrom, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use sysinfo::{Pid, System};
use uuid::Uuid;

const STORAGE_LOCK_FILE: &str = ".storage.lock";
const STORAGE_LOCK_SCHEMA_VERSION: u32 = 1;
const MAX_STORAGE_LOCK_BYTES: u64 = 4 * 1024;
#[cfg(windows)]
const ROOT_LEASE_DIRECTORY: &str = "root-leases";
#[cfg(unix)]
const ROOT_LEASE_FALLBACK_PREFIX: &str = "kerminal-root-leases";
const ROOT_LEASE_FILE_PREFIX: &str = "root-lease-";

#[cfg(windows)]
const WINDOWS_LOCK_SENTINEL_OFFSET_HIGH: u32 = 0x4000_0000;

/// Handle of the root external lease; the file is located in the user's private temporary
/// directory. Root rename does not move or release it. Shared leases allow concurrent access by
/// ordinary storage writers, while exclusive leases exclude all holders of shared leases.
pub(crate) struct RootLease {
    // Closing the handle means releasing the OS lease; there is no need for another potentially failed unlocking protocol.
    _file: File,
}

/// Conditional variable slots within a process, based on the data root path. This eliminates the need for blind polling during situations where multiple coordinators in the same process compete with each other.
struct RootWaitSlot {
    generation: Mutex<u64>,
    condvar: Condvar,
}

impl RootWaitSlot {
    /// Created a new wake-up slot. The slot number increases monotonically, ensuring that notifications are not lost during the waiting period.
    fn new() -> Self {
        Self {
            generation: Mutex::new(0),
            condvar: Condvar::new(),
        }
    }

    /// Records the current snapshot, which is used for subsequent conditional waits with a deadline.
    fn current_generation(&self) -> u64 {
        match self.generation.lock() {
            Ok(guard) => *guard,
            Err(poisoned) => *poisoned.into_inner(),
        }
    }

    /// Wake up all threads in this process that are waiting for the lock on the same data root to be released.
    fn notify_all(&self) {
        let mut guard = match self.generation.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        *guard = guard.wrapping_add(1);
        self.condvar.notify_all();
    }

    /// Waiting for the number of generations to change or reaching a timeout; even if the notification from the external process does not trigger, it can still be probed with bounded backoff.
    fn wait_until_changed_or_timeout(&self, seen_generation: u64, timeout: Duration) {
        let guard = match self.generation.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        if *guard != seen_generation {
            return;
        }
        let _ = self.condvar.wait_timeout(guard, timeout);
    }
}

/// Obtain the wake-up slots within the process corresponding to the specified data root. The number of slots increases as the number of roots opened in this process also increases.
fn root_wait_slot(root: &Path) -> Arc<RootWaitSlot> {
    static SLOTS: OnceLock<Mutex<BTreeMap<PathBuf, Arc<RootWaitSlot>>>> = OnceLock::new();
    let key = canonical_root_identity(root).unwrap_or_else(|_| root.to_path_buf());
    let slots = SLOTS.get_or_init(|| Mutex::new(BTreeMap::new()));
    let mut map = match slots.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    };
    Arc::clone(
        map.entry(key)
            .or_insert_with(|| Arc::new(RootWaitSlot::new())),
    )
}

/// RAII wake guard; must be declared as the last field of `StorageLock` so notification happens only after the OS lock and lease are fully released.
struct RootLockNotifier {
    slot: Arc<RootWaitSlot>,
}

impl Drop for RootLockNotifier {
    /// After releasing all locks, leases, and process mutual exclusives, the system will broadcast an wake-up signal to awaken the threads. This helps reduce unnecessary secondary lock grabs by threads that are waiting for resources.
    fn drop(&mut self) {
        self.slot.notify_all();
    }
}

/// Multiple persistent adapters share a single lock file, preventing conflicts between configuration changes, vault operations, and database migrations.
#[derive(Clone)]
pub struct StorageCoordinator {
    root: Arc<PathBuf>,
    process_lock: Arc<Mutex<()>>,
}

impl StorageCoordinator {
    /// Bind the same parsed user data to the shared process lock. This allows the caller to avoid having to manually specify the lock path.
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self {
            root: Arc::new(root.into()),
            process_lock: Arc::new(Mutex::new(())),
        }
    }

    /// Exposing the resolved root directory allows the same adapter to locate its data files according to a fixed relative layout.
    pub fn root(&self) -> &Path {
        self.root.as_path()
    }

    /// The root directory lock is issued based on the v1 owner metadata, which is still readable in
    /// older versions. Processes across different versions will make the same decisions regarding
    /// deadlocks and outdated locks. Ordinary writers first obtain the shared lease for the root
    /// directory, then acquire `.storage.lock`. As a result, no backups can access this directory.
    pub fn lock(&self) -> Result<StorageLock<'_>, StorageLockError> {
        // The original behavior of creating directories when the “lock does not exist” condition is
        // met remains unchanged. However, the root directory itself will only be created after the
        // shared lease is obtained. The lease-related directories are created from private
        // directories within the temporary directory; no sibling files will be left in the root
        // directory.
        let root_lease = acquire_root_lease_shared(self.root())?;
        self.lock_inner(Some(root_lease))
    }

    /// This method is used when the caller already holds an exclusive lease for the same root. It
    /// skips shared leases to avoid self-locking in Windows. This method can only be used for
    /// internal migration of entire backup copies and must never replace the normal `lock()` lease
    /// gateways.
    pub(crate) fn lock_under_exclusive_lease<'a>(
        &'a self,
        _exclusive_lease: &RootLease,
    ) -> Result<StorageLock<'a>, StorageLockError> {
        self.lock_inner(None)
    }

    /// General lock internal process; `root_lease` being None indicates that the caller has already held an exclusive lease on the resource.
    fn lock_inner<'a>(
        &'a self,
        root_lease: Option<RootLease>,
    ) -> Result<StorageLock<'a>, StorageLockError> {
        let process_guard = self
            .process_lock
            .lock()
            .map_err(|_| StorageLockError::ProcessLockPoisoned)?;
        fs::create_dir_all(self.root.as_path()).map_err(StorageLockError::Io)?;
        let path = self.root.join(STORAGE_LOCK_FILE);
        let owner = current_lock_metadata().map_err(StorageLockError::Io)?;

        // In the same process, multiple coordinators may be created from the same root. Processes
        // of different coordinators do not share resources mutually, but they share OS locks. The
        // locks can be reclaimed immediately after being released by another coordinator.
        // Therefore, bounded retries are used instead of misreporting normal startup sequences as
        // deadlocks. Reclaiming and releasing also causes the lock path to briefly enter a Windows
        // delete-pending state. Other coordinators will receive an ERROR_ACCESS_DENIED error when
        // trying to access the lock. Such transient conflicts are counted separately. Once they are
        // exhausted, the situation returns to normal, preventing the false reporting of real issues
        // such as permissions problems or disk failures as being due to locked locks.
        let wait_slot = root_wait_slot(self.root());
        let mut contention_attempts = 0u32;
        let mut transient_attempts = 0u32;
        let contention_deadline = Instant::now() + Duration::from_secs(1);
        let file = loop {
            let seen_generation = wait_slot.current_generation();
            match ensure_safe_lock_path(&path) {
                Ok(()) => {}
                Err(StorageLockError::Io(error)) if is_transient_path_conflict(&error) => {
                    retry_transient_lock_conflict(
                        &wait_slot,
                        seen_generation,
                        &mut transient_attempts,
                        error,
                    )?;
                    continue;
                }
                Err(error) => return Err(error),
            }
            match publish_lock_metadata(&self.root, &path, &owner) {
                Ok(file) => break file,
                Err(error) if error.kind() == ErrorKind::AlreadyExists => {
                    match reclaim_stale_lock(&self.root, &path, &owner)? {
                        StaleLockRecovery::Acquired(file) => break file,
                        StaleLockRecovery::Retry => continue,
                        StaleLockRecovery::RetryTransient(error) => {
                            retry_transient_lock_conflict(
                                &wait_slot,
                                seen_generation,
                                &mut transient_attempts,
                                error,
                            )?;
                        }
                        StaleLockRecovery::Locked => {
                            contention_attempts += 1;
                            let now = Instant::now();
                            if contention_attempts >= 100 || now >= contention_deadline {
                                return Err(StorageLockError::Locked);
                            }
                            let backoff_ms = (1u64 << contention_attempts.min(4)).min(16);
                            let timeout = contention_deadline
                                .saturating_duration_since(now)
                                .min(Duration::from_millis(backoff_ms));
                            wait_slot.wait_until_changed_or_timeout(seen_generation, timeout);
                        }
                    }
                }
                Err(error) if is_transient_path_conflict(&error) => {
                    retry_transient_lock_conflict(
                        &wait_slot,
                        seen_generation,
                        &mut transient_attempts,
                        error,
                    )?;
                }
                Err(error) => return Err(StorageLockError::Io(error)),
            }
        };

        if let Err(error) = sync_commit_directories(None, Some(self.root())) {
            tracing::warn!(
                event = "storage_lock_directory_sync_failed",
                error_kind = ?error.kind(),
                os_error_code = error.raw_os_error(),
            );
        }
        Ok(StorageLock {
            file,
            // Normal paths must hold a shared lease from the root level. Internal exclusive paths, on the other hand, are managed by external guards responsible for maintaining stability during recovery processes.
            _root_lease: root_lease,
            _process_guard: process_guard,
            path,
            nonce: owner.nonce,
            // Placed last in the sequence: This order ensures that the OS lock, leases, and process mutexes are released first, followed by waking up any waiting parties.
            _notifier: RootLockNotifier { slot: wait_slot },
        })
    }
}

/// It represents the deterministic lease path within the private temporary directories of derived users. The root identity remains stable even before the root itself is created.
pub(crate) fn root_lease_path(root: &Path) -> Result<PathBuf, StorageLockError> {
    let identity = canonical_root_identity(root)?;
    Ok(root_lease_directory()?.join(root_lease_file_name(&identity)))
}

/// Leases use a fixed per-user OS directory; never reads TMPDIR/TEMP/XDG_STATE_HOME/HOME and never creates siblings next to the config root parent.
fn root_lease_directory() -> Result<PathBuf, StorageLockError> {
    #[cfg(windows)]
    let directory = dirs::data_local_dir()
        .map(|dir| dir.join("Kerminal").join(ROOT_LEASE_DIRECTORY))
        .or_else(|| dirs::home_dir().map(|dir| dir.join(".kerminal-leases")));

    // Unix uses the effective UID instead of the real UID. The setuid mechanism also cannot
    // transfer ownership of files to another user. Fixed values for the /tmp path prevent
    // process-related changes to variables like TMPDIR, XDG STATE_HOME, and HOME.
    #[cfg(unix)]
    let directory =
        Some(PathBuf::from("/tmp").join(format!("{ROOT_LEASE_FALLBACK_PREFIX}-{}", current_uid())));

    #[cfg(not(any(windows, unix)))]
    let directory = dirs::home_dir().map(|dir| dir.join(".kerminal-leases"));

    directory.ok_or_else(|| {
        StorageLockError::Io(io::Error::new(
            ErrorKind::NotFound,
            "no stable per-user root lease directory is available",
        ))
    })
}

#[cfg(unix)]
fn current_uid() -> u32 {
    // SECURITY: geteuid does not accept pointers or buffers. It only returns the effective user ID of the current process.
    unsafe { libc::geteuid() }
}

/// Analyze each component individually, taking into account any existing prefixes. Then, add the
/// missing suffixes back into the filenames, so that a complete SHA-256 hash can be generated for
/// each filename. Key constraint: `..` must not be collapsed before normalization; otherwise, the
/// symlink/../root will point to the incorrect root directory.
fn canonical_root_identity(root: &Path) -> Result<PathBuf, StorageLockError> {
    // `absolute` only completes the path to the current directory, while keeping `..` intact. Actual parsing should be performed by accessing the file system based on specific components.
    let absolute = std::path::absolute(root).map_err(StorageLockError::Io)?;
    let mut resolved = PathBuf::new();
    let mut missing = Vec::new();
    for component in absolute.components() {
        match component {
            Component::Prefix(_) | Component::RootDir => {
                resolved.push(component.as_os_str());
            }
            Component::CurDir => {}
            Component::Normal(part) => {
                if !missing.is_empty() {
                    // After the first missing component, the suffix remains undefined, preventing the subsequent paths from being parsed properly.
                    missing.push(part.to_os_string());
                    continue;
                }
                let candidate = resolved.join(part);
                match fs::canonicalize(&candidate) {
                    Ok(canonical) => resolved = canonical,
                    Err(error) if error.kind() == ErrorKind::NotFound => {
                        // A “dangling symlink” refers to a path that exists, but cannot be resolved. It cannot be treated as an ordinary missing suffix.
                        match fs::symlink_metadata(&candidate) {
                            Ok(_) => return Err(StorageLockError::Io(error)),
                            Err(metadata_error) if metadata_error.kind() == ErrorKind::NotFound => {
                                missing.push(part.to_os_string());
                            }
                            Err(metadata_error) => {
                                return Err(StorageLockError::Io(metadata_error));
                            }
                        }
                    }
                    Err(error) => return Err(StorageLockError::Io(error)),
                }
            }
            Component::ParentDir => {
                if !missing.is_empty() {
                    // The `..` suffix is missing. It only serves to remove the token from the lexical stack. The existing prefix has already been canonicalized.
                    missing.pop();
                } else {
                    // The `..` prefix already exists in the existing entries. This prefix must be evaluated by the OS after the symlink is resolved.
                    resolved =
                        fs::canonicalize(resolved.join("..")).map_err(StorageLockError::Io)?;
                }
            }
        }
    }
    let mut identity = fs::canonicalize(&resolved).map_err(StorageLockError::Io)?;
    for part in missing {
        identity.push(part);
    }
    Ok(identity)
}

/// In Windows, file paths do not distinguish between drive letters, case sensitivity of directories, or extended namespace prefixes. In Unix systems, the original byte order is retained.
fn root_identity_bytes(identity: &Path) -> Vec<u8> {
    #[cfg(windows)]
    let bytes = normalize_windows_root_identity(identity).into_bytes();
    #[cfg(unix)]
    let bytes = {
        use std::os::unix::ffi::OsStrExt;
        identity.as_os_str().as_bytes().to_vec()
    };
    #[cfg(not(any(windows, unix)))]
    let bytes = identity.to_string_lossy().as_bytes().to_vec();
    bytes
}

/// Unify the Windows separator character, extended prefixes, and end separators, as well as case sensitivity. This helps prevent different locks from being named with the same root name.
#[cfg(windows)]
fn normalize_windows_root_identity(identity: &Path) -> String {
    let mut normalized = identity.to_string_lossy().replace('/', "\\");
    if normalized
        .get(..8)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("\\\\?\\UNC\\"))
    {
        normalized = format!("\\\\{}", &normalized[8..]);
    } else if normalized.get(..4).is_some_and(|prefix| {
        prefix.eq_ignore_ascii_case("\\\\?\\") || prefix.eq_ignore_ascii_case("\\\\.\\")
    }) {
        normalized = normalized[4..].to_owned();
    }
    while normalized.len() > 3 && normalized.ends_with('\\') {
        normalized.pop();
    }
    normalized.to_lowercase()
}

/// Perform a full SHA-256 hash on the standardized root identity, and use the fixed `root-lease-<digest>.lock` file name.
fn root_lease_file_name(identity: &Path) -> String {
    let digest = Sha256::digest(root_identity_bytes(identity));
    format!(
        "{ROOT_LEASE_FILE_PREFIX}{}.lock",
        root_lease_hex(&digest[..])
    )
}

/// The lease path is represented in lowercase hexadecimal format, to avoid relying on any helper functions provided by the crate root. This approach helps to reduce dependencies between different components.
fn root_lease_hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// Create and verify each user’s private directory permissions. On Unix systems, also check the owner rights, as well as whether there are any link permissions or precise 0700 permissions set for the directory.
fn ensure_root_lease_directory() -> Result<PathBuf, StorageLockError> {
    let directory = root_lease_directory()?;
    #[cfg(unix)]
    let create_result = {
        use std::os::unix::fs::DirBuilderExt;
        let mut builder = fs::DirBuilder::new();
        builder.recursive(true).mode(0o700);
        builder.create(&directory)
    };
    #[cfg(not(unix))]
    let create_result = fs::create_dir_all(&directory);
    match create_result {
        Ok(()) => {}
        Err(error) if error.kind() == ErrorKind::AlreadyExists => {}
        Err(error) => return Err(StorageLockError::Io(error)),
    }
    let metadata = fs::symlink_metadata(&directory).map_err(StorageLockError::Io)?;
    if metadata.file_type().is_symlink() || !metadata.is_dir() {
        return Err(StorageLockError::UnsafeLockPath);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        // The existing directory must be a private directory belonging to the current user. Do not use directories whose permissions are not properly set, or allow access to other users.
        if metadata.uid() != current_uid() || metadata.permissions().mode() & 0o7777 != 0o700 {
            return Err(StorageLockError::UnsafeLockPath);
        }
        let verified = fs::symlink_metadata(&directory).map_err(StorageLockError::Io)?;
        if verified.file_type().is_symlink()
            || !verified.is_dir()
            || verified.uid() != current_uid()
            || verified.permissions().mode() & 0o7777 != 0o700
        {
            return Err(StorageLockError::UnsafeLockPath);
        }
    }
    Ok(directory)
}

/// Successfully obtained shared leases for resources outside the root directory. Multiple ordinary StorageCoordinators can hold these leases simultaneously. Exclusive backups cannot be used across different instances.
pub(crate) fn acquire_root_lease_shared(root: &Path) -> Result<RootLease, StorageLockError> {
    acquire_root_lease(root, true)
}

/// Obtain exclusive lease rights to the root node; any existing shared or exclusive holders will cause this acquisition to fail with a “Locked” error.
pub(crate) fn acquire_root_lease_exclusive(root: &Path) -> Result<RootLease, StorageLockError> {
    acquire_root_lease(root, false)
}

/// Unify the process of opening and locking the lease files in each user’s directory. Prevent any attempts to access these files, and mark all competing entries as “Locked”.
fn acquire_root_lease(root: &Path, shared: bool) -> Result<RootLease, StorageLockError> {
    let path = root_lease_path(root)?;
    let directory = ensure_root_lease_directory()?;
    // If the state of each user directory changes between creation and subsequent modifications, it’s better to fail than to end up locked in another directory.
    if path.parent() != Some(directory.as_path()) {
        return Err(StorageLockError::UnsafeLockPath);
    }
    ensure_safe_lock_path(&path)?;
    let mut options = OpenOptions::new();
    options.read(true).write(true).create(true).truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let file = options.open(&path).map_err(StorageLockError::Io)?;
    // After opening it, check the directory items again. Reduce the time between checking and opening the path.
    ensure_safe_lock_path(&path)?;
    let result = if shared {
        file.try_lock_shared()
    } else {
        file.try_lock()
    };
    match result {
        Ok(()) => Ok(RootLease { _file: file }),
        Err(fs::TryLockError::WouldBlock) => Err(StorageLockError::Locked),
        Err(fs::TryLockError::Error(error)) => Err(StorageLockError::Io(error)),
    }
}

/// During the period of holding this lock, other processes that also use the same lock file will be prevented from performing storage write operations.
pub struct StorageLock<'a> {
    // First, declare the OS lock handle. After the Drop operation is completed, release the cross-process lock, root lease, and process lock in order. Finally, wake up any waiters in the same process.
    file: LockedStorageFile,
    _root_lease: Option<RootLease>,
    _process_guard: MutexGuard<'a, ()>,
    path: PathBuf,
    nonce: String,
    _notifier: RootLockNotifier,
}

impl Drop for StorageLock<'_> {
    /// Only those owner files that still contain the nonce associated with this guardian will be removed. If ownership cannot be determined, evidence will be retained, and security diagnostics will be performed.
    fn drop(&mut self) {
        let source = match read_locked_owner_source(self.file.as_file_mut()) {
            Ok(source) => source,
            Err(StorageLockError::Io(error)) => {
                tracing::warn!(
                    event = "storage_lock_release_failed",
                    reason = "read_owner_failed",
                    error_kind = ?error.kind(),
                    os_error_code = error.raw_os_error(),
                );
                return;
            }
            Err(_) => {
                tracing::warn!(
                    event = "storage_lock_release_failed",
                    reason = "owner_metadata_invalid",
                );
                return;
            }
        };
        let owner = match decode_lock_metadata(&source) {
            Ok(owner) => owner,
            Err(()) => {
                tracing::warn!(
                    event = "storage_lock_release_failed",
                    reason = "owner_metadata_invalid",
                );
                return;
            }
        };
        if owner.nonce != self.nonce {
            tracing::warn!(
                event = "storage_lock_release_skipped",
                reason = "owner_nonce_changed",
            );
            return;
        }
        match read_locked_owner_source(self.file.as_file_mut()) {
            Ok(current_source) if current_source == source => {}
            Ok(_) => {
                tracing::warn!(
                    event = "storage_lock_release_skipped",
                    reason = "owner_record_changed",
                );
                return;
            }
            Err(StorageLockError::Io(error)) => {
                tracing::warn!(
                    event = "storage_lock_release_failed",
                    reason = "recheck_owner_failed",
                    error_kind = ?error.kind(),
                    os_error_code = error.raw_os_error(),
                );
                return;
            }
            Err(_) => {
                tracing::warn!(
                    event = "storage_lock_release_failed",
                    reason = "owner_metadata_invalid",
                );
                return;
            }
        }
        match path_refers_to_open_file(&self.path, self.file.as_file()) {
            Ok(true) => {}
            Ok(false) => {
                tracing::warn!(
                    event = "storage_lock_release_skipped",
                    reason = "owner_path_changed",
                );
                return;
            }
            Err(StorageLockError::Io(error)) => {
                tracing::warn!(
                    event = "storage_lock_release_failed",
                    reason = "recheck_owner_path_failed",
                    error_kind = ?error.kind(),
                    os_error_code = error.raw_os_error(),
                );
                return;
            }
            Err(_) => {
                tracing::warn!(
                    event = "storage_lock_release_failed",
                    reason = "owner_path_unsafe",
                );
                return;
            }
        }

        match fs::remove_file(&self.path) {
            Ok(()) => {
                if let Some(parent) = self.path.parent()
                    && let Err(error) = sync_commit_directories(None, Some(parent))
                {
                    tracing::warn!(
                        event = "storage_lock_release_sync_failed",
                        error_kind = ?error.kind(),
                        os_error_code = error.raw_os_error(),
                    );
                }
            }
            Err(error) if error.kind() == ErrorKind::NotFound => {}
            Err(error) => {
                tracing::warn!(
                    event = "storage_lock_release_failed",
                    reason = "remove_owner_failed",
                    error_kind = ?error.kind(),
                    os_error_code = error.raw_os_error(),
                );
            }
        }
    }
}

/// Storage lock failure categories; underlying I/O issues are recorded in the source code. Public documentation does not include absolute paths.
#[derive(Debug)]
pub enum StorageLockError {
    ProcessLockPoisoned,
    UnsafeLockPath,
    Locked,
    InvalidMetadata,
    Io(io::Error),
}

impl std::fmt::Display for StorageLockError {
    /// Only the security summary is returned. Detailed OS errors are provided for internal analysis through `source`.
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(match self {
            Self::ProcessLockPoisoned => "存储进程锁状态异常",
            Self::UnsafeLockPath => "存储锁路径不是普通文件",
            Self::Locked => "存储锁由其他进程持有",
            Self::InvalidMetadata => "存储锁元数据损坏或版本未知",
            Self::Io(_) => "无法取得存储锁",
        })
    }
}

impl std::error::Error for StorageLockError {
    /// Retains the lock file I/O information, but does not include the path in the stable public message.
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(error) => Some(error),
            Self::ProcessLockPoisoned
            | Self::UnsafeLockPath
            | Self::Locked
            | Self::InvalidMetadata => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct LockMetadata {
    schema_version: u32,
    pid: u32,
    process_started_at_unix_seconds: u64,
    created_at_unix_ms: u64,
    nonce: String,
}

/// Generates schema-v1 owner metadata consistent with the frozen legacy FileStore, ensuring downgrade reads recognize a valid lock file.
fn current_lock_metadata() -> io::Result<LockMetadata> {
    let pid = std::process::id();
    let process_started_at_unix_seconds = current_process_started_at()?;
    let created_at_unix_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(io::Error::other)?
        .as_millis()
        .try_into()
        .map_err(|_| io::Error::other("storage lock timestamp overflow"))?;
    Ok(LockMetadata {
        schema_version: STORAGE_LOCK_SCHEMA_VERSION,
        pid,
        process_started_at_unix_seconds,
        created_at_unix_ms,
        nonce: Uuid::new_v4().to_string(),
    })
}

/// The cache process is initiated promptly, preventing the need to refresh the entire system process table every time a short transaction lock occurs.
fn current_process_started_at() -> io::Result<u64> {
    static START_TIME: OnceLock<u64> = OnceLock::new();
    if let Some(started_at) = START_TIME.get() {
        return Ok(*started_at);
    }

    let pid = std::process::id();
    let system = System::new_all()
        .map_err(|error| io::Error::other(format!("cannot read system processes: {error}")))?;
    let started_at = system
        .process(Pid::from_u32(pid))
        .map(|process| process.start_time())
        .filter(|started_at| *started_at > 0)
        .ok_or_else(|| io::Error::other("cannot determine current process start time"))?;
    let _ = START_TIME.set(started_at);
    Ok(*START_TIME.get().unwrap_or(&started_at))
}

/// Only ordinary lock files can participate in the old version of the metadata protocol. Symbolic links and directories are completely prohibited from being used for this purpose.
fn ensure_safe_lock_path(path: &Path) -> Result<(), StorageLockError> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_file() => {
            Err(StorageLockError::UnsafeLockPath)
        }
        Ok(_) => Ok(()),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(()),
        Err(error) => Err(StorageLockError::Io(error)),
    }
}

/// Syncs the complete pending TOML first, then publishes atomically via hard-link, so a crash cannot leave an empty visible owner file.
fn publish_lock_metadata(
    root: &Path,
    lock_path: &Path,
    owner: &LockMetadata,
) -> io::Result<LockedStorageFile> {
    let encoded = toml::to_string_pretty(owner)
        .map_err(|error| io::Error::new(ErrorKind::InvalidData, error))?;
    // Use a unique staging name for each release: Reclaim retries will reuse the same owner nonce.
    // If the previous cleanup failed, using a fixed name will cause create_new to always return
    // "AlreadyExists", leading to an incorrect assumption that the lock file is already occupied.
    let pending_path = root.join(format!("{STORAGE_LOCK_FILE}.pending-{}", Uuid::new_v4()));
    let mut pending = OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .open(&pending_path)?;
    let staged = pending
        .write_all(encoded.as_bytes())
        .and_then(|()| pending.sync_all());
    if let Err(error) = staged {
        drop(pending);
        cleanup_pending_lock_file(&pending_path);
        return Err(error);
    }

    let pending = match LockedStorageFile::try_acquire(pending) {
        Ok(pending) => pending,
        Err(AdvisoryLockError::WouldBlock) => {
            cleanup_pending_lock_file(&pending_path);
            return Err(io::Error::new(
                ErrorKind::WouldBlock,
                "cannot lock staged storage owner",
            ));
        }
        Err(AdvisoryLockError::Io(error)) => {
            cleanup_pending_lock_file(&pending_path);
            return Err(error);
        }
    };

    let published = fs::hard_link(&pending_path, lock_path);
    cleanup_pending_lock_file(&pending_path);
    published?;
    Ok(pending)
}

/// Only those pending files that were successfully created during the create_new operation are cleaned up. This prevents any unnecessary directory entries from being left behind, which could lead to writing or synchronization failures.
fn cleanup_pending_lock_file(path: &Path) {
    if let Err(error) = fs::remove_file(path)
        && error.kind() != ErrorKind::NotFound
    {
        tracing::warn!(
            event = "storage_lock_pending_cleanup_failed",
            error_kind = ?error.kind(),
            os_error_code = error.raw_os_error(),
        );
    }
}

/// Decoded and verified the data of the old version of v1 owner. Unknown fields and those that will be included in the future schema are stored on disk and remain locked.
fn decode_lock_metadata(source: &str) -> Result<LockMetadata, ()> {
    let metadata = toml::from_str::<LockMetadata>(source).map_err(|_| ())?;
    if metadata.schema_version != STORAGE_LOCK_SCHEMA_VERSION
        || metadata.pid == 0
        || metadata.process_started_at_unix_seconds == 0
        || metadata.created_at_unix_ms == 0
        || metadata.nonce.trim().is_empty()
    {
        return Err(());
    }
    Ok(metadata)
}

/// It is only when the PID no longer exists, or when it is reused by processes with different startup times, that it is considered outdated. All PIDs that remain valid are retained.
fn owner_is_provably_dead(owner: &LockMetadata) -> bool {
    #[cfg(unix)]
    if libc::pid_t::try_from(owner.pid).is_err() {
        return false;
    }

    if owner.pid == std::process::id() {
        return current_process_started_at()
            .map(|started_at| started_at != owner.process_started_at_unix_seconds)
            .unwrap_or(false);
    }

    let Ok(system) = System::new_all() else {
        return false;
    };
    match system.process(Pid::from_u32(owner.pid)) {
        Some(process) => {
            let observed_start_time = process.start_time();
            observed_start_time > 0 && observed_start_time != owner.process_started_at_unix_seconds
        }
        None => matches!(probe_target_pid(owner.pid), TargetPidStatus::Missing),
    }
}

/// Target process detection results; only “Missing” can be used as evidence for safely reclaiming locked files.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TargetPidStatus {
    Running,
    Missing,
    Unknown,
}

/// When the PID is not listed in the sysinfo snapshot, a limited system check is performed. Unknown results are kept locked to prevent accidental deletion of active owners.
#[cfg(windows)]
fn probe_target_pid(pid: u32) -> TargetPidStatus {
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::Threading::{OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION};

    // SAFETY: The OpenProcess only obtains a handle with limited query permissions; it closes immediately after successful execution, without reading or writing to the target process.
    let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
    if handle.is_null() {
        let error_code = io::Error::last_os_error()
            .raw_os_error()
            .and_then(|code| u32::try_from(code).ok())
            .unwrap_or(0);
        return classify_windows_open_process_error(error_code);
    }

    // SAFETY: This handle has just been returned by OpenProcess and is only used within this function.
    if unsafe { CloseHandle(handle) } == 0 {
        tracing::warn!(
            event = "storage_lock_pid_probe_close_failed",
            os_error_code = io::Error::last_os_error().raw_os_error(),
        );
    }
    TargetPidStatus::Running
}

/// The reasons for OpenProcess failures have been categorized into three states. Except for cases where the specified PID is clearly invalid, there is no way to prove that the process actually does not exist.
#[cfg(windows)]
fn classify_windows_open_process_error(error_code: u32) -> TargetPidStatus {
    use windows_sys::Win32::Foundation::ERROR_INVALID_PARAMETER;

    if error_code == ERROR_INVALID_PARAMETER {
        TargetPidStatus::Missing
    } else {
        TargetPidStatus::Unknown
    }
}

/// Use kill(pid, 0) to directly detect the target. Only when ESRCH is returned indicates that the target does not exist. All other errors are treated as potential issues, and locks are retained accordingly.
#[cfg(unix)]
fn probe_target_pid(pid: u32) -> TargetPidStatus {
    let Ok(pid) = libc::pid_t::try_from(pid) else {
        return TargetPidStatus::Unknown;
    };
    if pid <= 0 {
        return TargetPidStatus::Unknown;
    }

    // SECURITY: Signal 0 indicates that no signal will be sent. Instead, the system requests the kernel to check whether the PID exists, and to verify the caller’s permissions.
    if unsafe { libc::kill(pid, 0) } == 0 {
        return TargetPidStatus::Running;
    }
    classify_unix_kill_error(io::Error::last_os_error().raw_os_error())
}

/// Simply mark ESRCH as non-existent, to prevent detection failures such as EPERM and EINTR from being misinterpreted as indicating an outdated owner status.
#[cfg(unix)]
fn classify_unix_kill_error(error_code: Option<i32>) -> TargetPidStatus {
    if error_code == Some(libc::ESRCH) {
        TargetPidStatus::Missing
    } else {
        TargetPidStatus::Unknown
    }
}

/// Reclaim is rejected on platforms without supported target PID detection APIs. It remains in a fail closed state.
#[cfg(not(any(windows, unix)))]
fn probe_target_pid(_pid: u32) -> TargetPidStatus {
    TargetPidStatus::Unknown
}

/// Mark the results of old locks as reclaimed, distinguishing between released owner locks, path-competing locks, and activity locks that cannot be proven to be reclaimable.
enum StaleLockRecovery {
    Acquired(LockedStorageFile),
    Retry,
    /// Another coordinator is currently deleting or publishing the same path. The original error message will be retained, so that it can be explicitly reported when all bounded retries are exhausted.
    RetryTransient(io::Error),
    Locked,
}

impl StaleLockRecovery {
    /// Separate I/O errors on the reclaim path into transient directory item conflicts and irrecoverable failures, to avoid mistaking permission issues for retries.
    fn from_io(error: io::Error) -> Result<Self, StorageLockError> {
        if is_transient_path_conflict(&error) {
            Ok(Self::RetryTransient(error))
        } else {
            Err(StorageLockError::Io(error))
        }
    }
}

/// It is possible that the error arises from the simultaneous reclaim/release of the same lock path by another coordinator, leading to an instant directory item conflict.
///
/// Files deleted in Windows will remain marked as “delete-pending” until they are actually deleted.
/// If you try to open the file by its name again, or delete it once more, or create a hard link to
/// the file, the error code `ERROR_ACCESS_DENIED` or `ERROR_SHARING_VIOLATION` will be returned.
/// These errors simply indicate that the path is being changed. Just try again. The caller must
/// implement a bounded retry mechanism; if the retries are exhausted, they should report the
/// original error to the system, thereby avoiding attempts to mask real disk failures as lock
/// conflicts.
fn is_transient_path_conflict(error: &io::Error) -> bool {
    #[cfg(windows)]
    {
        use windows_sys::Win32::Foundation::{
            ERROR_ACCESS_DENIED, ERROR_FILE_NOT_FOUND, ERROR_PATH_NOT_FOUND,
            ERROR_SHARING_VIOLATION,
        };
        error.kind() == ErrorKind::NotFound
            || matches!(
                error.raw_os_error(),
                Some(code)
                    if code == ERROR_ACCESS_DENIED as i32
                        || code == ERROR_FILE_NOT_FOUND as i32
                        || code == ERROR_PATH_NOT_FOUND as i32
                        || code == ERROR_SHARING_VIOLATION as i32
            )
    }
    #[cfg(not(windows))]
    {
        error.kind() == ErrorKind::NotFound
    }
}

/// Implement bounded-time waiting mechanisms to handle instantaneous path competition issues. When resources are exhausted, revert back to the original I/O error, thereby avoiding attempts to mask real problems as simply lock conflicts.
fn retry_transient_lock_conflict(
    wait_slot: &RootWaitSlot,
    seen_generation: u64,
    attempts: &mut u32,
    error: io::Error,
) -> Result<(), StorageLockError> {
    const MAX_TRANSIENT_ATTEMPTS: u32 = 100;
    *attempts += 1;
    if *attempts >= MAX_TRANSIENT_ATTEMPTS {
        return Err(StorageLockError::Io(error));
    }
    // The release of locks within the same process will immediately wake up the condition variable; for cross-process operations involving delete-pending actions, retries will be performed every 1ms to 4ms.
    let backoff_ms = (1u64 << (*attempts).saturating_sub(1).min(2)).min(4);
    wait_slot.wait_until_changed_or_timeout(seen_generation, Duration::from_millis(backoff_ms));
    Ok(())
}

/// During the period when the OS exclusive lock on the old file object is held, the owner, identity, and path are verified. Then, the v1 lock file is atomically taken over by the new process.
fn reclaim_stale_lock(
    root: &Path,
    lock_path: &Path,
    replacement: &LockMetadata,
) -> Result<StaleLockRecovery, StorageLockError> {
    match ensure_safe_lock_path(lock_path) {
        Ok(()) => {}
        Err(StorageLockError::Io(error)) => return StaleLockRecovery::from_io(error),
        Err(error) => return Err(error),
    }
    let file = match OpenOptions::new().read(true).open(lock_path) {
        Ok(file) => file,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(StaleLockRecovery::Retry),
        Err(error) => return StaleLockRecovery::from_io(error),
    };
    let mut locked_file = match LockedStorageFile::try_acquire(file) {
        Ok(file) => file,
        Err(AdvisoryLockError::WouldBlock) => return Ok(StaleLockRecovery::Locked),
        Err(AdvisoryLockError::Io(error)) => return StaleLockRecovery::from_io(error),
    };

    match path_refers_to_open_file(lock_path, locked_file.as_file()) {
        Ok(true) => {}
        Ok(false) => return Ok(StaleLockRecovery::Retry),
        Err(StorageLockError::Io(error)) => return StaleLockRecovery::from_io(error),
        Err(error) => return Err(error),
    }
    let first_source = match read_locked_owner_source(locked_file.as_file_mut()) {
        Ok(source) => source,
        Err(StorageLockError::Io(error)) => return StaleLockRecovery::from_io(error),
        Err(error) => return Err(error),
    };
    let first_owner =
        decode_lock_metadata(&first_source).map_err(|_| StorageLockError::InvalidMetadata)?;
    if !owner_is_provably_dead(&first_owner) {
        return Ok(StaleLockRecovery::Locked);
    }

    let confirmed_source = match read_locked_owner_source(locked_file.as_file_mut()) {
        Ok(source) => source,
        Err(StorageLockError::Io(error)) => return StaleLockRecovery::from_io(error),
        Err(error) => return Err(error),
    };
    let confirmed_owner =
        decode_lock_metadata(&confirmed_source).map_err(|_| StorageLockError::InvalidMetadata)?;
    if confirmed_source != first_source
        || confirmed_owner.nonce != first_owner.nonce
        || !owner_is_provably_dead(&confirmed_owner)
    {
        return Ok(StaleLockRecovery::Locked);
    }
    match path_refers_to_open_file(lock_path, locked_file.as_file()) {
        Ok(true) => {}
        Ok(false) => return Ok(StaleLockRecovery::Retry),
        Err(StorageLockError::Io(error)) => return StaleLockRecovery::from_io(error),
        Err(error) => return Err(error),
    }

    match fs::remove_file(lock_path) {
        Ok(()) => {}
        Err(error) if error.kind() == ErrorKind::NotFound => {
            return Ok(StaleLockRecovery::Retry);
        }
        Err(error) => return StaleLockRecovery::from_io(error),
    }
    // The handle is closed immediately after the old file is deleted: In Windows, the
    // delete-pending name is only released after all handles have been closed. Continuing to hold
    // the handle will cause other coordinators to receive an ERROR_ACCESS_DENIED error when trying
    // to open the file by name. After deletion, the old handle is no longer needed, and subsequent
    // operations are still guaranteed to succeed due to the no-clobber semantics of hard links.
    drop(locked_file);
    if let Some(parent) = lock_path.parent()
        && let Err(error) = sync_commit_directories(None, Some(parent))
    {
        return StaleLockRecovery::from_io(error);
    }

    match publish_lock_metadata(root, lock_path, replacement) {
        Ok(file) => Ok(StaleLockRecovery::Acquired(file)),
        Err(error) if error.kind() == ErrorKind::AlreadyExists => Ok(StaleLockRecovery::Locked),
        Err(error) => StaleLockRecovery::from_io(error),
    }
}

/// Read the complete v1 record from the same file handle that has already acquired an OS exclusive lock, to avoid read conflicts in the Windows lock queue.
fn read_locked_owner_source(file: &mut File) -> Result<String, StorageLockError> {
    file.seek(SeekFrom::Start(0))
        .map_err(StorageLockError::Io)?;
    if file.metadata().map_err(StorageLockError::Io)?.len() > MAX_STORAGE_LOCK_BYTES {
        return Err(StorageLockError::InvalidMetadata);
    }
    let mut bytes = Vec::new();
    (&mut *file)
        .take(MAX_STORAGE_LOCK_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(StorageLockError::Io)?;
    if bytes.len() as u64 > MAX_STORAGE_LOCK_BYTES {
        return Err(StorageLockError::InvalidMetadata);
    }
    String::from_utf8(bytes).map_err(|_| StorageLockError::InvalidMetadata)
}

/// Bind the OS exclusive lock with the same file handle used to read v1 metadata, to avoid accidentally releasing other people’s locks during path switching.
struct LockedStorageFile {
    file: File,
    #[cfg(windows)]
    overlapped: windows_sys::Win32::System::IO::OVERLAPPED,
}

/// It only differentiates between lock contention and system call failures. This allows the caller to retain control of the lock file and identify potential errors.
enum AdvisoryLockError {
    WouldBlock,
    Io(io::Error),
}

impl LockedStorageFile {
    /// Unix uses an advisory version of the flock mechanism; in Windows, a sentinel byte is set
    /// after EOF, allowing older readers to continue accessing the actual content of the file. This
    /// uniform locking semantics enables callers to maintain the same level of ownership and error
    /// handling across different platforms.
    ///
    /// @author kongweiguang
    fn try_acquire(file: File) -> Result<Self, AdvisoryLockError> {
        #[cfg(unix)]
        {
            match file.try_lock() {
                Ok(()) => Ok(Self { file }),
                Err(std::fs::TryLockError::WouldBlock) => Err(AdvisoryLockError::WouldBlock),
                Err(std::fs::TryLockError::Error(error)) => Err(AdvisoryLockError::Io(error)),
            }
        }

        #[cfg(windows)]
        {
            use std::os::windows::io::AsRawHandle;

            use windows_sys::Win32::Foundation::ERROR_LOCK_VIOLATION;
            use windows_sys::Win32::Storage::FileSystem::{
                LOCKFILE_EXCLUSIVE_LOCK, LOCKFILE_FAIL_IMMEDIATELY, LockFileEx,
            };
            use windows_sys::Win32::System::IO::{OVERLAPPED, OVERLAPPED_0, OVERLAPPED_0_0};

            let mut overlapped = OVERLAPPED {
                Anonymous: OVERLAPPED_0 {
                    Anonymous: OVERLAPPED_0_0 {
                        Offset: 0,
                        OffsetHigh: WINDOWS_LOCK_SENTINEL_OFFSET_HIGH,
                    },
                },
                ..OVERLAPPED::default()
            };
            // SECURITY: The “OVERLAPPED” flag remains effective during the synchronization lock period. The range of this flag is determined by one byte after “EOF”.
            let locked = unsafe {
                LockFileEx(
                    file.as_raw_handle(),
                    LOCKFILE_EXCLUSIVE_LOCK | LOCKFILE_FAIL_IMMEDIATELY,
                    0,
                    1,
                    0,
                    &mut overlapped,
                )
            };
            if locked == 0 {
                let error = io::Error::last_os_error();
                if error.raw_os_error() == Some(ERROR_LOCK_VIOLATION as i32) {
                    return Err(AdvisoryLockError::WouldBlock);
                }
                return Err(AdvisoryLockError::Io(error));
            }
            Ok(Self { file, overlapped })
        }

        #[cfg(not(any(unix, windows)))]
        {
            let _ = file;
            Err(AdvisoryLockError::Io(io::Error::new(
                ErrorKind::Unsupported,
                "advisory storage lock is unavailable on this platform",
            )))
        }
    }

    /// Only those who have access to the metadata within the lock and can verify the path identity are allowed to read the lock information. The ownership of the OS lock is not transferred to anyone else.
    fn as_file(&self) -> &File {
        &self.file
    }

    /// Keeping the read position modification applied to the lock handle itself prevents read conflicts in the lock area when a new handle is created in Windows.
    fn as_file_mut(&mut self) -> &mut File {
        &mut self.file
    }
}

impl Drop for LockedStorageFile {
    /// Windows explicitly releases the sentinel lock; if there is a failure, a security diagnostic is recorded. After that, the handle remains in the system’s reclaim state.
    fn drop(&mut self) {
        #[cfg(windows)]
        {
            use std::os::windows::io::AsRawHandle;

            use windows_sys::Win32::Storage::FileSystem::UnlockFileEx;

            // SAFETY: `overlapped` is the same as when requesting a lock. The handle remains open, and the lock only covers that specific byte.
            let unlocked =
                unsafe { UnlockFileEx(self.file.as_raw_handle(), 0, 1, 0, &mut self.overlapped) };
            if unlocked == 0 {
                let error = io::Error::last_os_error();
                tracing::warn!(
                    event = "storage_lock_os_unlock_failed",
                    error_kind = ?error.kind(),
                    os_error_code = error.raw_os_error(),
                );
            }
        }
    }
}

/// Compare the current path handle with the file identity of the locked handle. The caller must not delete directory items when the path is missing or has been changed.
fn path_refers_to_open_file(path: &Path, opened_file: &File) -> Result<bool, StorageLockError> {
    ensure_safe_lock_path(path)?;
    let current_path_file = match OpenOptions::new().read(true).open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(StorageLockError::Io(error)),
    };
    ensure_safe_lock_path(path)?;
    same_file_object(opened_file, &current_path_file).map_err(StorageLockError::Io)
}

/// Unix compares devices with inodes through still-open handles, avoiding relying solely on reusable path names.
#[cfg(unix)]
fn same_file_object(left: &File, right: &File) -> io::Result<bool> {
    use std::os::unix::fs::MetadataExt;

    let left = left.metadata()?;
    let right = right.metadata()?;
    if left.ino() == 0 || right.ino() == 0 {
        return Err(io::Error::new(
            ErrorKind::Unsupported,
            "stable file identity is unavailable",
        ));
    }
    Ok(left.dev() == right.dev() && left.ino() == right.ino())
}

/// Windows uses a 128-bit FileIdInfo to compare two still open handles, avoiding re-reading the locked handle twice.
#[cfg(windows)]
fn same_file_object(left: &File, right: &File) -> io::Result<bool> {
    /// Reads the 128-bit Windows file identification information, preventing incorrect judgments due to the use of 64-bit indices.
    fn file_identity(file: &File) -> io::Result<(u64, [u8; 16])> {
        use std::os::windows::io::AsRawHandle;

        use windows_sys::Win32::Storage::FileSystem::{
            FILE_ID_INFO, FileIdInfo, GetFileInformationByHandleEx,
        };

        let mut info = FILE_ID_INFO::default();
        // SAFETY: `info` is a sufficiently large writable FILE_IDINFO. The handle remains open during the call.
        let success = unsafe {
            GetFileInformationByHandleEx(
                file.as_raw_handle(),
                FileIdInfo,
                (&mut info as *mut FILE_ID_INFO).cast(),
                std::mem::size_of::<FILE_ID_INFO>() as u32,
            )
        };
        if success == 0 {
            return Err(io::Error::last_os_error());
        }
        let identifier = info.FileId.Identifier;
        if identifier.iter().all(|byte| *byte == 0) {
            return Err(io::Error::new(
                ErrorKind::Unsupported,
                "stable file identity is unavailable",
            ));
        }
        Ok((info.VolumeSerialNumber, identifier))
    }

    let left_identity = file_identity(left)?;
    let right_identity = file_identity(right)?;
    Ok(left_identity == right_identity)
}

/// Target platforms that do not provide the stable file identification API are prohibited from reclaiming files, to avoid turning uncertainties into accidental deletions.
#[cfg(not(any(unix, windows)))]
fn same_file_object(_left: &File, _right: &File) -> io::Result<bool> {
    Err(io::Error::new(
        ErrorKind::Unsupported,
        "stable file identity is unavailable on this platform",
    ))
}

/// The atomic operations used when submitting files to the staging directory have been defined. The choice between overwriting and creating new files is determined explicitly by the caller.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CommitMode {
    /// Install the contents of the same directory into the "staging" folder. Synchronize the data in the "staging" folder before submitting the changes. If the target folder already exists, do not overwrite it.
    CreateNew,
    /// Replace the existing regular file with the content from the staging directory; ensure that the target directory has the necessary permissions.
    ReplaceExisting,
    /// Move existing files or directories. Only the directory entries are changed; files are not opened, their contents are not refreshed, and the source properties are not modified.
    MoveNoReplace,
    /// Submit the ordinary files generated locally to the staging directory. Files can be moved between parent directories, but moves between volumes are not allowed. Please ensure that the content is synchronized first.
    MoveStagedNoReplace,
}

/// Failed submissions may occur during the system replacement process or directory synchronization phase. For unknown results, the caller should perform a read-back to determine the next steps.
#[derive(Debug)]
pub enum AtomicCommitError {
    NotCommitted(io::Error),
    CommitUnknown(io::Error),
}

impl std::fmt::Display for AtomicCommitError {
    /// The public summary does not include any paths. Callers can independently check the source and failure stages.
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(match self {
            Self::NotCommitted(_) => "原子提交未完成",
            Self::CommitUnknown(_) => "原子提交结果未知",
        })
    }
}

impl std::error::Error for AtomicCommitError {
    /// Platform errors are retained for internal analysis purposes. The target path is not displayed in the output.
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::NotCommitted(error) | Self::CommitUnknown(error) => Some(error),
        }
    }
}

/// Submit the content to the staging area, or move it to an existing path. Only in the explicit staging mode will the file contents be synchronized, ensuring that the original user-defined properties are not altered.
///
/// @author kongweiguang
pub fn commit_staged_file(
    source: &Path,
    destination: &Path,
    mode: CommitMode,
) -> Result<(), AtomicCommitError> {
    #[cfg(windows)]
    {
        // Verify the Win32 path before submitting the API request. Relative paths are simply lexical absolutes; the target may not exist at all.
        windows_api_path(source).map_err(AtomicCommitError::NotCommitted)?;
        windows_api_path(destination).map_err(AtomicCommitError::NotCommitted)?;
    }

    let source_metadata = fs::symlink_metadata(source).map_err(AtomicCommitError::NotCommitted)?;
    if source_metadata.file_type().is_symlink() {
        return Err(AtomicCommitError::NotCommitted(io::Error::new(
            io::ErrorKind::InvalidInput,
            "staging source must not be a symbolic link",
        )));
    }
    if mode != CommitMode::MoveNoReplace && !source_metadata.is_file() {
        return Err(AtomicCommitError::NotCommitted(io::Error::new(
            io::ErrorKind::InvalidInput,
            "staging source must be a regular file",
        )));
    }
    if matches!(mode, CommitMode::CreateNew | CommitMode::ReplaceExisting)
        && source.parent() != destination.parent()
    {
        return Err(AtomicCommitError::NotCommitted(io::Error::new(
            io::ErrorKind::InvalidInput,
            "staging file must share its destination directory",
        )));
    }

    if mode == CommitMode::ReplaceExisting {
        let metadata =
            fs::symlink_metadata(destination).map_err(AtomicCommitError::NotCommitted)?;
        if metadata.file_type().is_symlink() || !metadata.is_file() {
            return Err(AtomicCommitError::NotCommitted(io::Error::new(
                io::ErrorKind::InvalidInput,
                "replacement destination must be a regular file",
            )));
        }
        preserve_replacement_permissions(source, &metadata)
            .map_err(AtomicCommitError::NotCommitted)?;
    }

    if mode != CommitMode::MoveNoReplace {
        sync_staged_file(source).map_err(AtomicCommitError::NotCommitted)?;
    }

    let committed = match mode {
        CommitMode::CreateNew | CommitMode::MoveNoReplace | CommitMode::MoveStagedNoReplace => {
            rename_no_replace(source, destination).map_err(AtomicCommitError::NotCommitted)
        }
        CommitMode::ReplaceExisting => {
            replace_existing_file(source, destination).map_err(classify_replace_failure)
        }
    };
    committed?;

    sync_commit_directories(source.parent(), destination.parent())
        .map_err(AtomicCommitError::CommitUnknown)
}

/// Submit and allow a narrow retry attempt for ReplaceFileW 1175.
///
/// 1175 indicates that the system’s replace call is not completed, and both parties retain their
/// file names. Only in Windows does ReplaceExisting encounter a brief wait at `CommitUnknown` 1175.
/// The re-checking of the staging data confirms that the exact bytes remain intact, allowing the
/// caller to re-confirm the CAS. After that, it can be committed once more. Any I/O failures,
/// cancellations, or recheck failures will return an unknown result. The caller must handle this
/// situation as an unknown read-back; it will never be upgraded to a confirmed non-submission or a
/// new success.
///
/// @author kongweiguang
pub(crate) fn commit_staged_file_with_replace_retry(
    source: &Path,
    destination: &Path,
    mode: CommitMode,
    expected_staged: &[u8],
    revalidate: impl FnOnce() -> bool,
) -> Result<(), AtomicCommitError> {
    #[cfg(windows)]
    {
        commit_staged_file_with_replace_retry_using(
            source,
            destination,
            mode,
            expected_staged,
            revalidate,
            commit_staged_file,
            || wait_for_replace_retry(destination),
        )
    }
    #[cfg(not(windows))]
    {
        let _ = (expected_staged, revalidate);
        commit_staged_file(source, destination, mode)
    }
}

/// Break down the 1175 gate operations, waiting times, and secondary submissions into manageable components, so that fault injection can be used to verify that there is only one retry attempt without changing the classification.
///
/// The process is straightforward: first, make a commit; then verify that the value is exactly
/// 1175. After that, wait for a while, and then re-check the staging status. Finally, the caller
///       will perform another check using CAS. Only if all these steps succeed will a second commit be
///       allowed. If any of the preliminary checks fail, an error will be reported immediately,
///       preventing any potential conflicts or unverified states from being resolved.
///
/// @author kongweiguang
#[cfg(windows)]
fn commit_staged_file_with_replace_retry_using<C, W>(
    source: &Path,
    destination: &Path,
    mode: CommitMode,
    expected_staged: &[u8],
    revalidate: impl FnOnce() -> bool,
    mut commit: C,
    mut wait: W,
) -> Result<(), AtomicCommitError>
where
    C: FnMut(&Path, &Path, CommitMode) -> Result<(), AtomicCommitError>,
    W: FnMut(),
{
    let first = commit(source, destination, mode);
    if !is_replace_1175_unknown(&first, mode) {
        return first;
    }
    wait();
    // Waiting may leave a window for external processes to make changes. It is necessary to carefully review all input data before submitting the request again.
    if !staging_still_matches(source, expected_staged) || !revalidate() {
        return first;
    }
    // The upgrade is only considered successful if both attempts are successful. Any further
    // failures will result in retaining the first unknown value assigned to 1175. It’s especially
    // important not to consider the “NotCommitted” status before the second attempt as indicating
    // that no submission was made at all, thereby eliminating the first unknown value.
    match commit(source, destination, mode) {
        Ok(()) => Ok(()),
        Err(_) => first,
    }
}

/// Only the precise error code “ReplaceFileW 1175” is considered a retryable error; other error codes, modes, and situations where no action has been taken remain in their original categories.
///
/// @author kongweiguang
#[cfg(windows)]
fn is_replace_1175_unknown(result: &Result<(), AtomicCommitError>, mode: CommitMode) -> bool {
    use windows_sys::Win32::Foundation::ERROR_UNABLE_TO_REMOVE_REPLACED;

    if mode != CommitMode::ReplaceExisting {
        return false;
    }
    let Err(AtomicCommitError::CommitUnknown(error)) = result else {
        return false;
    };
    error
        .raw_os_error()
        .and_then(|code| u32::try_from(code).ok())
        == Some(ERROR_UNABLE_TO_REMOVE_REPLACED)
}

/// It is still considered a regular file during the review process. The expected length is increased by one byte to ensure that the content is completely identical.
///
/// First, verify the constraints related to the path of the ordinary files. Then, proceed with a
/// negotiated approach for reading the files. If the number of files exceeds the expected amount,
/// it indicates that the files have been replaced or added. If the number is insufficient, or if
/// there are errors in reading the files, or if the types of the files have changed, it means that
/// the situation cannot be confirmed. Therefore, it’s important to avoid considering any changes
/// between the metadata checks and the actual content as successful.
///
/// @author kongweiguang
#[cfg(windows)]
fn staging_still_matches(source: &Path, expected_staged: &[u8]) -> bool {
    let Ok(metadata) = fs::symlink_metadata(source) else {
        return false;
    };
    if metadata.file_type().is_symlink() || !metadata.is_file() {
        return false;
    }
    let Ok(file) = OpenOptions::new().read(true).open(source) else {
        return false;
    };
    let mut staged = Vec::with_capacity(expected_staged.len().saturating_add(1));
    let mut bounded = file.take(expected_staged.len() as u64 + 1);
    match bounded.read_to_end(&mut staged) {
        Ok(_) => staged == expected_staged,
        Err(_) => false,
    }
}

/// The value of 1175 typically represents the temporary usage of a handle by the target file. By
/// utilizing the waiting slots in the target parent directory, this process can be awakened in
/// advance when it releases its lock. External antivirus/indexing tools, on the other hand, can
/// wait up to 50 milliseconds before blocking indefinitely.
///
/// Constraint: This function can only be called from the Windows 1175 retry branch during
/// synchronous blocking I/O operations (`spawn_blocking` or during the startup phase). It cannot be
/// invoked directly by asynchronous Tokio worker threads.
///
/// @author kongweiguang
#[cfg(windows)]
fn wait_for_replace_retry(destination: &Path) {
    let slot = destination
        .parent()
        .map(root_wait_slot)
        .unwrap_or_else(|| root_wait_slot(destination));
    let seen = slot.current_generation();
    slot.wait_until_changed_or_timeout(seen, Duration::from_millis(50));
}

/// Deletes ordinary files that have been verified and locked by the caller. If synchronization with the Unix parent directory fails, the result will be returned as unknown.
pub(crate) fn remove_file_with_parent_sync(path: &Path) -> Result<(), AtomicCommitError> {
    remove_file_with_parent_sync_using(path, |parent| sync_commit_directories(None, Some(parent)))
}

/// Separating the functions of “unlink” from those of directory synchronization, allows recovery calls to distinguish between cases where the data has not been deleted, and cases where the durability after deletion is unknown.
fn remove_file_with_parent_sync_using(
    path: &Path,
    sync_parent: impl FnOnce(&Path) -> io::Result<()>,
) -> Result<(), AtomicCommitError> {
    let metadata = fs::symlink_metadata(path).map_err(AtomicCommitError::NotCommitted)?;
    if metadata.file_type().is_symlink() || !metadata.is_file() {
        return Err(AtomicCommitError::NotCommitted(io::Error::new(
            io::ErrorKind::InvalidInput,
            "delete target must be a regular file",
        )));
    }
    let parent = path.parent().ok_or_else(|| {
        AtomicCommitError::NotCommitted(io::Error::new(
            io::ErrorKind::InvalidInput,
            "delete target has no parent directory",
        ))
    })?;
    fs::remove_file(path).map_err(AtomicCommitError::NotCommitted)?;
    sync_parent(parent).map_err(AtomicCommitError::CommitUnknown)
}

#[cfg(test)]
#[path = "../tests/support/storage_remove_unit.rs"]
mod remove_file_tests;

#[cfg(all(test, windows))]
#[path = "../tests/unit/storage_replace_retry.rs"]
mod replace_retry_tests;

/// Synchronizes the staging environment before committing any content. On Windows, the read-only
/// attribute is temporarily removed to obtain write access, and the original permissions are
/// restored after synchronization. This standard library call only exists in the Windows-specific
/// branch, thereby avoiding unnecessary adjustments to Unix-based permission semantics.
///
/// @author kongweiguang
fn sync_staged_file(source: &Path) -> io::Result<()> {
    #[cfg(windows)]
    {
        let metadata = fs::symlink_metadata(source)?;
        if metadata.file_type().is_symlink() || !metadata.is_file() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "staging source changed before durable sync",
            ));
        }
        let permissions = metadata.permissions();
        let was_readonly = permissions.readonly();
        if was_readonly {
            let mut writable_permissions = permissions.clone();
            // Only in Windows does it temporarily clear the read-only status of the local staging area. After that, the original permissions are restored completely.
            #[expect(
                clippy::permissions_set_readonly_false,
                reason = "仅 Windows 分支为同步 staging 临时移除只读属性；Unix 分支不经过此代码"
            )]
            writable_permissions.set_readonly(false);
            fs::set_permissions(source, writable_permissions)?;
        }

        let sync_result = OpenOptions::new()
            .write(true)
            .open(source)
            .and_then(|file| file.sync_all());
        if !was_readonly {
            return sync_result;
        }

        let restore_result = fs::set_permissions(source, permissions);
        match (sync_result, restore_result) {
            (Ok(()), Ok(())) => Ok(()),
            (Err(sync_error), Ok(())) => Err(sync_error),
            (Ok(()), Err(restore_error)) => Err(restore_error),
            (Err(sync_error), Err(restore_error)) => {
                Err(io::Error::other(StagedSyncAndRestoreError {
                    sync_error,
                    restore_error,
                }))
            }
        }
    }
    #[cfg(not(windows))]
    {
        File::open(source).and_then(|file| file.sync_all())
    }
}

#[cfg(windows)]
#[derive(Debug)]
struct StagedSyncAndRestoreError {
    sync_error: io::Error,
    restore_error: io::Error,
}

#[cfg(windows)]
impl std::fmt::Display for StagedSyncAndRestoreError {
    /// At the same time, it reveals information about the OS classification involved in flushing and restoring properties, thereby preventing any hidden issues that may arise during the read-only phase.
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "staging flush failed ({:?}, {:?}) and read-only restoration failed ({:?}, {:?})",
            self.sync_error.kind(),
            self.sync_error.raw_os_error(),
            self.restore_error.kind(),
            self.restore_error.raw_os_error(),
        )
    }
}

#[cfg(windows)]
impl std::error::Error for StagedSyncAndRestoreError {
    /// The summary also includes the details of any flush errors that prevent the submission from continuing. The results of any failed recoveries for the OS categories are also included in the summary.
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.sync_error)
    }
}

/// When replacing files, the old file permissions are retained to avoid accidentally exposing sensitive configurations due to the default permissions of temporary files.
fn preserve_replacement_permissions(source: &Path, destination: &fs::Metadata) -> io::Result<()> {
    #[cfg(unix)]
    {
        fs::set_permissions(source, destination.permissions())
    }
    #[cfg(windows)]
    {
        let _ = (source, destination);
        Ok(())
    }
    #[cfg(not(any(unix, windows)))]
    {
        fs::set_permissions(source, destination.permissions())
    }
}

/// The failure to synchronize Unix directory entries occurs after the rename operation is successful. Therefore, it is recommended to report commit-unknown so that the caller can read-back the data.
fn sync_commit_directories(source: Option<&Path>, destination: Option<&Path>) -> io::Result<()> {
    #[cfg(unix)]
    {
        let mut directories = Vec::new();
        if let Some(source) = source {
            directories.push(source);
        }
        if let Some(destination) = destination
            && !directories.contains(&destination)
        {
            directories.push(destination);
        }
        for directory in directories {
            File::open(directory)?.sync_all()?;
        }
    }
    #[cfg(not(unix))]
    {
        let _ = (source, destination);
    }
    Ok(())
}

/// Windows ReplaceFileW does not make any strong promises regarding the status of files after an error occurs. Therefore, if the system fails to replace the file, it should be considered as an unknown result and read-back.
fn classify_replace_failure(error: io::Error) -> AtomicCommitError {
    #[cfg(windows)]
    {
        AtomicCommitError::CommitUnknown(error)
    }
    #[cfg(not(windows))]
    {
        AtomicCommitError::NotCommitted(error)
    }
}

/// Use operating system primitives to perform no-clobber renaming of the same volume, and prevent check-then-rename operations from overwriting race condition files.
///
/// @author kongweiguang
fn rename_no_replace(source: &Path, destination: &Path) -> io::Result<()> {
    #[cfg(windows)]
    {
        use windows_sys::Win32::Storage::FileSystem::{MOVEFILE_WRITE_THROUGH, MoveFileExW};

        let source = windows_api_path(source)?;
        let destination = windows_api_path(destination)?;
        // SAFETY: `source` and `destination` are both validated NUL-terminated UTF-16 buffers within this function,
        // The lifetime covers the entire MoveFileExW call; REPLACE_EXISTING is not passed, so the system atomically refuses when the target already exists.
        let result = unsafe {
            MoveFileExW(
                source.as_ptr(),
                destination.as_ptr(),
                MOVEFILE_WRITE_THROUGH,
            )
        };
        if result == 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(())
        }
    }
    #[cfg(target_os = "linux")]
    {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;
        let source = CString::new(source.as_os_str().as_bytes())
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "path contains NUL"))?;
        let destination = CString::new(destination.as_os_str().as_bytes())
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "path contains NUL"))?;
        // SECURITY: `source` and `destination` are both valid NUL-terminated CStrings that remain
        // active throughout the entire call period. `AT_FDCWD` and `RENAME_NOREPLACE` are valid
        // constants. The checks and operations are performed by a single kernel call.
        let result = unsafe {
            libc::renameat2(
                libc::AT_FDCWD,
                source.as_ptr(),
                libc::AT_FDCWD,
                destination.as_ptr(),
                libc::RENAME_NOREPLACE,
            )
        };
        if result == 0 {
            Ok(())
        } else {
            Err(io::Error::last_os_error())
        }
    }
    #[cfg(target_os = "macos")]
    {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;
        let source = CString::new(source.as_os_str().as_bytes())
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "path contains NUL"))?;
        let destination = CString::new(destination.as_os_str().as_bytes())
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "path contains NUL"))?;
        // SECURITY: `source` and `destination` are both valid NUL-terminated CStrings that remain
        // active throughout the entire call period. `renamex_np(RENAME_EXCL)` represents a
        // macOS-specific mechanism for atomic renaming without affecting other processes.
        let result =
            unsafe { libc::renamex_np(source.as_ptr(), destination.as_ptr(), libc::RENAME_EXCL) };
        if result == 0 {
            Ok(())
        } else {
            Err(io::Error::last_os_error())
        }
    }
    #[cfg(all(unix, not(any(target_os = "linux", target_os = "macos"))))]
    {
        let _ = (source, destination);
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "atomic no-replace rename is unavailable on this Unix target",
        ))
    }
}

/// In Unix, renaming files in the same directory can be done atomically. On Windows, the
/// ReplaceFileW function preserves the target file’s DACL and security attributes. If the
/// replacement fails on Windows, the system will first record an error message. Only diagnostic
/// information related to paths and data itself is recorded, and the existing submission
/// classification remains intact.
///
/// @author kongweiguang
fn replace_existing_file(source: &Path, destination: &Path) -> io::Result<()> {
    #[cfg(windows)]
    {
        use windows_sys::Win32::Storage::FileSystem::ReplaceFileW;

        let destination = windows_api_path(destination)?;
        let source = windows_api_path(source)?;
        // SAFETY: `destination` and `source` are both validated NUL-terminated UTF-16 buffers that remain valid for the duration of the call;
        // Backup and reserved parameters are null per Win32 docs. ReplaceFileW preserves the target ACL; source has already been fully written and synced in the same directory.
        let result = unsafe {
            ReplaceFileW(
                destination.as_ptr(),
                source.as_ptr(),
                std::ptr::null(),
                0,
                std::ptr::null(),
                std::ptr::null(),
            )
        };
        if result == 0 {
            let error = io::Error::last_os_error();
            tracing::warn!(
                target: "kerminal_atomic_commit_diagnostic",
                event = "atomic_commit_failed",
                stage = "replace_file_w",
                mode = "replace_existing",
                error_kind = ?error.kind(),
                raw_os_error = error.raw_os_error(),
            );
            Err(error)
        } else {
            Ok(())
        }
    }
    #[cfg(not(windows))]
    {
        fs::rename(source, destination)
    }
}

/// Convert drive letters, UNC paths, or relative paths to Win32 extended format. Keep the extended paths, and reject any NUL values.
///
/// The target often hasn’t been created yet. Therefore, only the delimiter and namespace prefix are specified. The actual path elements aren’t canonicalized, resolved, or replaced in any way.
///
/// @author kongweiguang
#[cfg(windows)]
pub(crate) fn windows_api_path(path: &Path) -> io::Result<Vec<u16>> {
    use std::os::windows::ffi::OsStrExt;

    const SEPARATOR: u16 = b'\\' as u16;
    const EXTENDED_PREFIX: [u16; 4] = [b'\\' as u16, b'\\' as u16, b'?' as u16, SEPARATOR];

    let encoded_input = path.as_os_str().encode_wide().collect::<Vec<_>>();
    if encoded_input.contains(&0) {
        return Err(io::Error::new(
            ErrorKind::InvalidInput,
            "path contains an embedded NUL",
        ));
    }
    let is_extended = encoded_input.starts_with(&EXTENDED_PREFIX);
    let absolute = if is_extended {
        if !path.is_absolute() {
            return Err(io::Error::new(
                ErrorKind::InvalidInput,
                "extended path must be absolute",
            ));
        }
        path.to_path_buf()
    } else {
        // It only requires lexical supplementation to form an absolute path. The canonicalization process will ensure that the target path exists, and it will also change the semantics of link aliases.
        std::path::absolute(path)?
    };
    let mut path_wide = absolute.as_os_str().encode_wide().collect::<Vec<_>>();
    if path_wide.contains(&0) {
        return Err(io::Error::new(
            ErrorKind::InvalidInput,
            "path contains an embedded NUL",
        ));
    }
    for unit in &mut path_wide {
        if *unit == b'/' as u16 {
            *unit = SEPARATOR;
        }
    }

    if path_wide.starts_with(&EXTENDED_PREFIX) {
        let inner = &path_wide[EXTENDED_PREFIX.len()..];
        let is_drive_root = inner.len() >= 3
            && ((inner[0] >= b'A' as u16 && inner[0] <= b'Z' as u16)
                || (inner[0] >= b'a' as u16 && inner[0] <= b'z' as u16))
            && inner[1] == b':' as u16
            && inner[2] == SEPARATOR;
        let is_unc_marker = inner.len() >= 3
            && (inner[0] == b'U' as u16 || inner[0] == b'u' as u16)
            && (inner[1] == b'N' as u16 || inner[1] == b'n' as u16)
            && (inner[2] == b'C' as u16 || inner[2] == b'c' as u16);
        if is_unc_marker {
            if inner.get(3) != Some(&SEPARATOR) {
                return Err(io::Error::new(
                    ErrorKind::InvalidInput,
                    "extended UNC path requires a server and share",
                ));
            }
            let mut parts = inner[4..]
                .split(|unit| *unit == SEPARATOR)
                .filter(|part| !part.is_empty());
            if parts.next().is_none() || parts.next().is_none() {
                return Err(io::Error::new(
                    ErrorKind::InvalidInput,
                    "extended UNC path requires a server and share",
                ));
            }
        } else if !is_drive_root && (inner.is_empty() || !inner.contains(&SEPARATOR)) {
            return Err(io::Error::new(
                ErrorKind::InvalidInput,
                "extended path has no rooted namespace",
            ));
        }
    } else if path_wide.starts_with(&[SEPARATOR, SEPARATOR, b'.' as u16, SEPARATOR]) {
        return Err(io::Error::new(
            ErrorKind::InvalidInput,
            "device namespace paths are not file paths",
        ));
    } else if path_wide.starts_with(&[SEPARATOR, SEPARATOR]) {
        let unc_tail = &path_wide[2..];
        let mut parts = unc_tail
            .split(|unit| *unit == SEPARATOR)
            .filter(|part| !part.is_empty());
        if parts.next().is_none() || parts.next().is_none() {
            return Err(io::Error::new(
                ErrorKind::InvalidInput,
                "UNC path requires a server and share",
            ));
        }
        let mut extended = EXTENDED_PREFIX.to_vec();
        extended.extend([b'U' as u16, b'N' as u16, b'C' as u16, SEPARATOR]);
        extended.extend_from_slice(unc_tail);
        path_wide = extended;
    } else if path_wide.len() < 3
        || !((path_wide[0] >= b'A' as u16 && path_wide[0] <= b'Z' as u16)
            || (path_wide[0] >= b'a' as u16 && path_wide[0] <= b'z' as u16))
        || path_wide[1] != b':' as u16
        || path_wide[2] != SEPARATOR
    {
        return Err(io::Error::new(
            ErrorKind::InvalidInput,
            "an absolute drive, UNC, or extended path is required",
        ));
    } else {
        let mut extended = EXTENDED_PREFIX.to_vec();
        extended.extend_from_slice(&path_wide);
        path_wide = extended;
    }

    path_wide.push(0);
    Ok(path_wide)
}

#[cfg(test)]
#[path = "../tests/support/storage_lock_probe_unit.rs"]
mod storage_lock_probe_unit;

#[cfg(all(test, windows))]
#[path = "../tests/support/storage_windows_path_unit.rs"]
mod storage_windows_path_unit;
