//! Strict read-only validation and initialization write for the `.kerminal-format.toml` current-format marker.
//!
//! Accepts only the current format (`data_format = 4`, `migration_contract = 5`); any legacy, future
//! (including raw decimal assignments exceeding `u32::MAX`), corrupt, or oversized marker fails closed and protects the original root,
//! never overwriting user data.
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
/// For an oversized marker only a bounded prefix is read to diagnose the version, never treating unknown content as overwritable input.
const MAX_MARKER_PROBE_BYTES: u64 = 64 * 1024;

/// Strict classification of the data-generation marker; everything except `Missing` and `Current` enters the protected recovery window.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum MarkerRead {
    Missing,
    Current,
    Blocked(DataMigrationBlocker),
}

/// Best-effort integer generation info extracted from the raw marker text, for diagnostic display in the recovery window only.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct MarkerFields {
    pub data_format: Option<u32>,
    pub migration_contract: Option<u32>,
}

/// Returns both the strict classification and the visible version, so future or unsupported formats retain their detected value in the recovery window.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct MarkerReadDetails {
    pub state: MarkerRead,
    pub fields: MarkerFields,
    /// `true` means the marker exceeds the safe read limit and the original root must be kept in the `RootProtected` recovery window.
    pub protected_unclassifiable: bool,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct FormatMarker {
    data_format: u32,
    migration_contract: u32,
}

/// Reads the marker only from a small plain file and keeps the visible version, never following symlinks or reading unbounded content.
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

/// Detects a future version first (so new fields are not misreported as corruption by `deny_unknown_fields`), then performs strict field validation.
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
    // Future-version comparison must happen before narrowing to u32, otherwise >u32::MAX is misclassified as a corrupt marker.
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

/// Produces the `.kerminal-format.toml` bytes for the current format, written atomically only when initializing an empty root.
///
/// @author kongweiguang
pub(super) fn current_marker_bytes() -> Vec<u8> {
    format!(
        "data_format = {CURRENT_DATA_FORMAT}\nmigration_contract = {CURRENT_MIGRATION_CONTRACT}\n"
    )
    .into_bytes()
}

/// When the TOML parser rejects an oversized integer, conservatively identifies a future version from top-level raw assignments.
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

/// Finds the first assignment `=` outside quotes, avoiding mistaking `=` in quoted keys or comments for an assignment.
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

/// Decodes a bounded key name; double-quoted keys go through the TOML parser's unescaping for full `\u`/`\U` compatibility.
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

/// Extracts positive decimal integer digits; negative, floating-point, and hexadecimal values do not participate in future-version comparison.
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

/// Strips leading zeros and performs arbitrary-precision decimal comparison, covering integers beyond `u64::MAX`.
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

/// Saturates an arbitrary-length decimal digit string to `u32`.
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

/// Best-effort version extraction from a bounded prefix, used for recovery diagnostics of oversized markers.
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

/// Accepts only non-negative TOML integers, preventing negative or mistyped values from entering version comparison.
fn probe_i64(value: Option<&toml::Value>) -> Option<i64> {
    value
        .and_then(toml::Value::as_integer)
        .filter(|number| *number >= 0)
}

/// The DTO carries only `u32`; comparison still happens on the preceding `i64` / arbitrary-precision path.
fn saturate_u32(value: i64) -> u32 {
    u32::try_from(value).unwrap_or(u32::MAX)
}

/// Constructs the uniform classification for a corrupt marker.
fn corrupt_marker() -> MarkerReadDetails {
    MarkerReadDetails {
        state: MarkerRead::Blocked(DataMigrationBlocker::MarkerCorrupt),
        fields: MarkerFields::default(),
        protected_unclassifiable: false,
    }
}
