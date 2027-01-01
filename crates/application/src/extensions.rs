//! Boundary between the Extensions page use cases and the catalog/install store.
//! @author kongweiguang

use std::{
    collections::{BTreeMap, BTreeSet},
    path::PathBuf,
    sync::Arc,
};

use async_trait::async_trait;
use kerminal_domain::plugins::{PluginId, PluginInstallStatus, PluginStoreState, PluginVersion};
use kerminal_plugin_protocol::Platform;
use serde::{Deserialize, Serialize};
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

use crate::{AppError, AppResult};

/// The official catalog URL is a product default; the composition root normalizes empty settings to this address.
///
/// It lives in the application layer so settings validation, the composition root, and the UI share one stable constant,
/// avoiding divergence over what an empty value means. Custom sources only replace the runtime address,
/// without changing the catalog JSON structure or the install record format.
///
/// @author kongweiguang
pub const DEFAULT_PLUGIN_CATALOG_URL: &str =
    "https://github.com/kongweiguang/Kerminal-Plugins/releases/download/catalog-v1/catalog.json";

/// The catalog is a read-only projection loaded and validated by the host; its source is the configured catalog URL, not entry declarations.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct PluginCatalog {
    pub schema: u32,
    pub source_id: String,
    pub sequence: u64,
    pub plugins: Vec<CatalogPlugin>,
}

/// Localized copy keeps the catalog original text; the UI picks by current language.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct CatalogPlugin {
    pub id: PluginId,
    pub name: BTreeMap<String, String>,
    pub description: BTreeMap<String, String>,
    pub publisher: String,
    pub categories: Vec<String>,
    pub icon_url: Option<String>,
    pub readme_url: Option<String>,
    pub repository: String,
    pub permissions: Vec<String>,
    pub versions: Vec<CatalogVersion>,
}

/// Versions and assets are bound in the same catalog; the UI must not assemble URLs itself.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct CatalogVersion {
    pub version: PluginVersion,
    pub api: String,
    pub published_at: String,
    pub changelog_url: Option<String>,
    pub assets: Vec<CatalogAsset>,
}

impl CatalogVersion {
    /// Shares npm semver semantics with manifest validation so installable versions are not mis-filtered by the UI.
    pub fn compatible_with(&self, host_api: &str) -> AppResult<bool> {
        let requirement = node_semver::Range::parse(&self.api)
            .map_err(|_| AppError::invalid("插件目录 API 范围无效"))?;
        let version = node_semver::Version::parse(host_api)
            .map_err(|_| AppError::invalid("宿主 API 版本无效"))?;
        Ok(requirement.satisfies(&version))
    }

    /// Platform assets map to sidecar packages; full access is display-only and no longer gates runtime capability.
    pub fn requires_full_access(&self) -> bool {
        self.assets
            .iter()
            .any(|asset| asset.platform != Platform::Any)
    }
}

/// Install progress is reported per phase; completion is proven by the operation receipt, not progress events.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum InstallProgress {
    Preparing,
    Downloading { received: u64, total: u64 },
    Verifying,
    Publishing,
}
/// The progress channel is created by the application layer so the UI does not depend on the runtime implementation.
pub fn install_progress_channel() -> (
    watch::Sender<InstallProgress>,
    watch::Receiver<InstallProgress>,
) {
    watch::channel(InstallProgress::Preparing)
}

/// Digest and size come from catalog declarations; since catalogs are no longer signed, downloaded bytes must still be integrity-checked.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct CatalogAsset {
    pub platform: Platform,
    pub url: String,
    pub sha256: String,
    pub size: u64,
}

