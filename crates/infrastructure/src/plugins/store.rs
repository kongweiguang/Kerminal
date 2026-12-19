//! 单一插件状态文件 `state.toml` 的内容指纹 CAS 与 schema v2→v3 平滑升级。
//!
//! 阶段 2 移除 `builtins`、`pending`、`failures`、`pending_failures` 等冗余字段，
//! 并把启动防崩溃标记拆至独立的 `.boot.toml`，使 `state.toml` 只保留启停开关、
//! 开发链接与市场来源；未知或未来版本（`schema < 2` 或 `schema > 3`）一律拒绝，
//! 绝不静默覆盖原文件。
//!
//! @author kongweiguang

use std::{
    collections::BTreeMap,
    fs::{self, File},
    io::{self, Read, Write},
    path::{Path, PathBuf},
};

use kerminal_domain::plugins::{
    PLUGIN_STORE_SCHEMA, PluginBootMarker, PluginBootPhase, PluginId, PluginStoreState,
};
use sha2::{Digest, Sha256};
use thiserror::Error;

use super::layout::{self, LayoutError};
use crate::storage::{
    AtomicCommitError, CommitMode, StorageCoordinator, commit_staged_file,
    commit_staged_file_with_replace_retry, remove_file_with_parent_sync,
};

const MAX_STATE_BYTES: u64 = 16 * 1024 * 1024;
const MAX_RECOVERY_BYTES: u64 = MAX_STATE_BYTES + 4096;
/// `.boot.toml` 当前显式 schema；旧标记没有 schema 字段，按当前代隐式接受。
pub const PLUGIN_BOOT_MARKER_SCHEMA: u64 = 1;
/// 启动标记有界读取上限；超过上限视为不可分类的受保护状态。
pub const MAX_BOOT_MARKER_BYTES: u64 = 64 * 1024;
const MAX_RECOVERIES_PER_LIST: usize = 1024;
const MAX_PLUGINS: usize = 4096;
const MAX_MARKETPLACE_SOURCES: usize = 256;
const MAX_SOURCE_URL_BYTES: usize = 2048;

/// `.boot.toml` 的共享只读探测结果；store 与布局分类器必须使用同一份解析规则。
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum BootMarkerProbe {
    Missing,
    Valid(PluginBootMarker),
    Corrupt,
    Oversized,
    FutureSchema,
}

/// TOML 顶层整数 token 的原始分类；先于 TOML 解析器识别 i64/u64 溢出。
pub(crate) enum TomlIntegerToken {
    Value(u64),
    Overflow(String),
    NotInteger,
}

/// JSON schema 数字的原始分类；`as_u64() == None` 不再一律等于损坏。
pub(crate) enum JsonSchemaNumber {
    Value(u64),
    Future(String),
    Invalid,
}

/// 扫描 TOML 顶层指定键的十进制整数 token，避免解析器在整数溢出时丢失未来 schema 证据。
///
/// @author kongweiguang
pub(crate) fn scan_top_level_toml_integer(text: &str, key: &str) -> Option<TomlIntegerToken> {
    let mut in_table = false;
    for raw_line in text.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if line.starts_with('[') {
            in_table = true;
            continue;
        }
        if in_table {
            continue;
        }
        let Some(rest) = strip_toml_key(line, key) else {
            continue;
        };
        let rest = rest.trim_start();
        let Some(rest) = rest.strip_prefix('=') else {
            continue;
        };
        let value = rest.trim_start();
        let end = value
            .find(|character: char| character.is_whitespace() || character == '#')
            .unwrap_or(value.len());
        let token = &value[..end];
        let normalized = token
            .chars()
            .filter(|character| *character != '_')
            .collect::<String>();
        let digits = normalized.strip_prefix('+').unwrap_or(&normalized);
        if digits.is_empty()
            || digits.starts_with('-')
            || !digits.bytes().all(|byte| byte.is_ascii_digit())
        {
            return Some(TomlIntegerToken::NotInteger);
        }
        return Some(match digits.parse::<u128>() {
            Ok(value) if value <= u64::MAX as u128 => TomlIntegerToken::Value(value as u64),
            Ok(_) | Err(_) => TomlIntegerToken::Overflow(digits.to_owned()),
        });
    }
    None
}

/// 找到 TOML 双引号键的闭合引号，跳过反斜杠转义。
fn toml_double_quoted_key_end(line: &str) -> Option<usize> {
    let bytes = line.as_bytes();
    let mut index = 1;
    while index < bytes.len() {
        match bytes[index] {
            b'\\' => index = index.saturating_add(2),
            b'\"' => return Some(index + 1),
            _ => index += 1,
        }
    }
    None
}

/// 通过 TOML 解析器解码双引号键，覆盖 `\uXXXX` 等转义。
fn decode_toml_double_quoted_key(raw_key: &str) -> Option<String> {
    let document = format!("v = {raw_key}");
    let value: toml::Value = toml::from_str(&document).ok()?;
    value.get("v")?.as_str().map(str::to_owned)
}

/// 裸键、双引号键与单引号键共用同一顶层 TOML 键匹配规则。
fn strip_toml_key<'a>(line: &'a str, key: &str) -> Option<&'a str> {
    if let Some(rest) = line.strip_prefix(key)
        && rest
            .chars()
            .next()
            .is_none_or(|character| character.is_whitespace() || character == '=')
    {
        return Some(rest);
    }
    if line.starts_with('\"') {
        let end = toml_double_quoted_key_end(line)?;
        let raw_key = &line[..end];
        return (decode_toml_double_quoted_key(raw_key).as_deref() == Some(key))
            .then_some(&line[end..]);
    }
    if let Some(rest) = line.strip_prefix('\'') {
        let closing = rest.find('\'')?;
        return (&rest[..closing] == key).then_some(&rest[closing + 1..]);
    }
    None
}

/// 将 ASCII 数字 token 分类为 u64 值或溢出未来代。
fn json_digits_to_number(digits: &str) -> JsonSchemaNumber {
    match digits.parse::<u128>() {
        Ok(value) if value <= u64::MAX as u128 => JsonSchemaNumber::Value(value as u64),
        Ok(_) | Err(_) => JsonSchemaNumber::Future(digits.to_owned()),
    }
}

/// 跳过 JSON 字符串并返回闭合引号后的字节索引。
fn skip_json_string(bytes: &[u8], start: usize) -> Option<usize> {
    if bytes.get(start) != Some(&b'\"') {
        return None;
    }
    let mut index = start + 1;
    while index < bytes.len() {
        match bytes[index] {
            b'\\' => index = index.saturating_add(2),
            b'\"' => return Some(index + 1),
            _ => index += 1,
        }
    }
    None
}

