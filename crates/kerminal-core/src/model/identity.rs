//! Opaque identifiers shared across different domain contexts.
//!
//! @author kongweiguang

use std::fmt::{Display, Formatter};

use serde::{Deserialize, Deserializer, Serialize, Serializer};
use uuid::Uuid;

use crate::model::DomainError;

pub use kerminal_terminal::SessionId;

macro_rules! opaque_identity {
    ($name:ident) => {
        /// An opaque stable identifier that is safe to use as one storage path component.
        #[derive(Clone, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
        pub struct $name(String);

        impl $name {
            /// New entities use UUID to generate stable identifiers; reading old identifiers is not bound to UUID format, preserving on-disk compatibility.
            pub fn new() -> Self {
                Self(Uuid::new_v4().to_string())
            }

            /// Parses a persisted opaque identifier, rejecting only empty values and control characters; path safety is handled by storage adapter encoding.
            pub fn parse(value: &str) -> Result<Self, DomainError> {
                if value.is_empty() {
                    return Err(DomainError::EmptyIdentity);
                }
                if value.chars().any(char::is_control) {
                    return Err(DomainError::UnsafeIdentity);
                }
                Ok(Self(value.to_owned()))
            }

            /// Returns the persisted identifier as-is, avoiding repeated normalization at UI, MCP, and repository boundaries.
            pub fn as_str(&self) -> &str {
                &self.0
            }
        }

        impl Default for $name {
            /// New entities create a new identifier by default; a fixed empty value cannot represent an unassigned ID.
            fn default() -> Self {
                Self::new()
            }
        }

        impl Display for $name {
            /// Only formats the raw identifier; callers should avoid splicing it directly into filesystem paths.
            fn fmt(&self, formatter: &mut Formatter<'_>) -> std::fmt::Result {
                formatter.write_str(&self.0)
            }
        }

        impl Serialize for $name {
            /// Continues to serialize as the historical plain string form, compatible with existing JSON data such as workspace v3.
            fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
            where
                S: Serializer,
            {
                serializer.serialize_str(self.as_str())
            }
        }

        impl<'de> Deserialize<'de> for $name {
            /// Re-runs lightweight invariant validation on deserialize, but does not guess the format or semantics of an old identifier.
            fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
            where
                D: Deserializer<'de>,
            {
                let value = String::deserialize(deserializer)?;
                Self::parse(&value).map_err(serde::de::Error::custom)
            }
        }
    };
}

opaque_identity!(HostId);
opaque_identity!(PaneId);
opaque_identity!(TabId);
opaque_identity!(AgentSessionId);
opaque_identity!(TransferId);
