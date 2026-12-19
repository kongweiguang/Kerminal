//! `.kerminal-format.toml` 持久化数据代标记的严格读写规则。
//!
//! @author kongweiguang

use std::{
    fs,
    io::{self, Read},
    path::Path,
};

use kerminal_application::{AppError, AppResult, data_migration::DataMigrationBlocker};
use serde::{Deserialize, Serialize};

pub(super) const MARKER_FILE_NAME: &str = ".kerminal-format.toml";
pub(super) const CURRENT_DATA_FORMAT: u32 = 4;
pub(super) const CURRENT_MIGRATION_CONTRACT: u32 = 5;
/// 契约 4 为旧版 Git CLI 同步时代的最后契约，升级到契约 5 时自动检测老 `.git/` 并写入一次性过渡提示。
pub(super) const LEGACY_GIT_SYNC_MIGRATION_CONTRACT: u32 = 4;
/// 契约 3 首次完成 Profile 与独立本地主机的拆分，后续升级不得重新创建已删除的快照。
pub(super) const PROFILE_HOST_SPLIT_CONTRACT: u32 = 3;
/// 契约 3 已发布的独立文件标签仍需保留精确 journal 摘要，再进入聚合迁移。
pub(super) const FILE_TABS_MIGRATION_CONTRACT: u32 = 3;
pub(super) const PREVIOUS_MIGRATION_CONTRACT: u32 = 2;
pub(super) const EARLIEST_MIGRATION_CONTRACT: u32 = 1;
const MAX_MARKER_BYTES: u64 = 4 * 1024;
/// 超大 marker 只读取有限前缀用于诊断版本号，绝不把完整未知内容当作可迁移输入。
const MAX_MARKER_PROBE_BYTES: u64 = 64 * 1024;

/// 只为明确已发布的同代契约开放显式升级，保留版本以核对原 journal 的恢复目标。
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum MarkerRead {
    Missing,
    Current,
    PreviousSupported(u32),
    Blocked(DataMigrationBlocker),
}

/// 从 marker 原文尽力提取的整数代信息；只在诊断 DTO 使用，不参与安全判定。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct MarkerFields {
    pub data_format: Option<u32>,
    pub migration_contract: Option<u32>,
}

/// 同时返回严格分类与可见版本号，使未来格式在恢复窗口中不丢失检测值。
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct MarkerReadDetails {
    pub state: MarkerRead,
    pub fields: MarkerFields,
    /// true 表示 marker 超过安全读取上限，必须进入 RootProtected 恢复窗口，绝不能自动隔离。
    pub protected_unclassifiable: bool,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct FormatMarker {
    data_format: u32,
    migration_contract: u32,
}

/// 只从普通小文件读取 marker，避免跟随链接、读取无界内容或接受未来字段后误写。
pub(super) fn read_marker(root: &Path) -> AppResult<MarkerRead> {
    Ok(read_marker_detailed(root)?.state)
}

/// 读取 marker 原文并同时保留可见版本号，供恢复窗口展示降级边界。
///
/// @author kongweiguang
pub(super) fn read_marker_detailed(root: &Path) -> AppResult<MarkerReadDetails> {
    let path = root.join(MARKER_FILE_NAME);
    let metadata = match fs::symlink_metadata(&path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Ok(MarkerReadDetails {
                state: MarkerRead::Missing,
                fields: MarkerFields::default(),
                protected_unclassifiable: false,
            });
        }
        Err(source) => {
            return Err(AppError::infrastructure_with_source(
                "读取用户数据格式标记失败",
                source,
            ));
        }
    };
    if metadata.file_type().is_symlink() || !metadata.is_file() {
        return Ok(MarkerReadDetails {
            state: MarkerRead::Blocked(DataMigrationBlocker::MarkerCorrupt),
            fields: MarkerFields::default(),
            protected_unclassifiable: false,
        });
    }
    if metadata.len() > MAX_MARKER_BYTES {
        // 超大 marker 可能是未来版本附加了元数据；不能按损坏自动隔离，必须保留原根进入恢复窗口。
        let file = fs::File::open(&path).map_err(|source| {
            AppError::infrastructure_with_source("读取用户数据格式标记失败", source)
        })?;
        let mut probe = Vec::new();
        file.take(MAX_MARKER_PROBE_BYTES)
            .read_to_end(&mut probe)
            .map_err(|source| {
                AppError::infrastructure_with_source("读取用户数据格式标记失败", source)
            })?;
        return Ok(MarkerReadDetails {
            state: MarkerRead::Blocked(DataMigrationBlocker::MarkerCorrupt),
            fields: probe_marker_fields(&probe),
            protected_unclassifiable: true,
        });
    }
    let bytes = fs::read(path).map_err(|source| {
        AppError::infrastructure_with_source("读取用户数据格式标记失败", source)
    })?;
    classify_marker_bytes_detailed(&bytes)
}