/// 当 serde_json 因超大整数直接失败时，从顶层对象原文恢复 `"schema"` 正整数证据。
///
/// @author kongweiguang
pub(crate) fn scan_top_level_json_integer(text: &str, key: &str) -> Option<JsonSchemaNumber> {
    let bytes = text.as_bytes();
    let mut containers: Vec<u8> = Vec::new();
    let mut expect_key = false;
    let mut index = 0;
    while index < bytes.len() {
        match bytes[index] {
            b'\"' => {
                let end = skip_json_string(bytes, index)?;
                if containers.len() == 1 && containers[0] == b'{' && expect_key {
                    let raw_key = &text[index..end];
                    let decoded_key = serde_json::from_str::<String>(raw_key).ok();
                    if decoded_key.as_deref() == Some(key) {
                        let mut cursor = end;
                        while cursor < bytes.len() && bytes[cursor].is_ascii_whitespace() {
                            cursor += 1;
                        }
                        if bytes.get(cursor) != Some(&b':') {
                            return Some(JsonSchemaNumber::Invalid);
                        }
                        cursor += 1;
                        while cursor < bytes.len() && bytes[cursor].is_ascii_whitespace() {
                            cursor += 1;
                        }
                        if cursor >= bytes.len() || !bytes[cursor].is_ascii_digit() {
                            return Some(JsonSchemaNumber::Invalid);
                        }
                        let start = cursor;
                        while cursor < bytes.len() && bytes[cursor].is_ascii_digit() {
                            cursor += 1;
                        }
                        let digits = &text[start..cursor];
                        while cursor < bytes.len() && bytes[cursor].is_ascii_whitespace() {
                            cursor += 1;
                        }
                        if cursor < bytes.len() && !matches!(bytes[cursor], b',' | b'}') {
                            return Some(JsonSchemaNumber::Invalid);
                        }
                        return Some(json_digits_to_number(digits));
                    }
                    expect_key = false;
                }
                index = end;
            }
            b'{' | b'[' => {
                containers.push(bytes[index]);
                if containers.len() == 1 && bytes[index] == b'{' {
                    expect_key = true;
                }
                index += 1;
            }
            b'}' | b']' => {
                containers.pop();
                expect_key = false;
                index += 1;
            }
            b',' => {
                if containers.len() == 1 && containers[0] == b'{' {
                    expect_key = true;
                }
                index += 1;
            }
            b':' => {
                if containers.len() == 1 && containers[0] == b'{' {
                    expect_key = false;
                }
                index += 1;
            }
            _ => index += 1,
        }
    }
    None
}

/// 分类 JSON schema 数字；超出 u64 的正整数 literal 或等价大浮点都视为未来代。
///
/// @author kongweiguang
pub(crate) fn probe_json_schema_number(value: &serde_json::Value) -> Option<JsonSchemaNumber> {
    let serde_json::Value::Number(number) = value else {
        return None;
    };
    if let Some(value) = number.as_u64() {
        return Some(JsonSchemaNumber::Value(value));
    }
    let literal = number.to_string();
    if !literal.is_empty() && literal.bytes().all(|byte| byte.is_ascii_digit()) {
        return Some(json_digits_to_number(&literal));
    }
    let float = number.as_f64()?;
    if float.is_finite() && float > 0.0 && float.fract() == 0.0 && float >= u64::MAX as f64 {
        return Some(JsonSchemaNumber::Future(literal));
    }
    Some(JsonSchemaNumber::Invalid)
}

/// 显式 schema 可选；当前写入仍沿用无 schema 字段的隐式当前格式。
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct BootMarkerDocument {
    #[serde(default)]
    schema: Option<i64>,
    id: String,
    phase: PluginBootPhase,
    consecutive_early_crashes: u8,
}

/// 有界、no-follow 读取并验证 `.boot.toml`；不创建目录、锁或任何写入。
///
/// @author kongweiguang
pub(crate) fn probe_boot_marker(path: &Path) -> io::Result<BootMarkerProbe> {
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Ok(BootMarkerProbe::Missing);
        }
        Err(error) => return Err(error),
    };
    if !metadata.is_file() || !safe_metadata(&metadata) {
        return Ok(BootMarkerProbe::Corrupt);
    }
    if metadata.len() > MAX_BOOT_MARKER_BYTES {
        return Ok(BootMarkerProbe::Oversized);
    }
    let file = open_read_no_follow(path)?;
    let opened = file.metadata()?;
    if !opened.is_file() || !safe_metadata(&opened) {
        return Ok(BootMarkerProbe::Corrupt);
    }
    if opened.len() > MAX_BOOT_MARKER_BYTES {
        return Ok(BootMarkerProbe::Oversized);
    }
    let mut bytes = Vec::new();
    file.take(MAX_BOOT_MARKER_BYTES + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_BOOT_MARKER_BYTES {
        return Ok(BootMarkerProbe::Oversized);
    }
    let text = match std::str::from_utf8(&bytes) {
        Ok(text) => text,
        Err(_) => return Ok(BootMarkerProbe::Corrupt),
    };
    // 裸键整数溢出时 TOML 解析器会直接失败；先保留未来 schema 证据。
    match scan_top_level_toml_integer(text, "schema") {
        Some(TomlIntegerToken::Overflow(_)) => return Ok(BootMarkerProbe::FutureSchema),
        Some(TomlIntegerToken::Value(schema)) => {
            if schema > PLUGIN_BOOT_MARKER_SCHEMA {
                return Ok(BootMarkerProbe::FutureSchema);
            }
            if schema < PLUGIN_BOOT_MARKER_SCHEMA {
                return Ok(BootMarkerProbe::Corrupt);
            }
        }
        Some(TomlIntegerToken::NotInteger) | None => {}
    }
    let value: toml::Value = match toml::from_str(text) {
        Ok(value) => value,
        Err(_) => return Ok(BootMarkerProbe::Corrupt),
    };
    // 先于字段解析识别未来 schema，避免把未来标记误归档为损坏文件。
    if let Some(schema) = value.get("schema") {
        match schema.as_integer() {
            Some(schema) if schema == PLUGIN_BOOT_MARKER_SCHEMA as i64 => {}
            Some(schema) if schema > PLUGIN_BOOT_MARKER_SCHEMA as i64 => {
                return Ok(BootMarkerProbe::FutureSchema);
            }
            _ => return Ok(BootMarkerProbe::Corrupt),
        }
    }
    let document: BootMarkerDocument = match toml::from_str(text) {
        Ok(document) => document,
        Err(_) => return Ok(BootMarkerProbe::Corrupt),
    };
    if document
        .schema
        .is_some_and(|schema| schema != PLUGIN_BOOT_MARKER_SCHEMA as i64)
        || uuid::Uuid::parse_str(&document.id).is_err()
    {
        return Ok(BootMarkerProbe::Corrupt);
    }
    Ok(BootMarkerProbe::Valid(PluginBootMarker {
        id: document.id,
        phase: document.phase,
        consecutive_early_crashes: document.consecutive_early_crashes,
    }))
}

