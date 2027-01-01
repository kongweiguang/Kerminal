//! HTTP(S) directories can be configured accordingly, with caching functionality based on source, and atomic commits also available.
//! @author kongweiguang

use async_trait::async_trait;
use kerminal_core::{
    AppError, AppResult,
    extensions::{
        CatalogIdentity, CatalogSnapshot, CatalogSource, DEFAULT_PLUGIN_CATALOG_URL, PluginCatalog,
    },
};
use reqwest::{Client, redirect};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeSet, HashMap},
    fs,
    io::{Read, Write},
    path::{Path, PathBuf},
    sync::{Arc, Mutex, OnceLock, RwLock},
    time::Duration,
};
use tokio_util::sync::CancellationToken;

use kerminal_storage::plugin_store::layout;
use kerminal_storage::storage::{
    AtomicCommitError, CommitMode, StorageCoordinator, commit_staged_file,
};

/// The official address uses a fixed cache name, ensuring that the old signature cache can still be accessed after the upgrade.
const OFFICIAL_CACHE_FILE: &str = "official.json";
const MAX_CATALOG: usize = 4 * 1024 * 1024;
const MAX_ICON_BYTES: usize = 2 * 1024 * 1024;
const MAX_ICON_CACHE_ENTRIES: usize = 64;
/// The old signature cache may still contain up to 16 KiB of signatures. This is only applicable for read operations; new writes no longer generate any signatures.
const MAX_SIGNATURE: usize = 16 * 1024;
const MAX_SOURCE_ID: usize = 128;
const MAX_SOURCE_URL: usize = 2048;

/// The directory source snapshot binds the normalized address with the cache file.
///
/// At the beginning of each asynchronous operation, a snapshot is cloned. Subsequent network
/// operations, parsing, and submission only use this snapshot. During runtime, the source of the
/// data is only changed to replace the next snapshot in the shared state. This means that any
/// updates that are already in transit will not be written into the new source’s cache, and the
/// confirmation from the old source will not be transferred to the new source.
#[derive(Clone, Debug, Eq, PartialEq)]
struct SourceState {
    /// The standardized version of the actual URL. In cases where no configuration is provided, the URL will be set to the default official address.
    url: String,
    /// The cache file name is derived from the address string. The official address is still represented as `official.json`.
    cache_file: String,
}

impl SourceState {
    /// By default, official sources do not involve URL parsing, thereby avoiding the need to rely on network libraries for such parsing.
    fn official() -> Self {
        Self {
            url: DEFAULT_PLUGIN_CATALOG_URL.to_owned(),
            cache_file: OFFICIAL_CACHE_FILE.to_owned(),
        }
    }

    /// Empty configuration indicates the official default setting. For custom addresses, the shared URL contract should be verified first before generating cache files.
    ///
    /// The cache name uses the SHA-256 hash of the URL, rather than simply concatenating the URL
    /// into the file name. Custom addresses may contain path separators, query strings, or other
    /// complex structures. If the URL is concatenated directly into the file name, it could lead to
    /// issues such as exceeding the cache directory limit or triggering file name restrictions
    /// imposed by the platform. The official address retains `official.json` in its name, so that
    /// it can still access the cached data from before the update.
    fn new(configured: &str) -> AppResult<Self> {
        let configured = configured.trim();
        if configured.is_empty() {
            return Ok(Self::official());
        }
        if configured.len() > MAX_SOURCE_URL {
            return Err(AppError::invalid("插件目录地址过长"));
        }
        let url = kerminal_plugin_protocol::validate_asset_url(configured)
            .map_err(|_| AppError::invalid("插件目录地址无效"))?
            .to_string();
        let cache_file = if url == DEFAULT_PLUGIN_CATALOG_URL {
            OFFICIAL_CACHE_FILE.to_owned()
        } else {
            format!("catalog-{}.json", sha256_hex(url.as_bytes()))
        };
        Ok(Self { url, cache_file })
    }
}

/// The identity anchor point for the loaded directories is used to ensure that the user sees the original files during subsequent installations.
///
/// The definition of identity types is located at the application layer. The infrastructure is only
/// responsible for calculating summaries from the original JSON data and constructing them. In this
/// way, both the interface and installation use cases do not need to rely on this module.
/// Additionally, cross-layer comparisons will not result in two sets of fields drifting
/// independently.
///
/// The summary is based solely on the original JSON data as it was loaded, rather than the struct
/// that was re-serialized. Blank spaces, field order, and other discrepancies that are unknown but
/// still valid are all part of what users see. Re-serialization will eliminate these differences,
/// thereby ensuring that the installation choices still point to the same directory. `source_url`
/// also ensures that the actual source is identified accurately, preventing situations where the
/// same source is used in both sources, thereby avoiding the possibility of using the incorrect
/// source for installation.
fn identity_from_raw(source_url: &str, raw: &str, catalog: &PluginCatalog) -> CatalogIdentity {
    CatalogIdentity::new(
        catalog.source_id.clone(),
        catalog.sequence,
        sha256_hex(raw.as_bytes()),
    )
    .with_source_url(source_url)
}

/// The directory snapshot is returned together with the identity anchor point. Returning only the snapshot would cause the caller to lose information about which version of the original document the user is viewing.
///
/// The identity is stored only in `snapshot.identity`; `identity()` serves as a read-only
/// projection to ensure that the two fields remain synchronized during subsequent modifications.
/// The snapshot already contains the identity, so you can simply clone it during installation.
#[derive(Clone, Debug)]
pub struct VerifiedCatalog {
    pub snapshot: CatalogSnapshot,
}