/// Catalog identity anchor: source URL, catalog origin, sequence, and raw-byte digest jointly prove which catalog the user saw.
///
/// The digest must be computed over the original bytes as loaded, not a re-serialized struct: field order and whitespace
/// differences are part of the same document the user actually saw, and re-serialization would erase them so a
/// post-confirmation catalog change goes undetected. `source_url` additionally binds the configured catalog URL,
/// preventing a stale confirmation from being reused against a different source that happens to serve identical bytes.
/// The application layer only carries identity; digest computation stays in infrastructure.
///
/// @author kongweiguang
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CatalogIdentity {
    pub source_id: String,
    pub sequence: u64,
    pub raw_sha256: String,
    /// The currently effective catalog URL; written by infrastructure when constructing the identity, the UI only passes it through.
    pub source_url: String,
}

impl CatalogIdentity {
    /// Construct the identity from a load result; the caller must pass the digest of the same load's original bytes, never recompute later.
    ///
    /// The three-parameter constructor is kept so test doubles that do not care about the source URL remain usable; production paths
    /// must additionally call `with_source_url` to bind the actual address, otherwise the installer rejects cross-source confirmations.
    ///
    /// @author kongweiguang
    pub fn new(source_id: impl Into<String>, sequence: u64, raw_sha256: impl Into<String>) -> Self {
        Self {
            source_id: source_id.into(),
            sequence,
            raw_sha256: raw_sha256.into(),
            source_url: String::new(),
        }
    }

    /// Bind the current catalog URL; the address is the source boundary between confirmation and install and cannot be replaced by the UI alone.
    ///
    /// @author kongweiguang
    pub fn with_source_url(mut self, source_url: impl Into<String>) -> Self {
        self.source_url = source_url.into();
        self
    }
}

/// When refresh fails, the previously loaded cache may be shown with a clear notice that the catalog was not updated.
///
/// Snapshot and identity travel together so the UI can freeze "the catalog the user saw" into the confirmation when picking an install target;
/// carrying only the struct would let a refresh race silently swap the package during confirmation.
///
/// @author kongweiguang
#[derive(Clone, Debug)]
pub struct CatalogSnapshot {
    pub catalog: PluginCatalog,
    pub identity: CatalogIdentity,
    pub stale: bool,
    pub fetched_at: u64,
}

/// Install targets carry verifiable identity only; catalog source and download URL are decided by infrastructure.
///
/// `identity` freezes the catalog seen at confirmation time; the installer must re-read the current source cache against it
/// before resolving assets, returning a conflict when the source URL changed, the catalog refreshed to another sequence,
/// or the original bytes differ — forcing the user to re-confirm instead of silently swapping packages.
///
/// @author kongweiguang
#[derive(Clone, Debug)]
pub struct CatalogSelection {
    pub id: PluginId,
    pub version: PluginVersion,
    pub platform: Platform,
    pub identity: CatalogIdentity,
}

/// Icon sources the Extensions page can safely consume.
///
/// The application layer does not depend on GPUI, so it only distinguishes "built-in icon name" from "verified SVG bytes";
/// mapping names to concrete Kit icons and coloring/scaling SVGs is left to the UI. In-package bytes are read by infrastructure
/// against installed records with package validation; the UI thread never touches plugin directories directly.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ExtensionIcon {
    Builtin(String),
    Svg(Arc<[u8]>),
}

/// Distinct operations express user intent only; state transitions are verified by the store against the authoritative snapshot or `.pending/` markers.
///
/// @author kongweiguang
#[derive(Clone, Debug)]
pub enum ExtensionChange {
    Enable(PluginId),
    Disable(PluginId),
    Uninstall(PluginId),
    /// Registered entries whose directory is missing only have their record removed; `data/` and on-disk material are untouched.
    RemoveMissingRecord(PluginId),
}

/// Read-only projection of installed plugins for the Extensions page and acceptance entry, derived jointly from `plugins/*/`, `dev_links`, and `state.toml`.
///
/// @author kongweiguang
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct InstalledPluginView {
    pub version: Option<PluginVersion>,
    pub enabled: bool,
    pub dev_link: bool,
    pub status: PluginInstallStatus,
}

