//! 启动时执行 5 步幂等收敛、冻结插件选择，并把包损坏隔离在单个插件范围内。
//!
//! 收敛顺序固定为：
//! 1. 清理 `.staging/` 残留；
//! 2. 清理 `.trash/` 残留；
//! 3. 原子应用 `.pending/<id>`（旧目录移入 `.trash/` -> 新目录移入 `plugins/<id>` -> 清 `.trash/`）；
//! 4. 执行 `.pending/<id>.remove`（删 `plugins/<id>`、清理 `state.toml` 中该条目及关联 `dev_links`）；
//! 5. 扫描 `plugins/*/` 与 `dev_links`，与 `state.toml`（`schema = 3`）对齐并构建激活清单。
//!
//! @author kongweiguang

use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, File, OpenOptions},
    io::Read,
    path::{Path, PathBuf},
    sync::Arc,
};

use kerminal_application::{
    external_contributions::PreparedPlugin, plugins::is_reserved_plugin_id,
};
use kerminal_domain::plugins::{
    PluginBootMarker, PluginBootPhase, PluginId, PluginSource, PluginStoreState, PluginVersion,
};
use serde::de::{Deserialize, Deserializer, MapAccess, Visitor};

use super::{
    layout::{self, LayoutError},
    store::{PluginStore, PluginStoreError, PluginStoreSnapshot, empty_snapshot, layout_error},
};
use crate::storage::remove_file_with_parent_sync;

/// 宿主通过同一协议校验器实现该端口，启动和安装不能各自解释清单。
pub trait BootPackageValidator {
    type Manifest: Clone;

    /// 调用方已限定版本目录；实现仍须核对清单、包内容、身份与 API 兼容性。
    fn validate(
        &self,
        directory: &Path,
        id: &PluginId,
        version: &PluginVersion,
        source: PluginSource,
    ) -> Result<Self::Manifest, BootPackageError>;
}

/// 启动与安装共用 protocol crate 的包校验，不在基础设施复制清单规则。
pub struct ProtocolBootValidator {
    pub host_api: String,
    pub platform: kerminal_plugin_protocol::Platform,
}

impl BootPackageValidator for ProtocolBootValidator {
    type Manifest = PreparedPlugin;

    /// 来源授权保留命名空间；身份、API 与当前平台都必须与包内容一致。
    fn validate(
        &self,
        directory: &Path,
        id: &PluginId,
        version: &PluginVersion,
        source: PluginSource,
    ) -> Result<Self::Manifest, BootPackageError> {
        let package = self.validated_package(directory, id, version, source)?;
        prepare_plugin(directory, id, version, package)
    }
}

impl ProtocolBootValidator {
    /// 只完成包级校验并返回已验证内容，不提前构造 UI 资源快照。
    ///
    /// @author kongweiguang
    pub(super) fn validated_package(
        &self,
        directory: &Path,
        id: &PluginId,
        version: &PluginVersion,
        source: PluginSource,
    ) -> Result<kerminal_plugin_protocol::ValidatedPackage, BootPackageError> {
        use kerminal_plugin_protocol::{ManifestPolicy, Platform, PluginRuntime, ProtocolError};

        let policy = if source == PluginSource::Official && id.as_str().starts_with("kerminal.") {
            ManifestPolicy::Official
        } else {
            ManifestPolicy::ThirdParty
        };
        let package =
            kerminal_plugin_protocol::validate_package(directory, policy).map_err(|error| {
                if matches!(error, ProtocolError::Io { .. }) {
                    BootPackageError::Unavailable
                } else {
                    BootPackageError::Corrupt
                }
            })?;
        if package.manifest.id != id.as_str() || package.manifest.version != version.to_string() {
            return Err(BootPackageError::Corrupt);
        }
        if !package
            .manifest
            .supports_host_api(&self.host_api)
            .map_err(|_| BootPackageError::Corrupt)?
        {
            return Err(BootPackageError::Incompatible);
        }
        let platform = match &package.manifest.runtime {
            PluginRuntime::None { .. } => Platform::Any,
            PluginRuntime::Sidecar { .. } | PluginRuntime::Oneshot { .. } => self.platform,
        };
        package
            .validate_for_platform(platform)
            .map_err(|_| BootPackageError::Incompatible)?;
        Ok(package)
    }
}

const MAX_LOCALE_BYTES: u64 = 1024 * 1024;
pub(super) const MAX_UI_RESOURCE_BYTES: u64 = 8 * 1024 * 1024;
const MAX_UI_SNAPSHOT_BYTES: u64 = 32 * 1024 * 1024;
const MAX_UI_SNAPSHOT_FILES: usize = 1024;