/// 明确区分损坏、冲突与未知提交，调用方不得把任何一种当成空状态重试。
#[derive(Debug, Error)]
pub enum PluginStoreError {
    #[error("插件状态文件损坏或不受支持")]
    InvalidState,
    #[error("插件状态已被其他操作修改")]
    Conflict,
    #[error("插件状态提交结果未知，请先读回核对")]
    OutcomeUnknown {
        recovery_path: PathBuf,
        recovery_persisted: bool,
    },
    #[error("插件状态存在待处理的恢复记录")]
    RecoveryRequired { recovery_path: PathBuf },
    #[error("插件恢复记录损坏或不安全")]
    InvalidRecovery { recovery_path: PathBuf },
    #[error("插件恢复记录的准备结果未知，状态尚未提交")]
    RecoveryPreparationUnknown { recovery_path: PathBuf },
    #[error("插件恢复记录清理失败，请先读回核对")]
    RecoveryCleanupFailed {
        recovery_path: PathBuf,
        state_committed: bool,
        deletion_unknown: bool,
        #[source]
        source: io::Error,
    },
    #[error("插件恢复记录的处理结果未知，请先重新检查")]
    RecoveryResolutionUnknown {
        recovery_path: PathBuf,
        #[source]
        source: io::Error,
    },
    #[error("插件目录布局操作失败")]
    Layout(#[source] LayoutError),
    #[error("插件存储不可用")]
    Io(#[source] io::Error),
    #[error("插件存储锁不可用")]
    Lock,
}

/// 摘要保持私有，防止调用方伪造写入凭据。
#[derive(Clone, Debug)]
pub struct PluginStoreSnapshot {
    pub state: PluginStoreState,
    fingerprint: Option<[u8; 32]>,
}

impl PluginStoreSnapshot {
    /// 返回快照是否已有对应的已落盘状态文件。
    ///
    /// @author kongweiguang
    pub fn is_persisted(&self) -> bool {
        self.fingerprint.is_some()
    }
}

/// 仅描述读回时可证明的关系；旧记录缺少基线时不能推断是否未提交。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PluginRecoveryDisposition {
    Applied,
    NotApplied,
    Diverged,
    Indeterminate,
}

/// 检查结果携带私有内容摘要，处理时必须重新核对，不能伪造过期凭据。
#[derive(Clone, Debug)]
pub struct PluginRecoveryInspection {
    path: PathBuf,
    current: PluginStoreSnapshot,
    candidate: PluginStoreState,
    disposition: PluginRecoveryDisposition,
    fingerprint: [u8; 32],
}

impl PluginRecoveryInspection {
    /// 恢复路径来自存储目录，调用方应使用该路径重新发现而非自行拼接。
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// 返回检查时的权威快照，以便调用方核对实际生效状态。
    pub fn current(&self) -> &PluginStoreSnapshot {
        &self.current
    }

    /// 候选仅供比较，显式处理不会把它写入权威文件。
    pub fn candidate(&self) -> &PluginStoreState {
        &self.candidate
    }

    /// 给出检查时可证明的关系，后续处理仍会重新验证内容。
    pub fn disposition(&self) -> PluginRecoveryDisposition {
        self.disposition
    }
}

/// 已知缺失与旧记录没有基线证据是不同的情况，不能使用同一个 Option 表达。
enum RecoveryBaseline {
    Known(Option<[u8; 32]>),
    Legacy,
}

/// 当前格式严格拒绝额外和重复字段；缺失基线不能被误解为首次创建。
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct RecoveryDocumentV1 {
    recovery_schema: u32,
    #[serde(deserialize_with = "deserialize_baseline")]
    base_fingerprint: Option<[u8; 32]>,
    candidate: PluginStoreState,
}

/// 兼容旧版只有候选状态的记录，同时让每个分支各自进行严格字段校验。
#[derive(serde::Deserialize)]
#[serde(untagged)]
enum RecoveryDocument {
    Current(RecoveryDocumentV1),
    Legacy(PluginStoreState),
}

/// 要求基线字段显式存在，null 才表示提交前文件缺失。
fn deserialize_baseline<'de, D>(deserializer: D) -> Result<Option<[u8; 32]>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    <Option<[u8; 32]> as serde::Deserialize>::deserialize(deserializer)
}

/// 识别到的可就地升级来源，决定加载成功后如何写回 `state.toml`。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum UpgradeSource {
    TomlV2,
    JsonV2,
}

/// 兼容解析 `schema = 2` 的 `state.toml`：保留 `enabled`、`dev_links`、
/// `marketplace_sources` 及可选 `plugins.*.enabled`，剥离旧过渡字段。
///
/// @author kongweiguang
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct LegacyV2TomlState {
    schema: u32,
    #[serde(default)]
    marketplace_sources: Vec<String>,
    #[serde(default)]
    enabled: BTreeMap<PluginId, bool>,
    #[serde(default)]
    dev_links: BTreeMap<PluginId, PathBuf>,
    #[serde(default)]
    plugins: BTreeMap<PluginId, toml::Value>,
    #[serde(default)]
    #[allow(dead_code)]
    revision: Option<u64>,
    #[serde(default)]
    #[allow(dead_code)]
    builtins: Option<toml::Value>,
    #[serde(default)]
    #[allow(dead_code)]
    pending: Option<toml::Value>,
    #[serde(default)]
    #[allow(dead_code)]
    failures: Option<toml::Value>,
    #[serde(default)]
    #[allow(dead_code)]
    pending_failures: Option<toml::Value>,
    #[serde(default)]
    #[allow(dead_code)]
    boot: Option<toml::Value>,
}

/// 兼容解析旧版 `schema = 2` 的 `state.json`：提取启用状态并升级到 v3 `state.toml`。
///
/// @author kongweiguang
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct LegacyV2JsonState {
    schema: u32,
    #[serde(default)]
    marketplace_sources: Vec<String>,
    #[serde(default)]
    enabled: BTreeMap<PluginId, bool>,
    #[serde(default)]
    dev_links: BTreeMap<PluginId, PathBuf>,
    #[serde(default)]
    plugins: BTreeMap<PluginId, serde_json::Value>,
    #[serde(default)]
    #[allow(dead_code)]
    revision: Option<u64>,
    #[serde(default)]
    #[allow(dead_code)]
    builtins: Option<serde_json::Value>,
    #[serde(default)]
    #[allow(dead_code)]
    pending: Option<serde_json::Value>,
    #[serde(default)]
    #[allow(dead_code)]
    failures: Option<serde_json::Value>,
    #[serde(default)]
    #[allow(dead_code)]
    pending_failures: Option<serde_json::Value>,
    #[serde(default)]
    #[allow(dead_code)]
    boot: Option<serde_json::Value>,
}

