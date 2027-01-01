//! Single source of truth for external plugin declarations and the wire protocol, independent of
//! the host or UI implementation.
//! @author kongweiguang

pub mod asset_url;
pub mod configuration;
pub mod manifest;
pub mod native;
pub mod package;
pub mod runtime;
pub mod schema;

pub use asset_url::*;
pub use configuration::*;
pub use manifest::*;
pub use native::*;
pub use package::*;
pub use runtime::*;

use std::collections::BTreeMap;

use serde::de::{DeserializeSeed, MapAccess, SeqAccess, Visitor};
use serde_json::{Map, Value};

/// Expose only the error location and rule, avoiding writing user data or plugin secrets to logs.
#[derive(Debug, thiserror::Error)]
pub enum ProtocolError {
    #[error("{location}: {reason}")]
    Invalid { location: String, reason: String },
    #[error("{location}: JSON 格式无效: {source}")]
    Json {
        location: String,
        #[source]
        source: serde_json::Error,
    },
    #[error("{location}: 文件访问失败: {source}")]
    Io {
        location: String,
        #[source]
        source: std::io::Error,
    },
}

/// Construct a validation error with location uniformly; callers need not parse the actual plugin
/// content.
pub(crate) fn invalid(location: impl Into<String>, reason: impl Into<String>) -> ProtocolError {
    ProtocolError::Invalid {
        location: location.into(),
        reason: reason.into(),
    }
}

/// Reject duplicate JSON keys, avoiding the installer, host, and SDK interpreting the same bytes
/// differently.
pub(crate) fn parse_json(bytes: &[u8], location: &str) -> Result<Value, ProtocolError> {
    let mut deserializer = serde_json::Deserializer::from_slice(bytes);
    let value = StrictValue
        .deserialize(&mut deserializer)
        .map_err(|source| ProtocolError::Json {
            location: location.into(),
            source,
        })?;
    deserializer.end().map_err(|source| ProtocolError::Json {
        location: location.into(),
        source,
    })?;
    Ok(value)
}

struct StrictValue;

impl<'de> DeserializeSeed<'de> for StrictValue {
    type Value = Value;

    /// Nested objects reuse the same accessor, ensuring duplicate fields cannot hide in sub-objects.
    fn deserialize<D: serde::Deserializer<'de>>(self, deserializer: D) -> Result<Value, D::Error> {
        deserializer.deserialize_any(StrictVisitor)
    }
}

struct StrictVisitor;

impl<'de> Visitor<'de> for StrictVisitor {
    type Value = Value;

    /// Errors only state the format requirement and do not echo values that may contain secrets.
    fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("没有重复键的 JSON 值")
    }

    /// Preserve JSON booleans without changing their semantics.
    fn visit_bool<E: serde::de::Error>(self, value: bool) -> Result<Value, E> {
        Ok(value.into())
    }
    /// Preserve the range of JSON signed integers.
    fn visit_i64<E: serde::de::Error>(self, value: i64) -> Result<Value, E> {
        Ok(value.into())
    }
    /// Preserve the range of JSON unsigned integers.
    fn visit_u64<E: serde::de::Error>(self, value: u64) -> Result<Value, E> {
        Ok(value.into())
    }
    /// Accept only finite floating-point numbers representable in JSON.
    fn visit_f64<E: serde::de::Error>(self, value: f64) -> Result<Value, E> {
        serde_json::Number::from_f64(value)
            .map(Value::Number)
            .ok_or_else(|| E::custom("无效数字"))
    }
    /// Keep text for later contract validation without rewriting messages during parsing.
    fn visit_str<E: serde::de::Error>(self, value: &str) -> Result<Value, E> {
        Ok(value.into())
    }
    /// Null must be distinguishable from a missing field.
    fn visit_unit<E: serde::de::Error>(self) -> Result<Value, E> {
        Ok(Value::Null)
    }

    /// All array elements continue recursively checking object keys.
    fn visit_seq<A: SeqAccess<'de>>(self, mut access: A) -> Result<Value, A::Error> {
        let mut values = Vec::new();
        while let Some(value) = access.next_element_seed(StrictValue)? {
            values.push(value);
        }
        Ok(Value::Array(values))
    }

    /// Reject immediately when a duplicate member appears; the last value must not overwrite.
    fn visit_map<A: MapAccess<'de>>(self, mut access: A) -> Result<Value, A::Error> {
        let mut values = Map::new();
        while let Some(key) = access.next_key::<String>()? {
            let value = access.next_value_seed(StrictValue)?;
            if values.insert(key, value).is_some() {
                return Err(serde::de::Error::custom("JSON 对象存在重复字段"));
            }
        }
        Ok(Value::Object(values))
    }
}

/// Typed objects accept only reserved x- extensions; extension values are kept as-is for round trips.
pub(crate) fn validate_extensions(
    extensions: &BTreeMap<String, Value>,
    location: &str,
) -> Result<(), ProtocolError> {
    for key in extensions.keys() {
        if !key.starts_with("x-") || key.len() <= 2 {
            return Err(invalid(location, format!("未知字段 {key}")));
        }
    }
    Ok(())
}