/// 只接受完整的两个字段；已知契约 1、2、3 只进入迁移，不成为业务 reader 的兼容分支。
/// 未来版本判断必须先于 deny_unknown_fields，避免新版本新增字段被误报为损坏而阻断降级选择。
///
/// @author kongweiguang
pub(super) fn classify_marker_bytes(bytes: &[u8]) -> AppResult<MarkerRead> {
    Ok(classify_marker_bytes_detailed(bytes)?.state)
}

/// 先探测未来版本号，再做严格字段校验；非 UTF-8 与非法 TOML 都按损坏隔离。
///
/// @author kongweiguang
pub(super) fn classify_marker_bytes_detailed(bytes: &[u8]) -> AppResult<MarkerReadDetails> {
    // 所有入口都执行同一大小门禁，避免 journal/CAS 调用绕过文件读取路径接受超大 marker。
    if bytes.len() as u64 > MAX_MARKER_BYTES {
        let probe_len = bytes
            .len()
            .min(usize::try_from(MAX_MARKER_PROBE_BYTES).unwrap_or(usize::MAX));
        return Ok(MarkerReadDetails {
            state: MarkerRead::Blocked(DataMigrationBlocker::MarkerCorrupt),
            fields: probe_marker_fields(&bytes[..probe_len]),
            protected_unclassifiable: true,
        });
    }
    let text = match std::str::from_utf8(bytes) {
        Ok(text) => text,
        Err(_) => return Ok(corrupt_marker()),
    };
    let value: toml::Value = match toml::from_str(text) {
        Ok(value) => value,
        Err(_) => return Ok(raw_future_marker(text).unwrap_or_else(corrupt_marker)),
    };
    let Some(table) = value.as_table() else {
        return Ok(raw_future_marker(text).unwrap_or_else(corrupt_marker));
    };
    let data_format_raw = probe_i64(table.get("data_format"));
    let migration_contract_raw = probe_i64(table.get("migration_contract"));
    let fields = MarkerFields {
        data_format: data_format_raw.map(saturate_u32),
        migration_contract: migration_contract_raw.map(saturate_u32),
    };
    // 未来版本比较必须在窄化到 u32 之前完成，避免 >u32::MAX 被误判为损坏 marker。
    if let Some(data_format) = data_format_raw
        && data_format > i64::from(CURRENT_DATA_FORMAT)
    {
        return Ok(MarkerReadDetails {
            state: MarkerRead::Blocked(DataMigrationBlocker::FutureDataFormat {
                data_format: saturate_u32(data_format),
            }),
            fields,
            protected_unclassifiable: false,
        });
    }
    if let Some(migration_contract) = migration_contract_raw
        && migration_contract > i64::from(CURRENT_MIGRATION_CONTRACT)
    {
        return Ok(MarkerReadDetails {
            state: MarkerRead::Blocked(DataMigrationBlocker::FutureMigrationContract {
                migration_contract: saturate_u32(migration_contract),
            }),
            fields,
            protected_unclassifiable: false,
        });
    }
    let marker = match toml::from_str::<FormatMarker>(text) {
        Ok(marker) => marker,
        Err(_) => {
            return Ok(raw_future_marker(text).unwrap_or(MarkerReadDetails {
                state: MarkerRead::Blocked(DataMigrationBlocker::MarkerCorrupt),
                fields,
                protected_unclassifiable: false,
            }));
        }
    };
    let state = if marker.data_format != CURRENT_DATA_FORMAT {
        MarkerRead::Blocked(DataMigrationBlocker::UnsupportedDataFormat {
            data_format: marker.data_format,
        })
    } else if matches!(
        marker.migration_contract,
        EARLIEST_MIGRATION_CONTRACT
            | PREVIOUS_MIGRATION_CONTRACT
            | FILE_TABS_MIGRATION_CONTRACT
            | LEGACY_GIT_SYNC_MIGRATION_CONTRACT
    ) {
        MarkerRead::PreviousSupported(marker.migration_contract)
    } else if marker.migration_contract != CURRENT_MIGRATION_CONTRACT {
        MarkerRead::Blocked(DataMigrationBlocker::UnsupportedMigrationContract {
            migration_contract: marker.migration_contract,
        })
    } else {
        MarkerRead::Current
    };
    Ok(MarkerReadDetails {
        state,
        fields,
        protected_unclassifiable: false,
    })
}

