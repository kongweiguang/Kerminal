//! 将旧 Profile 的本地主机投影迁移为独立 host 快照。
//!
//! @author kongweiguang

use std::{
    collections::{BTreeMap, BTreeSet},
    ffi::OsStr,
    fs, io,
    path::{Path, PathBuf},
};

use kerminal_application::{
    AppError, AppResult,
    data_migration::{DataMigrationSubsystem, RecoveryImpact},
    local_shells::{LocalShellCandidate, LocalShellDiscovery},
    preferences::DefaultLocalShellProvider,
};
use kerminal_domain::preferences::ConfigDocumentPath;
use serde::{Deserialize, Serialize};
use tokio_util::sync::CancellationToken;
use zeroize::Zeroize;

use super::workspace::outcome::PlannerOutcome;
use super::{FileEdit, journal};
use crate::{
    configuration,
    platform::{
        default_shell::SystemDefaultLocalShellProvider, local_shells::SystemLocalShellDiscovery,
    },
    vault::profile_migration,
};

const MAX_PROFILE_COUNT: usize = 16_384;

/// Profile 来源与新主机映射只存在一次规划期；环境变量在释放时清除。
#[derive(Deserialize)]
struct LegacyProfile {
    id: String,
    name: String,
    shell: String,
    #[serde(default)]
    args: Vec<String>,
    cwd: Option<String>,
    #[serde(default)]
    env: BTreeMap<String, String>,
    #[serde(default)]
    sidebar_group_id: Option<String>,
    sort_order: i64,
    created_at: String,
    updated_at: String,
    #[serde(skip)]
    source: Vec<u8>,
    #[serde(skip)]
    had_group_field: bool,
}

impl Drop for LegacyProfile {
    /// 模板本身可能携带敏感环境覆盖，不让临时解码值在内存中长期残留。
    fn drop(&mut self) {
        for value in self.env.values_mut() {
            value.zeroize();
        }
        self.source.zeroize();
    }
}

#[derive(Serialize)]
struct LocalHostDocument<'a> {
    schema_version: u8,
    protocol: &'static str,
    id: &'a str,
    name: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    group_id: Option<&'a str>,
    sort_order: i64,
    created_at: &'a str,
    updated_at: &'a str,
    migration_origin: &'a str,
    local: LocalHostFields<'a>,
}

#[derive(Serialize)]
struct LocalHostFields<'a> {
    shell: &'a str,
    args: &'a [String],
    #[serde(skip_serializing_if = "Option::is_none")]
    cwd: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    environment_ref: Option<&'a str>,
}

#[derive(Deserialize)]
struct ExistingLocalHost {
    id: String,
    protocol: String,
    name: String,
    group_id: Option<String>,
    sort_order: i64,
    created_at: String,
    updated_at: String,
    migration_origin: Option<String>,
    local: ExistingLocalFields,
}

#[derive(Deserialize)]
struct ExistingLocalFields {
    shell: String,
    #[serde(default)]
    args: Vec<String>,
    cwd: Option<String>,
    environment_ref: Option<String>,
}

/// 原地迁移按已完成的契约决定是否创建缺失主机；跨根导入始终保护目标快照。
#[derive(Clone, Copy)]
pub(super) enum ProfileHostMode {
    InPlace { create_missing: bool },
    ExternalImport,
}

/// 同一映射供 workspace、Agent 与主机快照共同使用，避免独立生成不同 ID。
pub(super) struct ProfileHostPlan {
    #[allow(dead_code)]
    pub(super) mapping: BTreeMap<String, String>,
    pub(super) edits: Vec<FileEdit>,
}

/// 原地迁移的 salvage 结果：保留稳定映射，同时携带损坏文件隔离计划与提示。
pub(super) struct ProfileHostSalvagePlan {
    pub(super) mapping: BTreeMap<String, String>,
    pub(super) outcome: PlannerOutcome,
}

#[derive(Serialize)]
struct InitialProfileDocument<'a> {
    schema_version: u8,
    id: &'a str,
    name: &'a str,
    shell: &'a str,
    args: Vec<&'a str>,
    is_default: bool,
    sort_order: i64,
    created_at: &'a str,
    updated_at: &'a str,
}

