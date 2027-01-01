//! The content fingerprint of the single plugin status file `state.toml` is compared with that of the current `schema = 3` for verification.
//!
//! Only `state.toml` in the current `PLUGIN_STORE_SCHEMA`(3) format will be accepted. Paths using
//! `schema = 2` or older `state.json` formats will not be allowed. Any files that do not follow the
//! current schema (including older or future versions) will be rejected, and no silent overwriting
//! of the original files will occur.
//!
//! @author kongweiguang

use std::{
    fs::{self, File},
    io::{self, Read, Write},
    path::{Path, PathBuf},
};

use kerminal_domain::plugins::{
    PLUGIN_STORE_SCHEMA, PluginBootMarker, PluginBootPhase, PluginStoreState,
};
use sha2::{Digest, Sha256};
use thiserror::Error;

use super::layout::{self, LayoutError};
use kerminal_storage::storage::{
    AtomicCommitError, CommitMode, StorageCoordinator, commit_staged_file,
    commit_staged_file_with_replace_retry, remove_file_with_parent_sync,
};

const MAX_STATE_BYTES: u64 = 16 * 1024 * 1024;
const MAX_RECOVERY_BYTES: u64 = MAX_STATE_BYTES + 4096;
/// `.boot.toml` is the current explicit schema. The old version does not have a schema field; therefore, it accepts the implicit schema defined in the current generation.
pub const PLUGIN_BOOT_MARKER_SCHEMA: u64 = 1;
/// The startup marker sets a limit on the amount of data that can be read. Any amount exceeding this limit will be considered as a protected state, and cannot be classified further.
pub const MAX_BOOT_MARKER_BYTES: u64 = 64 * 1024;
const MAX_RECOVERIES_PER_LIST: usize = 1024;
const MAX_PLUGINS: usize = 4096;
const MAX_MARKETPLACE_SOURCES: usize = 256;
const MAX_SOURCE_URL_BYTES: usize = 2048;

/// The shared read-only detection results of `.boot.toml`; the store and layout classifier must use the same parsing rules.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum BootMarkerProbe {
    Missing,
    Valid(PluginBootMarker),
    Corrupt,
    Oversized,
    FutureSchema,
}

/// The original classification of TOML top-level integer tokens; enables detection of i64/u64 overflows before the TOML parser processes the data.
pub(crate) enum TomlIntegerToken {
    Value(u64),
    Overflow(String),
    NotInteger,
}

/// The original classification for JSON schema numbers is as follows: `as_u64() == None` no longer always means “damaged”.
pub(crate) enum JsonSchemaNumber {
    Value(u64),
    Future(String),
    Invalid,
}

/// Scans the decimal integer values of the top-level keys in the TOML format. This helps prevent the parser from losing future schema information due to integer overflow issues.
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

/// Find the closing quotation mark for the TOML double-quoted key, and skip over any backslashes that serve as escape characters.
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

/// Decodes double quotes in keys using the TOML parser, allowing for the override of special characters like `\uXXXX` etc.
fn decode_toml_double_quoted_key(raw_key: &str) -> Option<String> {
    let document = format!("v = {raw_key}");
    let value: toml::Value = toml::from_str(&document).ok()?;
    value.get("v")?.as_str().map(str::to_owned)
}

/// Naked keys, double quotes keys, and single quotes keys share the same matching rules for the top-level TOML key.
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

/// Classify the ASCII numeric tokens as either u64 values or “overflow future generations”.
fn json_digits_to_number(digits: &str) -> JsonSchemaNumber {
    match digits.parse::<u128>() {
        Ok(value) if value <= u64::MAX as u128 => JsonSchemaNumber::Value(value as u64),
        Ok(_) | Err(_) => JsonSchemaNumber::Future(digits.to_owned()),
    }
}

/// Skip the JSON string and proceed to the byte index after the closing quotation mark.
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

/// When serde_json fails due to excessive large integers, restore the positive integer evidence from the top-level object `"schema"`.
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

/// In the category of JSON schemas, numbers are categorized accordingly. Positive integers that exceed the limit of u64, as well as equivalent large floating-point numbers, will be considered as “future generations”.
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

/// The explicit schema is optional. Currently, no schema is used, and the data is stored in the implicit format without any defined fields.
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct BootMarkerDocument {
    #[serde(default)]
    schema: Option<i64>,
    id: String,
    phase: PluginBootPhase,
    consecutive_early_crashes: u8,
}

/// Read and validate `.boot.toml`; do not create directories, locks, or any other writes.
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
    // When there is an integer overflow due to exposed keys, the TOML parser will fail immediately. For now, we need to keep this issue for future consideration as part of the schema validation process.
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
    // Pre-process the fields to identify potential issues with the future schema, thereby avoiding the accidental classification of valid files as damaged ones.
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