/// 文件 owner 与其他配置仓储共享同一个 StorageCoordinator 锁。
#[derive(Clone)]
pub struct PluginStore {
    storage: StorageCoordinator,
}

impl PluginStore {
    /// 相对路径只由宿主定义，安装器不能通过插件元数据替换状态文件位置。
    pub fn new(storage: StorageCoordinator) -> Result<Self, PluginStoreError> {
        if !storage.root().is_absolute() {
            return Err(PluginStoreError::InvalidState);
        }
        Ok(Self { storage })
    }

    /// 暴露相同配置根，供启动快照和安装器定位受约束的插件目录。
    pub fn root(&self) -> &Path {
        self.storage.root()
    }

    /// 加载 `state.toml`；若命中 `schema = 2`（含旧 `state.json` v2）且无未处理恢复材料，
    /// 则在锁内平滑就地升级为 `schema = 3`。未知或未来 `schema < 2` / `> 3` 原样拒绝。
    ///
    /// @author kongweiguang
    pub fn load(&self) -> Result<PluginStoreSnapshot, PluginStoreError> {
        let _guard = self.storage.lock().map_err(|_| PluginStoreError::Lock)?;
        let (snapshot, upgrade_source) = self.read_with_upgrade_status_unlocked()?;
        if let Some(source) = upgrade_source
            && self.find_recoveries_unlocked(1)?.is_empty()
        {
            return self.upgrade_in_place_unlocked(snapshot.state, source);
        }
        Ok(snapshot)
    }

    /// 每批最多返回固定数量，逐条处理后可重复发现，避免异常目录耗尽内存。
    pub fn list_recoveries(&self) -> Result<Vec<PathBuf>, PluginStoreError> {
        let _guard = self.storage.lock().map_err(|_| PluginStoreError::Lock)?;
        self.find_recoveries_unlocked(MAX_RECOVERIES_PER_LIST)
    }

    /// 同时读回权威状态与恢复材料，旧格式在缺少基线时只给出保守结论。
    pub fn inspect_recovery(
        &self,
        path: &Path,
    ) -> Result<PluginRecoveryInspection, PluginStoreError> {
        let _guard = self.storage.lock().map_err(|_| PluginStoreError::Lock)?;
        self.inspect_recovery_unlocked(path)
    }

    /// 纯只读检查恢复记录：不获取存储锁、不创建锁文件，供预检分类器判断
    /// `Applied`/`NotApplied`/`Diverged`/`Indeterminate` 而不产生任何磁盘副作用。
    ///
    /// @author kongweiguang
    pub fn inspect_recovery_readonly(
        &self,
        path: &Path,
    ) -> Result<PluginRecoveryInspection, PluginStoreError> {
        self.inspect_recovery_unlocked(path)
    }

    /// 显式接受当前权威状态并移除已核对的记录；绝不重放或覆盖候选。
    pub fn resolve_recovery(
        &self,
        inspected: &PluginRecoveryInspection,
    ) -> Result<PluginStoreSnapshot, PluginStoreError> {
        let _guard = self.storage.lock().map_err(|_| PluginStoreError::Lock)?;
        let latest = self.inspect_recovery_unlocked(&inspected.path)?;
        if latest.fingerprint != inspected.fingerprint
            || latest.current.fingerprint != inspected.current.fingerprint
            || latest.current.state != inspected.current.state
        {
            return Err(PluginStoreError::Conflict);
        }
        match remove_file_with_parent_sync(&inspected.path) {
            Ok(()) => Ok(latest.current),
            Err(AtomicCommitError::NotCommitted(source)) => Err(PluginStoreError::Io(source)),
            Err(AtomicCommitError::CommitUnknown(source)) => {
                Err(PluginStoreError::RecoveryResolutionUnknown {
                    recovery_path: inspected.path.clone(),
                    source,
                })
            }
        }
    }

    /// 清理期间持有共享锁并重新读状态，避免删除刚被其他存储操作引用的版本。
    #[allow(dead_code)] // 恢复单元测试与后续维护入口共用锁内读状态。
    pub(super) fn with_locked_state<T>(
        &self,
        operation: impl FnOnce(&PluginStoreState) -> T,
    ) -> Result<T, PluginStoreError> {
        let _guard = self.storage.lock().map_err(|_| PluginStoreError::Lock)?;
        self.require_no_recovery_unlocked()?;
        let current = self.read_unlocked()?;
        Ok(operation(&current.state))
    }

    /// 仅在内容指纹与状态均匹配时提交；未知结果向上保留读回义务。
    pub fn compare_and_swap(
        &self,
        expected: &PluginStoreSnapshot,
        next: PluginStoreState,
    ) -> Result<PluginStoreSnapshot, PluginStoreError> {
        self.publish_and_compare(expected, next, || Ok(()))
    }

    /// 启动事务在统一存储锁内完成 5 步收敛和状态更新；若状态来自 `schema = 2`，
    /// 会把就地升级状态与目标对齐一并提交为 `schema = 3`。
    ///
    /// @author kongweiguang
    pub(super) fn with_write_lock<T>(
        &self,
        operation: impl FnOnce(&PluginStoreSnapshot, bool) -> Result<T, PluginStoreError>,
    ) -> Result<T, PluginStoreError> {
        let _guard = self.storage.lock().map_err(|_| PluginStoreError::Lock)?;
        self.require_no_recovery_unlocked()?;
        let (current, upgrade_source) = self.read_with_upgrade_status_unlocked()?;
        operation(&current, upgrade_source.is_some())
    }

    /// 启动标记的读改必须持同一把根锁并经过完整恢复门禁。
    ///
    /// @author kongweiguang
    pub(super) fn with_recovery_guarded_write_lock<T>(
        &self,
        operation: impl FnOnce() -> Result<T, PluginStoreError>,
    ) -> Result<T, PluginStoreError> {
        let _guard = self.storage.lock().map_err(|_| PluginStoreError::Lock)?;
        self.require_no_recovery_unlocked()?;
        operation()
    }

    /// 已持有写锁时的内容联合 CAS；直接写入 `state.toml`（或走恢复保护提交）。
    pub(super) fn compare_and_swap_locked(
        &self,
        expected: &PluginStoreSnapshot,
        next: PluginStoreState,
    ) -> Result<PluginStoreSnapshot, PluginStoreError> {
        self.publish_and_compare_locked(expected, next, || Ok(()))
    }

    /// 版本发布与状态 CAS 共用同一锁；清理不能介入发布和状态提交之间。
    pub(super) fn publish_and_compare(
        &self,
        expected: &PluginStoreSnapshot,
        next: PluginStoreState,
        publish: impl FnOnce() -> Result<(), PluginStoreError>,
    ) -> Result<PluginStoreSnapshot, PluginStoreError> {
        let _guard = self.storage.lock().map_err(|_| PluginStoreError::Lock)?;
        self.require_no_recovery_unlocked()?;
        self.publish_and_compare_locked(expected, next, publish)
    }