/// 自动生成只用于全新配置根；与用户显式重新扫描使用相同 ID，避免重复创建。
pub(super) fn plan_initial_profiles() -> AppResult<Vec<FileEdit>> {
    let candidates = SystemLocalShellDiscovery::new().discover(&CancellationToken::new())?;
    let candidates = candidates
        .into_iter()
        .filter(|candidate| {
            candidate.program().to_str().is_some()
                && candidate
                    .args()
                    .iter()
                    .all(|argument| argument.to_str().is_some())
        })
        .collect::<Vec<_>>();
    if candidates.is_empty() {
        return Ok(Vec::new());
    }
    let default_program = SystemDefaultLocalShellProvider::new()
        .resolve_default()?
        .program;
    let default_ix = candidates
        .iter()
        .position(|candidate| programs_match(candidate, &default_program))
        .unwrap_or(0);
    let timestamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_err(|_| AppError::infrastructure("初始化 Profile 的系统时钟无效"))?
        .as_secs()
        .to_string();
    let mut edits = Vec::with_capacity(candidates.len());
    for (ix, candidate) in candidates.iter().enumerate() {
        let id = candidate.standard_profile_id();
        let shell = candidate
            .program()
            .to_str()
            .ok_or_else(|| AppError::invalid("系统 Shell 路径无法表示"))?;
        let args = candidate
            .args()
            .iter()
            .map(|argument| {
                argument
                    .to_str()
                    .ok_or_else(|| AppError::invalid("系统 Shell 参数无法表示"))
            })
            .collect::<AppResult<Vec<_>>>()?;
        let document = InitialProfileDocument {
            schema_version: 1,
            id: &id,
            name: candidate.display_name(),
            shell,
            args,
            is_default: ix == default_ix,
            sort_order: i64::try_from(ix).map_err(|_| AppError::invalid("系统 Shell 数量超限"))?,
            created_at: &timestamp,
            updated_at: &timestamp,
        };
        let source = toml::to_string_pretty(&document)
            .map_err(|_| AppError::invalid("系统 Profile 无法编码"))?;
        let path = ConfigDocumentPath::Profile(id);
        configuration::validate_current_configuration_document(&path, &source)?;
        edits.push(FileEdit {
            relative_path: path
                .relative_path()
                .map_err(|_| AppError::invalid("系统 Profile ID 无效"))?,
            before: None,
            after: source.into_bytes(),
        });
    }
    Ok(edits)
}

/// 使用系统解析出的默认可执行文件确定唯一默认项；无法精确匹配时由调用方选择首项。
fn programs_match(candidate: &LocalShellCandidate, default: &std::ffi::OsStr) -> bool {
    let candidate = candidate.program().to_string_lossy();
    let default = default.to_string_lossy();
    if cfg!(windows) {
        candidate.eq_ignore_ascii_case(&default)
    } else {
        candidate == default
    }
}

/// 原地迁移以来源标记认领现有主机，保留用户编辑；契约 3 及以后不重建缺失快照。
/// 契约 1、2 和无标记旧根仍须首次创建；跨根导入则严格比较已有快照以防覆盖。
/// 查找来源先于空 ID 分配，避免基础 ID 被删除后漏掉已有后缀主机。
/// @author kongweiguang
pub(super) fn plan_profile_hosts(
    source_root: &Path,
    target_root: &Path,
    vault_edits: &mut Vec<FileEdit>,
    imported_groups: &BTreeSet<String>,
    mode: ProfileHostMode,
) -> AppResult<ProfileHostPlan> {
    let plan = plan_profile_hosts_internal(
        source_root,
        target_root,
        vault_edits,
        imported_groups,
        mode,
        false,
    )?;
    if !plan.outcome.quarantine.is_empty() {
        return Err(AppError::conflict(
            "Profile 或主机分组迁移存在不可自动隔离的损坏项",
        ));
    }
    Ok(ProfileHostPlan {
        mapping: plan.mapping,
        edits: plan.outcome.edits,
    })
}

/// 原地迁移逐文件 salvages：损坏 Profile/分组独立隔离，悬空分组引用清除为未分组，其他配置继续迁移。
///
/// @author kongweiguang
pub(super) fn plan_profile_hosts_outcome(
    source_root: &Path,
    target_root: &Path,
    vault_edits: &mut Vec<FileEdit>,
    imported_groups: &BTreeSet<String>,
    mode: ProfileHostMode,
) -> AppResult<ProfileHostSalvagePlan> {
    plan_profile_hosts_internal(
        source_root,
        target_root,
        vault_edits,
        imported_groups,
        mode,
        true,
    )
}