/// It is necessary to clearly distinguish between damaged cases, conflicts, and unknown submissions. The caller should not treat any of these situations as an empty state and proceed with retrying.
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

/// The summary is kept private to prevent the caller from manipulating the written credentials.
#[derive(Clone, Debug)]
pub struct PluginStoreSnapshot {
    pub state: PluginStoreState,
    fingerprint: Option<[u8; 32]>,
}

impl PluginStoreSnapshot {
    /// Returns whether there is already a corresponding persisted-to-disk file for the snapshot.
    ///
    /// @author kongweiguang
    pub fn is_persisted(&self) -> bool {
        self.fingerprint.is_some()
    }
}

/// Only those relationships that can be proven upon read-back are described; it is not possible to determine whether a record has been unsubmitted when the baseline information is missing.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PluginRecoveryDisposition {
    Applied,
    NotApplied,
    Diverged,
    Indeterminate,
}

/// The test results include summaries of private data. Therefore, it’s necessary to recheck these results during processing. It’s not allowed to create fake credentials or use expired credentials.
#[derive(Clone, Debug)]
pub struct PluginRecoveryInspection {
    path: PathBuf,
    current: PluginStoreSnapshot,
    candidate: PluginStoreState,
    disposition: PluginRecoveryDisposition,
    fingerprint: [u8; 32],
}

impl PluginRecoveryInspection {
    /// The recovery path comes from the storage directory. The caller should use this path for reconnection, rather than creating a custom path themselves.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Return the authoritative snapshot during inspection, so that the caller can verify the actual effective status.
    pub fn current(&self) -> &PluginStoreSnapshot {
        &self.current
    }

    /// Candidates are only used for comparison purposes. Any explicit processing applied to them will not be recorded in the authoritative files.
    pub fn candidate(&self) -> &PluginStoreState {
        &self.candidate
    }

    /// The relationships that can be proven during the inspection process will still be verified again during subsequent processing.
    pub fn disposition(&self) -> PluginRecoveryDisposition {
        self.disposition
    }
}

/// It should be noted that the situation where there is a known absence of certain records differs from those without any baseline evidence. Therefore, it’s not possible to use the same “Option” to describe both types of situations.
enum RecoveryBaseline {
    Known(Option<[u8; 32]>),
    Legacy,
}

/// The current format strictly prohibits the use of additional or duplicate fields. Missing baseline data cannot be misinterpreted as indicating that it was created during the first attempt.
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct RecoveryDocumentV1 {
    recovery_schema: u32,
    #[serde(deserialize_with = "deserialize_baseline")]
    base_fingerprint: Option<[u8; 32]>,
    candidate: PluginStoreState,
}

/// It is compatible with records from older versions, where only candidate states are retained. At the same time, each branch undergoes strict field validation processes.
#[derive(serde::Deserialize)]
#[serde(untagged)]
enum RecoveryDocument {
    Current(RecoveryDocumentV1),
    Legacy(PluginStoreState),
}

/// It is required that the baseline field exists explicitly. A null value indicates that the file is missing before submission.
fn deserialize_baseline<'de, D>(deserializer: D) -> Result<Option<[u8; 32]>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    <Option<[u8; 32]> as serde::Deserialize>::deserialize(deserializer)
}

/// The file’s owner shares the same StorageCoordinator lock with other configuration resources.
#[derive(Clone)]
pub struct PluginStore {
    storage: StorageCoordinator,
}

impl PluginStore {
    /// Relative paths are defined solely by the host. The installer cannot replace the location of the status file through plugin metadata.
    pub fn new(storage: StorageCoordinator) -> Result<Self, PluginStoreError> {
        if !storage.root().is_absolute() {
            return Err(PluginStoreError::InvalidState);
        }
        Ok(Self { storage })
    }

    /// Expose the root of the same configuration, so that the snapshot and installer can locate the restricted plugin directory.
    pub fn root(&self) -> &Path {
        self.storage.root()
    }

    /// Loaded the `state.toml` of the current `schema = 3`; any files that are not of the correct
    /// version or are damaged will be returned as `InvalidState`, and those files will not be
    /// overwritten.
    ///
    /// @author kongweiguang
    pub fn load(&self) -> Result<PluginStoreSnapshot, PluginStoreError> {
        let _guard = self.storage.lock().map_err(|_| PluginStoreError::Lock)?;
        self.read_unlocked()
    }

    /// Only a fixed number of items can be returned per batch. After processing each item, it can be re-checked to ensure that abnormal entries are not used up all the memory.
    pub fn list_recoveries(&self) -> Result<Vec<PathBuf>, PluginStoreError> {
        let _guard = self.storage.lock().map_err(|_| PluginStoreError::Lock)?;
        self.find_recoveries_unlocked(MAX_RECOVERIES_PER_LIST)
    }