/// Projection of operations waiting in the on-disk `.pending/` directory for reconciliation at next startup.
///
/// @author kongweiguang
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum PendingPluginOperation {
    Install { version: Option<PluginVersion> },
    Update { version: Option<PluginVersion> },
    Remove,
}

/// Authoritative read-only snapshot for the Extensions page and acceptance entry: combines v3 `state.toml`, installed plugins, `.pending/` changes, and orphan data directories.
///
/// @author kongweiguang
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ExtensionsOverview {
    pub state: PluginStoreState,
    pub installed: BTreeMap<PluginId, InstalledPluginView>,
    pub pending: BTreeMap<PluginId, PendingPluginOperation>,
    pub orphan_data: BTreeSet<PluginId>,
}

/// Read-only observation of manually dropped-in plugins; confirmation is bound by fingerprint to the directory content the user actually saw.
///
/// @author kongweiguang
#[derive(Clone, Debug)]
pub struct DropInInspection {
    pub id: PluginId,
    pub version: PluginVersion,
    /// Names keep per-language original text for the UI to choose; empty when the directory is corrupt or the manifest unreadable.
    pub name: BTreeMap<String, String>,
    /// Permissions are descriptive only; full access implied by sidecar is appended by infrastructure.
    pub permissions: Vec<String>,
    /// Content digest of the directory at inspection time; empty when the directory is missing or unreadable, in which case the UI must not confirm.
    pub fingerprint: Option<String>,
    pub enabled: bool,
    /// Report on-disk evidence faithfully; never fake corrupt, missing, or stale runtimes as ready.
    pub status: PluginInstallStatus,
}

/// Preflight results bind the file digest pending confirmation; permission fields are for display only and are not re-authorized at install time.
#[derive(Clone, Debug)]
pub struct LocalPackageInspection {
    pub id: PluginId,
    pub version: PluginVersion,
    pub name: BTreeMap<String, String>,
    /// Manifest declarations are kept verbatim; sidecar appends "full-access" for display only.
    pub permissions: Vec<String>,
    pub size: u64,
    pub sha256: String,
}

/// Operation receipt after actual commit; install/update/uninstall/enable-disable all take effect only after restart.
///
/// @author kongweiguang
#[derive(Clone, Debug)]
pub struct ExtensionReceipt {
    pub restart_required: bool,
    /// State committed but dangerous residue not deleted; the caller must still re-read state and surface the cleanup problem explicitly.
    pub cleanup_warning: Option<AppError>,
}

#[async_trait]
pub trait CatalogSource: Send + Sync + 'static {
    /// The currently effective catalog URL; always returns the normalized actual URL.
    ///
    /// Empty configuration is already folded into the official default at construction, so this never returns an empty string: the UI and install identity
    /// compare against the same actual address, avoiding the implicit "empty means default" rule getting lost across layers.
    ///
    /// @author kongweiguang
    fn source_url(&self) -> String;

    /// Switch the catalog URL; validate with the unified URL rules first, replace atomically on success, keep the old source on failure.
    ///
    /// No silent no-op default implementation: implementations that cannot switch sources must fail explicitly, otherwise the UI would treat
    /// "not switched" as "saved and applied". An empty string means returning to the official default URL.
    ///
    /// @author kongweiguang
    fn set_source_url(&self, source_url: &str) -> AppResult<()>;

    /// Read the last successfully loaded catalog of the current source; returns None when missing.
    async fn cached(&self) -> AppResult<Option<CatalogSnapshot>>;
    /// Read only README addresses present in the current catalog; the body must be treated as untrusted text by the caller.
    async fn readme(
        &self,
        id: &PluginId,
        cancellation: CancellationToken,
    ) -> AppResult<Option<String>>;
    /// Fetch and cache icon bytes by the `icon_url` of entries in the current catalog.
    ///
    /// Only accepts addresses provided by the currently loaded catalog — the UI cannot pass arbitrary URLs; implementations must bound
    /// response size, follow the shared URL contract, and explicitly validate SVG bytes, returning empty on failure instead of handing
    /// unrenderable content to the UI.
    ///
    /// @author kongweiguang
    async fn icon(
        &self,
        id: &PluginId,
        cancellation: CancellationToken,
    ) -> AppResult<Option<Arc<[u8]>>>;
    /// Refresh failure must not overwrite the cache; network reads support cancellation.
    async fn refresh(&self, cancellation: CancellationToken) -> AppResult<CatalogSnapshot>;
}