/// 从同一受验包形成不可变快照；本函数只应在启动工作线程或后台执行器调用。
fn prepare_plugin(
    directory: &Path,
    id: &PluginId,
    version: &PluginVersion,
    package: kerminal_plugin_protocol::ValidatedPackage,
) -> Result<PreparedPlugin, BootPackageError> {
    let mut localizations = BTreeMap::new();
    let mut total = 0u64;
    if let Some(l10n) = &package.manifest.l10n {
        let prefix = format!("{l10n}/");
        for (path, metadata) in &package.files {
            let Some(locale) = path
                .strip_prefix(&prefix)
                .and_then(|name| name.strip_suffix(".json"))
            else {
                continue;
            };
            let bytes = read_snapshot_file(directory, path, metadata.size, MAX_LOCALE_BYTES)?;
            total = total
                .checked_add(bytes.len() as u64)
                .ok_or(BootPackageError::Corrupt)?;
            if total > MAX_UI_SNAPSHOT_BYTES || localizations.len() >= MAX_UI_SNAPSHOT_FILES {
                return Err(BootPackageError::Corrupt);
            }
            let dictionary: LocaleDictionary =
                serde_json::from_slice(&bytes).map_err(|_| BootPackageError::Corrupt)?;
            localizations.insert(locale.to_owned(), dictionary.0);
        }
        if !localizations.contains_key("en") {
            return Err(BootPackageError::Corrupt);
        }
    }

    let mut native_views = BTreeMap::new();
    let mut resource_paths = BTreeSet::new();
    if let Some(icon) = &package.manifest.icon
        && matches!(
            kerminal_plugin_protocol::classify_icon_reference(icon),
            Ok(kerminal_plugin_protocol::IconReference::PackagePath)
        )
    {
        resource_paths.insert(icon.clone());
    }
    for tool in &package.manifest.contributes.tools {
        if let Some(icon) = &tool.icon
            && matches!(
                kerminal_plugin_protocol::classify_icon_reference(icon),
                Ok(kerminal_plugin_protocol::IconReference::PackagePath)
            )
        {
            resource_paths.insert(icon.clone());
        }
    }
    for (view_id, view) in &package.views {
        let value = serde_json::to_value(view).map_err(|_| BootPackageError::Corrupt)?;
        collect_icon_paths(&value, &package.files, &mut resource_paths);
        native_views.insert(view_id.clone(), Arc::new(value));
    }
    let mut resources = BTreeMap::new();
    let mut total = 0u64;
    for path in resource_paths {
        let file = package.files.get(&path).ok_or(BootPackageError::Corrupt)?;
        let bytes = read_snapshot_file(directory, &path, file.size, MAX_UI_RESOURCE_BYTES)?;
        total = total
            .checked_add(bytes.len() as u64)
            .ok_or(BootPackageError::Corrupt)?;
        if total > MAX_UI_SNAPSHOT_BYTES || resources.len() >= MAX_UI_SNAPSHOT_FILES {
            return Err(BootPackageError::Corrupt);
        }
        resources.insert(path, Arc::<[u8]>::from(bytes));
    }
    Ok(PreparedPlugin {
        id: id.clone(),
        version: version.clone(),
        directory: directory.to_path_buf(),
        package: Arc::new(package),
        native_views,
        localizations,
        resources,
    })
}

/// 图标值可能深藏在容器节点中；只收集清点内的实际文件，不把图标名当作路径。
fn collect_icon_paths(
    node: &serde_json::Value,
    files: &BTreeMap<String, kerminal_plugin_protocol::PackageFile>,
    paths: &mut BTreeSet<String>,
) {
    match node {
        serde_json::Value::Object(map) => {
            if let Some(icon) = map.get("icon").and_then(serde_json::Value::as_str)
                && files.contains_key(icon)
            {
                paths.insert(icon.to_owned());
            }
            for child in map.values() {
                collect_icon_paths(child, files, paths);
            }
        }
        serde_json::Value::Array(array) => {
            for child in array {
                collect_icon_paths(child, files, paths);
            }
        }
        _ => {}
    }
}