/// 同一映射与主机创建逻辑由严格导入和自愈迁移共用，仅损坏文件处理策略不同。
#[allow(clippy::too_many_arguments)]
fn plan_profile_hosts_internal(
    source_root: &Path,
    target_root: &Path,
    vault_edits: &mut Vec<FileEdit>,
    imported_groups: &BTreeSet<String>,
    mode: ProfileHostMode,
    salvage: bool,
) -> AppResult<ProfileHostSalvagePlan> {
    let mut outcome = PlannerOutcome::new();
    let mut profiles = if salvage {
        read_legacy_profiles_salvage(source_root, &mut outcome)
    } else {
        read_legacy_profiles(source_root)?
    };
    let source_identity = source_identity(source_root)?;
    let (mut groups, quarantined_hosts) = if salvage {
        let groups = group_ids_salvage(target_root, &mut outcome);
        let quarantined_hosts = scan_corrupt_host_files(target_root, &mut outcome);
        (groups, quarantined_hosts)
    } else {
        (group_ids(target_root)?, BTreeSet::new())
    };
    // 后续读取现有主机时必须跳过这些已进入隔离计划的文件，同时 occupied 仍保留其 stem ID，
    // 避免损坏的 local-* 文件阻断有效 Profile 迁移或造成文件名冲突。
    groups.extend(imported_groups.iter().cloned());
    if salvage {
        for profile in &mut profiles {
            if profile
                .sidebar_group_id
                .as_ref()
                .is_some_and(|id| !groups.contains(id))
            {
                profile.sidebar_group_id = None;
                outcome.push_issue(
                    "dangling_profile_group_cleared",
                    DataMigrationSubsystem::Configuration,
                    RecoveryImpact::Notice,
                    Some(format!("profiles/{}.toml", profile.id)),
                    Some("Profile 引用的主机分组不存在，已清除分组引用".to_owned()),
                );
            }
        }
    }
    if profiles.is_empty() {
        return Ok(ProfileHostSalvagePlan {
            mapping: BTreeMap::new(),
            outcome,
        });
    }
    let mut occupied = existing_host_paths(target_root)?;
    let existing_hosts = existing_migrated_hosts(&occupied, &quarantined_hosts)?;
    let normalized_vault = vault_edits.first().map(|edit| edit.after.as_slice());
    let mut mapping = BTreeMap::new();
    let mut create = Vec::new();
    for profile in &profiles {
        let origin = migration_origin(&source_identity, &profile.id);
        let matching = existing_hosts.get(&origin);
        if matches!(mode, ProfileHostMode::ExternalImport)
            && let Some(hosts) = matching
        {
            for host in hosts {
                if !host_matches_profile(target_root, host, profile, normalized_vault)? {
                    return Err(AppError::conflict("已迁移的本地主机已被修改，导入未覆盖"));
                }
            }
        }
        if let Some(host) = matching.and_then(|hosts| hosts.first()) {
            if mapping
                .insert(profile.id.clone(), host.id.clone())
                .is_some()
            {
                return Err(AppError::conflict("旧 Profile ID 重复，迁移未执行"));
            }
            continue;
        }
        if matches!(
            mode,
            ProfileHostMode::InPlace {
                create_missing: false
            }
        ) {
            continue;
        }
        if !salvage
            && profile
                .sidebar_group_id
                .as_ref()
                .is_some_and(|id| !groups.contains(id))
        {
            return Err(AppError::conflict("本地主机的旧分组不存在，迁移未执行"));
        }
        let base = format!("local-{}", journal::sha256(profile.id.as_bytes()));
        let mut suffix = 0usize;
        let host_id = loop {
            let candidate = if suffix == 0 {
                base.clone()
            } else {
                format!("{base}-{suffix}")
            };
            if !occupied.contains_key(&candidate.to_ascii_lowercase()) {
                break candidate;
            }
            suffix = suffix
                .checked_add(1)
                .ok_or_else(|| AppError::conflict("本地主机 ID 无法分配"))?;
            if suffix > MAX_PROFILE_COUNT {
                return Err(AppError::conflict("本地主机 ID 冲突过多"));
            }
        };
        if mapping
            .insert(profile.id.clone(), host_id.clone())
            .is_some()
        {
            return Err(AppError::conflict("旧 Profile ID 重复，迁移未执行"));
        }
        occupied.insert(
            host_id.to_ascii_lowercase(),
            target_root.join("hosts").join(format!("{host_id}.toml")),
        );
        create.push((profile, host_id, origin));
    }

    let environments = create
        .iter()
        .map(|(profile, host_id, _)| (host_id.clone(), &profile.env))
        .collect::<BTreeMap<_, _>>();
    let sealed =
        profile_migration::seal_profile_environments(target_root, &environments, normalized_vault)
            .map_err(|source| {
                AppError::infrastructure_with_source("封存本地主机环境失败", source)
            })?;
    let mut references = BTreeMap::new();
    if let Some(sealed) = sealed {
        // 严格导入模式下单条加密失败仍整体拒绝；自愈迁移只跳过失败项并提示。
        if !salvage && !sealed.failed.is_empty() {
            return Err(AppError::conflict(
                "部分 Profile 环境变量加密失败，严格导入未执行",
            ));
        }
        if salvage {
            for host_id in &sealed.failed {
                if let Some((profile, _, _)) = create.iter().find(|(_, id, _)| id == host_id) {
                    outcome.push_issue(
                        "profile_environment_seal_failed",
                        DataMigrationSubsystem::Configuration,
                        RecoveryImpact::Notice,
                        Some(format!("profiles/{}.toml", profile.id)),
                        Some("Profile 环境变量加密失败，已跳过凭据引用但保留主机配置".to_owned()),
                    );
                }
            }
        }
        references = sealed.references;
        // 所有条目均失败时不改写 Vault，避免产生无意义的空事务。
        let has_new_entries = !references.is_empty() || sealed.new_key.is_some();
        if has_new_entries || sealed.failed.is_empty() {
            vault_edits.clear();
            if let Some(key) = sealed.new_key {
                vault_edits.push(FileEdit {
                    relative_path: PathBuf::from("secrets/vault-key.toml"),
                    before: None,
                    after: key.as_slice().to_vec(),
                });
            }
            vault_edits.push(FileEdit {
                relative_path: PathBuf::from("secrets/vault.toml"),
                before: sealed.vault_before.as_ref().map(|bytes| bytes.to_vec()),
                after: sealed.vault_after,
            });
        }
    }

    let mut edits = Vec::with_capacity(create.len() + profiles.len());
    for (profile, host_id, origin) in create {
        let document = LocalHostDocument {
            schema_version: 3,
            protocol: "local",
            id: &host_id,
            name: &profile.name,
            group_id: profile.sidebar_group_id.as_deref(),
            sort_order: profile.sort_order,
            created_at: &profile.created_at,
            updated_at: &profile.updated_at,
            migration_origin: &origin,
            local: LocalHostFields {
                shell: &profile.shell,
                args: &profile.args,
                cwd: profile.cwd.as_deref(),
                environment_ref: references.get(&host_id).map(String::as_str),
            },
        };
        let after = toml::to_string_pretty(&document)
            .map_err(|_| AppError::invalid("本地主机快照无法编码"))?;
        let path = ConfigDocumentPath::Host(host_id);
        configuration::validate_current_configuration_document(&path, &after)?;
        edits.push(FileEdit {
            relative_path: path
                .relative_path()
                .map_err(|_| AppError::invalid("本地主机 ID 无效"))?,
            before: None,
            after: after.into_bytes(),
        });
    }
    if matches!(mode, ProfileHostMode::InPlace { .. }) {
        for profile in &profiles {
            // 仅原本就没有分组字段的 Profile 生成无改写哨兵；有字段的由配置迁移统一移除，
            // 避免同一路径出现两份 CAS 编辑，也确保悬空分组字段被清零。
            if profile.sidebar_group_id.is_none() && !profile.had_group_field {
                let path = ConfigDocumentPath::Profile(profile.id.clone());
                edits.push(FileEdit {
                    relative_path: path
                        .relative_path()
                        .map_err(|_| AppError::invalid("Profile ID 无效"))?,
                    before: Some(profile.source.clone()),
                    after: profile.source.clone(),
                });
            }
        }
    }
    outcome.edits.extend(edits);
    Ok(ProfileHostSalvagePlan { mapping, outcome })
}
/// 判断本轮是否真的需要读取 Vault；无环境 Profile 不应因孤立的历史 key 被迫归档。
pub(super) fn profiles_require_credentials(root: &Path) -> bool {
    match read_legacy_profiles(root) {
        Ok(profiles) => profiles.iter().any(|profile| !profile.env.is_empty()),
        Err(_) => fs::read_dir(root.join("profiles"))
            .map(|entries| {
                entries
                    .filter_map(Result::ok)
                    .any(|entry| entry.path().extension() == Some(OsStr::new("toml")))
            })
            .unwrap_or(false),
    }
}

