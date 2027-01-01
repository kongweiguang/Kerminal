//! Short-term name projection for file targets; FileEndpoint and ContainerTarget remain the only valid identities for operations.
//!
//! @author kongweiguang

use std::collections::{HashMap, HashSet};

use kerminal_application::{
    AppError, AppResult,
    connections::management::{HostGroup, HostManagementService, HostSftpOptions},
    operations::OperationsService,
};
use kerminal_domain::{
    connections::RemoteProtocol,
    files::{ContainerRuntime, FileEndpoint},
    identity::HostId,
    operations::{ContainerListQuery, ContainerTarget},
};
use tokio_util::sync::CancellationToken;

/// It only distinguishes between host identities and complete container identities, without incorporating paths or display names into the business target keys.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub(crate) enum FileTargetNameKey {
    Host(HostId),
    Container(ContainerTarget),
}

/// The name resolution only uses the host directories and container use cases that have been created with the desktop combination root.
#[derive(Clone, Default)]
pub(crate) struct FileTargetNameLookup {
    hosts: Option<HostManagementService>,
    operations: Option<std::sync::Arc<OperationsService>>,
}

impl FileTargetNameLookup {
    /// The constructor only accepts existing applications. When a service is missing, the system reverts to using the complete and stable ID.
    ///
    /// @author kongweiguang
    pub(crate) fn new(
        hosts: Option<HostManagementService>,
        operations: Option<std::sync::Arc<OperationsService>>,
    ) -> Self {
        Self { hosts, operations }
    }

    /// Only those injected application services are queried. In case the service is not available, only the ID will be returned; other names will not be considered.
    ///
    /// @author kongweiguang
    fn can_resolve(&self, key: &FileTargetNameKey) -> bool {
        match key {
            FileTargetNameKey::Host(_) => self.hosts.is_some(),
            FileTargetNameKey::Container(_) => self.operations.is_some(),
        }
    }

    /// The name reading is performed by an exact match to the complete target. If there are any errors or missing entries, they are handed over to the UI for use as a fallback with a stable ID.
    ///
    /// @author kongweiguang
    pub(crate) async fn resolve(
        &self,
        key: FileTargetNameKey,
        cancellation: CancellationToken,
    ) -> AppResult<Option<String>> {
        if cancellation.is_cancelled() {
            return Err(AppError::cancelled("文件目标名称查询已取消"));
        }
        let name = match key {
            FileTargetNameKey::Host(host_id) => {
                let Some(hosts) = &self.hosts else {
                    return Ok(None);
                };
                hosts
                    .load_host(&host_id)
                    .await?
                    .filter(|host| host.id == host_id)
                    .map(|host| host.name)
            }
            FileTargetNameKey::Container(target) => {
                let Some(operations) = &self.operations else {
                    return Ok(None);
                };
                operations
                    .containers
                    .list(
                        ContainerListQuery {
                            host_id: target.host_id.clone(),
                            runtime: target.runtime,
                            include_stopped: true,
                        },
                        cancellation.clone(),
                    )
                    .await?
                    .into_iter()
                    .find(|container| container.target == target)
                    .map(|container| container.name)
            }
        };
        if cancellation.is_cancelled() {
            return Err(AppError::cancelled("文件目标名称查询已取消"));
        }
        Ok(name.and_then(nonempty_name))
    }

