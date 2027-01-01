//! `.kerminal-format.toml` 当前格式标记的严格只读校验与初始化写入。
//!
//! 只接受当前格式（`data_format = 4`, `migration_contract = 5`）；任何旧版本、未来版本
//! （含超出 `u32::MAX` 的原始十进制赋值）、损坏或超大标记都会 fail closed 并保护原根，
//! 绝不覆盖用户数据。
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
const MAX_MARKER_BYTES: u64 = 4 * 1024;
/// 超大 marker 只读取有限前缀用于诊断版本号，绝不把未知内容当作可覆盖输入。
const MAX_MARKER_PROBE_BYTES: u64 = 64 * 1024;

/// 严格数据代标记分类；除 `Missing` 与 `Current` 外一律进入受保护恢复窗口。
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum MarkerRead {
    Missing,
    Current,
    Blocked(DataMigrationBlocker),
}

/// 从 marker 原文尽力提取的整数代信息，仅供恢复窗口诊断展示。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct MarkerFields {
    pub data_format: Option<u32>,
    pub migration_contract: Option<u32>,
}

/// 同时返回严格分类与可见版本号，使未来或不受支持格式在恢复窗口保留检测值。
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct MarkerReadDetails {
    pub state: MarkerRead,
    pub fields: MarkerFields,
    /// `true` 表示 marker 超过安全读取上限，必须保留原根进入 `RootProtected` 恢复窗口。
    pub protected_unclassifiable: bool,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct FormatMarker {
    data_format: u32,
    migration_contract: u32,
}

/// 只从普通小文件读取 marker 并保留可见版本号，绝不跟随链接或读取无界内容。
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
        return Ok(corrupt_marker());
    }
    if metadata.len() > MAX_MARKER_BYTES {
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

/// 先探测未来版本号（避免新版本新增字段被 `deny_unknown_fields` 误报为损坏），再做严格字段校验。
///
/// @author kongweiguang
pub(super) fn classify_marker_bytes_detailed(bytes: &[u8]) -> AppResult<MarkerReadDetails> {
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
    let Ok(text) = std::str::from_utf8(bytes) else {
        return Ok(corrupt_marker());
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
            state: MarkerRead::Blocked(DataMigrationBlocker::FutureDataFormat {
                data_format: saturate_u32(
                    data_format_raw.unwrap_or(i64::from(CURRENT_DATA_FORMAT)),
                ),
            }),
            fields,
            protected_unclassifiable: false,
        });
    }
    let Ok(marker) = toml::from_str::<FormatMarker>(text) else {
        return Ok(raw_future_marker(text).unwrap_or(MarkerReadDetails {
            state: MarkerRead::Blocked(DataMigrationBlocker::MarkerCorrupt),
            fields,
            protected_unclassifiable: false,
        }));
    };
    let state = if marker.data_format != CURRENT_DATA_FORMAT
        || marker.migration_contract != CURRENT_MIGRATION_CONTRACT
    {
        MarkerRead::Blocked(DataMigrationBlocker::UnsupportedDataFormat {
            data_format: marker.data_format,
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

/// 生成当前格式的 `.kerminal-format.toml` 字节，只在初始化空根时原子写入。
///
/// @author kongweiguang
pub(super) fn current_marker_bytes() -> Vec<u8> {
    format!(
        "data_format = {CURRENT_DATA_FORMAT}\nmigration_contract = {CURRENT_MIGRATION_CONTRACT}\n"
    )
    .into_bytes()
}

/// TOML 解析器拒绝超大整数时，仍从顶层原始赋值中保守识别未来版本。
fn raw_future_marker(text: &str) -> Option<MarkerReadDetails> {
    let mut fields = MarkerFields::default();
    let mut data_future = None;
    let mut contract_future = None;
    for line in text.lines() {
        let line = line.trim();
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
        let _ = contract_future?;
        MarkerRead::Blocked(DataMigrationBlocker::FutureDataFormat {
            data_format: fields.data_format.unwrap_or(CURRENT_DATA_FORMAT),
        })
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
            Some(b'"') => {
                if escaped {
                    escaped = false;
                } else if byte == b'\\' {
                    escaped = true;
                } else if byte == b'"' {
                    quote = None;
                }
            }
            Some(b'\'') => {
                if byte == b'\'' {
                    quote = None;
                }
            }
            _ => match byte {
                b'"' | b'\'' => quote = Some(byte),
                b'=' => return Some((&line[..index], &line[index + 1..])),
                b'#' => return None,
                _ => {}
            },
        }
    }
    None
}

/// 解码受控键名；双引号键交给 TOML 解析器反转义以完整兼容 `\u`/`\U`。
fn raw_key_name(raw: &str) -> Option<String> {
    let key = raw.trim();
    if key.len() >= 2 {
        let bytes = key.as_bytes();
        if bytes[0] == b'"' && bytes[key.len() - 1] == b'"' {
            let value = toml::from_str::<toml::Value>(&format!("{key} = 0")).ok()?;
            let table = value.as_table()?;
            if table.len() != 1
                || table.values().next().and_then(toml::Value::as_integer) != Some(0)
            {
                return None;
            }
            return table.keys().next().cloned();
        }
        if bytes[0] == b'\'' && bytes[key.len() - 1] == b'\'' {
            return Some(key[1..key.len() - 1].to_owned());
        }
    }
    (!key.is_empty()).then(|| key.to_owned())
}

/// 提取正整数十进制数字；负数、浮点、十六进制均不参与未来版本比较。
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
    (!digits.is_empty()).then_some(digits)
}

/// 去除前导零后做任意精度十进制比较，覆盖超过 `u64::MAX` 的整数。
fn raw_digits_exceed(digits: &str, upper: u32) -> bool {
    let significant = digits.trim_start_matches('0');
    let significant = if significant.is_empty() {
        "0"
    } else {
        significant
    };
    let upper = upper.to_string();
    significant.len() > upper.len()
        || significant.len() == upper.len() && significant > upper.as_str()
}

/// 将任意长度十进制数字饱和到 `u32`。
fn raw_saturated_u32(digits: &str) -> u32 {
    if raw_digits_exceed(digits, u32::MAX) {
        u32::MAX
    } else {
        let trimmed = digits.trim_start_matches('0');
        if trimmed.is_empty() {
            0
        } else {
            trimmed.parse().unwrap_or(u32::MAX)
        }
    }
}

/// 从有限前缀尽力提取版本号，供超大标记的恢复诊断使用。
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

/// 只接受非负 TOML 整数，避免负数或类型错误参与版本比较。
fn probe_i64(value: Option<&toml::Value>) -> Option<i64> {
    value
        .and_then(toml::Value::as_integer)
        .filter(|number| *number >= 0)
}

/// DTO 只携带 `u32`，比较仍在前置的 `i64` / 任意精度路径上完成。
fn saturate_u32(value: i64) -> u32 {
    u32::try_from(value).unwrap_or(u32::MAX)
}

/// 构造损坏标记的统一分类。
fn corrupt_marker() -> MarkerReadDetails {
    MarkerReadDetails {
        state: MarkerRead::Blocked(DataMigrationBlocker::MarkerCorrupt),
        fields: MarkerFields::default(),
        protected_unclassifiable: false,
    }
}