/// 只接受根内普通 Profile 文件和稳定文件名，不能通过链接迁入外部文件。
fn read_legacy_profiles(root: &Path) -> AppResult<Vec<LegacyProfile>> {
    let directory = root.join("profiles");
    match fs::symlink_metadata(&directory) {
        Ok(metadata) if metadata.is_dir() && !metadata.file_type().is_symlink() => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        _ => return Err(AppError::conflict("Profile 目录不可安全读取")),
    }
    let mut entries = fs::read_dir(&directory)
        .map_err(|source| AppError::infrastructure_with_source("读取 Profile 目录失败", source))?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|source| AppError::infrastructure_with_source("读取 Profile 列表失败", source))?;
    entries.sort_by_key(|entry| entry.file_name());
    let mut profiles = Vec::new();
    for entry in entries {
        if entry.path().extension() != Some(OsStr::new("toml")) {
            continue;
        }
        if profiles.len() >= MAX_PROFILE_COUNT {
            return Err(AppError::invalid("Profile 数量超出迁移限制"));
        }
        let file_type = entry
            .file_type()
            .map_err(|_| AppError::conflict("Profile 路径不可读取"))?;
        if file_type.is_symlink() || !file_type.is_file() {
            return Err(AppError::conflict("Profile 迁移只接受普通文件"));
        }
        let file_name = entry
            .file_name()
            .into_string()
            .map_err(|_| AppError::invalid("Profile 文件名无效"))?;
        let id = Path::new(&file_name)
            .file_stem()
            .and_then(OsStr::to_str)
            .ok_or_else(|| AppError::invalid("Profile 文件名无效"))?;
        let path = ConfigDocumentPath::Profile(id.to_owned());
        if path
            .relative_path()
            .map_err(|_| AppError::invalid("Profile ID 无效"))?
            != PathBuf::from("profiles").join(&file_name)
        {
            return Err(AppError::invalid("Profile 文件名与 ID 不一致"));
        }
        let mut source =
            zeroize::Zeroizing::new(fs::read(entry.path()).map_err(|source| {
                AppError::infrastructure_with_source("读取 Profile 失败", source)
            })?);
        if source.len() > 16 * 1024 * 1024 {
            return Err(AppError::invalid("Profile 文件超出迁移限制"));
        }
        let text = std::str::from_utf8(source.as_slice())
            .map_err(|_| AppError::invalid("Profile 不是有效 UTF-8"))?;
        let mut profile: LegacyProfile =
            toml::from_str(text).map_err(|_| AppError::invalid("Profile 结构无效"))?;
        if profile.id != id {
            return Err(AppError::invalid("Profile 文件名与 ID 不一致"));
        }
        let mut template = text
            .parse::<toml_edit::DocumentMut>()
            .map_err(|_| AppError::invalid("Profile 结构无效"))?;
        profile.had_group_field = template.remove("sidebar_group_id").is_some();
        configuration::validate_current_configuration_document(&path, &template.to_string())?;
        profile.source = source.to_vec();
        profiles.push(profile);
        source.zeroize();
    }
    Ok(profiles)
}

