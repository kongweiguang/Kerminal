//! 共享用户数据根上的进程内与跨进程互斥。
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

/// 根外租约句柄；文件位于用户私有临时目录，root rename 不会移动或释放它。
/// 共享租约允许普通存储写者并发，独占租约则排除所有共享租约持有者。
pub(crate) struct RootLease {
    // 关闭句柄即释放 OS 租约；无需另一套可能失败的 unlock 协议。
    _file: File,
}

/// 进程内按数据根路径共享的条件变量槽位，消除同进程多协调器竞争时的盲目轮询睡眠。
struct RootWaitSlot {
    generation: Mutex<u64>,
    condvar: Condvar,
}

impl RootWaitSlot {
    /// 新建唤醒槽位；代数单调递增，避免释放通知在等待前丢失。
    fn new() -> Self {
        Self {
            generation: Mutex::new(0),
            condvar: Condvar::new(),
        }
    }

    /// 记录当前代数快照，用于后续带截止时间的条件等待。
    fn current_generation(&self) -> u64 {
        match self.generation.lock() {
            Ok(guard) => *guard,
            Err(poisoned) => *poisoned.into_inner(),
        }
    }

    /// 唤醒所有等待同一数据根锁释放的本进程线程。
    fn notify_all(&self) {
        let mut guard = match self.generation.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        *guard = guard.wrapping_add(1);
        self.condvar.notify_all();
    }

    /// 等待代数变化或达到超时；即使通知来自外部进程未触发，也能按有界退避重新探测。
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

/// 获取指定数据根对应的进程内唤醒槽位；槽位数量只随本进程打开过的根数增长。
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

/// RAII 唤醒守卫；必须作为 `StorageLock` 最后一个字段声明，确保 OS 锁与租约完全释放后才通知。
struct RootLockNotifier {
    slot: Arc<RootWaitSlot>,
}

impl Drop for RootLockNotifier {
    /// 锁、租约和进程互斥全部释放后再广播唤醒，减少等待线程无谓的二次抢锁。
    fn drop(&mut self) {
        self.slot.notify_all();
    }
}

/// 多个持久化 adapter 共用一个锁文件，避免配置、vault 与数据库迁移互相踩写。
#[derive(Clone)]
pub struct StorageCoordinator {
    root: Arc<PathBuf>,
    process_lock: Arc<Mutex<()>>,
}

impl StorageCoordinator {
    /// 将同一个解析后的用户数据根绑定到共享进程锁，调用方无需自行拼锁路径。
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self {
            root: Arc::new(root.into()),
            process_lock: Arc::new(Mutex::new(())),
        }
    }

    /// 暴露已解析根目录，让同一 adapter 按固定相对布局定位自己的数据文件。
    pub fn root(&self) -> &Path {
        self.root.as_path()
    }

    /// 按旧版可读的 v1 owner metadata 发布根目录锁，跨版本进程对活锁与陈旧锁作出相同判断。
    /// 普通写者先持有根外共享租约，再取得 `.storage.lock`，整根备份因此不能穿过此窗口。
    pub fn lock(&self) -> Result<StorageLock<'_>, StorageLockError> {
        // 保留原有“锁不存在根时创建目录”的行为，但根本身要等共享租约取得后再创建。
        // 租约目录由临时目录中的私有目录统一创建，绝不在 root 父目录留下兄弟文件。
        let root_lease = acquire_root_lease_shared(self.root())?;
        self.lock_inner(Some(root_lease))
    }

    /// 调用方已持有同一 root 的独占租约时使用；跳过共享租约，避免 Windows 上自锁。
    /// 该方法只供整根备份的内部迁移调用，绝不能替代普通 `lock()` 的租约门禁。
    pub(crate) fn lock_under_exclusive_lease<'a>(
        &'a self,
        _exclusive_lease: &RootLease,
    ) -> Result<StorageLock<'a>, StorageLockError> {
        self.lock_inner(None)
    }

    /// 通用锁内流程；`root_lease` 为 None 仅表示调用方已持有外部独占租约。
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

        // 同进程可能为同一根创建多个协调器；不同协调器的进程互斥不共享，但 OS 锁共享。
        // 短暂持有会在另一个协调器释放后立刻可用，因此有界重试，而不是把正常启动顺序误报为活锁。
        // 回收与发布还会让锁路径短暂进入 Windows delete-pending，其他协调器此时按名打开
        // 会收到 ERROR_ACCESS_DENIED；这类瞬时冲突单独计数，耗尽后原样返回，避免把真实
        // 权限或磁盘故障伪装成 Locked。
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
            // 正常路径必须同时持有根外共享租约；内部独占路径由 recovery 外部守卫持有。
            _root_lease: root_lease,
            _process_guard: process_guard,
            path,
            nonce: owner.nonce,
            // 放在最后字段：Drop 顺序保证先释放 OS 锁、租约和进程互斥，再唤醒等待者。
            _notifier: RootLockNotifier { slot: wait_slot },
        })
    }
}