    /// 在已持锁下把升级后的 v3 状态原地写入 `state.toml`；若来源为旧 `state.json`，
    /// 写入成功后移除旧文件，避免下次误读。
    ///
    /// @author kongweiguang
    fn upgrade_in_place_unlocked(
        &self,
        mut state: PluginStoreState,
        source: UpgradeSource,
    ) -> Result<PluginStoreSnapshot, PluginStoreError> {
        state.schema = PLUGIN_STORE_SCHEMA;
        validate_state(&state)?;
        let serialized =
            toml::to_string_pretty(&state).map_err(|_| PluginStoreError::InvalidState)?;
        let bytes = serialized.as_bytes();
        if bytes.len() as u64 > MAX_STATE_BYTES {
            return Err(PluginStoreError::InvalidState);
        }
        let directory = self.plugin_directory(true)?;
        let mut temporary =
            tempfile::NamedTempFile::new_in(&directory).map_err(PluginStoreError::Io)?;
        temporary.write_all(bytes).map_err(PluginStoreError::Io)?;
        temporary
            .as_file()
            .sync_all()
            .map_err(PluginStoreError::Io)?;
        let temporary = temporary.into_temp_path();
        let target = directory.join(layout::STATE_FILE);
        let mode = if layout::exists(&target).map_err(layout_error)? {
            CommitMode::ReplaceExisting
        } else {
            CommitMode::CreateNew
        };
        commit_staged_file_with_replace_retry(&temporary, &target, mode, bytes, || false).map_err(
            |error| match error {
                AtomicCommitError::NotCommitted(source) => PluginStoreError::Io(source),
                AtomicCommitError::CommitUnknown(_) => PluginStoreError::OutcomeUnknown {
                    recovery_path: target.clone(),
                    recovery_persisted: false,
                },
            },
        )?;
        if source == UpgradeSource::JsonV2 {
            let legacy = directory.join(layout::LEGACY_STATE_JSON_FILE);
            if layout::exists(&legacy).map_err(layout_error)? {
                let _ = remove_file_with_parent_sync(&legacy);
            }
        }
        Ok(PluginStoreSnapshot {
            state,
            fingerprint: Some(Sha256::digest(bytes).into()),
        })
    }

    /// 目录发布和候选状态只执行一次。Windows 短暂占用状态文件时，只有读回原基线
    /// 才能在同一恢复记录内重试文件替换，避免覆盖并发写入或重放目录事务。
    ///
    /// @author kongweiguang
    fn publish_and_compare_locked(
        &self,
        expected: &PluginStoreSnapshot,
        mut next: PluginStoreState,
        publish: impl FnOnce() -> Result<(), PluginStoreError>,
    ) -> Result<PluginStoreSnapshot, PluginStoreError> {
        let current = self.read_unlocked()?;
        if current.fingerprint != expected.fingerprint || current.state != expected.state {
            return Err(PluginStoreError::Conflict);
        }
        next.schema = PLUGIN_STORE_SCHEMA;
        validate_state(&next)?;
        let serialized =
            toml::to_string_pretty(&next).map_err(|_| PluginStoreError::InvalidState)?;
        let bytes = serialized.into_bytes();
        if bytes.len() as u64 > MAX_STATE_BYTES {
            return Err(PluginStoreError::InvalidState);
        }
        let directory = self.plugin_directory(true)?;
        let mut temporary =
            tempfile::NamedTempFile::new_in(&directory).map_err(PluginStoreError::Io)?;
        temporary.write_all(&bytes).map_err(PluginStoreError::Io)?;
        temporary
            .as_file()
            .sync_all()
            .map_err(PluginStoreError::Io)?;
        let temporary = temporary.into_temp_path();
        let latest = self.read_unlocked()?;
        if latest.fingerprint != expected.fingerprint || latest.state != expected.state {
            return Err(PluginStoreError::Conflict);
        }
        let target = directory.join(layout::STATE_FILE);
        let mode = if layout::exists(&target).map_err(layout_error)? {
            CommitMode::ReplaceExisting
        } else {
            CommitMode::CreateNew
        };
        let baseline = if mode == CommitMode::ReplaceExisting {
            latest.fingerprint
        } else {
            None
        };
        publish()?;
        commit_with_recovery(
            &directory,
            &temporary,
            mode,
            baseline,
            &next,
            |staged, target, mode| {
                commit_staged_file_with_replace_retry(staged, target, mode, &bytes, || {
                    self.read_unlocked().is_ok_and(|current| {
                        current.fingerprint == latest.fingerprint && current.state == latest.state
                    })
                })
            },
        )?;
        let legacy = directory.join(layout::LEGACY_STATE_JSON_FILE);
        if layout::exists(&legacy).map_err(layout_error)? {
            let _ = remove_file_with_parent_sync(&legacy);
        }
        Ok(PluginStoreSnapshot {
            state: next,
            fingerprint: Some(Sha256::digest(&bytes).into()),
        })
    }

    /// 读取独立的启动阶段标记 `plugins/.boot.toml`；缺失返回 None，损坏返回 `InvalidState`。
    ///
    /// @author kongweiguang
    pub(super) fn read_boot_marker_unlocked(
        &self,
    ) -> Result<Option<PluginBootMarker>, PluginStoreError> {
        let directory = match self.plugin_directory(false) {
            Ok(directory) => directory,
            Err(PluginStoreError::Io(error)) if error.kind() == io::ErrorKind::NotFound => {
                return Ok(None);
            }
            Err(error) => return Err(error),
        };
        let path = directory.join(layout::BOOT_MARKER_FILE);
        match probe_boot_marker(&path).map_err(PluginStoreError::Io)? {
            BootMarkerProbe::Missing => Ok(None),
            BootMarkerProbe::Valid(marker) => Ok(Some(marker)),
            BootMarkerProbe::Corrupt
            | BootMarkerProbe::Oversized
            | BootMarkerProbe::FutureSchema => Err(PluginStoreError::InvalidState),
        }
    }

    /// 在已持锁下原子写入启动阶段标记 `plugins/.boot.toml`。
    ///
    /// @author kongweiguang
    pub(super) fn write_boot_marker_unlocked(
        &self,
        marker: &PluginBootMarker,
    ) -> Result<(), PluginStoreError> {
        let directory = self.plugin_directory(true)?;
        let serialized =
            toml::to_string_pretty(marker).map_err(|_| PluginStoreError::InvalidState)?;
        let bytes = serialized.as_bytes();
        let mut temporary =
            tempfile::NamedTempFile::new_in(&directory).map_err(PluginStoreError::Io)?;
        temporary.write_all(bytes).map_err(PluginStoreError::Io)?;
        temporary
            .as_file()
            .sync_all()
            .map_err(PluginStoreError::Io)?;
        let temporary = temporary.into_temp_path();
        let target = directory.join(layout::BOOT_MARKER_FILE);
        let mode = if layout::exists(&target).map_err(layout_error)? {
            CommitMode::ReplaceExisting
        } else {
            CommitMode::CreateNew
        };
        commit_staged_file_with_replace_retry(&temporary, &target, mode, bytes, || false).map_err(
            |error| match error {
                AtomicCommitError::NotCommitted(source)
                | AtomicCommitError::CommitUnknown(source) => PluginStoreError::Io(source),
            },
        )?;
        Ok(())
    }