/// 损坏的单份 Profile 只隔离该文件并继续处理其他 Profile；目录链接只给提示不跟进。
fn read_legacy_profiles_salvage(root: &Path, outcome: &mut PlannerOutcome) -> Vec<LegacyProfile> {
    let directory = root.join("profiles");
    match fs::symlink_metadata(&directory) {
        Ok(metadata) if metadata.is_dir() && !metadata.file_type().is_symlink() => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Vec::new(),
        _ => {
            outcome.push_issue(
                "unsafe_profile_directory",
                DataMigrationSubsystem::Configuration,
                RecoveryImpact::Notice,
                Some("profiles".to_owned()),
                Some("Profile 目录不是安全目录，已跳过".to_owned()),
            );
            return Vec::new();
        }
    }
    let mut entries = match fs::read_dir(&directory) {
        Ok(entries) => entries.filter_map(Result::ok).collect::<Vec<_>>(),
        Err(_) => {
            outcome.push_issue(
                "unsafe_profile_directory",
                DataMigrationSubsystem::Configuration,
                RecoveryImpact::Notice,
                Some("profiles".to_owned()),
                Some("Profile 目录不可读取".to_owned()),
            );
            return Vec::new();
        }
    };
    entries.sort_by_key(|entry| entry.file_name());
    let mut profiles = Vec::new();
    for entry in entries {
        if entry.path().extension() != Some(OsStr::new("toml")) {
            continue;
        }
        if profiles.len() >= MAX_PROFILE_COUNT {
            outcome.push_issue(
                "profile_limit_exceeded",
                DataMigrationSubsystem::Configuration,
                RecoveryImpact::Notice,
                Some("profiles".to_owned()),
                Some("Profile 数量超出迁移限制，其余文件已跳过".to_owned()),
            );
            break;
        }
        let file_name = entry.file_name().to_string_lossy().into_owned();
        let relative = PathBuf::from("profiles").join(&file_name);
        let relative_text = relative.to_string_lossy().replace('\\', "/");
        let file_type = match entry.file_type() {
            Ok(file_type) => file_type,
            Err(_) => continue,
        };
        if file_type.is_symlink() || !file_type.is_file() {
            outcome.push_issue(
                "unsafe_profile_path",
                DataMigrationSubsystem::Configuration,
                RecoveryImpact::Notice,
                Some(relative_text),
                Some("Profile 路径包含链接或非普通文件，已跳过".to_owned()),
            );
            continue;
        }
        let mut corrupt = false;
        let profile = (|| -> AppResult<Option<LegacyProfile>> {
            let metadata = fs::symlink_metadata(entry.path()).map_err(|source| {
                AppError::infrastructure_with_source("读取 Profile 元数据失败", source)
            })?;
            if metadata.len() > 16 * 1024 * 1024 {
                return Ok(None);
            }
            let source = zeroize::Zeroizing::new(fs::read(entry.path()).map_err(|source| {
                AppError::infrastructure_with_source("读取 Profile 失败", source)
            })?);
            let id = Path::new(&file_name)
                .file_stem()
                .and_then(OsStr::to_str)
                .ok_or_else(|| AppError::invalid("Profile 文件名无效"))?;
            let path = ConfigDocumentPath::Profile(id.to_owned());
            if path
                .relative_path()
                .map_err(|_| AppError::invalid("Profile ID 无效"))?
                != relative
            {
                return Err(AppError::invalid("Profile 文件名与 ID 不一致"));
            }
            let text = std::str::from_utf8(source.as_slice())
                .map_err(|_| AppError::invalid("Profile 不是有效 UTF-8"))?;
            let mut profile: LegacyProfile =
                toml::from_str(text).map_err(|_| AppError::invalid("Profile 结构无效"))?;
            if profile.id != id {
                return Err(AppError::invalid("Profile 文件名与 ID 不一致"));
            }
            let mut template = text
                .parse::<toml_edit::DocumentMut>()
                .map_err(|_| AppError::invalid("Profile 结构无效"))?;
            profile.had_group_field = template.remove("sidebar_group_id").is_some();
            configuration::validate_current_configuration_document(&path, &template.to_string())?;
            profile.source = source.to_vec();
            Ok(Some(profile))
        })();
        let profile = match profile {
            Ok(Some(profile)) => Some(profile),
            Ok(None) | Err(_) => {
                corrupt = true;
                None
            }
        };
        if let Some(profile) = profile {
            profiles.push(profile);
        }
        if corrupt {
            outcome.push_quarantine(
                DataMigrationSubsystem::Configuration,
                relative,
                "corrupt_profile",
                RecoveryImpact::Notice,
                Some("Profile 无法解析或不符合当前格式，已归档".to_owned()),
                true,
            );
        }
    }
    profiles
}