/// 派生用户私有临时目录中的确定性租约路径；根身份在根尚未创建时也保持稳定。
pub(crate) fn root_lease_path(root: &Path) -> Result<PathBuf, StorageLockError> {
    let identity = canonical_root_identity(root)?;
    Ok(root_lease_directory()?.join(root_lease_file_name(&identity)))
}

/// 租约使用固定的 OS 每用户目录，绝不读取 TMPDIR/TEMP/XDG_STATE_HOME/HOME，也不在配置根父目录创建兄弟项。
fn root_lease_directory() -> Result<PathBuf, StorageLockError> {
    #[cfg(windows)]
    let directory = dirs::data_local_dir()
        .map(|dir| dir.join("Kerminal").join(ROOT_LEASE_DIRECTORY))
        .or_else(|| dirs::home_dir().map(|dir| dir.join(".kerminal-leases")));

    // Unix 使用有效 UID 而非真实 UID，setuid 场景也不能把租约切到另一个用户。
    // 固定 /tmp 路径同时免疫 TMPDIR、XDG_STATE_HOME 和 HOME 的进程间漂移。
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
    // SAFETY: geteuid 不接收指针或缓冲区，只返回当前进程的有效用户 ID。
    unsafe { libc::geteuid() }
}

/// 逐组件解析已有前缀，再把尚不存在后缀接回，供文件名求全量 SHA-256。
/// 关键约束：不能在 canonicalize 之前折叠 `..`，否则 symlink/../root 会解析到错误根。
fn canonical_root_identity(root: &Path) -> Result<PathBuf, StorageLockError> {
    // `absolute` 只补全当前目录并保留 `..`；真正的解析必须按组件访问文件系统。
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
                    // 首个缺失组件之后仍处于尚不存在后缀，不能提前解析后续路径。
                    missing.push(part.to_os_string());
                    continue;
                }
                let candidate = resolved.join(part);
                match fs::canonicalize(&candidate) {
                    Ok(canonical) => resolved = canonical,
                    Err(error) if error.kind() == ErrorKind::NotFound => {
                        // dangling symlink 是存在但不可解析的路径，不能当成普通缺失后缀。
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
                    // 缺失后缀中的 `..` 只做词法出栈；已有前缀已经 canonicalize。
                    missing.pop();
                } else {
                    // 已有前缀中的 `..` 必须由 OS 在 symlink 解析后求值。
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

/// Windows 路径不区分驱动器字母、目录大小写和扩展命名空间前缀；Unix 保留原始字节。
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

/// 统一 Windows 分隔符、扩展前缀、尾部分隔符和大小写，避免同一根派生出不同锁名。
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

/// 对规范根身份求全量 SHA-256，并使用固定的 `root-lease-<digest>.lock` 文件名。
fn root_lease_file_name(identity: &Path) -> String {
    let digest = Sha256::digest(root_identity_bytes(identity));
    format!(
        "{ROOT_LEASE_FILE_PREFIX}{}.lock",
        root_lease_hex(&digest[..])
    )
}

/// 租约路径摘要使用本地小写十六进制编码，避免依赖引用方 crate root 的辅助函数。
fn root_lease_hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// 创建并校验每用户私有租约目录；Unix 同时检查所有者、非链接和精确 0700 权限。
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
        // 已存在目录必须已经是当前有效用户的私有目录；不 chmod 或写入他人/放宽权限的目录。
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

/// 取得根外共享租约；多个普通 StorageCoordinator 可以同时持有，独占备份不能穿过。
pub(crate) fn acquire_root_lease_shared(root: &Path) -> Result<RootLease, StorageLockError> {
    acquire_root_lease(root, true)
}

/// 取得根外独占租约；任何共享或独占持有者都会让本次获取以 Locked 失败。
pub(crate) fn acquire_root_lease_exclusive(root: &Path) -> Result<RootLease, StorageLockError> {
    acquire_root_lease(root, false)
}

/// 统一打开并锁定每用户目录中的租约文件，拒绝链接路径，并把竞争明确映射为 Locked。
fn acquire_root_lease(root: &Path, shared: bool) -> Result<RootLease, StorageLockError> {
    let path = root_lease_path(root)?;
    let directory = ensure_root_lease_directory()?;
    // 每用户目录若在派生与创建之间变化，宁可失败也不锁到另一个目录。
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
    // 打开后再次检查目录项，降低路径在检查与打开之间被替换的窗口。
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

/// 持有期间阻止本进程与其他使用同一锁文件的进程执行存储写事务。
pub struct StorageLock<'a> {
    // 先声明 OS 锁句柄，Drop 体完成后按顺序释放跨进程锁、根外租约和进程锁，最后唤醒同进程等待者。
    file: LockedStorageFile,
    _root_lease: Option<RootLease>,
    _process_guard: MutexGuard<'a, ()>,
    path: PathBuf,
    nonce: String,
    _notifier: RootLockNotifier,
}

impl Drop for StorageLock<'_> {
    /// 只移除仍带有本守卫 nonce 的 owner 文件；无法确认所有权时保留证据并记录安全诊断。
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

/// 存储锁失败分类；底层 I/O 原因留在 source 中，公开文案不带绝对路径。
#[derive(Debug)]
pub enum StorageLockError {
    ProcessLockPoisoned,
    UnsafeLockPath,
    Locked,
    InvalidMetadata,
    Io(io::Error),
}

impl std::fmt::Display for StorageLockError {
    /// 只返回安全摘要，具体 OS 错误通过 `source` 提供给内部诊断。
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
    /// 保留锁文件 I/O 原因，但不把路径拼进稳定公开消息。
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

/// 生成与冻结旧版 FileStore 一致的 schema v1 owner 元数据，确保降级读取可识别正常锁文件。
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

/// 缓存进程启动时间，避免每次短事务锁都刷新整张系统进程表。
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

/// 只有普通锁文件可参与旧版元数据协议，符号链接和目录一律拒绝跟随。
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

/// 先同步完整 pending TOML，再用 hard-link 原子发布，避免崩溃留下空的可见 owner 文件。
fn publish_lock_metadata(
    root: &Path,
    lock_path: &Path,
    owner: &LockMetadata,
) -> io::Result<LockedStorageFile> {
    let encoded = toml::to_string_pretty(owner)
        .map_err(|error| io::Error::new(ErrorKind::InvalidData, error))?;
    // 每次发布都用独立 staging 名：回收重试会复用同一 owner nonce，若上一次清理失败，
    // 固定名字会让 create_new 永远返回 AlreadyExists，并被误判成锁文件已被占用。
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

/// 仅清理本次 create_new 成功创建的 pending 文件，避免写入或同步失败留下垃圾目录项。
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

/// 解码并校验旧版 v1 owner；未知字段和未来 schema 均保留在磁盘并 fail closed。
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

/// 仅当 PID 不存在或已被不同启动时间的进程复用时认定陈旧，无法表示的 PID 一律保留。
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

/// 目标进程探测结果；只有 Missing 能作为安全回收锁文件的证据。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TargetPidStatus {
    Running,
    Missing,
    Unknown,
}

/// 在 sysinfo 快照未列出 PID 时进行有限的系统探测，未知结果保持锁定以避免误删活 owner。
#[cfg(windows)]
fn probe_target_pid(pid: u32) -> TargetPidStatus {
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::Threading::{OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION};

    // SAFETY: OpenProcess 只获取有限查询权限的句柄；成功后立即关闭，不读写目标进程。
    let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
    if handle.is_null() {
        let error_code = io::Error::last_os_error()
            .raw_os_error()
            .and_then(|code| u32::try_from(code).ok())
            .unwrap_or(0);
        return classify_windows_open_process_error(error_code);
    }

    // SAFETY: 该句柄刚由 OpenProcess 返回且只在本函数内使用。
    if unsafe { CloseHandle(handle) } == 0 {
        tracing::warn!(
            event = "storage_lock_pid_probe_close_failed",
            os_error_code = io::Error::last_os_error().raw_os_error(),
        );
    }
    TargetPidStatus::Running
}

/// 将 OpenProcess 失败原因收敛为三态；除明确的无效 PID 外一律不能证明进程不存在。
#[cfg(windows)]
fn classify_windows_open_process_error(error_code: u32) -> TargetPidStatus {
    use windows_sys::Win32::Foundation::ERROR_INVALID_PARAMETER;

    if error_code == ERROR_INVALID_PARAMETER {
        TargetPidStatus::Missing
    } else {
        TargetPidStatus::Unknown
    }
}

/// 以 kill(pid, 0) 直接探测目标；仅 ESRCH 表示不存在，权限和其它错误均保守保留锁。
#[cfg(unix)]
fn probe_target_pid(pid: u32) -> TargetPidStatus {
    let Ok(pid) = libc::pid_t::try_from(pid) else {
        return TargetPidStatus::Unknown;
    };
    if pid <= 0 {
        return TargetPidStatus::Unknown;
    }

    // SAFETY: signal 0 不发送信号，只请求内核检查 PID 是否存在及调用方权限。
    if unsafe { libc::kill(pid, 0) } == 0 {
        return TargetPidStatus::Running;
    }
    classify_unix_kill_error(io::Error::last_os_error().raw_os_error())
}

/// 仅把 ESRCH 映射为不存在，避免 EPERM、EINTR 等探测失败被误作陈旧 owner。
#[cfg(unix)]
fn classify_unix_kill_error(error_code: Option<i32>) -> TargetPidStatus {
    if error_code == Some(libc::ESRCH) {
        TargetPidStatus::Missing
    } else {
        TargetPidStatus::Unknown
    }
}

/// 在没有受支持的目标 PID 探测 API 的平台上拒绝回收，保持 fail closed。
#[cfg(not(any(windows, unix)))]
fn probe_target_pid(_pid: u32) -> TargetPidStatus {
    TargetPidStatus::Unknown
}

/// 标记陈旧锁回收结果，区分已发布 owner、路径竞争和不能证明可回收的活动锁。
enum StaleLockRecovery {
    Acquired(LockedStorageFile),
    Retry,
    /// 另一个协调器正在删除或发布同一路径；保留原始错误供有界重试耗尽后显式返回。
    RetryTransient(io::Error),
    Locked,
}

impl StaleLockRecovery {
    /// 把回收路径上的 I/O 错误分成瞬时目录项竞争与不可恢复故障，避免把权限问题伪装成重试。
    fn from_io(error: io::Error) -> Result<Self, StorageLockError> {
        if is_transient_path_conflict(&error) {
            Ok(Self::RetryTransient(error))
        } else {
            Err(StorageLockError::Io(error))
        }
    }
}

/// 判断错误是否可能来自另一个协调器同时回收/发布同一锁路径造成的瞬时目录项竞争。
///
/// Windows 删除中的文件会以 delete-pending 状态继续占用名字，此时按名打开、再次删除
/// 或创建硬链接会返回 `ERROR_ACCESS_DENIED` / `ERROR_SHARING_VIOLATION`；这些错误在
/// 锁协议里只表示“路径正在换主”，重试即可。调用方必须保留有界重试，耗尽后把原始错误
/// 交还，避免把真正的 ACL 或磁盘故障伪装成锁竞争。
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

/// 对瞬时路径竞争做有界条件等待退避；耗尽后返回原始 I/O 错误，避免把真实故障伪装成锁竞争。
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
    // 同进程锁释放会立刻唤醒条件变量；跨进程 delete-pending 则按 1ms–4ms 短退避重试。
    let backoff_ms = (1u64 << (*attempts).saturating_sub(1).min(2)).min(4);
    wait_slot.wait_until_changed_or_timeout(seen_generation, Duration::from_millis(backoff_ms));
    Ok(())
}

/// 持有旧文件对象的 OS 排他锁期间验证 owner、身份与路径，再原子接管 v1 锁文件。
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
    // 旧文件删除后立即关闭句柄：Windows 的 delete-pending 名字要等所有句柄关闭才释放，
    // 继续持有会让其他协调器按名打开时收到 ERROR_ACCESS_DENIED。删除后不再需要旧句柄，
    // 后续接管仍由 hard-link 的 no-clobber 语义保证只有一方成功。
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

/// 从已经取得 OS 排他锁的同一文件句柄读取完整 v1 记录，避免 Windows 锁区读冲突。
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

/// 将 OS 排他锁和用于读取 v1 元数据的同一文件句柄绑定，避免路径换主时误释放他人锁。
struct LockedStorageFile {
    file: File,
    #[cfg(windows)]
    overlapped: windows_sys::Win32::System::IO::OVERLAPPED,
}

/// 只区分锁竞争与系统调用失败，让调用方保留锁文件并给出可判定错误。
enum AdvisoryLockError {
    WouldBlock,
    Io(io::Error),
}

impl LockedStorageFile {
    /// Unix 使用 advisory flock；Windows 锁住 EOF 后的 sentinel 字节以保留旧 reader 的正文读取能力。
    /// 统一的文件锁语义让调用方可跨平台沿用同一所有权与错误分类。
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
            // SAFETY: OVERLAPPED 在同步锁期间保持有效，范围固定在 EOF 后的一个字节。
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

    /// 仅开放给锁内 metadata 与路径身份校验读取，不转移 OS 锁所有权。
    fn as_file(&self) -> &File {
        &self.file
    }

    /// 保持读取位置修改作用于锁句柄本身，避免 Windows 另开句柄触发锁区读冲突。
    fn as_file_mut(&mut self) -> &mut File {
        &mut self.file
    }
}

impl Drop for LockedStorageFile {
    /// Windows 显式释放 sentinel 锁；失败时记录安全诊断，随后关闭句柄仍由系统回收锁。
    fn drop(&mut self) {
        #[cfg(windows)]
        {
            use std::os::windows::io::AsRawHandle;

            use windows_sys::Win32::Storage::FileSystem::UnlockFileEx;

            // SAFETY: `overlapped` 与申请锁时相同，句柄仍然打开且锁只覆盖该字节。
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

/// 比较当前路径句柄与已锁句柄的文件身份；路径缺失或换主时调用方不得删除目录项。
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

/// Unix 通过仍然打开的句柄比较设备与 inode，避免仅依赖可复用路径名。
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

/// Windows 使用 128 位 FileIdInfo 比较两个仍打开的句柄，不在锁定句柄上二次读取。
#[cfg(windows)]
fn same_file_object(left: &File, right: &File) -> io::Result<bool> {
    /// 读取 Windows 128 位文件身份，避免复用 64 位 index 产生误判。
    fn file_identity(file: &File) -> io::Result<(u64, [u8; 16])> {
        use std::os::windows::io::AsRawHandle;

        use windows_sys::Win32::Storage::FileSystem::{
            FILE_ID_INFO, FileIdInfo, GetFileInformationByHandleEx,
        };

        let mut info = FILE_ID_INFO::default();
        // SAFETY: `info` 是足够大的可写 FILE_ID_INFO，句柄在调用期间保持打开。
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

/// 未提供稳定文件身份 API 的目标平台禁止回收，以免把不确定性变成误删除。
#[cfg(not(any(unix, windows)))]
fn same_file_object(_left: &File, _right: &File) -> io::Result<bool> {
    Err(io::Error::new(
        ErrorKind::Unsupported,
        "stable file identity is unavailable on this platform",
    ))
}

/// 已写好同目录 staging 文件提交时使用的原子操作；覆盖与新建语义由调用方显式选择。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CommitMode {
    /// 安装同目录内容 staging；提交前同步 staging，目标已存在时不覆盖。
    CreateNew,
    /// 用同目录内容 staging 原子替换现有普通文件；保留目标已有权限。
    ReplaceExisting,
    /// 移动既有文件或目录；仅变更目录项，不打开文件、不刷新内容或更改源属性。
    MoveNoReplace,
    /// 提交本机生成的普通文件 staging；可跨父目录但由系统拒绝跨卷移动，先同步内容。
    MoveStagedNoReplace,
}

/// 提交失败可能发生在系统替换调用或目录同步阶段，未知结果要求调用方回读再决定。
#[derive(Debug)]
pub enum AtomicCommitError {
    NotCommitted(io::Error),
    CommitUnknown(io::Error),
}

impl std::fmt::Display for AtomicCommitError {
    /// 公开摘要不含路径；调用方可单独检查 source 和失败阶段。
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(match self {
            Self::NotCommitted(_) => "原子提交未完成",
            Self::CommitUnknown(_) => "原子提交结果未知",
        })
    }
}

impl std::error::Error for AtomicCommitError {
    /// 保留平台错误供内部诊断，不通过 Display 回显目标路径。
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::NotCommitted(error) | Self::CommitUnknown(error) => Some(error),
        }
    }
}

/// 提交内容 staging 或移动既有路径；只有显式 staging 模式会同步文件内容，避免改写用户原件属性。
///
/// @author kongweiguang
pub fn commit_staged_file(
    source: &Path,
    destination: &Path,
    mode: CommitMode,
) -> Result<(), AtomicCommitError> {
    #[cfg(windows)]
    {
        // 在系统提交 API 前验证 Win32 路径表示；相对路径只做词法绝对化，目标可尚不存在。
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

/// 提交并允许针对 ReplaceFileW 1175 的一次窄重试。
///
/// 1175 表示系统替换调用未完成且双方文件名保留；只有 Windows 的 ReplaceExisting 出现
/// `CommitUnknown` 1175 时才短暂等待，复核 staging 仍是指定字节并让调用方重新确认 CAS，
/// 然后最多再提交一次。等待后的任何 I/O 失败、取消或复核拒绝都返回首个未知结果，
/// 由调用方按未知回读，绝不升级为确定未提交或新的成功。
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

/// 把 1175 门禁、等待和二次提交拆成可注入实现，便于用故障注入验证只有一次重试且不改分类。
///
/// 顺序固定为：首次提交 -> 识别精确 1175 -> 等待 -> 复核 staging -> 调用方 CAS 复核 -> 二次提交。
/// 任何前置复核失败都直接返回首个未知错误，不给真实冲突或未确认状态制造覆盖机会。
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
    // 等待可能给外部进程留下改动窗口，必须在二次提交前紧贴复核全部 CAS 输入。
    if !staging_still_matches(source, expected_staged) || !revalidate() {
        return first;
    }
    // 只有二次提交给出确定成功才升级结果；任何再次失败都保留首个 1175 未知，
    // 尤其不能把二次提交前的 NotCommitted 当成整体未提交而抹掉首次未知。
    match commit(source, destination, mode) {
        Ok(()) => Ok(()),
        Err(_) => first,
    }
}

/// 只把精确的 ReplaceFileW 1175 视为可重试；其他错误码、模式以及确定未提交都保持原分类。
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

/// 复核 staging 仍是普通文件，且限定读取 expected 长度加一字节以确认内容完全相等。
///
/// 先验证普通文件路径约束，再协商式读取：超出 expected 说明文件已被替换或追加，
/// 不足、读取错误或类型变化都视为无法确认，避免把元数据检查与内容检查之间的变化当成功。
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

/// 1175 通常来自目标文件的短暂句柄占用；借助目标父目录的等待槽位做单次有界等待，
/// 本进程释锁时可提前唤醒，外部杀毒/索引器占锁时最多等待 50ms，避免无限阻塞。
///
/// 约束：此函数仅在同步阻塞 I/O（`spawn_blocking` 或启动阶段）的 Windows 1175 重试分支调用，
/// 不得在异步 Tokio worker 线程直接调用。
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

/// 删除已由调用方校验并持锁的普通文件；Unix 父目录同步失败按提交结果未知返回。
pub(crate) fn remove_file_with_parent_sync(path: &Path) -> Result<(), AtomicCommitError> {
    remove_file_with_parent_sync_using(path, |parent| sync_commit_directories(None, Some(parent)))
}

/// 把 unlink 和目录同步拆开，使恢复调用方能区分未删除与删除后耐久性未知。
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

/// 在内容提交前同步 staging；Windows 临时清除只读属性以取得写句柄，并在同步后恢复原 Permissions。
/// 该标准库调用只存在于 Windows 条件分支，避免对 Unix 权限语义作无关调整。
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
            // 只在 Windows 暂时清除自有 staging 的只读位，随后仍恢复完整原 Permissions。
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
    /// 同时暴露 flush 和属性恢复的 OS 分类，避免把只读 stage 留下的次生故障隐藏。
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
    /// 保留导致提交不继续的 flush 错误，恢复失败的 OS 分类已包含在摘要中。
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.sync_error)
    }
}

/// 替换时复用旧文件权限位，避免用临时文件的默认权限意外放宽秘密配置。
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

/// Unix 目录项同步失败发生在 rename 已成功之后，因此报告 commit-unknown 供调用方回读。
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

/// Windows ReplaceFileW 对错误后的文件状态不作强承诺，因此系统替换失败需作为未知结果回读。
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

/// 用操作系统原语完成同卷 no-clobber 重命名，禁止 check-then-rename 覆盖竞态文件。
///
/// @author kongweiguang
fn rename_no_replace(source: &Path, destination: &Path) -> io::Result<()> {
    #[cfg(windows)]
    {
        use windows_sys::Win32::Storage::FileSystem::{MOVEFILE_WRITE_THROUGH, MoveFileExW};

        let source = windows_api_path(source)?;
        let destination = windows_api_path(destination)?;
        // SAFETY: `source` 与 `destination` 均为本函数内校验并附加 NUL 结尾的 UTF-16 缓冲区，
        // 生命周期覆盖整个 MoveFileExW 调用；未传 REPLACE_EXISTING，目标已存在时由系统原子拒绝。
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
        // SAFETY: `source` 与 `destination` 均为有效的 NUL 结尾 CString 且在调用期间存活；
        // `AT_FDCWD` 与 `RENAME_NOREPLACE` 为合法常量，检查与移动由单个内核调用完成。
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
        // SAFETY: `source` 与 `destination` 均为有效的 NUL 结尾 CString 且在调用期间存活；
        // `renamex_np(RENAME_EXCL)` 是 macOS 的原子 no-clobber rename。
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

/// Unix 同目录 rename 原子替换；Windows ReplaceFileW 保留目标 DACL 和安全属性。
/// Windows 替换失败时先保存系统错误，只记录不含路径与数据的诊断并维持既有提交分类。
///
/// @author kongweiguang
fn replace_existing_file(source: &Path, destination: &Path) -> io::Result<()> {
    #[cfg(windows)]
    {
        use windows_sys::Win32::Storage::FileSystem::ReplaceFileW;

        let destination = windows_api_path(destination)?;
        let source = windows_api_path(source)?;
        // SAFETY: `destination` 与 `source` 均为校验并附加 NUL 结尾的 UTF-16 缓冲区，在调用期间保持有效；
        // 备份与保留参数按 Win32 文档传 null。ReplaceFileW 保留目标 ACL；source 已在同目录完成写入与同步。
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

/// 把盘符、UNC 或相对路径转换成 Win32 扩展长度形式，保留已扩展路径且拒绝 NUL。
///
/// 目标经常尚未创建，故只规范分隔符和命名空间前缀；不 canonicalize、解析或替换实际路径项。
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
        // 仅词法补成绝对路径；canonicalize 会要求目标存在，且会改变链接别名语义。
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