    /// 只有当前启动身份可以推进阶段标记；不修改 `state.toml`，只更新 `.boot.toml`。
    ///
    /// @author kongweiguang
    pub fn mark_boot_phase(
        &self,
        boot_id: &str,
        next_phase: PluginBootPhase,
    ) -> Result<PluginBootMarker, PluginStoreError> {
        self.with_recovery_guarded_write_lock(|| {
            let mut marker = self
                .read_boot_marker_unlocked()?
                .ok_or(PluginStoreError::Conflict)?;
            if marker.id != boot_id
                || !matches!(
                    (marker.phase, next_phase),
                    (PluginBootPhase::Starting, PluginBootPhase::RegistryFrozen)
                        | (PluginBootPhase::RegistryFrozen, PluginBootPhase::FirstFrame)
                )
            {
                return Err(PluginStoreError::Conflict);
            }
            marker.phase = next_phase;
            if next_phase == PluginBootPhase::FirstFrame {
                marker.consecutive_early_crashes = 0;
            }
            self.write_boot_marker_unlocked(&marker)?;
            Ok(marker)
        })
    }

    /// 状态恢复文件无法由启动自动判定，必须在任何写入前显式处理。
    fn require_no_recovery_unlocked(&self) -> Result<(), PluginStoreError> {
        if let Some(recovery_path) = self.find_recoveries_unlocked(1)?.into_iter().next() {
            return Err(PluginStoreError::RecoveryRequired { recovery_path });
        }
        Ok(())
    }

    /// 文件类型和内容暂不筛选，以免损坏文件或重解析点绕过写入门禁。
    fn find_recoveries_unlocked(&self, limit: usize) -> Result<Vec<PathBuf>, PluginStoreError> {
        let directory = match self.plugin_directory(false) {
            Ok(directory) => directory,
            Err(PluginStoreError::Io(error)) if error.kind() == io::ErrorKind::NotFound => {
                return Ok(Vec::new());
            }
            Err(error) => return Err(error),
        };
        let mut paths = Vec::new();
        for entry in fs::read_dir(directory).map_err(PluginStoreError::Io)? {
            let entry = entry.map_err(PluginStoreError::Io)?;
            if is_recovery_name(&entry.file_name()) {
                paths.push(entry.path());
                if paths.len() == limit {
                    break;
                }
            }
        }
        paths.sort();
        Ok(paths)
    }

    /// 固定目录、文件类型和大小均须满足约束；无法识别的内容保持原样并阻断写入。
    fn inspect_recovery_unlocked(
        &self,
        path: &Path,
    ) -> Result<PluginRecoveryInspection, PluginStoreError> {
        let directory = self.plugin_directory(false)?;
        let invalid = || PluginStoreError::InvalidRecovery {
            recovery_path: path.to_path_buf(),
        };
        if path.parent() != Some(directory.as_path())
            || !path.file_name().is_some_and(is_recovery_name)
        {
            return Err(invalid());
        }
        let metadata = fs::symlink_metadata(path).map_err(PluginStoreError::Io)?;
        if !metadata.is_file() || !safe_metadata(&metadata) || metadata.len() > MAX_RECOVERY_BYTES {
            return Err(invalid());
        }
        let file = open_read_no_follow(path).map_err(PluginStoreError::Io)?;
        let opened = file.metadata().map_err(PluginStoreError::Io)?;
        if !opened.is_file() || !safe_metadata(&opened) || opened.len() > MAX_RECOVERY_BYTES {
            return Err(invalid());
        }
        let mut bytes = Vec::new();
        file.take(MAX_RECOVERY_BYTES + 1)
            .read_to_end(&mut bytes)
            .map_err(PluginStoreError::Io)?;
        if bytes.len() as u64 > MAX_RECOVERY_BYTES {
            return Err(invalid());
        }
        let (candidate, baseline) = parse_recovery(&bytes).ok_or_else(invalid)?;
        let current = self.read_unlocked()?;
        let disposition = if current.fingerprint.is_some() && current.state == candidate {
            PluginRecoveryDisposition::Applied
        } else {
            match baseline {
                RecoveryBaseline::Known(fingerprint) if current.fingerprint == fingerprint => {
                    PluginRecoveryDisposition::NotApplied
                }
                RecoveryBaseline::Known(_) => PluginRecoveryDisposition::Diverged,
                RecoveryBaseline::Legacy => PluginRecoveryDisposition::Indeterminate,
            }
        };
        Ok(PluginRecoveryInspection {
            path: path.to_path_buf(),
            current,
            candidate,
            disposition,
            fingerprint: Sha256::digest(&bytes).into(),
        })
    }

    /// 仅接受普通目录；符号链接或重解析点不能把状态文件重定向到配置根之外。
    fn plugin_directory(&self, create: bool) -> Result<PathBuf, PluginStoreError> {
        let directory = self.storage.root().join(layout::PLUGINS_DIRECTORY);
        match fs::symlink_metadata(&directory) {
            Ok(metadata) if metadata.is_dir() && safe_metadata(&metadata) => Ok(directory),
            Ok(_) => Err(PluginStoreError::InvalidState),
            Err(error) if error.kind() == io::ErrorKind::NotFound && create => {
                fs::create_dir(&directory).map_err(PluginStoreError::Io)?;
                Ok(directory)
            }
            Err(error) => Err(PluginStoreError::Io(error)),
        }
    }

    /// 纯只读加载权威状态；供无头 MCP 与只读检验调用，不修改磁盘。
    ///
    /// @author kongweiguang
    pub(super) fn read_unlocked(&self) -> Result<PluginStoreSnapshot, PluginStoreError> {
        let (snapshot, _) = self.read_with_upgrade_status_unlocked()?;
        Ok(snapshot)
    }