#[async_trait]
pub trait PluginPackageStore: Send + Sync + 'static {
    /// Read the single authoritative state; corrupt or unknown commits must not masquerade as empty state.
    async fn state(&self) -> AppResult<PluginStoreState>;
    /// Read the authoritative v3 state plus on-disk installed/pending-restart projection for the Extensions page and acceptance entry.
    ///
    /// @author kongweiguang
    async fn overview(&self) -> AppResult<ExtensionsOverview>;
    /// Re-resolve the selection from the trusted directory itself; never adopt URLs or digests supplied by the UI.
    async fn install_catalog(
        &self,
        selection: CatalogSelection,
        progress: watch::Sender<InstallProgress>,
        cancellation: CancellationToken,
    ) -> AppResult<ExtensionReceipt>;
    /// Safely unpack and validate before showing the confirmation UI; permissions must not be inferred from file names.
    async fn inspect_file(
        &self,
        path: PathBuf,
        cancellation: CancellationToken,
    ) -> AppResult<LocalPackageInspection>;
    /// A confirmed local file still undergoes full package validation, with the source fixed to local.
    async fn install_file(
        &self,
        path: PathBuf,
        inspected: LocalPackageInspection,
        progress: watch::Sender<InstallProgress>,
        cancellation: CancellationToken,
    ) -> AppResult<ExtensionReceipt>;
    /// Each intent executes CAS against the current state; unknown results are never replayed.
    async fn change(&self, change: ExtensionChange) -> AppResult<ExtensionReceipt>;
    /// Read-only listing of manually dropped-in plugins; missing, corrupt, or stale-runtime directories must be reported faithfully without mutating state.
    async fn inspect_drop_ins(
        &self,
        cancellation: CancellationToken,
    ) -> AppResult<Vec<DropInInspection>>;
    /// Confirmation must bind the fingerprint captured at inspection time; on success `state.enabled` is updated and the runtime takes effect after restart.
    ///
    /// @author kongweiguang
    async fn confirm_drop_in(
        &self,
        id: PluginId,
        expected_fingerprint: String,
    ) -> AppResult<ExtensionReceipt>;
    /// Data deletion is a separate explicit operation; the repository verifies plugin lifecycle and path safety.
    async fn delete_data(&self, id: PluginId) -> AppResult<()>;
    /// Read the verified icon of an installed plugin.
    ///
    /// On each icon request, re-verify the directory fingerprint and manifest against current install records without caching cross-version
    /// results, so updates do not keep showing stale icons; built-in names return the name directly, in-package SVGs are bounded by UI
    /// resource size limits. Read failures must return an error or empty — arbitrary files must never be treated as icons.
    ///
    /// @author kongweiguang
    async fn icon(
        &self,
        id: &PluginId,
        cancellation: CancellationToken,
    ) -> AppResult<Option<ExtensionIcon>>;
}

/// The mode of this run is independent of on-disk plugin enablement preferences; explicit safe mode persists across managed restarts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExternalPluginStartupMode {
    Normal,
    AutomaticSafeMode,
    ExplicitSafeMode,
}

/// The application layer only orchestrates trusted ports; network, disk, and restart are all provided by the composition root.
pub struct ExtensionsService {
    catalog: Arc<dyn CatalogSource>,
    packages: Arc<dyn PluginPackageStore>,
    startup_mode: ExternalPluginStartupMode,
}