    /// At the same time, it reads back the authoritative status and recovery information. In the old format, conservative conclusions are only provided when there is a lack of baseline data.
    pub fn inspect_recovery(
        &self,
        path: &Path,
    ) -> Result<PluginRecoveryInspection, PluginStoreError> {
        let _guard = self.storage.lock().map_err(|_| PluginStoreError::Lock)?;
        self.inspect_recovery_unlocked(path)
    }

    /// Purely read-only check for recovery records: No storage locks are acquired, and no lock
    /// files are created. This allows the pre-check classifier to determine whether
    /// `Applied`/`NotApplied`/`Diverged`/`Indeterminate` is applicable, without causing any
    /// disk-related issues.
    ///
    /// @author kongweiguang
    pub fn inspect_recovery_readonly(
        &self,
        path: &Path,
    ) -> Result<PluginRecoveryInspection, PluginStoreError> {
        self.inspect_recovery_unlocked(path)
    }

    /// Explicitly accept the current authoritative state and remove any already verified records; never replay or overwrite the candidates.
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

    /// Only submit when the content fingerprint matches the current state. If the result is unknown, a responsibility to provide feedback must be fulfilled.
    pub fn compare_and_swap(
        &self,
        expected: &PluginStoreSnapshot,
        next: PluginStoreState,
    ) -> Result<PluginStoreSnapshot, PluginStoreError> {
        self.publish_and_compare(expected, next, || Ok(()))
    }

    /// Starting the transaction involves five steps of convergence within the unified storage lock, along with updates to the `schema = 3` state.
    ///
    /// @author kongweiguang
    pub(super) fn with_write_lock<T>(
        &self,
        operation: impl FnOnce(&PluginStoreSnapshot) -> Result<T, PluginStoreError>,
    ) -> Result<T, PluginStoreError> {
        let _guard = self.storage.lock().map_err(|_| PluginStoreError::Lock)?;
        self.require_no_recovery_unlocked()?;
        let current = self.read_unlocked()?;
        operation(&current)
    }

    /// The read and modify operations of the startup marker must be performed using the same root lock, and the gate must be fully restored before proceeding.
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

    /// A combined CAS operation performed when a write lock is already held on the data. The data is directly written to `state.toml` (or submitted under recovery protection).
    pub(super) fn compare_and_swap_locked(
        &self,
        expected: &PluginStoreSnapshot,
        next: PluginStoreState,
    ) -> Result<PluginStoreSnapshot, PluginStoreError> {
        self.publish_and_compare_locked(expected, next, || Ok(()))
    }

    /// The version release and status management mechanisms share the same lock. Cleanup operations cannot interfere with either of these processes.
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

    /// The directory release and candidate states are only executed once. When Windows temporarily
    /// occupies the state file, the file replacement can only be attempted again within the same
    /// recovery record by reading back the original baseline. This prevents overwriting files that
    /// have been written concurrently or replaying directory transactions.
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
        Ok(PluginStoreSnapshot {
            state: next,
            fingerprint: Some(Sha256::digest(&bytes).into()),
        })
    }

    /// Reads the indicator for the initial startup phase `plugins/.boot.toml`. If it is missing, returns None; if it is damaged, returns `InvalidState`.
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

    /// During the atomic write initialization phase, the flag `plugins/.boot.toml` is set.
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

    /// Only the currently active identities can be marked with this phase indicator. `state.toml` remains unchanged; only `.boot.toml` is updated.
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

    /// Status recovery files cannot be automatically determined during startup; they must be explicitly processed before any data is written to them.
    fn require_no_recovery_unlocked(&self) -> Result<(), PluginStoreError> {
        if let Some(recovery_path) = self.find_recoveries_unlocked(1)?.into_iter().next() {
            return Err(PluginStoreError::RecoveryRequired { recovery_path });
        }
        Ok(())
    }

    /// The file type and content are not filtered for now, to avoid damaging the files or allowing bypasses in the write process.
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

    /// The fixed directory, file type, and size must all meet the specified requirements. Any content that cannot be recognized will remain unchanged, and no write operations will be allowed for such content.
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

    /// Only ordinary directories are allowed; symbolic links or reroutes cannot redirect status files outside of the configured root directory.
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

    /// Pure read-only loading mechanism `state.toml` (only accepts `schema = 3`); used for calls from headless MCPs and read-only verification purposes, without any modifications to the disk.
    ///
    /// @author kongweiguang
    pub(super) fn read_unlocked(&self) -> Result<PluginStoreSnapshot, PluginStoreError> {
        let directory = match self.plugin_directory(false) {
            Ok(directory) => directory,
            Err(PluginStoreError::Io(error)) if error.kind() == io::ErrorKind::NotFound => {
                return Ok(empty_snapshot());
            }
            Err(error) => return Err(error),
        };
        let toml_path = directory.join(layout::STATE_FILE);
        match fs::symlink_metadata(&toml_path) {
            Ok(metadata) => {
                let bytes = read_bounded_regular_file(&toml_path, &metadata)?;
                let state = parse_toml_state(&bytes)?;
                Ok(PluginStoreSnapshot {
                    state,
                    fingerprint: Some(Sha256::digest(&bytes).into()),
                })
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                // If `state.toml` is missing, but the older version of `state.json` still exists, then a explicit rejection is required. This prevents silent overrides or bypasses of isolation measures.
                let legacy_json = directory.join(layout::LEGACY_STATE_JSON_FILE);
                match fs::symlink_metadata(&legacy_json) {
                    Ok(_) => Err(PluginStoreError::InvalidState),
                    Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(empty_snapshot()),
                    Err(error) => Err(PluginStoreError::Io(error)),
                }
            }
            Err(error) => Err(PluginStoreError::Io(error)),
        }
    }
}