/// 读取主机分组；损坏或不可读时隔离该单文件并返回空集合，让 Profile 分组引用安全清空。
fn group_ids_salvage(root: &Path, outcome: &mut PlannerOutcome) -> BTreeSet<String> {
    let directory = root.join("hosts");
    match fs::symlink_metadata(&directory) {
        Ok(metadata) if metadata.is_dir() && !metadata.file_type().is_symlink() => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => return BTreeSet::new(),
        _ => {
            outcome.push_issue(
                "unsafe_host_directory",
                DataMigrationSubsystem::Configuration,
                RecoveryImpact::Notice,
                Some("hosts".to_owned()),
                Some("主机目录不是安全目录，已跳过".to_owned()),
            );
            return BTreeSet::new();
        }
    }
    let relative = PathBuf::from("hosts/groups.toml");
    let path = root.join(&relative);
    let metadata = match fs::symlink_metadata(&path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return BTreeSet::new(),
        Err(_) => {
            outcome.push_issue(
                "unsafe_host_groups_path",
                DataMigrationSubsystem::Configuration,
                RecoveryImpact::Notice,
                Some("hosts/groups.toml".to_owned()),
                Some("主机分组路径不可读取".to_owned()),
            );
            return BTreeSet::new();
        }
    };
    if metadata.file_type().is_symlink() || !metadata.is_file() {
        outcome.push_issue(
            "unsafe_host_groups_path",
            DataMigrationSubsystem::Configuration,
            RecoveryImpact::Notice,
            Some("hosts/groups.toml".to_owned()),
            Some("主机分组路径不是可安全归档的普通文件".to_owned()),
        );
        return BTreeSet::new();
    }
    let valid = metadata.len() <= 16 * 1024 * 1024
        && fs::read(&path).ok().is_some_and(|bytes| {
            let Ok(text) = std::str::from_utf8(&bytes) else {
                return false;
            };
            configuration::validate_current_configuration_document(
                &ConfigDocumentPath::HostGroups,
                text,
            )
            .is_ok()
                && toml::from_str::<toml::Value>(text).is_ok()
        });
    if !valid {
        outcome.push_quarantine(
            DataMigrationSubsystem::Configuration,
            relative,
            "corrupt_host_groups",
            RecoveryImpact::Notice,
            Some("主机分组文件无法解析或不符合当前格式，已归档".to_owned()),
            true,
        );
        return BTreeSet::new();
    }
    let Ok(bytes) = fs::read(&path) else {
        return BTreeSet::new();
    };
    let Ok(text) = std::str::from_utf8(&bytes) else {
        return BTreeSet::new();
    };
    let Ok(value) = toml::from_str::<toml::Value>(text) else {
        return BTreeSet::new();
    };
    value
        .get("groups")
        .and_then(toml::Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|group| {
            group
                .get("id")
                .and_then(toml::Value::as_str)
                .map(str::to_owned)
        })
        .collect()
}