impl ExtensionsService {
    /// Inject the shared repository and catalog so the UI does not construct a separate trust configuration. Callers without an injected startup mode are treated as normal startups.
    pub fn new(catalog: Arc<dyn CatalogSource>, packages: Arc<dyn PluginPackageStore>) -> Self {
        Self {
            catalog,
            packages,
            startup_mode: ExternalPluginStartupMode::Normal,
        }
    }

    /// The frozen actual startup mode is received at construction, so the Extensions page never guesses runtime permission from mutable install state.
    pub fn with_startup_mode(mut self, startup_mode: ExternalPluginStartupMode) -> Self {
        self.startup_mode = startup_mode;
        self
    }

    /// Returns the load mode constant for the whole process, so refresh, filtering, and network failures never clear the recovery notice.
    pub fn startup_mode(&self) -> ExternalPluginStartupMode {
        self.startup_mode
    }

    /// Echo the current actual catalog URL; the official default source also returns the full URL so the UI can display the current source.
    ///
    /// @author kongweiguang
    pub fn source_url(&self) -> String {
        self.catalog.source_url()
    }

    /// Switch to the new catalog source after settings are saved and read back.
    ///
    /// Switch only the runtime port — settings are not written here: on write failure the source must stay unchanged,
    /// otherwise the UI would display a configuration that never landed on disk. Switch failure propagates as-is for the UI to surface while keeping the old source;
    /// after switching, refresh results from the old source are discarded by the port via source snapshot and never enter the new source's cache.
    ///
    /// @author kongweiguang
    pub fn set_source_url(&self, source_url: &str) -> AppResult<()> {
        self.catalog.set_source_url(source_url)
    }

    /// Cache and refresh are separate so the page can show existing content first and update asynchronously.
    pub async fn cached_catalog(&self) -> AppResult<Option<CatalogSnapshot>> {
        self.catalog.cached().await
    }

    /// Cancellation is held by the caller; the port stops the download and keeps the trusted cache.
    pub async fn refresh_catalog(
        &self,
        cancellation: CancellationToken,
    ) -> AppResult<CatalogSnapshot> {
        self.catalog.refresh(cancellation).await
    }

    /// Routine refresh is bounded by cache age; when the system clock jumps backwards, refresh conservatively instead of extending cache lifetime.
    pub async fn refresh_if_due(
        &self,
        cancellation: CancellationToken,
    ) -> AppResult<CatalogSnapshot> {
        if let Some(snapshot) = self.catalog.cached().await? {
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_err(|_| AppError::infrastructure("系统时间无效"))?
                .as_secs();
            if now >= snapshot.fetched_at && now - snapshot.fetched_at < 24 * 60 * 60 {
                return Ok(snapshot);
            }
        }
        self.catalog.refresh(cancellation).await
    }
    /// README links may only come from the currently loaded catalog; the UI cannot pass arbitrary URLs.
    pub async fn readme(
        &self,
        id: &PluginId,
        cancellation: CancellationToken,
    ) -> AppResult<Option<String>> {
        self.catalog.readme(id, cancellation).await
    }

    /// Read a marketplace entry's icon; the address always comes from the current catalog snapshot and the UI passes only stable identity.
    ///
    /// @author kongweiguang
    pub async fn catalog_icon(
        &self,
        id: &PluginId,
        cancellation: CancellationToken,
    ) -> AppResult<Option<Arc<[u8]>>> {
        self.catalog.icon(id, cancellation).await
    }