/// 再次检查路径每一级及打开句柄，防止资源阶段跟随链接或读取超过清点大小。
pub(super) fn read_snapshot_file(
    root: &Path,
    path: &str,
    expected: u64,
    limit: u64,
) -> Result<Vec<u8>, BootPackageError> {
    kerminal_plugin_protocol::validate_package_path(path).map_err(|_| BootPackageError::Corrupt)?;
    if expected > limit {
        return Err(BootPackageError::Corrupt);
    }
    let mut current = root.to_path_buf();
    let mut segments = path.split('/').peekable();
    while let Some(segment) = segments.next() {
        current.push(segment);
        let metadata = fs::symlink_metadata(&current).map_err(|_| BootPackageError::Unavailable)?;
        if !safe_metadata(&metadata)
            || if segments.peek().is_some() {
                !metadata.is_dir()
            } else {
                !metadata.is_file()
            }
        {
            return Err(BootPackageError::Corrupt);
        }
    }
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        options.custom_flags(0x0020_0000); // FILE_FLAG_OPEN_REPARSE_POINT
    }
    let file = options
        .open(current)
        .map_err(|_| BootPackageError::Unavailable)?;
    let metadata = file.metadata().map_err(|_| BootPackageError::Unavailable)?;
    if !metadata.is_file() || !safe_metadata(&metadata) || metadata.len() != expected {
        return Err(BootPackageError::Corrupt);
    }
    ensure_single_open_link(&file, &metadata)?;
    let mut bytes = Vec::new();
    file.take(limit + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| BootPackageError::Unavailable)?;
    if bytes.len() as u64 != expected {
        return Err(BootPackageError::Corrupt);
    }
    Ok(bytes)
}

/// Unix 从打开的文件句柄核对链接数，避免资源读取绕过包目录边界。
#[cfg(unix)]
fn ensure_single_open_link(_file: &File, metadata: &fs::Metadata) -> Result<(), BootPackageError> {
    use std::os::unix::fs::MetadataExt;
    if metadata.nlink() != 1 {
        return Err(BootPackageError::Corrupt);
    }
    Ok(())
}

/// Windows 标准库不暴露链接数，复用协议校验器相同的句柄信息检查。
#[cfg(windows)]
fn ensure_single_open_link(file: &File, _metadata: &fs::Metadata) -> Result<(), BootPackageError> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, GetFileInformationByHandle,
    };
    let mut information = BY_HANDLE_FILE_INFORMATION::default();
    if unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut information) } == 0 {
        return Err(BootPackageError::Unavailable);
    }
    if information.nNumberOfLinks != 1 {
        return Err(BootPackageError::Corrupt);
    }
    Ok(())
}

/// 无法确认硬链接的平台必须拒绝读取，而不是把未知风险当作已验证。
#[cfg(not(any(unix, windows)))]
fn ensure_single_open_link(_file: &File, _metadata: &fs::Metadata) -> Result<(), BootPackageError> {
    Err(BootPackageError::Unavailable)
}

/// 读取翻译时保留协议的重复键拒绝语义，避免与已验证的解释产生分歧。
struct LocaleDictionary(BTreeMap<String, String>);

impl<'de> Deserialize<'de> for LocaleDictionary {
    /// 只接受字符串字典；重复键不允许被 JSON 解析器静默覆盖。
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct DictionaryVisitor;
        impl<'de> Visitor<'de> for DictionaryVisitor {
            type Value = LocaleDictionary;

            /// 错误只描述格式，避免回显插件提供的翻译内容。
            fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                formatter.write_str("a translation object without duplicate keys")
            }

            /// 逐项检查重复身份，不接受嵌套结构或非字符串翻译。
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut entries = BTreeMap::new();
                while let Some((key, value)) = map.next_entry::<String, String>()? {
                    if entries.insert(key, value).is_some() {
                        return Err(serde::de::Error::custom("duplicate translation key"));
                    }
                }
                Ok(LocaleDictionary(entries))
            }
        }
        deserializer.deserialize_map(DictionaryVisitor)
    }
}

/// 固定错误类别供界面展示，避免把不可信清单正文和本机路径带入状态。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum BootPackageError {
    Missing,
    Corrupt,
    Incompatible,
    Unavailable,
    /// 旧 script 清单仍保留目录以便卸载，但当前协议不再解析或执行。
    Unsupported,
    /// 手工放入的插件尚未确认启用。
    Unconfirmed,
}

/// 安装选择与声明一并冻结；禁用插件仍可提供静态主机配置校验信息。
#[derive(Clone, Debug)]
pub struct BootPlugin<M> {
    pub id: PluginId,
    pub version: PluginVersion,
    pub directory: PathBuf,
    pub enabled: bool,
    pub manifest: M,
}

/// 快照只在 5 步收敛和状态提交后返回，调用方不能注册未收敛的待生效版本。
#[derive(Clone, Debug)]
pub struct BootSnapshot<M> {
    pub boot_id: String,
    pub safe_mode: bool,
    /// 本次启动是否完全绕过磁盘启动事务，仅加载内置能力。
    pub builtin_only: bool,
    pub store: PluginStoreSnapshot,
    pub plugins: Vec<BootPlugin<M>>,
    pub rejected: BTreeMap<PluginId, BootPackageError>,
    pub cleanup_failed: bool,
}

