//! The data contract shared between the local GPU probe and server resource monitoring.
//!
//! @author kongweiguang

use serde::{Deserialize, Serialize};

/// A fixed classification used when the collection source is missing or when reading fails. This classification does not include any information about the underlying path or error messages.
#[derive(Debug, Clone, Copy, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum DiagnosticUnavailableReason {
    NotFound,
    InvalidData,
    PermissionDenied,
    Unsupported,
    CollectionFailed,
}

/// Available metrics for the identified graphics card; indicators that are not supported remain set to “None”. Unknown values are not represented by zero.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RuntimeGpuHealth {
    pub name: String,
    pub vendor: Option<String>,
    pub driver_version: Option<String>,
    pub memory_total_bytes: Option<u64>,
    pub memory_used_bytes: Option<u64>,
    pub utilization_percent: Option<f32>,
    pub temperature_celsius: Option<f32>,
}