    /// 优先读取 `state.toml`（支持 v3 与就地升级 v2）；当它不存在时尝试平滑读取旧 `state.json` v2。
    /// 任何 `schema < 2`、`schema > 3` 或格式损坏均直接返回 `InvalidState`，不覆盖原文件。
    ///
    /// @author kongweiguang
    fn read_with_upgrade_status_unlocked(
        &self,
    ) -> Result<(PluginStoreSnapshot, Option<UpgradeSource>), PluginStoreError> {
        let directory = match self.plugin_directory(false) {
            Ok(directory) => directory,
            Err(PluginStoreError::Io(error)) if error.kind() == io::ErrorKind::NotFound => {
                return Ok((empty_snapshot(), None));
            }
            Err(error) => return Err(error),
        };
        let toml_path = directory.join(layout::STATE_FILE);
        match fs::symlink_metadata(&toml_path) {
            Ok(metadata) => {
                let bytes = read_bounded_regular_file(&toml_path, &metadata)?;
                let (state, upgraded) = parse_toml_state(&bytes)?;
                return Ok((
                    PluginStoreSnapshot {
                        state,
                        fingerprint: Some(Sha256::digest(&bytes).into()),
                    },
                    upgraded.then_some(UpgradeSource::TomlV2),
                ));
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(PluginStoreError::Io(error)),
        }

        let json_path = directory.join(layout::LEGACY_STATE_JSON_FILE);
        match fs::symlink_metadata(&json_path) {
            Ok(metadata) => {
                let bytes = read_bounded_regular_file(&json_path, &metadata)?;
                let state = parse_legacy_json_v2_state(&bytes)?;
                Ok((
                    PluginStoreSnapshot {
                        state,
                        fingerprint: Some(Sha256::digest(&bytes).into()),
                    },
                    Some(UpgradeSource::JsonV2),
                ))
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok((empty_snapshot(), None)),
            Err(error) => Err(PluginStoreError::Io(error)),
        }
    }
}

/// 按 no-follow 安全属性读取有界普通文件。
///
/// @author kongweiguang
fn read_bounded_regular_file(
    path: &Path,
    metadata: &fs::Metadata,
) -> Result<Vec<u8>, PluginStoreError> {
    if !metadata.is_file() || !safe_metadata(metadata) || metadata.len() > MAX_STATE_BYTES {
        return Err(PluginStoreError::InvalidState);
    }
    let file = open_read_no_follow(path).map_err(PluginStoreError::Io)?;
    let opened = file.metadata().map_err(PluginStoreError::Io)?;
    if !opened.is_file() || !safe_metadata(&opened) || opened.len() > MAX_STATE_BYTES {
        return Err(PluginStoreError::InvalidState);
    }
    let mut bytes = Vec::new();
    file.take(MAX_STATE_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(PluginStoreError::Io)?;
    if bytes.len() as u64 > MAX_STATE_BYTES {
        return Err(PluginStoreError::InvalidState);
    }
    Ok(bytes)
}

/// 解析 `state.toml`：v3 严格解析；v2 提取 `enabled`/`dev_links`/`marketplace_sources` 并剥离
/// 旧过渡字段；`schema < 2` 或 `schema > 3` 拒绝。
///
/// @author kongweiguang
pub(crate) fn parse_toml_state(bytes: &[u8]) -> Result<(PluginStoreState, bool), PluginStoreError> {
    let text = std::str::from_utf8(bytes).map_err(|_| PluginStoreError::InvalidState)?;
    let probe: toml::Value = toml::from_str(text).map_err(|_| PluginStoreError::InvalidState)?;
    let schema = probe
        .get("schema")
        .and_then(toml::Value::as_integer)
        .and_then(|value| u32::try_from(value).ok())
        .ok_or(PluginStoreError::InvalidState)?;
    match schema {
        PLUGIN_STORE_SCHEMA => {
            let state: PluginStoreState =
                toml::from_str(text).map_err(|_| PluginStoreError::InvalidState)?;
            validate_state(&state)?;
            Ok((state, false))
        }
        2 => {
            let legacy: LegacyV2TomlState =
                toml::from_str(text).map_err(|_| PluginStoreError::InvalidState)?;
            if legacy.schema != 2 {
                return Err(PluginStoreError::InvalidState);
            }
            let mut enabled = legacy.enabled;
            for (id, value) in legacy.plugins {
                if !enabled.contains_key(&id)
                    && let Some(flag) = value.get("enabled").and_then(toml::Value::as_bool)
                {
                    enabled.insert(id, flag);
                }
            }
            let state = PluginStoreState {
                schema: PLUGIN_STORE_SCHEMA,
                marketplace_sources: legacy.marketplace_sources,
                enabled,
                dev_links: legacy.dev_links,
            };
            validate_state(&state)?;
            Ok((state, true))
        }
        _ => Err(PluginStoreError::InvalidState),
    }
}

/// 解析旧版 `state.json`（仅支持 `schema = 2`），转换为 v3 内存模型；`schema != 2` 一律拒绝。
///
/// @author kongweiguang
pub(crate) fn parse_legacy_json_v2_state(
    bytes: &[u8],
) -> Result<PluginStoreState, PluginStoreError> {
    let probe: serde_json::Value =
        serde_json::from_slice(bytes).map_err(|_| PluginStoreError::InvalidState)?;
    let schema = match probe.get("schema").and_then(probe_json_schema_number) {
        Some(JsonSchemaNumber::Value(value)) => {
            u32::try_from(value).map_err(|_| PluginStoreError::InvalidState)?
        }
        Some(JsonSchemaNumber::Future(_)) | Some(JsonSchemaNumber::Invalid) | None => {
            return Err(PluginStoreError::InvalidState);
        }
    };
    if schema != 2 {
        return Err(PluginStoreError::InvalidState);
    }
    let legacy: LegacyV2JsonState =
        serde_json::from_slice(bytes).map_err(|_| PluginStoreError::InvalidState)?;
    if legacy.schema != 2 {
        return Err(PluginStoreError::InvalidState);
    }
    let mut enabled = legacy.enabled;
    for (id, value) in legacy.plugins {
        if !enabled.contains_key(&id)
            && let Some(flag) = value.get("enabled").and_then(serde_json::Value::as_bool)
        {
            enabled.insert(id, flag);
        }
    }
    let state = PluginStoreState {
        schema: PLUGIN_STORE_SCHEMA,
        marketplace_sources: legacy.marketplace_sources,
        enabled,
        dev_links: legacy.dev_links,
    };
    validate_state(&state)?;
    Ok(state)
}

/// 先持久发布基线与候选，进程中断后也能发现记录；状态提交未知时绝不清理它。
fn commit_with_recovery(
    directory: &Path,
    staged: &Path,
    mode: CommitMode,
    baseline: Option<[u8; 32]>,
    candidate: &PluginStoreState,
    commit: impl FnOnce(&Path, &Path, CommitMode) -> Result<(), AtomicCommitError>,
) -> Result<(), PluginStoreError> {
    let recovery_path = prepare_recovery(directory, baseline, candidate, commit_staged_file)?;
    let result = match commit(staged, &directory.join(layout::STATE_FILE), mode) {
        Ok(()) => Ok(()),
        Err(AtomicCommitError::NotCommitted(source)) => Err(source),
        Err(AtomicCommitError::CommitUnknown(_)) => {
            return Err(PluginStoreError::OutcomeUnknown {
                recovery_path,
                recovery_persisted: true,
            });
        }
    };
    finish_recovery_cleanup(result, recovery_path, remove_file_with_parent_sync)
}

/// 恢复材料自身先经过原子发布和目录同步，准备结果未知时不执行状态提交。
fn prepare_recovery(
    directory: &Path,
    baseline: Option<[u8; 32]>,
    candidate: &PluginStoreState,
    publish: impl FnOnce(&Path, &Path, CommitMode) -> Result<(), AtomicCommitError>,
) -> Result<PathBuf, PluginStoreError> {
    let bytes = serde_json::to_vec(&serde_json::json!({
        "recovery_schema": 1,
        "base_fingerprint": baseline,
        "candidate": candidate,
    }))
    .map_err(|_| PluginStoreError::InvalidState)?;
    if bytes.len() as u64 > MAX_RECOVERY_BYTES {
        return Err(PluginStoreError::InvalidState);
    }
    let mut recovery = tempfile::Builder::new()
        .prefix(".plugin-recovery-stage-")
        .tempfile_in(directory)
        .map_err(PluginStoreError::Io)?;
    recovery.write_all(&bytes).map_err(PluginStoreError::Io)?;
    recovery
        .as_file()
        .sync_all()
        .map_err(PluginStoreError::Io)?;
    // keep 清除 Windows TEMPORARY 属性；TempPath 只负责清理尚未发布的暂存文件。
    let (file, staged_path) = recovery
        .keep()
        .map_err(|error| PluginStoreError::Io(error.error))?;
    drop(file);
    let recovery_stage =
        tempfile::TempPath::try_from_path(staged_path).map_err(PluginStoreError::Io)?;
    let recovery_path = directory.join(format!("state-recovery-{}.json", uuid::Uuid::new_v4()));
    match publish(&recovery_stage, &recovery_path, CommitMode::CreateNew) {
        Ok(()) => Ok(recovery_path),
        Err(AtomicCommitError::NotCommitted(source)) => Err(PluginStoreError::Io(source)),
        Err(AtomicCommitError::CommitUnknown(_)) => {
            Err(PluginStoreError::RecoveryPreparationUnknown { recovery_path })
        }
    }
}

/// 状态结果已知但删除失败时分别报告两者，避免把已提交状态当成未提交重试。
fn finish_recovery_cleanup(
    result: Result<(), io::Error>,
    recovery_path: PathBuf,
    remove: impl FnOnce(&Path) -> Result<(), AtomicCommitError>,
) -> Result<(), PluginStoreError> {
    let state_committed = result.is_ok();
    match remove(&recovery_path) {
        Ok(()) => result.map_err(PluginStoreError::Io),
        Err(error) => {
            let (deletion_unknown, source) = match error {
                AtomicCommitError::NotCommitted(source) => (false, source),
                AtomicCommitError::CommitUnknown(source) => (true, source),
            };
            Err(PluginStoreError::RecoveryCleanupFailed {
                recovery_path,
                state_committed,
                deletion_unknown,
                source,
            })
        }
    }
}

/// 名称匹配对 Windows 大小写不敏感，并故意包含损坏、链接及非普通文件。
pub(crate) fn is_recovery_name(name: &std::ffi::OsStr) -> bool {
    let name = name.to_string_lossy().to_ascii_lowercase();
    name.starts_with("state-recovery-") && name.ends_with(".json")
}

/// 新格式保存完整基线摘要；旧格式只有候选，不得猜测提交是否发生。
fn parse_recovery(bytes: &[u8]) -> Option<(PluginStoreState, RecoveryBaseline)> {
    let (candidate, baseline) = match serde_json::from_slice(bytes).ok()? {
        RecoveryDocument::Current(record) if record.recovery_schema == 1 => (
            record.candidate,
            RecoveryBaseline::Known(record.base_fingerprint),
        ),
        RecoveryDocument::Current(_) => return None,
        RecoveryDocument::Legacy(candidate) => (candidate, RecoveryBaseline::Legacy),
    };
    validate_state(&candidate).ok()?;
    if toml::to_string_pretty(&candidate).ok()?.len() as u64 > MAX_STATE_BYTES {
        return None;
    }
    Some((candidate, baseline))
}

#[cfg(test)]
#[path = "../../tests/unit/plugin_store_recovery.rs"]
mod tests;

/// 打开最终路径时禁止跟随链接，避免检查元数据后被替换而读取链接目标。
fn open_read_no_follow(path: &Path) -> io::Result<File> {
    let mut options = fs::OpenOptions::new();
    options.read(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        // FILE_FLAG_OPEN_REPARSE_POINT 令句柄指向重解析点本身，再检查句柄元数据。
        options.custom_flags(0x0020_0000);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW);
    }
    options.open(path)
}

/// Windows 的 junction 也是重解析点，不能只检查普通符号链接。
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

/// 缺失状态的指纹凭据为 None，首次创建必须采用 no-clobber 提交。
pub(super) fn empty_snapshot() -> PluginStoreSnapshot {
    PluginStoreSnapshot {
        state: PluginStoreState::default(),
        fingerprint: None,
    }
}

/// 不要求根路径绝对化的只读恢复检查入口；分类器只做预检，不能因解析路径
/// 创建锁或改动用户数据根。
pub(crate) fn inspect_recovery_readonly_at(
    root: &Path,
    path: &Path,
) -> Result<PluginRecoveryInspection, PluginStoreError> {
    let store = PluginStore {
        storage: StorageCoordinator::new(root),
    };
    store.inspect_recovery_unlocked(path)
}

/// 校验 v3 状态字段上限与格式合法性。
///
/// @author kongweiguang
pub(crate) fn validate_state(state: &PluginStoreState) -> Result<(), PluginStoreError> {
    if state.schema != PLUGIN_STORE_SCHEMA
        || state.enabled.len() > MAX_PLUGINS
        || state.dev_links.len() > MAX_PLUGINS
        || state.marketplace_sources.len() > MAX_MARKETPLACE_SOURCES
        || state
            .dev_links
            .values()
            .any(|path| path.as_os_str().is_empty())
        || state
            .marketplace_sources
            .iter()
            .any(|source| source.trim().is_empty() || source.len() > MAX_SOURCE_URL_BYTES)
    {
        return Err(PluginStoreError::InvalidState);
    }
    Ok(())
}

/// 布局错误统一映射到存储错误，调用方只依赖稳定类别。
pub(super) fn layout_error(error: LayoutError) -> PluginStoreError {
    match error {
        LayoutError::Io(source) => PluginStoreError::Io(source),
        other => PluginStoreError::Layout(other),
    }
}