/// 扫描明显损坏或非普通的主机文件；具体 schema 迁移仍由 configuration planner 继续逐文件处理。
fn scan_corrupt_host_files(root: &Path, outcome: &mut PlannerOutcome) -> BTreeSet<PathBuf> {
    let mut quarantined = BTreeSet::new();
    let directory = root.join("hosts");
    let Ok(metadata) = fs::symlink_metadata(&directory) else {
        return quarantined;
    };
    if metadata.file_type().is_symlink() || !metadata.is_dir() {
        return quarantined;
    }
    let Ok(entries) = fs::read_dir(&directory) else {
        return quarantined;
    };
    let mut entries = entries.filter_map(Result::ok).collect::<Vec<_>>();
    entries.sort_by_key(|entry| entry.file_name());
    for entry in entries {
        let path = entry.path();
        if path.extension() != Some(OsStr::new("toml")) {
            continue;
        }
        if entry.file_name() == OsStr::new("groups.toml") {
            continue;
        }
        let Some(file_name) = entry.file_name().into_string().ok() else {
            continue;
        };
        let relative = PathBuf::from("hosts").join(&file_name);
        let relative_text = relative.to_string_lossy().replace('\\', "/");
        let file_type = match entry.file_type() {
            Ok(file_type) => file_type,
            Err(_) => continue,
        };
        if file_type.is_symlink() || !file_type.is_file() {
            outcome.push_issue(
                "unsafe_host_path",
                DataMigrationSubsystem::Configuration,
                RecoveryImpact::Notice,
                Some(relative_text),
                Some("主机配置路径包含链接或非普通文件，已跳过".to_owned()),
            );
            continue;
        }
        let metadata = match fs::symlink_metadata(&path) {
            Ok(metadata) => metadata,
            Err(_) => continue,
        };
        let corrupt = metadata.len() > 16 * 1024 * 1024
            || fs::read(&path).ok().is_none_or(|bytes| {
                std::str::from_utf8(&bytes)
                    .ok()
                    .is_none_or(|text| toml::from_str::<toml::Value>(text).is_err())
            });
        if corrupt {
            quarantined.insert(path.clone());
            outcome.push_quarantine(
                DataMigrationSubsystem::Configuration,
                relative,
                "corrupt_host_configuration",
                RecoveryImpact::Notice,
                Some("主机配置无法解析，已归档".to_owned()),
                true,
            );
        }
    }
    quarantined
}
/// 以规范化源根身份区分不同导入来源，相同来源的重复导入产生同一摘要。
fn source_identity(root: &Path) -> AppResult<String> {
    let canonical = fs::canonicalize(root)
        .map_err(|source| AppError::infrastructure_with_source("确认迁移来源失败", source))?;
    let path = canonical.to_string_lossy();
    let stable = if cfg!(windows) {
        path.to_lowercase()
    } else {
        path.into_owned()
    };
    Ok(journal::sha256(stable.as_bytes()))
}

/// 来源身份与 Profile ID 均作为有界字段参与摘要，避免不同来源同名模板被错误合并。
fn migration_origin(source_identity: &str, profile_id: &str) -> String {
    journal::sha256(format!("{source_identity}\0{profile_id}").as_bytes())
}

/// 旧分组必须已在目标根中存在，无法确定归属时阻止静默丢失关系。
fn group_ids(root: &Path) -> AppResult<BTreeSet<String>> {
    let directory = root.join("hosts");
    match fs::symlink_metadata(&directory) {
        Ok(metadata) if metadata.is_dir() && !metadata.file_type().is_symlink() => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(BTreeSet::new()),
        _ => return Err(AppError::conflict("主机分组目录不可安全读取")),
    }
    let path = root.join("hosts").join("groups.toml");
    match fs::symlink_metadata(&path) {
        Ok(metadata)
            if metadata.is_file()
                && !metadata.file_type().is_symlink()
                && metadata.len() <= 16 * 1024 * 1024 => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(BTreeSet::new()),
        _ => return Err(AppError::conflict("主机分组文件不可安全读取")),
    }
    let bytes = match fs::read(&path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(BTreeSet::new()),
        Err(source) => {
            return Err(AppError::infrastructure_with_source(
                "读取主机分组失败",
                source,
            ));
        }
    };
    let text = std::str::from_utf8(&bytes).map_err(|_| AppError::invalid("主机分组无效"))?;
    configuration::validate_current_configuration_document(&ConfigDocumentPath::HostGroups, text)?;
    let value: toml::Value = toml::from_str(text).map_err(|_| AppError::invalid("主机分组无效"))?;
    Ok(value
        .get("groups")
        .and_then(toml::Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|group| {
            group
                .get("id")
                .and_then(toml::Value::as_str)
                .map(str::to_owned)
        })
        .collect())
}