/// 离线快照同时返回可用声明和拒绝原因，不伪造启动事务标记。
pub type StaticPluginSnapshot<M> = (Vec<BootPlugin<M>>, BTreeMap<PluginId, BootPackageError>);

/// 无窗口运行态只读快照：不执行任何目录修改或状态升级，仅按当前磁盘目录与状态只读投影。
///
/// @author kongweiguang
#[derive(Clone, Debug)]
pub struct StaticPluginCatalogSnapshot<M> {
    pub plugins: Vec<BootPlugin<M>>,
    pub rejected: BTreeMap<PluginId, BootPackageError>,
}

impl<M> BootSnapshot<M> {
    /// 安全模式与禁用状态只影响加载，不抹除已校验的声明和持久身份。
    pub fn enabled_plugins(&self) -> impl Iterator<Item = &BootPlugin<M>> {
        self.plugins
            .iter()
            .filter(|plugin| plugin.enabled && !self.safe_mode)
    }
}

impl PluginStore {
    /// 离线工具只读取已生效版本，不创建锁、不应用 `.pending/`、不修改 `state.toml` 或 `.boot.toml`。
    /// 两次读取状态确保包校验期间安装选择没有改变；不可用包保留为拒绝项。
    ///
    /// @author kongweiguang
    pub fn read_static_plugins<V: BootPackageValidator>(
        &self,
        validator: &V,
    ) -> Result<StaticPluginSnapshot<V::Manifest>, PluginStoreError> {
        let snapshot = self.read_static_catalog(validator)?;
        Ok((snapshot.plugins, snapshot.rejected))
    }

    /// 纯只读加载当前磁盘与 `dev_links` 中的已就绪外部包，绝不写入任何磁盘状态或启动标记。
    /// 通过前后两次状态比对确保读取期间未被并发改写，冲突时明确返回错误而不拼接半新视图。
    ///
    /// @author kongweiguang
    pub fn read_static_catalog<V: BootPackageValidator>(
        &self,
        validator: &V,
    ) -> Result<StaticPluginCatalogSnapshot<V::Manifest>, PluginStoreError> {
        let before = self.read_unlocked()?;
        let mut plugins = Vec::new();
        let mut rejected = BTreeMap::new();
        let candidates = collect_static_candidates(self.root(), &before.state)?;
        for (id, directory) in candidates {
            if is_reserved_plugin_id(id.as_str()) {
                rejected.insert(id, BootPackageError::Unsupported);
                continue;
            }
            let enabled = before.state.enabled.get(&id).copied().unwrap_or(false);
            match read_discovered_package(&directory, validator, &id) {
                Ok((version, manifest)) => plugins.push(BootPlugin {
                    id,
                    version,
                    directory,
                    enabled,
                    manifest,
                }),
                Err(reason) => {
                    rejected.insert(id, reason);
                }
            }
        }
        if self.read_unlocked()?.state != before.state {
            return Err(PluginStoreError::Conflict);
        }
        Ok(StaticPluginCatalogSnapshot { plugins, rejected })
    }

    /// 5 步幂等启动收敛：在统一存储锁内按固定顺序收敛磁盘目录与 `state.toml`（`schema = 3`），
    /// 并维护独立的 `.boot.toml` 早崩保护标记。任意一步中断重启重跑结果一致。
    ///
    /// @author kongweiguang
    pub fn begin_startup<V: BootPackageValidator>(
        &self,
        validator: &V,
        requested_safe_mode: bool,
    ) -> Result<BootSnapshot<V::Manifest>, PluginStoreError> {
        self.with_write_lock(|current, upgraded| {
            let prior_crashes =
                self.read_boot_marker_unlocked()?
                    .map_or(0, |boot| match boot.phase {
                        PluginBootPhase::RegistryFrozen => {
                            boot.consecutive_early_crashes.saturating_add(1)
                        }
                        PluginBootPhase::Starting | PluginBootPhase::FirstFrame => 0,
                    });
            let safe_mode = requested_safe_mode || prior_crashes >= 2;
            let boot_id = uuid::Uuid::new_v4().to_string();
            let boot_marker = PluginBootMarker {
                id: boot_id.clone(),
                phase: PluginBootPhase::Starting,
                consecutive_early_crashes: prior_crashes,
            };

            let mut next = current.state.clone();

            // 第 1 步：清理 `.staging/` 残留目录。
            let mut cleanup_failed = !layout::cleanup_staging(self.root()).unwrap_or(false);
            // 第 2 步：清理 `.trash/` 残留目录。
            cleanup_failed |= !layout::cleanup_trash(self.root()).unwrap_or(false);

            let mut rejected = BTreeMap::new();
            // 第 3 步：原子应用 `.pending/<id>`（旧版先移 `.trash/`，再重命名新版本，随后清 `.trash/`）。
            cleanup_failed |= apply_pending_packages(self.root(), &mut next, &mut rejected)?;
            // 第 4 步：执行 `.pending/<id>.remove`（删 `plugins/<id>`、清理 `state.toml` 与 `dev_links`）。
            cleanup_failed |= apply_pending_removals(self.root(), &mut next, &mut rejected)?;
            // 第 5 步：扫描 `plugins/*/` 与 `dev_links`，与 `state.toml`（schema = 3）对齐、清理无效记录并构建激活清单。
            let plugins =
                align_and_build_plugins(self.root(), validator, &mut next, &mut rejected)?;

            let store = if upgraded || !current.is_persisted() || next != current.state {
                self.compare_and_swap_locked(current, next)?
            } else {
                current.clone()
            };
            self.write_boot_marker_unlocked(&boot_marker)?;

            Ok(BootSnapshot {
                boot_id,
                safe_mode,
                builtin_only: false,
                store,
                plugins,
                rejected,
                cleanup_failed,
            })
        })
    }