/// TOML 解析器拒绝超大整数时，仍从顶层原始赋值中保守识别未来版本。
/// 只接受裸、双引号和单引号键；任意精度十进制比较避免 i64/u64 narrowing 溢出。
fn raw_future_marker(text: &str) -> Option<MarkerReadDetails> {
    let mut fields = MarkerFields::default();
    let mut data_future = None;
    let mut contract_future = None;
    for line in text.lines() {
        let line = line.trim();
        // 表头之后的键属于子表，不能冒充顶层 data_format/migration_contract。
        if line.starts_with('[') {
            break;
        }
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((raw_key, raw_value)) = raw_assignment(line) else {
            continue;
        };
        let Some(key) = raw_key_name(raw_key) else {
            continue;
        };
        if key != "data_format" && key != "migration_contract" {
            continue;
        }
        let Some(digits) = raw_positive_digits(raw_value) else {
            continue;
        };
        let saturated = raw_saturated_u32(&digits);
        if key == "data_format" {
            fields.data_format = Some(saturated);
            if data_future.is_none() && raw_digits_exceed(&digits, CURRENT_DATA_FORMAT) {
                data_future = Some(saturated);
            }
        } else {
            fields.migration_contract = Some(saturated);
            if contract_future.is_none() && raw_digits_exceed(&digits, CURRENT_MIGRATION_CONTRACT) {
                contract_future = Some(saturated);
            }
        }
    }
    let state = if let Some(data_format) = data_future {
        MarkerRead::Blocked(DataMigrationBlocker::FutureDataFormat { data_format })
    } else {
        let migration_contract = contract_future?;
        MarkerRead::Blocked(DataMigrationBlocker::FutureMigrationContract { migration_contract })
    };
    Some(MarkerReadDetails {
        state,
        fields,
        protected_unclassifiable: false,
    })
}

/// 找到引号外的首个赋值等号，避免把引号键或注释中的 `=` 误当成赋值。
fn raw_assignment(line: &str) -> Option<(&str, &str)> {
    let mut quote = None;
    let mut escaped = false;
    for (index, byte) in line.bytes().enumerate() {
        match quote {
            Some(34) => {
                if escaped {
                    escaped = false;
                } else if byte == 92 {
                    escaped = true;
                } else if byte == 34 {
                    quote = None;
                }
            }
            Some(39) => {
                if byte == 39 {
                    quote = None;
                }
            }
            _ => match byte {
                34 | 39 => quote = Some(byte),
                b'=' => return Some((&line[..index], &line[index + 1..])),
                b'#' => return None,
                _ => {}
            },
        }
    }
    None
}

/// 去掉键两端空白并解码受控键名；双引号键按 TOML basic-string 规则反转义。
/// 仅精确匹配两个受控字段名，畸形引号键不参与未来版本比较。
fn raw_key_name(raw: &str) -> Option<String> {
    let key = raw.trim();
    if key.len() >= 2 {
        let bytes = key.as_bytes();
        let first = bytes[0];
        let last = bytes[key.len() - 1];
        if first == 34 && last == 34 {
            // 用 TOML 自身解析带引号的键，覆盖 \u/\U 及基本字符串转义，
            // 不自行实现不完整的 unescape。
            let value = toml::from_str::<toml::Value>(&format!("{key} = 0")).ok()?;
            let table = value.as_table()?;
            if table.len() != 1
                || table.values().next().and_then(toml::Value::as_integer) != Some(0)
            {
                return None;
            }
            return table.keys().next().cloned();
        }
        if first == 39 && last == 39 {
            return Some(key[1..key.len() - 1].to_owned());
        }
    }
    if key.is_empty() {
        None
    } else {
        Some(key.to_owned())
    }
}

/// 提取正整数的十进制数字；负数、浮点、十六进制和带字母后缀都不参与未来版本比较。
fn raw_positive_digits(value: &str) -> Option<String> {
    let value = value.trim_start();
    let value = value.strip_prefix('+').unwrap_or(value);
    let bytes = value.as_bytes();
    if !bytes.first().is_some_and(u8::is_ascii_digit) {
        return None;
    }
    let mut digits = String::new();
    for (index, byte) in bytes.iter().copied().enumerate() {
        if byte.is_ascii_digit() {
            digits.push(char::from(byte));
        } else if byte == b'_' {
            continue;
        } else if index > 0
            && (byte.is_ascii_whitespace() || matches!(byte, b'#' | b',' | b']' | b'}'))
        {
            break;
        } else {
            return None;
        }
    }
    if digits.is_empty() {
        None
    } else {
        Some(digits)
    }
}