    /// Read the icon of an installed external plugin; missing records yield empty from the implementation.
    ///
    /// @author kongweiguang
    pub async fn installed_icon(
        &self,
        id: &PluginId,
        cancellation: CancellationToken,
    ) -> AppResult<Option<ExtensionIcon>> {
        self.packages.icon(id, cancellation).await
    }
    /// Queries execute against the currently loaded snapshot; category and text filtering never mutate the catalog or trigger network access.
    pub fn search<'a>(
        &self,
        catalog: &'a PluginCatalog,
        query: &str,
        category: Option<&str>,
    ) -> Vec<&'a CatalogPlugin> {
        let query = query.trim().to_lowercase();
        catalog
            .plugins
            .iter()
            .filter(|plugin| {
                let category_matches = category
                    .is_none_or(|category| plugin.categories.iter().any(|value| value == category));
                category_matches
                    && (query.is_empty()
                        || plugin.id.as_str().contains(&query)
                        || plugin.publisher.to_lowercase().contains(&query)
                        || plugin
                            .name
                            .values()
                            .chain(plugin.description.values())
                            .any(|value| value.to_lowercase().contains(&query)))
            })
            .collect()
    }
    /// Display always follows authoritative state; request acceptance must not be taken as the effect having been applied.
    pub async fn state(&self) -> AppResult<PluginStoreState> {
        self.packages.state().await
    }

    /// Read the extensions overview projected jointly from `state.toml`, `plugins/*/`, `dev_links`, and `.pending/`.
    ///
    /// @author kongweiguang
    pub async fn overview(&self) -> AppResult<ExtensionsOverview> {
        self.packages.overview().await
    }

    /// Catalog assets are selected only through stable identity, preventing the page from replacing what the user saw with another catalog.
    ///
    /// Since catalogs are no longer signed, identity binds the source URL and raw-byte digest; the installer uses it to reject
    /// stale confirmations after the source switched or the catalog refreshed.
    ///
    /// @author kongweiguang
    pub async fn install(
        &self,
        selection: CatalogSelection,
        progress: watch::Sender<InstallProgress>,
        cancellation: CancellationToken,
    ) -> AppResult<ExtensionReceipt> {
        self.packages
            .install_catalog(selection, progress, cancellation)
            .await
    }

    /// Validate the actual package before displaying permissions; preflight neither schedules installs nor mutates authoritative state.
    pub async fn inspect_file(
        &self,
        path: PathBuf,
        cancellation: CancellationToken,
    ) -> AppResult<LocalPackageInspection> {
        self.packages.inspect_file(path, cancellation).await
    }

    /// Local packages require explicit user confirmation first; callers cannot disguise unreviewed files as official packages.
    pub async fn install_file(
        &self,
        path: PathBuf,
        inspected: LocalPackageInspection,
        confirmed: bool,
        progress: watch::Sender<InstallProgress>,
        cancellation: CancellationToken,
    ) -> AppResult<ExtensionReceipt> {
        if !confirmed {
            return Err(AppError::invalid("本地插件尚未确认未经市场审核"));
        }
        self.packages
            .install_file(path, inspected, progress, cancellation)
            .await
    }

    /// Lifecycle operations only write pending-restart state or `.pending/` markers; running contributions are never hot-swapped.
    ///
    /// @author kongweiguang
    pub async fn change(&self, change: ExtensionChange) -> AppResult<ExtensionReceipt> {
        self.packages.change(change).await
    }

    /// Manually dropped-in plugins are disabled by default; this only forwards read-only observation — confirmability is decided by directory evidence.
    pub async fn inspect_drop_ins(
        &self,
        cancellation: CancellationToken,
    ) -> AppResult<Vec<DropInInspection>> {
        self.packages.inspect_drop_ins(cancellation).await
    }

    /// The fingerprint comes from the inspection result the user saw; the store recomputes it under lock before committing enablement.
    ///
    /// @author kongweiguang
    pub async fn confirm_drop_in(
        &self,
        id: PluginId,
        expected_fingerprint: String,
    ) -> AppResult<ExtensionReceipt> {
        self.packages
            .confirm_drop_in(id, expected_fingerprint)
            .await
    }

    /// Data deletion requires explicit confirmation from the UI; uninstall never touches data implicitly.
    pub async fn delete_data(&self, id: PluginId, confirmed: bool) -> AppResult<()> {
        if !confirmed {
            return Err(AppError::invalid("删除插件数据尚未确认"));
        }
        self.packages.delete_data(id).await
    }
}