    /// The host selector only displays the non-credentials fields of available SFTP targets, preventing the UI from caching complete authentication configurations.
    ///
    /// Both candidate selection and pre-checking during panel operation use the same frozen
    /// enablement view. When the SFTP unit is disabled, no candidates are available at all.
    /// Additionally, for SSH hosts, the SSH unit must be enabled to prevent users from selecting
    /// options that will inevitably result in rejection. Offline/test configurations where the
    /// `hosts` service is missing still generate errors; thus, the original behavior should be
    /// maintained.
    ///
    /// @author kongweiguang
    pub(crate) async fn list_sftp_hosts(
        &self,
        cancellation: CancellationToken,
    ) -> AppResult<SftpHostDirectory> {
        if cancellation.is_cancelled() {
            return Err(AppError::cancelled("SFTP 主机列表读取已取消"));
        }
        let Some(host_service) = &self.hosts else {
            return Err(AppError::unsupported("主机目录服务尚未配置"));
        };
        let sftp_enabled = host_service.protocol_enabled(RemoteProtocol::Sftp);
        let ssh_enabled = host_service.protocol_enabled(RemoteProtocol::Ssh);
        let hosts = host_service.list_hosts().await?;
        if cancellation.is_cancelled() {
            return Err(AppError::cancelled("SFTP 主机列表读取已取消"));
        }
        let mut groups = host_service.load_groups().await?.groups;
        if cancellation.is_cancelled() {
            return Err(AppError::cancelled("SFTP 主机列表读取已取消"));
        }
        groups.sort_by(|left, right| {
            left.sort_order
                .cmp(&right.sort_order)
                .then_with(|| left.name.to_lowercase().cmp(&right.name.to_lowercase()))
                .then_with(|| left.id.cmp(&right.id))
        });
        let choices = hosts
            .iter()
            .filter(|host| {
                sftp_enabled
                    && matches!(host.protocol, RemoteProtocol::Ssh | RemoteProtocol::Sftp)
                    && HostSftpOptions::enabled_for(host.protocol, host.sftp_options.enabled)
                    && (host.protocol != RemoteProtocol::Ssh || ssh_enabled)
            })
            .map(|host| SftpHostChoice {
                id: host.id.clone(),
                name: host.name.clone(),
                address: host.endpoint.host.clone(),
                username: host.endpoint.username.clone(),
                port: host.endpoint.port,
                protocol: host.protocol,
                group_id: host.group_id.clone(),
            })
            .collect();
        Ok(SftpHostDirectory {
            hosts: choices,
            groups,
        })
    }
}

/// The SFTP picker requires both a supported host and a valid group ID. It’s important to avoid using the group_id as an easily readable tag by users.
///
/// @author kongweiguang
pub(crate) struct SftpHostDirectory {
    pub(crate) hosts: Vec<SftpHostChoice>,
    pub(crate) groups: Vec<HostGroup>,
}

/// The host selector only retains the fields required for searching and displaying, while not retaining credentials references or complete ManagedHost snapshots.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct SftpHostChoice {
    pub(crate) id: HostId,
    pub(crate) name: String,
    pub(crate) address: String,
    pub(crate) username: String,
    pub(crate) port: u16,
    pub(crate) protocol: RemoteProtocol,
    pub(crate) group_id: Option<String>,
}

impl SftpHostChoice {
    /// The list details the type of protocol, ensuring that users can avoid choosing hosts with the same name, thereby preventing reliance on arbitrary address guesses during selection.
    ///
    /// @author kongweiguang
    pub(crate) fn protocol_label(&self) -> String {
        match &self.protocol {
            RemoteProtocol::Ssh => "SSH".to_owned(),
            RemoteProtocol::Sftp => "SFTP".to_owned(),
            RemoteProtocol::Telnet => "Telnet".to_owned(),
            RemoteProtocol::Serial => "Serial".to_owned(),
            RemoteProtocol::Rdp => "RDP".to_owned(),
        }
    }
}

/// A precise target name request per generation; the generation and cancel tokens are held by the view. Late results cannot overwrite the new target.
pub(crate) struct FileTargetNameRequest {
    pub(crate) key: FileTargetNameKey,
    pub(crate) generation: u64,
    pub(crate) cancellation: CancellationToken,
}

struct PendingFileTargetName {
    generation: u64,
    cancellation: CancellationToken,
}

/// The name of the snapshot for the current view target collection; both left and right slots, or multiple editor tags, share the same exact query results.
#[derive(Default)]
pub(crate) struct FileTargetNameState {
    active: HashSet<FileTargetNameKey>,
    resolved: HashMap<FileTargetNameKey, Option<String>>,
    pending: HashMap<FileTargetNameKey, PendingFileTargetName>,
    next_generation: u64,
}