impl VerifiedCatalog {
    /// The identity anchor point is projected from the snapshot. The caller cannot replace the identity alone, so the snapshot still points to the old original text.
    pub fn identity(&self) -> &CatalogIdentity {
        &self.snapshot.identity
    }
}

/// The original text and the time of extraction are stored in the same atomic file. The old signature field is only retained for compatibility purposes.
///
/// The newly written data no longer generates a signature. Therefore, `signature` uses `Option`
/// instead, and the signature field is omitted during serialization. The cached data from before
/// the upgrade still contains the signature field. After deserialization, this field is simply
/// ignored. There is no need to maintain a separate mechanism for reading data in the old format.
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Cache {
    raw: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    signature: Option<String>,
    fetched_at: u64,
}

/// The cached identity includes information such as the source of the directory, plugin ID, and resource URL. After changing the source, the old icon will no longer be displayed.
type CatalogIconCache = HashMap<(String, String, String), Arc<[u8]>>;

/// Directory port: The source can be switched during operation, but each operation uses the frozen source snapshot at the beginning of the process.
pub struct CatalogClient {
    storage: StorageCoordinator,
    /// The cloned snapshot shares the same source status. The switch only replaces the next snapshot, without interrupting any ongoing operations.
    source: Arc<RwLock<SourceState>>,
    /// The HTTP client is established only when it first captures data from the server. Only when multiple clients clone from the same instance can their connection pools be reused across different calls.
    http: Arc<OnceLock<Client>>,
    icons: Arc<Mutex<CatalogIconCache>>,
}

impl Clone for CatalogClient {
    /// Clones must share the same source status. Otherwise, even after switching the source during installation, the installer will still use the old address.
    ///
    /// The HTTP client also needs to be shared among multiple instances. Creating a connection pool
    /// for each instance means that idle connections from different instances cannot be utilized
    /// simultaneously. This effectively reverts to the situation where each request requires a new
    /// handshake every time.
    fn clone(&self) -> Self {
        Self {
            storage: self.storage.clone(),
            source: Arc::clone(&self.source),
            http: Arc::clone(&self.http),
            icons: Arc::clone(&self.icons),
        }
    }
}