fn raw_significant_digits(digits: &str) -> &str {
    let significant = digits.trim_start_matches('0');
    if significant.is_empty() {
        "0"
    } else {
        significant
    }
}

/// 十进制字符串比较同时覆盖 u32、i64 和 u64 以上的任意长度输入。
fn raw_digits_exceed(digits: &str, upper: u32) -> bool {
    let significant = raw_significant_digits(digits);
    let upper = upper.to_string();
    significant.len() > upper.len()
        || significant.len() == upper.len() && significant > upper.as_str()
}

fn raw_saturated_u32(digits: &str) -> u32 {
    if raw_digits_exceed(digits, u32::MAX) {
        u32::MAX
    } else {
        raw_significant_digits(digits).parse().unwrap_or(u32::MAX)
    }
}

/// 从有限前缀尽力提取版本号；超大 marker 即使截断也只用于诊断，不改变保护分类。
fn probe_marker_fields(bytes: &[u8]) -> MarkerFields {
    let Ok(text) = std::str::from_utf8(bytes) else {
        return MarkerFields::default();
    };
    let Ok(value) = toml::from_str::<toml::Value>(text) else {
        return MarkerFields::default();
    };
    let Some(table) = value.as_table() else {
        return MarkerFields::default();
    };
    MarkerFields {
        data_format: probe_i64(table.get("data_format")).map(saturate_u32),
        migration_contract: probe_i64(table.get("migration_contract")).map(saturate_u32),
    }
}

/// 只接受非负 TOML 整数；负数与类型错误都不参与版本比较。
fn probe_i64(value: Option<&toml::Value>) -> Option<i64> {
    value
        .and_then(toml::Value::as_integer)
        .filter(|number| *number >= 0)
}

/// DTO 只能携带 u32；超过范围的未来版本饱和到 u32::MAX，比较仍在原始 i64 上完成。
fn saturate_u32(value: i64) -> u32 {
    u32::try_from(value).unwrap_or(u32::MAX)
}

/// 构造损坏 marker 的统一分类结果。
fn corrupt_marker() -> MarkerReadDetails {
    MarkerReadDetails {
        state: MarkerRead::Blocked(DataMigrationBlocker::MarkerCorrupt),
        fields: MarkerFields::default(),
        protected_unclassifiable: false,
    }
}

/// 生成稳定的小型 marker 正文；此内容由 core 最后作为事务提交项写入。
pub(super) fn current_marker_bytes() -> Vec<u8> {
    format!(
        "data_format = {CURRENT_DATA_FORMAT}\nmigration_contract = {CURRENT_MIGRATION_CONTRACT}\n"
    )
    .into_bytes()
}

/// 固定旧 journal 已发布的 marker 摘要，升级时绝不根据新契约重算旧事务的 after。
pub(super) fn previous_marker_bytes() -> Vec<u8> {
    format!(
        "data_format = {CURRENT_DATA_FORMAT}\nmigration_contract = {PREVIOUS_MIGRATION_CONTRACT}\n"
    )
    .into_bytes()
}

/// 已发布契约 1 的 journal 必须继续验证原始目标摘要，不能根据当前版本重算。
pub(super) fn earliest_marker_bytes() -> Vec<u8> {
    format!(
        "data_format = {CURRENT_DATA_FORMAT}\nmigration_contract = {EARLIEST_MIGRATION_CONTRACT}\n"
    )
    .into_bytes()
}

/// 固定契约 3 的原始 marker，避免升级后把仍在前滚的 journal 判成损坏。
/// @author kongweiguang
pub(super) fn file_tabs_marker_bytes() -> Vec<u8> {
    format!(
        "data_format = {CURRENT_DATA_FORMAT}\nmigration_contract = {FILE_TABS_MIGRATION_CONTRACT}\n"
    )
    .into_bytes()
}

/// 固定契约 4 的原始 marker，避免升级到端到端同步契约 5 后把仍在前滚的契约 4 journal 判成损坏。
/// @author kongweiguang
pub(super) fn legacy_git_sync_marker_bytes() -> Vec<u8> {
    format!(
        "data_format = {CURRENT_DATA_FORMAT}\nmigration_contract = {LEGACY_GIT_SYNC_MIGRATION_CONTRACT}\n"
    )
    .into_bytes()
}

#[cfg(test)]
#[path = "../../tests/support/data_migration_marker_unit.rs"]
mod tests;