impl FileTargetNameState {
    /// Cancel the name query only for the current endpoint set. Requests to remove items from the set will be canceled and invalidated first, followed by clearing the cache.
    ///
    /// @author kongweiguang
    pub(crate) fn synchronize(
        &mut self,
        endpoints: impl IntoIterator<Item = FileEndpoint>,
        lookup: &FileTargetNameLookup,
    ) -> Vec<FileTargetNameRequest> {
        let active = endpoints
            .into_iter()
            .flat_map(|endpoint| file_target_name_keys(&endpoint))
            .collect::<HashSet<_>>();

        self.pending.retain(|key, pending| {
            if active.contains(key) {
                true
            } else {
                pending.cancellation.cancel();
                false
            }
        });
        self.resolved.retain(|key, _| active.contains(key));
        self.active = active;

        let mut requests = Vec::new();
        for key in self.active.iter().cloned() {
            if self.resolved.contains_key(&key) || self.pending.contains_key(&key) {
                continue;
            }
            if !lookup.can_resolve(&key) {
                self.resolved.insert(key, None);
                continue;
            }

            self.next_generation = self.next_generation.wrapping_add(1).max(1);
            let generation = self.next_generation;
            let cancellation = CancellationToken::new();
            self.pending.insert(
                key.clone(),
                PendingFileTargetName {
                    generation,
                    cancellation: cancellation.clone(),
                },
            );
            requests.push(FileTargetNameRequest {
                key,
                generation,
                cancellation,
            });
        }
        requests
    }

    /// Only accept backorders that are still in the current target collection; if there is a failure, the ID will be dropped and the system will wait for the next explicit refresh.
    ///
    /// @author kongweiguang
    pub(crate) fn complete(
        &mut self,
        key: &FileTargetNameKey,
        generation: u64,
        result: AppResult<Option<String>>,
    ) -> bool {
        if !self.active.contains(key)
            || !self
                .pending
                .get(key)
                .is_some_and(|pending| pending.generation == generation)
        {
            return false;
        }
        self.pending.remove(key);
        self.resolved
            .insert(key.clone(), result.ok().flatten().and_then(nonempty_name));
        true
    }

    /// During explicit refreshing, only the name of that endpoint will be invalidated; the directory path remains unchanged, and the target identity remains unchanged.
    ///
    /// @author kongweiguang
    pub(crate) fn invalidate_endpoint(&mut self, endpoint: &FileEndpoint) {
        for key in file_target_name_keys(endpoint) {
            self.resolved.remove(&key);
            if let Some(pending) = self.pending.remove(&key) {
                pending.cancellation.cancel();
            }
        }
    }

    /// Only the name from the current target snapshot will be used. Uncompleted, failed, or canceled operations will not result in a readable name.
    ///
    /// @author kongweiguang
    fn name(&self, key: &FileTargetNameKey) -> Option<&str> {
        self.resolved.get(key).and_then(Option::as_deref)
    }

    /// The display name is given priority. If it cannot be read, a short, recognizable ID will be used instead. In all cases, the full target identity information is included in the output.
    ///
    /// @author kongweiguang
    pub(crate) fn display(&self, endpoint: &FileEndpoint) -> FileTargetDisplay {
        match endpoint {
            FileEndpoint::Local { .. } => FileTargetDisplay {
                compact: crate::locale::text("本机", "This device").to_string(),
                detail: crate::locale::text("本机", "This device").to_string(),
            },
            FileEndpoint::Remote { host_id, .. } => {
                let name = self.name(&FileTargetNameKey::Host(host_id.clone()));
                let short = name
                    .map(str::to_owned)
                    .unwrap_or_else(|| short_id(host_id.as_str()).to_owned());
                let detail = name.map_or_else(
                    || {
                        format!(
                            "{} {}",
                            crate::locale::text("SSH 主机", "SSH host"),
                            host_id
                        )
                    },
                    |name| format!("SSH · {name} · {host_id}"),
                );
                FileTargetDisplay {
                    compact: format!("SSH · {short}"),
                    detail,
                }
            }
            FileEndpoint::Container {
                host_id,
                runtime,
                container_id,
                ..
            } => {
                let target = ContainerTarget {
                    host_id: host_id.clone(),
                    runtime: *runtime,
                    container_id: container_id.clone(),
                };
                let host_name = host_id
                    .as_ref()
                    .and_then(|host| self.name(&FileTargetNameKey::Host(host.clone())));
                let container_name = self.name(&FileTargetNameKey::Container(target));
                let runtime_label = container_runtime_label(*runtime);
                let container_compact = container_name
                    .map(str::to_owned)
                    .unwrap_or_else(|| short_id(container_id).to_owned());
                let container_detail = container_name.map_or_else(
                    || {
                        format!(
                            "{} {container_id}",
                            crate::locale::text("容器", "container")
                        )
                    },
                    |name| format!("{name} ({container_id})"),
                );
                let host_compact = host_id.as_ref().map(|host| {
                    host_name
                        .map(str::to_owned)
                        .unwrap_or_else(|| short_id(host.as_str()).to_owned())
                });
                let host_detail = host_id.as_ref().map(|host| {
                    host_name.map_or_else(|| host.to_string(), |name| format!("{name} ({host})"))
                });
                let compact = match host_compact {
                    Some(host) => format!("{host} · {runtime_label} · {container_compact}"),
                    None => format!("{runtime_label} · {container_compact}"),
                };
                let detail = match host_detail {
                    Some(host) => format!("{host} · {runtime_label} · {container_detail}"),
                    None => format!(
                        "{} · {runtime_label} · {container_detail}",
                        crate::locale::text("本机", "This device")
                    ),
                };
                FileTargetDisplay { compact, detail }
            }
        }
    }