/// Windows 文件名大小写不敏感，因此即使在其他平台测试也采用相同的冲突规则。
fn existing_host_paths(root: &Path) -> AppResult<BTreeMap<String, PathBuf>> {
    let directory = root.join("hosts");
    match fs::symlink_metadata(&directory) {
        Ok(metadata) if metadata.is_dir() && !metadata.file_type().is_symlink() => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(BTreeMap::new()),
        _ => return Err(AppError::conflict("主机目录不可安全读取")),
    }
    let mut paths = BTreeMap::new();
    for entry in fs::read_dir(directory).map_err(|_| AppError::conflict("主机目录不可读取"))?
    {
        let entry = entry.map_err(|_| AppError::conflict("主机目录不可读取"))?;
        let path = entry.path();
        if path
            .extension()
            .and_then(OsStr::to_str)
            .is_none_or(|extension| !extension.eq_ignore_ascii_case("toml"))
        {
            continue;
        }
        let id = path
            .file_stem()
            .and_then(OsStr::to_str)
            .ok_or_else(|| AppError::invalid("主机文件名无效"))?;
        if paths
            .insert(id.to_ascii_lowercase(), path.clone())
            .is_some()
        {
            return Err(AppError::conflict("主机 ID 存在大小写冲突"));
        }
    }
    Ok(paths)
}

/// 按来源索引现有本地主机，覆盖被删除的基础 ID 与仍存在的后缀，且不依赖用户可编辑字段。
/// 同来源多份快照保留稳定文件名顺序；外部导入会逐个检查，不能借重复来源绕过冲突保护。
/// @author kongweiguang
fn existing_migrated_hosts(
    occupied: &BTreeMap<String, PathBuf>,
    quarantined_paths: &BTreeSet<PathBuf>,
) -> AppResult<BTreeMap<String, Vec<ExistingLocalHost>>> {
    let mut hosts: BTreeMap<String, Vec<ExistingLocalHost>> = BTreeMap::new();
    for (id, path) in occupied {
        if !id.starts_with("local-") {
            continue;
        }
        // 已计划隔离的损坏 local-* 文件不能再次阻断读取；occupied 已保留其 stem ID。
        if quarantined_paths.contains(path) {
            continue;
        }
        let metadata =
            fs::symlink_metadata(path).map_err(|_| AppError::conflict("主机文件已变化"))?;
        if metadata.file_type().is_symlink() || !metadata.is_file() {
            continue;
        }
        if metadata.len() > 16 * 1024 * 1024 {
            return Err(AppError::invalid("主机文件超出迁移限制"));
        }
        let source =
            fs::read_to_string(path).map_err(|_| AppError::conflict("主机文件不可读取"))?;
        let Ok(host) = toml::from_str::<ExistingLocalHost>(&source) else {
            continue;
        };
        if host.protocol == "local"
            && let Some(origin) = host.migration_origin.clone()
        {
            hosts.entry(origin).or_default().push(host);
        }
    }
    Ok(hosts)
}

/// 二次导入只接受尚未更改的快照；环境值以 Vault 解密结果比较，不写入日志。
fn host_matches_profile(
    root: &Path,
    host: &ExistingLocalHost,
    profile: &LegacyProfile,
    normalized_vault: Option<&[u8]>,
) -> AppResult<bool> {
    if host.name != profile.name
        || host.group_id != profile.sidebar_group_id
        || host.sort_order != profile.sort_order
        || host.created_at != profile.created_at
        || host.updated_at != profile.updated_at
        || host.local.shell != profile.shell
        || host.local.args != profile.args
        || host.local.cwd != profile.cwd
    {
        return Ok(false);
    }
    profile_migration::profile_environment_matches(
        root,
        &host.id,
        host.local.environment_ref.as_deref(),
        &profile.env,
        normalized_vault,
    )
    .map_err(|source| AppError::infrastructure_with_source("核对本地主机环境失败", source))
}

#[cfg(test)]
#[path = "../../tests/support/data_migration_profile_hosts_unit.rs"]
mod tests;