/// Read the bounded regular file using the no-follow security attribute.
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

/// Strictly follow the current `PLUGIN_STORE_SCHEMA` (3) specification for `state.toml`; versions from earlier or future versions are not allowed.
///
/// @author kongweiguang
pub(crate) fn parse_toml_state(bytes: &[u8]) -> Result<PluginStoreState, PluginStoreError> {
    let text = std::str::from_utf8(bytes).map_err(|_| PluginStoreError::InvalidState)?;
    let state: PluginStoreState =
        toml::from_str(text).map_err(|_| PluginStoreError::InvalidState)?;
    validate_state(&state)?;
    Ok(state)
}

/// Base and candidate versions are released gradually. Even after the process is interrupted, the records can still be found. When the status of these records is unknown, they will never be cleared.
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

/// To restore a material, it first needs to go through the process of atomic publishing and directory synchronization. If the preparation results are unknown, no state submission will be performed.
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
    // “Keep” clears the Windows TEMPORARY properties; “TempPath” is only responsible for cleaning up temporary files that have not yet been released.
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

/// If the status result is known, but deletion still fails, both situations should be reported accordingly. This helps prevent the situation where already submitted changes are retried as if they were still unsubmitted.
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

/// The name matching does not depend on case sensitivity in Windows, and it intentionally includes corrupted, linked, or non-standard files.
pub(crate) fn is_recovery_name(name: &std::ffi::OsStr) -> bool {
    let name = name.to_string_lossy().to_ascii_lowercase();
    name.starts_with("state-recovery-") && name.ends_with(".json")
}

/// The new format preserves the complete summary of the baseline; the old format only includes candidates, and there’s no way to guess whether a submission will actually take place or not.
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
#[path = "../tests/unit/plugin_store_recovery.rs"]
mod tests;

/// When the final path is accessed, following the link is prohibited. This prevents the target from being replaced after metadata checks, thereby ensuring that the link is still accessible.
fn open_read_no_follow(path: &Path) -> io::Result<File> {
    let mut options = fs::OpenOptions::new();
    options.read(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        // FILE_FLAG_OPEN_REPARSE_POINT allows the handle to point to the reparse point itself, and then checks the handle metadata.
        options.custom_flags(0x0020_0000);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW);
    }
    options.open(path)
}

/// The junction points in Windows are also considered as re-resolution points. Therefore, it’s not enough to simply check regular symbolic links alone.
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

/// For fingerprints in the missing state, the value is “None”. When creating such fingerprints for the first time, it’s necessary to use the “no-clobber” option.
pub(super) fn empty_snapshot() -> PluginStoreSnapshot {
    PluginStoreSnapshot {
        state: PluginStoreState::default(),
        fingerprint: None,
    }
}

/// It is a read-only recovery entry that does not require the root path to be absolutized. The
/// classifier only performs preliminary checks; it cannot create locks or modify user data
/// structures due to the parsing of paths.
pub(crate) fn inspect_recovery_readonly_at(
    root: &Path,
    path: &Path,
) -> Result<PluginRecoveryInspection, PluginStoreError> {
    let store = PluginStore {
        storage: StorageCoordinator::new(root),
    };
    store.inspect_recovery_unlocked(path)
}

/// Verify that the upper limit of the v3 status field is correct, and that the format is valid.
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

/// Layout errors are uniformly mapped to storage errors. Callers only rely on stable categories.
pub(super) fn layout_error(error: LayoutError) -> PluginStoreError {
    match error {
        LayoutError::Io(source) => PluginStoreError::Io(source),
        other => PluginStoreError::Layout(other),
    }
}