impl CatalogClient {
    /// It is the officially recognized source; the default address is a compile-time constant, thus no further parsing or verification is required.
    pub fn official(storage: StorageCoordinator) -> Self {
        Self {
            storage,
            source: Arc::new(RwLock::new(SourceState::official())),
            http: Arc::new(OnceLock::new()),
            icons: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    /// Configure the port for the assembly directory. Leaving it empty means using the official default value; specifying a custom address will trigger immediate verification.
    ///
    /// Verification failures are reported during the construction phase. This helps prevent invalid addresses from being used in the running state, thereby avoiding issues during the refresh process.
    pub fn new(storage: StorageCoordinator, configured: &str) -> AppResult<Self> {
        let source = SourceState::new(configured)?;
        Ok(Self {
            storage,
            source: Arc::new(RwLock::new(source)),
            http: Arc::new(OnceLock::new()),
            icons: Arc::new(Mutex::new(HashMap::new())),
        })
    }

    /// Combined root entry: During acceptance testing, environment variables can be used to override the directory address. In production builds, read-only settings are used.
    ///
    /// The acceptance criteria still require explicit isolation of the configuration root, to
    /// prevent test addresses from writing to the actual user directories. The public key
    /// environment variables are no longer used; directories are loaded in JSON format. Both custom
    /// and official HTTP sources use the same path for communication.
    pub fn for_runtime(storage: StorageCoordinator, configured: &str) -> AppResult<Self> {
        #[cfg(feature = "acceptance")]
        {
            if let Ok(url) = std::env::var("KERMINAL_PLUGIN_CATALOG_URL") {
                if std::env::var_os("KERMINAL_CONFIG_ROOT").is_none() {
                    return Err(AppError::invalid("插件验收目录不安全"));
                }
                if url.trim().is_empty() {
                    return Err(AppError::invalid("插件验收目录地址为空"));
                }
                return Self::new(storage, &url);
            }
        }
        Self::new(storage, configured)
    }

    /// Read the current source snapshot; lock poisoning indicates that the running state is no longer reliable, and old addresses cannot be used to send requests anymore.
    fn source_snapshot(&self) -> AppResult<SourceState> {
        self.source
            .read()
            .map(|source| source.clone())
            .map_err(|_| AppError::infrastructure("插件目录来源锁不可用"))
    }

    /// Compare whether the current source still contains the same data as when the operation started.
    fn source_unchanged(&self, expected: &SourceState) -> AppResult<bool> {
        Ok(self.source_snapshot()? == *expected)
    }

    /// Create the HTTP client later, ensuring that it remains unique throughout the process.
    ///
    /// The client configuration is static (connection timeout, entire request timeout, hop-by-hop
    /// redirection verification), and it has nothing to do with the source of the directory. If
    /// `Client` is created every time a request is made, the connection pool will be discarded
    /// along with the instance. Every time the README is refreshed or read, a new TCP/TLS handshake
    /// is required. Therefore, the construction is delayed until the first actual request is sent.
    /// This approach prevents the official default setup from relying on the network stack during
    /// startup, and also ensures that construction failures are only exposed when the network is
    /// needed.
    ///
    /// Use `OnceLock` instead of the construction phase field `official()`. If an error occurs
    /// during construction, the upper-level components will be forced to modify their signatures.
    /// After a delay of `fetch`, the request will still be sent using the original `AppError` path.
    /// If construction fails, no cache is retained; the next request will attempt again. For
    /// concurrent calls, the instance that was written first will be retained, to avoid splitting
    /// the connection pool.
    fn http_client(&self) -> AppResult<Client> {
        if let Some(client) = self.http.get() {
            return Ok(client.clone());
        }
        kerminal_storage::ensure_rustls_ring_provider();
        let client = Client::builder()
            .connect_timeout(Duration::from_secs(10))
            .timeout(Duration::from_secs(60))
            .redirect(redirect::Policy::custom(|attempt| {
                if attempt.previous().len() >= 3
                    || kerminal_plugin_protocol::validate_asset_url(attempt.url().as_str()).is_err()
                {
                    attempt.stop()
                } else {
                    attempt.follow()
                }
            }))
            .build()
            .map_err(|e| AppError::infrastructure_with_source("创建插件网络客户端失败", e))?;
        Ok(self.http.get_or_init(|| client).clone())
    }

    /// Redirects one by one for verification, limits the size of each response, and cancels the response during waiting periods.
    ///
    /// Allowlist, README, and asset sharing `validate_asset_url` Syntax contract: Allows HTTP(S),
    /// local area network, loopback, and non-default ports. Rejects userinfo, fragment, ambiguous
    /// original text, and port 0. No longer maintains the GitHub host allowlist; custom sources
    /// follow the same rules as official sources.
    ///
    /// The order of URL verification before the request, client-side construction, cancellation,
    /// and sending remains unchanged: Invalid addresses will still be returned before network
    /// errors occur, and client-side construction failures will still be exposed before the request
    /// is initiated.
    async fn fetch(
        &self,
        url: &str,
        maximum: usize,
        cancellation: &CancellationToken,
    ) -> AppResult<String> {
        let bytes = self.fetch_bytes(url, maximum, cancellation).await?;
        String::from_utf8(bytes).map_err(|_| AppError::invalid("插件目录编码无效"))
    }

    /// Both byte and text downloads use the same URL, cancel options, and size restrictions, preventing icons from bypassing the directory security boundaries.
    async fn fetch_bytes(
        &self,
        url: &str,
        maximum: usize,
        cancellation: &CancellationToken,
    ) -> AppResult<Vec<u8>> {
        if kerminal_plugin_protocol::validate_asset_url(url).is_err() {
            return Err(AppError::invalid("插件目录地址无效"));
        }
        let client = self.http_client()?;
        let mut response = tokio::select! {
            _ = cancellation.cancelled() => return Err(AppError::cancelled("插件目录刷新已取消")),
            result = client.get(url).send() => result.map_err(|e| AppError::infrastructure_with_source("获取插件目录失败", e))?,
        };
        if !response.status().is_success()
            || response
                .content_length()
                .is_some_and(|n| n > maximum as u64)
        {
            return Err(AppError::invalid("插件目录响应无效"));
        }
        let mut bytes = Vec::new();
        loop {
            let chunk = tokio::select! {
                _ = cancellation.cancelled() => return Err(AppError::cancelled("插件目录刷新已取消")),
                result = response.chunk() => result.map_err(|e| AppError::infrastructure_with_source("读取插件目录失败", e))?,
            };
            let Some(chunk) = chunk else {
                break;
            };
            if chunk.len() > maximum.saturating_sub(bytes.len()) {
                return Err(AppError::invalid("插件目录超过限额"));
            }
            bytes.extend_from_slice(&chunk);
        }
        Ok(bytes)
    }

    /// Read-back the old cache within the shared storage lock and perform atomic submission. Before
    /// submission, close the temporary write handle to prevent Windows from replacing it with its
    /// own handle. Unknown submissions retain temporary bytes for read-back verification. Only
    /// those failures that have not been submitted are cleared.
    ///
    /// The old cache only performs readability checks; it no longer compares sequences. `sequence`
    /// represents identity metadata, and there is no need for manual incrementing of this value.
    /// New content within the same sequence must also be able to refresh the cache. However, if the
    /// old cache becomes corrupted, an error should be returned instead of the data being
    /// overwritten. Otherwise, the user’s original evidence will be silently erased during the
    /// refresh process.
    ///
    /// During the synchronous disk submission phase, it is impossible to respond to cancellations.
    /// Once a submission has been made using this function, even if the caller cancels the
    /// operation later, a successful new cache must be returned. There should be no situation where
    /// the system claims that nothing was submitted or discards any written results.
    fn persist(&self, source: &SourceState, cache: &Cache) -> AppResult<VerifiedCatalog> {
        let incoming = parse_catalog(&cache.raw)?;
        let _guard = self
            .storage
            .lock()
            .map_err(|e| AppError::infrastructure_with_source("插件目录存储锁不可用", e))?;
        let directory = cache_directory(self.storage.root(), true)?;
        let path = directory.join(&source.cache_file);
        if let Some(previous) = self.read_cache_at(&path)? {
            // The old cache must still be accessible and resolvable. If it becomes damaged, the original file should be retained, allowing users to see the actual issue.
            parse_catalog(&previous.raw)?;
        }
        let mut temporary = tempfile::NamedTempFile::new_in(&directory)
            .map_err(|e| AppError::infrastructure_with_source("创建目录缓存失败", e))?;
        serde_json::to_writer(&mut temporary, cache)
            .map_err(|e| AppError::infrastructure_with_source("编码目录缓存失败", e))?;
        temporary
            .flush()
            .and_then(|_| temporary.as_file().sync_all())
            .map_err(|e| AppError::infrastructure_with_source("同步目录缓存失败", e))?;
        let temporary = temporary
            .into_temp_path()
            .keep()
            .map_err(|e| AppError::infrastructure_with_source("准备目录缓存提交失败", e))?;
        let mode = if path.exists() {
            CommitMode::ReplaceExisting
        } else {
            CommitMode::CreateNew
        };
        commit_staged_file(&temporary, &path, mode).map_err(|e| match e {
            AtomicCommitError::NotCommitted(_) => {
                if let Err(cleanup) = fs::remove_file(&temporary)
                    && cleanup.kind() != std::io::ErrorKind::NotFound
                {
                    tracing::warn!(
                        event = "catalog_staging_cleanup_failed",
                        error_kind = ?cleanup.kind(),
                        raw_os_error = cleanup.raw_os_error(),
                    );
                }
                AppError::infrastructure_with_source("目录缓存提交失败", e)
            }
            AtomicCommitError::CommitUnknown(_) => {
                AppError::outcome_unknown_with_source("目录缓存提交结果未知", e)
            }
        })?;
        Ok(VerifiedCatalog {
            snapshot: CatalogSnapshot {
                identity: identity_from_raw(&source.url, &cache.raw, &incoming),
                catalog: incoming,
                stale: false,
                fetched_at: cache.fetched_at,
            },
        })
    }

    /// The cache is a bounded, ordinary file. It should be avoided by not following the links within the directory.
    fn read_cache_at(&self, path: &Path) -> AppResult<Option<Cache>> {
        let metadata = match fs::symlink_metadata(path) {
            Ok(m) => m,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(AppError::infrastructure_with_source("读取目录缓存失败", e)),
        };
        if !safe_metadata(&metadata)
            || !metadata.is_file()
            || metadata.len() > (MAX_CATALOG * 6 + MAX_SIGNATURE * 6 + 65536) as u64
        {
            return Err(AppError::invalid("插件目录缓存不安全"));
        }
        let mut bytes = Vec::new();
        fs::File::open(path)
            .and_then(|f| {
                f.take((MAX_CATALOG * 6 + MAX_SIGNATURE * 6 + 65537) as u64)
                    .read_to_end(&mut bytes)
            })
            .map_err(|e| AppError::infrastructure_with_source("读取目录缓存失败", e))?;
        let cache =
            serde_json::from_slice(&bytes).map_err(|_| AppError::invalid("插件目录缓存损坏"))?;
        Ok(Some(cache))
    }

    /// Synchronously read data from the specified cache source. The caller has already frozen the source, so it is not possible to read the shared state again here.
    fn read_verified_sync(&self, source: &SourceState) -> AppResult<Option<VerifiedCatalog>> {
        let _guard = self
            .storage
            .lock()
            .map_err(|e| AppError::infrastructure_with_source("插件目录存储锁不可用", e))?;
        let directory = match cache_directory(self.storage.root(), false) {
            Ok(p) => p,
            Err(AppError::Infrastructure {
                source: Some(ref e),
                ..
            }) if e
                .downcast_ref::<std::io::Error>()
                .is_some_and(|e| e.kind() == std::io::ErrorKind::NotFound) =>
            {
                return Ok(None);
            }
            Err(e) => return Err(e),
        };
        self.read_cache_at(&directory.join(&source.cache_file))?
            .map(|cache| {
                parse_catalog(&cache.raw).map(|catalog| VerifiedCatalog {
                    snapshot: CatalogSnapshot {
                        identity: identity_from_raw(&source.url, &cache.raw, &catalog),
                        catalog,
                        stale: false,
                        fetched_at: cache.fetched_at,
                    },
                })
            })
            .transpose()
    }

    /// Cache reads are performed by blocking threads, thereby avoiding the need for large-scale directory parsing to be executed asynchronously.
    async fn read_verified(&self, source: &SourceState) -> AppResult<Option<VerifiedCatalog>> {
        let this = self.clone();
        let source = source.clone();
        tokio::task::spawn_blocking(move || this.read_verified_sync(&source))
            .await
            .map_err(|e| AppError::infrastructure_with_source("读取目录缓存任务失败", e))?
    }
}

/// When the task becomes disconnected, it should still report an unknown result. It must never be treated as a normal failure and should be rolled back to the fallback state.
///
/// The read-back operation is executed in `spawn_blocking`; failure to join indicates that the
/// caller cannot obtain the result. It’s possible that the task continues to write to disk even
/// after the atomic commit has completed, or the blocking task may still be ongoing when the join
/// attempt is abandoned. Neither of these scenarios can prove that the commit did not occur. If it
/// is treated as a common infrastructure error and the stale fallback mechanism is triggered, the
/// "unknown commit result" will be disguised as a confirmed failure, and the old cache will be
/// returned. The caller may then retry or clean up the already committed state. The
/// `OutcomeUnknown` category retains `JoinError` as the source error, requiring the orchestration
/// layer to perform a read-back check first. This aligns with the unknown commit contract of the
/// shared storage layer. The cancel operation does not involve any writes; it is determined by the
/// orchestration layer itself.
fn persist_result_lost(join: tokio::task::JoinError) -> AppError {
    AppError::outcome_unknown_with_source("目录缓存提交任务失联", join)
}

/// The verification of the directory structure has nothing to do with the old signature. It only checks aspects such as the schema, source identifier, maximum number of entries, and asset integrity.
///
/// For custom sources, it is only necessary to provide a non-empty and bounded `source_id`; it will
/// not be compared with fixed tracks. `sequence` is only used as identity metadata and does not
/// require manual incrementing. Assets and README addresses follow the same shared URL contract,
/// allowing use on local networks, loopback addresses, and non-default ports. Ports 0, userinfo,
/// fragment, and other ambiguous ports are not allowed.
fn parse_catalog(raw: &str) -> AppResult<PluginCatalog> {
    if raw.len() > MAX_CATALOG {
        return Err(AppError::invalid("插件目录超过限额"));
    }
    let catalog: PluginCatalog =
        serde_json::from_str(raw).map_err(|_| AppError::invalid("插件目录格式无效"))?;
    if catalog.schema != 1 || !valid_source_id(&catalog.source_id) || catalog.plugins.len() > 4096 {
        return Err(AppError::invalid("插件目录来源或版本无效"));
    }
    let mut ids = BTreeSet::new();
    for plugin in &catalog.plugins {
        if !ids.insert(plugin.id.clone())
            || plugin.versions.len() > 1024
            || plugin.publisher != plugin.id.as_str().split('.').next().unwrap_or_default()
        {
            return Err(AppError::invalid("插件目录条目重复或超限"));
        }
        if let Some(readme) = &plugin.readme_url
            && kerminal_plugin_protocol::validate_asset_url(readme).is_err()
        {
            return Err(AppError::invalid("插件目录资产无效"));
        }
        let mut versions = BTreeSet::new();
        for version in &plugin.versions {
            if !versions.insert(version.version.clone())
                || version.assets.is_empty()
                || version.assets.len() > 7
                || (version.api.len() > 256 || node_semver::Range::parse(&version.api).is_err())
            {
                return Err(AppError::invalid("插件目录版本重复或超限"));
            }
            let mut platforms = BTreeSet::new();
            if version.assets.len() > 1
                && version
                    .assets
                    .iter()
                    .any(|asset| asset.platform == kerminal_plugin_protocol::Platform::Any)
            {
                return Err(AppError::invalid("插件目录平台资产冲突"));
            }
            for asset in &version.assets {
                if !platforms.insert(asset.platform)
                    || kerminal_plugin_protocol::validate_asset_url(&asset.url).is_err()
                    || asset.size == 0
                    || asset.sha256.len() != 64
                    || !asset.sha256.bytes().all(|b| b.is_ascii_hexdigit())
                {
                    return Err(AppError::invalid("插件目录资产无效"));
                }
            }
        }
    }
    Ok(catalog)
}

/// The source identifier only performs bounded non-empty checks. Users are allowed to use their own naming conventions for sources that require such checks.
///
/// It does not participate in the process of combining cache file names or paths, so there is no
/// need to restrict it to ASCII identifiers. It only rejects empty strings, control characters, and
/// overly long values. This helps prevent the use of identity fields to hide content or create
/// unnecessary large cache sizes.
fn valid_source_id(value: &str) -> bool {
    !value.trim().is_empty() && value.len() <= MAX_SOURCE_ID && !value.chars().any(char::is_control)
}

/// Each cache directory rejects links and Windows redirection points, preventing writes from
/// escaping the configuration root. The directory names are derived from shared layout constants to
/// avoid inconsistencies in spelling when migrating pre-checks and cache writes for the same
/// product directory.
fn cache_directory(root: &Path, create: bool) -> AppResult<PathBuf> {
    let mut path = root.to_path_buf();
    for name in [layout::PLUGINS_DIRECTORY, layout::CATALOG_CACHE_DIRECTORY] {
        path.push(name);
        if create {
            match fs::create_dir(&path) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(e) => {
                    return Err(AppError::infrastructure_with_source(
                        "创建插件目录缓存失败",
                        e,
                    ));
                }
            }
        }
        let metadata = fs::symlink_metadata(&path)
            .map_err(|e| AppError::infrastructure_with_source("读取插件目录缓存失败", e))?;
        if !metadata.is_dir() || !safe_metadata(&metadata) {
            return Err(AppError::invalid("插件目录缓存路径不安全"));
        }
    }
    Ok(path)
}

/// The directory identity summary should use lowercase hexadecimal SHA-256 format. During subsequent installations, only this stable encoding will be used for comparison purposes.
///
/// Use fully qualified trait calls to avoid bringing the `Digest` name into the module’s scope.
/// Also, include the signature traits from blake2 in the tests. Coexistence of traits with the same
/// name can lead to complex dependencies during method resolution.
fn sha256_hex(bytes: &[u8]) -> String {
    <sha2::Sha256 as sha2::Digest>::digest(bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// Windows Junction points are also considered unreliable resolvers.
fn safe_metadata(metadata: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        !metadata.file_type().is_symlink() && metadata.file_attributes() & 0x400 == 0
    }
    #[cfg(not(windows))]
    {
        !metadata.file_type().is_symlink()
    }
}

#[async_trait]
impl CatalogSource for CatalogClient {
    /// The failure of the icon does not affect the extended list, but canceling and switching sources must prevent old results from appearing on the interface.
    async fn icon(
        &self,
        id: &kerminal_core::model::plugins::PluginId,
        cancellation: CancellationToken,
    ) -> AppResult<Option<Arc<[u8]>>> {
        if cancellation.is_cancelled() {
            return Err(AppError::cancelled("插件图标读取已取消"));
        }
        let source = self.source_snapshot()?;
        let snapshot = self.read_verified(&source).await;
        if !self.source_unchanged(&source)? {
            return Err(AppError::conflict("插件目录来源已切换，请重新刷新"));
        }
        if cancellation.is_cancelled() {
            return Err(AppError::cancelled("插件图标读取已取消"));
        }
        let snapshot = match snapshot {
            Ok(Some(snapshot)) => snapshot,
            Ok(None) => return Err(AppError::not_found("插件目录尚未加载")),
            Err(_) => return Ok(None),
        };
        let plugin = snapshot
            .snapshot
            .catalog
            .plugins
            .iter()
            .find(|plugin| &plugin.id == id)
            .ok_or_else(|| AppError::not_found("插件目录条目不存在"))?;
        let Some(url) = &plugin.icon_url else {
            return Ok(None);
        };
        let key = (source.url.clone(), id.as_str().to_owned(), url.clone());
        let cached = self
            .icons
            .lock()
            .ok()
            .and_then(|icons| icons.get(&key).cloned());
        if let Some(icon) = cached {
            if !self.source_unchanged(&source)? {
                return Err(AppError::conflict("插件目录来源已切换，请重新刷新"));
            }
            return Ok(Some(icon));
        }
        let result = self.fetch_bytes(url, MAX_ICON_BYTES, &cancellation).await;
        if !self.source_unchanged(&source)? {
            return Err(AppError::conflict("插件目录来源已切换，请重新刷新"));
        }
        if cancellation.is_cancelled() {
            return Err(AppError::cancelled("插件图标读取已取消"));
        }
        let bytes = match result {
            Ok(bytes) if valid_catalog_svg(&bytes) => bytes,
            Err(error @ AppError::Cancelled { .. }) => return Err(error),
            _ => return Ok(None),
        };
        let icon: Arc<[u8]> = Arc::from(bytes);
        if let Ok(mut icons) = self.icons.lock() {
            if icons.len() >= MAX_ICON_CACHE_ENTRIES
                && let Some(evicted) = icons.keys().next().cloned()
            {
                icons.remove(&evicted);
            }
            icons.insert(key, Arc::clone(&icon));
        }
        Ok(Some(icon))
    }

    /// Return the actual source address. In case of lock poisoning, it is recommended to use the official default value to prevent the interface from receiving an empty address.
    fn source_url(&self) -> String {
        self.source
            .read()
            .map(|source| source.url.clone())
            .unwrap_or_else(|_| DEFAULT_PLUGIN_CATALOG_URL.to_owned())
    }

    /// First, perform verification, then make atomic replacements. If the attempt fails, retain the old configuration to prevent the interface from treating invalid configurations as applied ones.
    fn set_source_url(&self, source_url: &str) -> AppResult<()> {
        let next = SourceState::new(source_url)?;
        let mut current = self
            .source
            .write()
            .map_err(|_| AppError::infrastructure("插件目录来源锁不可用"))?;
        *current = next;
        Ok(())
    }

    /// When cache corruption occurs, the actual error message is returned instead of silently overwriting it and installing a new version of the application.
    async fn cached(&self) -> AppResult<Option<CatalogSnapshot>> {
        Ok(self
            .cached_verified()
            .await?
            .map(|verified| verified.snapshot))
    }

    /// README: The address is provided by the current directory. Reading the text still requires restrictions regarding redirection and size limitations.
    async fn readme(
        &self,
        id: &kerminal_core::model::plugins::PluginId,
        cancellation: CancellationToken,
    ) -> AppResult<Option<String>> {
        // First, freeze the source file, then read from the cache. After changing the source, you cannot continue using the README file located in the old directory.
        let source = self.source_snapshot()?;
        let snapshot = self.read_verified(&source).await;
        // During the cache retrieval process, the source may have changed. The “no cache”, “no
        // entries”, or “no README” status of the old source is merely a reflection of the past
        // situation; it cannot be used as a representation of the current source’s results. It’s
        // advisable to verify the source first before checking the specific entries, thereby
        // avoiding unnecessary network requests due to outdated README URLs from the old source.
        // The verification process will still be performed after the download is completed,
        // ensuring that any changes made during the download period are reflected in the final
        // result.
        if !self.source_unchanged(&source)? {
            return Err(AppError::conflict("插件目录来源已切换，请重新刷新"));
        }
        let snapshot = snapshot?.ok_or_else(|| AppError::not_found("插件目录尚未加载"))?;
        let plugin = snapshot
            .snapshot
            .catalog
            .plugins
            .iter()
            .find(|plugin| &plugin.id == id)
            .ok_or_else(|| AppError::not_found("插件目录条目不存在"))?;
        match &plugin.readme_url {
            Some(url) => {
                let body = self.fetch(url, 1024 * 1024, &cancellation).await?;
                // When the source is changed during the download process, the old README file will not be displayed as part of the current directory content.
                if !self.source_unchanged(&source)? {
                    return Err(AppError::conflict("插件目录来源已切换，请重新刷新"));
                }
                Ok(Some(body))
            }
            None => Ok(None),
        }
    }

    /// If the download is successful, the original cache will be replaced. If there is a failure, the system will return to the old cache from the previous source.
    async fn refresh(&self, cancellation: CancellationToken) -> AppResult<CatalogSnapshot> {
        Ok(self.refresh_verified(cancellation).await?.snapshot)
    }
}

/// Only accepts UTF-8 content with a defined SVG document boundary, to avoid sending incorrect
/// pages to the icon renderer. Verify the external SVG bytes to prevent damaged files or non-SVG
/// HTML pages from being processed as icons in the rendering layer.
///
/// @author kongweiguang
pub(super) fn valid_catalog_svg(bytes: &[u8]) -> bool {
    let Ok(text) = std::str::from_utf8(bytes) else {
        return false;
    };
    let text = text.trim().trim_start_matches('﻿').trim();
    let lower = text.to_ascii_lowercase();
    (lower.starts_with("<svg") || lower.starts_with("<?xml"))
        && lower.contains("<svg")
        && lower.contains("</svg>")
        && !lower.contains("<html")
}

impl CatalogClient {
    /// Read the current cached content, along with the identity information. When installing frozen versions, it’s necessary to verify the source, sequence number, and original text summary simultaneously.
    ///
    /// The source is frozen before it enters the blocked read state, and the cache file name also
    /// comes from the same snapshot. Switching the source will not cause this read operation to
    /// misinterpret files from another source.
    pub async fn cached_verified(&self) -> AppResult<Option<VerifiedCatalog>> {
        let source = self.source_snapshot()?;
        let verified = self.read_verified(&source).await?;
        // When the source is switched during reading, the old snapshot cannot replace the current cache result.
        if !self.source_unchanged(&source)? {
            return Err(AppError::conflict("插件目录来源已切换，请重新刷新"));
        }
        Ok(verified)
    }

    /// Read the current source cache again based on the identity anchor point defined by the caller. If there is any inconsistency, a clear indication of the conflict will be provided.
    ///
    /// For installation and binding purposes, this entry should be reused directly. After
    /// confirmation by the user, if the source has been changed or the cache has been updated to a
    /// different version of the original file, it’s necessary to reject the current selection.
    /// Instead, the system should silently update the selection based on the ID/version/platform
    /// information in the latest directory. It’s important to compare the sources before reading
    /// the cache, to avoid loading a cache file with the same name as the new source from the old
    /// source.
    pub async fn cached_matching(&self, expected: &CatalogIdentity) -> AppResult<VerifiedCatalog> {
        let source = self.source_snapshot()?;
        if expected.source_url != source.url {
            return Err(AppError::conflict("插件目录来源已切换，请重新确认"));
        }
        let verified = self
            .read_verified(&source)
            .await?
            .ok_or_else(|| AppError::not_found("插件目录缓存不存在"))?;
        // When the source during reading is changed, the confirmation from the old source cannot be continued to be associated with the new source.
        if !self.source_unchanged(&source)? {
            return Err(AppError::conflict("插件目录来源已切换，请重新确认"));
        }
        if verified.identity() != expected {
            return Err(AppError::conflict("插件目录已变化，请重新确认"));
        }
        Ok(verified)
    }

    /// Refresh and return to the identity anchor point; cancel and pass unknown submissions as they are, and only fall back to the same source cache in case of other failures.
    ///
    /// The priority of canceling is defined by explicit checkpoints: before fetch internal, before
    /// normal error fallback, after fallback read completion. When network normal errors and
    /// cancellations are ready simultaneously, cancellation takes precedence; cancellations that
    /// occur during cache reading will also be thrown, and no stale success will be returned.
    /// Before canceling, the cache content remains unchanged due to this refresh operation, so
    /// throwing a cancel without any snapshot is safe.
    ///
    /// The two semantics must not be canceled and rewritten: `persist` returns an "Ok" as it was
    /// originally returned (the commit has occurred, and canceling cannot deny this);
    /// `OutcomeUnknown` throws the result as it was originally done (the commit result is unknown
    /// and must be checked by reading-back, which requires more user intervention than canceling).
    /// Unknown results include situations where the persist task fails (panic or join
    /// interruption): a failure in joining does not prove that the commit did not occur. It must be
    /// reported as OutcomeUnknown instead of being reverted to the cached state. These two branches
    /// are processed before the cancel review and are not affected by subsequent checks.
    ///
    /// When switching sources and refreshing concurrently, requests and submissions from the old
    /// source only use the snapshot frozen at the beginning. After submission is completed, if the
    /// current source has changed, the old snapshot will not be returned to the caller. Instead, it
    /// is required to refresh according to the new source.
    ///
    /// The remaining windows clearly indicate that: any cancels made after the last checkpoint but
    /// before returning to “Ok(stale)” cannot be intercepted anymore. The snapshot returned at this
    /// time will carry `stale = true`, and will never be used to simulate a completed refresh.
    pub async fn refresh_verified(
        &self,
        cancellation: CancellationToken,
    ) -> AppResult<VerifiedCatalog> {
        // First check, then send the request: A canceled refresh should not even attempt to connect
        // to the network. Otherwise, a connection error may occur before the cancelation is
        // reported, and this could be misdiagnosed as a normal failure by subsequent cache
        // fallsbacks, thereby concealing the fact that the user has already canceled the refresh
        // operation.
        if cancellation.is_cancelled() {
            return Err(AppError::cancelled("插件目录刷新已取消"));
        }
        let source = self.source_snapshot()?;
        let result = async {
            let raw = self.fetch(&source.url, MAX_CATALOG, &cancellation).await?;
            if cancellation.is_cancelled() {
                return Err(AppError::cancelled("插件目录刷新已取消"));
            }
            // When the source is changed during the download process, the old content becomes
            // ineffective for display. It’s important to reject the old source before submission,
            // so that the refreshed results from the old source aren’t written to the disk, and
            // thus don’t appear as new source content in the interface.
            if !self.source_unchanged(&source)? {
                return Err(AppError::conflict("插件目录来源已切换，请重新刷新"));
            }
            let fetched_at = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_err(|_| AppError::infrastructure("系统时间无效"))?
                .as_secs();
            let this = self.clone();
            let persist_source = source.clone();
            tokio::task::spawn_blocking(move || {
                this.persist(
                    &persist_source,
                    &Cache {
                        raw,
                        signature: None,
                        fetched_at,
                    },
                )
            })
            // The JoinError only indicates that the caller fails to obtain the result. It does not
            // mean that the submission process itself failed. A task may still be processing after
            // the atomic submission is completed, and the blocking of the task due to a missed join
            // may still lead to further writing to the disk.
            .await
            .map_err(persist_result_lost)?
        }
        .await;
        let verified = self.settle_refresh(&source, &cancellation, result).await?;
        // During the submission or fallback process, the source has been switched. The old snapshot cannot replace the current source result.
        if !self.source_unchanged(&source)? {
            return Err(AppError::conflict("插件目录来源已切换，请重新刷新"));
        }
        Ok(verified)
    }

    /// Final ruling for the fallback: Successfully return the actual results, cancel them if necessary, and only fall back in case of ordinary errors.
    ///
    /// The function extracted from `refresh_verified` into independent functions that can inject
    /// pure results is designed to ensure that testing can reliably drive this set of branches.
    /// End-to-end, only persist can follow the normal path; there is no way to compete for
    /// cancellation after a “success/unknown commit has been generated”. Simply injecting
    /// `AppResult` can cover the combined semantics of each branch.
    ///
    /// The priority order of the three non-fallback branches is deliberately arranged: `Ok` comes
    /// first—when persist returns successfully, the committed changes are considered valid. Even if
    /// cancellation occurs at the same time, these changes cannot be denied. `OutcomeUnknown` and
    /// `Cancelled` are placed before the cancel review process—unknown commits must be read-back
    /// for verification. They cannot be reverted to “stale” or “cancel” status due to subsequent
    /// cancellation checks. Only in case of ordinary errors will fallback be used, and it is up to
    /// the fallback’s own cancellation checkpoints to decide whether to revert to “stale” or
    /// “cancel” status.
    async fn settle_refresh(
        &self,
        source: &SourceState,
        cancellation: &CancellationToken,
        result: AppResult<VerifiedCatalog>,
    ) -> AppResult<VerifiedCatalog> {
        match result {
            // The submit phase does not respond to cancellations: After persist has written the
            // cache to disk and returned a success status, even if the cancellation is requested,
            // the new snapshot must still be returned. It cannot be treated as a failure, leading
            // to cache fallback or claiming that nothing was submitted.
            Ok(verified) => Ok(verified),
            // Cancel and let the unknown submission proceed as it was; unknown submissions take
            // precedence over cancellations. It requires more user read-back verification than a
            // cancelation. Never treat unknown results as cancellations, and ensure they do not
            // fall back into the cache.
            Err(error @ (AppError::Cancelled { .. } | AppError::OutcomeUnknown { .. })) => {
                Err(error)
            }
            Err(error) => self.stale_fallback(source, cancellation, error).await,
        }
    }

    /// The cache fallback for the same source after an ordinary error; canceling the priority over stale success and cache read errors before and after reading.
    ///
    /// Separating it into a separate method is to provide a deterministic entry point for testing:
    /// In end-to-end race conditions, "canceling exactly between an error return and a fallback
    /// read" cannot be reliably injected. In this case, simply calling with the canceled token can
    /// cover the same code path. Both cancel checks before and after the read must be retained: the
    /// former prevents "errors and cancels occurring simultaneously," while the latter prevents
    /// "cancels that arrive during fallback reads." If the cache read itself fails, cancel checks
    /// should still be performed first, to avoid covering up the fact that the user has already
    /// canceled the refresh operation due to a read error.
    async fn stale_fallback(
        &self,
        source: &SourceState,
        cancellation: &CancellationToken,
        error: AppError,
    ) -> AppResult<VerifiedCatalog> {
        self.stale_fallback_with(cancellation, error, self.read_verified(source))
            .await
    }

    /// A fallback solution that supports injecting read futures; a testable kernel for `stale_fallback`.
    ///
    /// The reading is performed by injecting the `future` parameter instead of using a fixed cache
    /// read call. As a result, the test can reliably include both overlapping events: “canceling
    /// during the reading process” and “reading an error/successful response”. In the old
    /// implementation, when a read error occurred and the
    /// ``.await?`` code directly propagated the error, injecting a `future` return value with `Err`
    /// would override the second cancel check before it became the final result, causing the test
    /// to fail. The production path involves passing actual cached reads from the source.
    async fn stale_fallback_with(
        &self,
        cancellation: &CancellationToken,
        error: AppError,
        read: impl std::future::Future<Output = AppResult<Option<VerifiedCatalog>>>,
    ) -> AppResult<VerifiedCatalog> {
        if cancellation.is_cancelled() {
            return Err(AppError::cancelled("插件目录刷新已取消"));
        }
        // Cancel the operation instead of proceeding directly to `?`: When cache read errors and
        // cancellations occur simultaneously during the reading process, it is necessary for the
        // cancel operation to determine what should be returned. The read error should not override
        // the final result.
        let cached = read.await;
        if cancellation.is_cancelled() {
            return Err(AppError::cancelled("插件目录刷新已取消"));
        }
        match cached? {
            Some(mut verified) => {
                verified.snapshot.stale = true;
                Ok(verified)
            }
            None => Err(error),
        }
    }
}

#[cfg(test)]
#[path = "../tests/unit/plugin_catalog.rs"]
mod tests;