    /// Combines the target details with the original endpoint path. This is used only for visibility labels, tooltips, and auxiliary technical descriptions.
    ///
    /// @author kongweiguang
    pub(crate) fn endpoint_detail(&self, endpoint: &FileEndpoint) -> String {
        let target = self.display(endpoint).detail;
        match endpoint {
            FileEndpoint::Local { path } => format!("{target} · {}", path.display()),
            FileEndpoint::Remote { path, .. } | FileEndpoint::Container { path, .. } => {
                format!("{target} · {}", path.as_str())
            }
        }
    }
}

impl Drop for FileTargetNameState {
    /// When the view is removed, the ongoing name-checking tasks for the collaboration will still be canceled to prevent the background requests from continuing to update the closed windows.
    fn drop(&mut self) {
        for pending in self.pending.values() {
            pending.cancellation.cancel();
        }
    }
}

/// Both the host endpoint and container endpoint retain their respective HostId and complete ContainerTarget values as query keys.
///
/// @author kongweiguang
fn file_target_name_keys(endpoint: &FileEndpoint) -> Vec<FileTargetNameKey> {
    match endpoint {
        FileEndpoint::Local { .. } => Vec::new(),
        FileEndpoint::Remote { host_id, .. } => {
            vec![FileTargetNameKey::Host(host_id.clone())]
        }
        FileEndpoint::Container {
            host_id,
            runtime,
            container_id,
            ..
        } => {
            let mut keys = Vec::with_capacity(2);
            if let Some(host_id) = host_id {
                keys.push(FileTargetNameKey::Host(host_id.clone()));
            }
            keys.push(FileTargetNameKey::Container(ContainerTarget {
                host_id: host_id.clone(),
                runtime: *runtime,
                container_id: container_id.clone(),
            }));
            keys
        }
    }
}

/// Blank or control character names should not override stable IDs in the fallback, to avoid displaying corrupted metadata as valid target names.
///
/// @author kongweiguang
fn nonempty_name(name: String) -> Option<String> {
    let name = name.trim();
    (!name.is_empty() && !name.chars().any(char::is_control)).then(|| name.to_owned())
}

/// The narrow label remains short in length; the full opaque ID is always displayed along with the details.
///
/// @author kongweiguang
fn short_id(value: &str) -> &str {
    value.get(..12).unwrap_or(value)
}

/// The container runtime only maps to fixed user contexts; it does not rely on the “Debug” flag.
///
/// @author kongweiguang
fn container_runtime_label(runtime: ContainerRuntime) -> String {
    match runtime {
        ContainerRuntime::Docker => crate::locale::text("Docker", "Docker").to_string(),
        ContainerRuntime::Podman => crate::locale::text("Podman", "Podman").to_string(),
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct FileTargetDisplay {
    pub(crate) compact: String,
    pub(crate) detail: String,
}

#[cfg(test)]
#[path = "../../../tests/unit/files_target_names.rs"]
mod tests;
