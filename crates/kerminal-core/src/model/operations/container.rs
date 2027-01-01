//! Domain projection of Docker/Podman; command lines and SSH transport stay in the infrastructure layer.
//!
//! @author kongweiguang

use serde::{Deserialize, Serialize};

use crate::model::identity::HostId;

pub use crate::model::files::ContainerRuntime;

/// Stable UI/interface value for the container lifecycle state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ContainerStatus {
    Running,
    Exited,
    Paused,
    Restarting,
    Created,
    Dead,
    Unknown,
}

/// A container target forms a precise identity from host, runtime, and container identifier, usable as a key, without splicing a shell command.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ContainerTarget {
    pub host_id: Option<HostId>,
    pub runtime: ContainerRuntime,
    pub container_id: String,
}

/// Metadata unified between the list and inspect results for Compose labels.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ComposeMetadata {
    pub project: Option<String>,
    pub service: Option<String>,
    pub working_dir: Option<String>,
    pub config_files: Vec<String>,
    pub config_paths: Vec<String>,
    pub container_number: Option<String>,
    pub oneoff: bool,
}

/// Stop preserves the container; teardown removes the project containers and networks; neither implicitly deletes persistent volumes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ComposeAction {
    Up,
    Stop,
    Down,
    Restart,
}

/// Compose project execution target extracted from container labels, carrying no arbitrary command text.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ComposeProjectTarget {
    pub host_id: Option<HostId>,
    pub runtime: ContainerRuntime,
    pub project: String,
    pub working_dir: String,
    pub config_files: Vec<String>,
}

/// A successful Compose operation only means the command completed; subsequent list refreshes are performed independently by the caller.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ComposeActionReceipt {
    pub target: ComposeProjectTarget,
    pub action: ComposeAction,
    pub refresh_required: bool,
}

/// A list row is a query projection and does not force the responsibility of a container aggregate root.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ContainerSummary {
    pub target: ContainerTarget,
    pub short_id: String,
    pub name: String,
    pub image: String,
    pub status: ContainerStatus,
    pub status_text: String,
    pub ports: Vec<String>,
    pub labels: Vec<(String, String)>,
    pub compose: Option<ComposeMetadata>,
}

/// Container inspect result, keeping only the fields needed by the UI, troubleshooting, and MCP.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ContainerInspect {
    pub target: ContainerTarget,
    pub id: String,
    pub name: String,
    pub image: String,
    pub status: String,
    pub running: bool,
    pub created: Option<String>,
    pub started_at: Option<String>,
    pub finished_at: Option<String>,
    pub entrypoint: Vec<String>,
    pub command: Vec<String>,
    pub working_dir: Option<String>,
    pub user: Option<String>,
    pub ports: Vec<String>,
    pub networks: Vec<String>,
    /// Detail display comes from this inspect; keeps the existing MCP/persistence serialization projection, preventing UI field completion from changing the external contract.
    #[serde(skip)]
    pub labels: Vec<(String, String)>,
}

/// Container resource snapshot; raw text is for display only, and computed fields stay nullable.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ContainerStats {
    pub target: ContainerTarget,
    pub cpu_percent: Option<String>,
    pub memory_percent: Option<String>,
    pub memory_usage: Option<String>,
    pub network_io: Option<String>,
    pub block_io: Option<String>,
    pub pids: Option<String>,
    pub raw: String,
}

/// Node type in container file browsing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ContainerFileKind {
    File,
    Directory,
    Symlink,
    Other,
}

/// An item in a container directory; the path stays as on the target machine, and the UI does not splice paths itself.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ContainerFileEntry {
    pub name: String,
    pub path: String,
    pub kind: ContainerFileKind,
    pub size: Option<u64>,
    pub modified: Option<String>,
    pub permissions: Option<String>,
    pub permissions_mode: Option<u32>,
}

/// Container list filter conditions.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ContainerListQuery {
    pub host_id: Option<HostId>,
    pub runtime: ContainerRuntime,
    pub include_stopped: bool,
}

/// The limited lifecycle actions a container can perform.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ContainerAction {
    Start,
    Stop,
    Restart,
    Remove,
}

/// A successful remote write and the subsequent summary refresh are represented separately, avoiding a refresh failure being disguised as a write failure.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ContainerMutationReceipt {
    pub target: ContainerTarget,
    pub action: ContainerAction,
    pub applied: bool,
    pub refresh_required: bool,
}