    /// 纯内存的内置模式快照：不读取、创建或清理 `plugins/` 任何条目，
    /// 因此未来 schema、分叉恢复记录或不安全目录保持 100% 原样。
    ///
    /// @author kongweiguang
    pub fn builtin_only_snapshot<M>(&self, requested_safe_mode: bool) -> BootSnapshot<M> {
        BootSnapshot {
            boot_id: uuid::Uuid::new_v4().to_string(),
            safe_mode: requested_safe_mode,
            builtin_only: true,
            store: empty_snapshot(),
            plugins: Vec::new(),
            rejected: BTreeMap::new(),
            cleanup_failed: false,
        }
    }

    /// 与正常启动对称的内置模式入口；保留校验器参数只为调用方统一装配，
    /// 绝不调用 `begin_startup()`、不写 `.boot.toml` 或状态文件。
    ///
    /// @author kongweiguang
    pub fn begin_builtin_only_startup<V: BootPackageValidator>(
        &self,
        _validator: &V,
        requested_safe_mode: bool,
    ) -> Result<BootSnapshot<V::Manifest>, PluginStoreError> {
        Ok(self.builtin_only_snapshot(requested_safe_mode))
    }
}

/// 第 3 步：原子应用 `.pending/<id>`。
///
/// 对每个有效且非保留身份的 `.pending/<id>`：若旧 `plugins/<id>` 存在，先原子移入
/// `.trash/<id>-<uuid>`，再将 `.pending/<id>` 原子重命名到 `plugins/<id>`，随后立即清理
/// `.trash/`。若在移入 `.trash/` 后崩溃，下次重启经第 2 步清 `.trash/` 后第 3 步重放移动即可幂等恢复。
///
/// @author kongweiguang
fn apply_pending_packages(
    root: &Path,
    state: &mut PluginStoreState,
    rejected: &mut BTreeMap<PluginId, BootPackageError>,
) -> Result<bool, PluginStoreError> {
    let pending_dir = layout::pending_root(root);
    let metadata = match fs::symlink_metadata(&pending_dir) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(PluginStoreError::Io(error)),
    };
    if !metadata.is_dir() || !safe_metadata(&metadata) {
        return Err(layout_error(LayoutError::Unsafe("插件待生效目录不安全")));
    }
    let mut entries = Vec::new();
    for entry in fs::read_dir(&pending_dir).map_err(PluginStoreError::Io)? {
        let entry = entry.map_err(PluginStoreError::Io)?;
        let file_name = entry.file_name();
        let Some(name) = file_name.to_str() else {
            continue;
        };
        if name.ends_with(layout::REMOVE_SUFFIX) {
            continue;
        }
        entries.push((name.to_owned(), entry.path()));
    }
    entries.sort_by(|left, right| left.0.cmp(&right.0));

    let mut cleanup_failed = false;
    for (name, pending_path) in entries {
        let Ok(id) = PluginId::parse(&name) else {
            cleanup_failed = true;
            continue;
        };
        if is_reserved_plugin_id(id.as_str()) {
            rejected.insert(id, BootPackageError::Unsupported);
            if layout::remove_tree_verified(&pending_path).is_err() {
                cleanup_failed = true;
            }
            continue;
        }
        if layout::verify_directory(&pending_path).is_err() {
            rejected.insert(id, BootPackageError::Corrupt);
            cleanup_failed = true;
            continue;
        }
        let target_path = layout::package_directory(root, &id);
        let operation_id = uuid::Uuid::new_v4().to_string();
        match fs::symlink_metadata(&target_path) {
            Ok(target_meta) => {
                if !target_meta.is_dir() || !safe_metadata(&target_meta) {
                    rejected.insert(id, BootPackageError::Corrupt);
                    cleanup_failed = true;
                    continue;
                }
                let Ok(trash_path) = layout::trash_directory(root, &id, &operation_id) else {
                    rejected.insert(id, BootPackageError::Corrupt);
                    cleanup_failed = true;
                    continue;
                };
                if layout::move_directory(&target_path, &trash_path, &operation_id).is_err() {
                    // 单插件目录被占用或搬移失败时仅隔离该插件并保留 .pending 供下次重试，绝不阻断整个应用启动。
                    rejected.insert(id, BootPackageError::Corrupt);
                    cleanup_failed = true;
                    continue;
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => {
                rejected.insert(id, BootPackageError::Corrupt);
                cleanup_failed = true;
                continue;
            }
        }
        if layout::move_directory(&pending_path, &target_path, &operation_id).is_err() {
            rejected.insert(id, BootPackageError::Corrupt);
            cleanup_failed = true;
            continue;
        }
        cleanup_failed |= !layout::cleanup_trash(root).unwrap_or(false);
        state.enabled.entry(id).or_insert(true);
    }
    Ok(cleanup_failed)
}

/// 第 4 步：执行 `.pending/<id>.remove`。
///
/// 先移除 `plugins/<id>`（若为内置保留身份则拒绝删目录并记入 `rejected`，若已不存在则幂等跳过），
/// 再清理 `state.enabled` 与 `state.dev_links` 中该插件条目，最后移除 `.pending/<id>.remove` 标记文件；
/// 注意绝不删除 `plugins/data/<id>/` 用户数据。
///
/// @author kongweiguang
fn apply_pending_removals(
    root: &Path,
    state: &mut PluginStoreState,
    rejected: &mut BTreeMap<PluginId, BootPackageError>,
) -> Result<bool, PluginStoreError> {
    let pending_dir = layout::pending_root(root);
    let metadata = match fs::symlink_metadata(&pending_dir) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(PluginStoreError::Io(error)),
    };
    if !metadata.is_dir() || !safe_metadata(&metadata) {
        return Err(layout_error(LayoutError::Unsafe("插件待生效目录不安全")));
    }
    let mut markers = Vec::new();
    for entry in fs::read_dir(&pending_dir).map_err(PluginStoreError::Io)? {
        let entry = entry.map_err(PluginStoreError::Io)?;
        let file_name = entry.file_name();
        let Some(name) = file_name.to_str() else {
            continue;
        };
        let Some(stem) = name.strip_suffix(layout::REMOVE_SUFFIX) else {
            continue;
        };
        markers.push((stem.to_owned(), entry.path()));
    }
    markers.sort_by(|left, right| left.0.cmp(&right.0));

    let mut cleanup_failed = false;
    for (stem, marker_path) in markers {
        let Ok(id) = PluginId::parse(&stem) else {
            cleanup_failed = true;
            continue;
        };
        let marker_meta = match fs::symlink_metadata(&marker_path) {
            Ok(meta) => meta,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(PluginStoreError::Io(error)),
        };
        if !marker_meta.is_file() || !safe_metadata(&marker_meta) {
            cleanup_failed = true;
            continue;
        }
        if is_reserved_plugin_id(id.as_str()) {
            // 保留身份绝不执行目录删除，但清理遗留的移除标记与状态条目。
            rejected.insert(id.clone(), BootPackageError::Unsupported);
            state.enabled.remove(&id);
            state.dev_links.remove(&id);
            if remove_file_with_parent_sync(&marker_path).is_err() {
                cleanup_failed = true;
            }
            continue;
        }
        let target_path = layout::package_directory(root, &id);
        match fs::symlink_metadata(&target_path) {
            Ok(meta) if meta.is_dir() && safe_metadata(&meta) => {
                // 先移入 `.trash/` 再清理，避免删除中途中断造成半残包目录被第 5 步认领；
                // 单插件移除失败时保留 `.remove` 标记等待下次启动重试，绝不阻断应用启动。
                let operation_id = uuid::Uuid::new_v4().to_string();
                let Ok(trash_path) = layout::trash_directory(root, &id, &operation_id) else {
                    cleanup_failed = true;
                    continue;
                };
                if layout::move_directory(&target_path, &trash_path, &operation_id).is_err() {
                    cleanup_failed = true;
                    continue;
                }
                cleanup_failed |= !layout::cleanup_trash(root).unwrap_or(false);
            }
            Ok(_) => {
                cleanup_failed = true;
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => {
                cleanup_failed = true;
                continue;
            }
        }
        state.enabled.remove(&id);
        state.dev_links.remove(&id);
        if remove_file_with_parent_sync(&marker_path).is_err() {
            cleanup_failed = true;
        }
    }
    Ok(cleanup_failed)
}

/// 第 5 步：扫描 `plugins/*/` 与已登记 `dev_links`，与 `state.toml` 对齐、清理无效记录并构建激活清单。
///
/// 规则取舍：
/// - 占用内置保留身份（如 `kerminal.core`）的外部目录或记录绝不进入运行激活清单；
///   记录从 `state.enabled` / `state.dev_links` 清理，并将该身份记入 `rejected`。
/// - 无效或缺失的 `dev_links` 路径直接从 `state.dev_links` 清除；若无对应 `plugins/<id>/`，
///   其 `state.enabled` 孤儿条目一并清理。
/// - 磁盘新发现的手动放入目录（未在 `state.enabled` 登记）绝不自动写入 `state.enabled`，
///   保持未确认状态且 `enabled = false`，直到用户在扩展页完成指纹确认。
///
/// @author kongweiguang
fn align_and_build_plugins<V: BootPackageValidator>(
    root: &Path,
    validator: &V,
    state: &mut PluginStoreState,
    rejected: &mut BTreeMap<PluginId, BootPackageError>,
) -> Result<Vec<BootPlugin<V::Manifest>>, PluginStoreError> {
    let mut disk_dirs = BTreeMap::new();
    let plugins_dir = layout::plugin_root(root);
    match fs::symlink_metadata(&plugins_dir) {
        Ok(metadata) => {
            if !metadata.is_dir() || !safe_metadata(&metadata) {
                return Err(layout_error(LayoutError::Unsafe("插件根目录不安全")));
            }
            for entry in fs::read_dir(&plugins_dir).map_err(PluginStoreError::Io)? {
                let entry = entry.map_err(PluginStoreError::Io)?;
                let name = entry.file_name();
                let Some(name) = name.to_str() else {
                    continue;
                };
                if is_reserved_plugin_entry(name) {
                    continue;
                }
                let Ok(id) = PluginId::parse(name) else {
                    continue;
                };
                if is_reserved_plugin_id(id.as_str()) {
                    rejected.insert(id, BootPackageError::Unsupported);
                    continue;
                }
                disk_dirs.insert(id, entry.path());
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(PluginStoreError::Io(error)),
    }

    // 校验并清理无效 `dev_links`。
    let mut valid_dev_links = BTreeMap::new();
    let dev_keys: Vec<_> = state.dev_links.keys().cloned().collect();
    for id in dev_keys {
        if is_reserved_plugin_id(id.as_str()) {
            state.dev_links.remove(&id);
            state.enabled.remove(&id);
            rejected.insert(id, BootPackageError::Unsupported);
            continue;
        }
        let path = state.dev_links.get(&id).expect("own key").clone();
        if path.is_absolute() && layout::verify_directory(&path).is_ok() {
            valid_dev_links.insert(id, path);
        } else {
            state.dev_links.remove(&id);
        }
    }

    // 清理 `state.enabled` 中的无效/保留/缺失记录。
    let enabled_keys: Vec<_> = state.enabled.keys().cloned().collect();
    for id in enabled_keys {
        if is_reserved_plugin_id(id.as_str()) {
            state.enabled.remove(&id);
            rejected.insert(id, BootPackageError::Unsupported);
            continue;
        }
        if !disk_dirs.contains_key(&id) && !valid_dev_links.contains_key(&id) {
            state.enabled.remove(&id);
        }
    }

    // 有效 dev_link 优先默认启用；磁盘新发现的手动 drop-in 绝不写入 `state.enabled`，
    // 保留未登记状态以强制走扩展页指纹确认，启动清单中按缺省 `false` 保持停用。
    for id in valid_dev_links.keys() {
        state.enabled.entry(id.clone()).or_insert(true);
    }

    // 合并磁盘目录与有效 dev_links（dev_links 优先），校验并构造激活清单。
    let mut resolved = disk_dirs;
    for (id, path) in valid_dev_links {
        resolved.insert(id, path);
    }

    let mut plugins = Vec::new();
    for (id, directory) in resolved {
        let enabled = state.enabled.get(&id).copied().unwrap_or(false);
        match read_discovered_package(&directory, validator, &id) {
            Ok((version, manifest)) => plugins.push(BootPlugin {
                id,
                version,
                directory,
                enabled,
                manifest,
            }),
            Err(reason) => {
                rejected.insert(id, reason);
            }
        }
    }
    Ok(plugins)
}

/// 纯只读枚举 `plugins/*/` 与 `dev_links` 中的包目录，供 `read_static_catalog` 使用。
///
/// @author kongweiguang
fn collect_static_candidates(
    root: &Path,
    state: &PluginStoreState,
) -> Result<BTreeMap<PluginId, PathBuf>, PluginStoreError> {
    let mut candidates = BTreeMap::new();
    let plugins_dir = layout::plugin_root(root);
    match fs::symlink_metadata(&plugins_dir) {
        Ok(metadata) => {
            if !metadata.is_dir() || !safe_metadata(&metadata) {
                return Err(layout_error(LayoutError::Unsafe("插件根目录不安全")));
            }
            for entry in fs::read_dir(&plugins_dir).map_err(PluginStoreError::Io)? {
                let entry = entry.map_err(PluginStoreError::Io)?;
                let name = entry.file_name();
                let Some(name) = name.to_str() else {
                    continue;
                };
                if is_reserved_plugin_entry(name) {
                    continue;
                }
                let Ok(id) = PluginId::parse(name) else {
                    continue;
                };
                candidates.insert(id, entry.path());
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(PluginStoreError::Io(error)),
    }
    for (id, path) in &state.dev_links {
        if path.is_absolute() && layout::verify_directory(path).is_ok() {
            candidates.insert(id.clone(), path.clone());
        }
    }
    Ok(candidates)
}

/// 探测包清单版本号并调用统一校验器构建运行清单；旧 script 包归类为 `Unsupported`。
///
/// @author kongweiguang
pub(super) fn read_discovered_package<V: BootPackageValidator>(
    directory: &Path,
    validator: &V,
    id: &PluginId,
) -> Result<(PluginVersion, V::Manifest), BootPackageError> {
    let metadata = match fs::symlink_metadata(directory) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Err(BootPackageError::Missing);
        }
        Err(_) => return Err(BootPackageError::Unavailable),
    };
    if !metadata.is_dir() || !safe_metadata(&metadata) {
        return Err(BootPackageError::Corrupt);
    }
    let Some(probed) = probe_manifest(directory) else {
        return Err(BootPackageError::Corrupt);
    };
    if probed.runtime_kind == "script" {
        return Err(BootPackageError::Unsupported);
    }
    let Ok(manifest_id) = PluginId::parse(&probed.id) else {
        return Err(BootPackageError::Corrupt);
    };
    if manifest_id != *id {
        return Err(BootPackageError::Corrupt);
    }
    let Ok(version) = PluginVersion::parse(&probed.version) else {
        return Err(BootPackageError::Corrupt);
    };
    let manifest = validator.validate(directory, id, &version, PluginSource::Local)?;
    Ok((version, manifest))
}

/// 状态文件、恢复材料、共享目录与点目录都不是插件身份。
pub(super) fn is_reserved_plugin_entry(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    name.starts_with('.')
        || name == layout::DATA_DIRECTORY
        || name == layout::LOGS_DIRECTORY
        || name == layout::CATALOG_CACHE_DIRECTORY
        || lower == layout::STATE_FILE
        || lower == layout::LEGACY_STATE_JSON_FILE
        || (lower.starts_with("state-recovery-") && lower.ends_with(".json"))
}

/// 受限只读探测只取 id、version 与运行类型，不解析视图、不执行、不写回。
pub(super) struct ProbedManifest {
    pub id: String,
    pub version: String,
    pub runtime_kind: String,
}

pub(super) fn probe_manifest(directory: &Path) -> Option<ProbedManifest> {
    let path = directory.join(kerminal_plugin_protocol::MANIFEST_FILE_NAME);
    let metadata = fs::symlink_metadata(&path).ok()?;
    if !metadata.is_file()
        || !safe_metadata(&metadata)
        || metadata.len() == 0
        || metadata.len() > kerminal_plugin_protocol::MAX_MANIFEST_BYTES as u64
    {
        return None;
    }
    let file = layout::open_read_no_follow(&path).ok()?;
    let opened = file.metadata().ok()?;
    if !opened.is_file() || !safe_metadata(&opened) || opened.len() != metadata.len() {
        return None;
    }
    let mut bytes = Vec::new();
    file.take(kerminal_plugin_protocol::MAX_MANIFEST_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    if bytes.len() > kerminal_plugin_protocol::MAX_MANIFEST_BYTES {
        return None;
    }
    let value: serde_json::Value = serde_json::from_slice(&bytes).ok()?;
    Some(ProbedManifest {
        id: value.get("id")?.as_str()?.to_owned(),
        version: value.get("version")?.as_str()?.to_owned(),
        runtime_kind: value.get("runtime")?.get("kind")?.as_str()?.to_owned(),
    })
}

/// Windows junction 与其他重解析点都不允许参与启动和清理路径。
fn safe_metadata(metadata: &fs::Metadata) -> bool {
    layout::safe_metadata(metadata)
}
