//! The plugin-controlled workspace has a read-only context port. Only non-sensitive identifiers and summaries are exposed. It is strictly prohibited to disclose Vault credentials or other private states of plugins.
//!
//! @author kongweiguang

use async_trait::async_trait;
use kerminal_domain::plugins::PluginId;
use serde::Serialize;
use tokio_util::sync::CancellationToken;

use crate::{AppResult, plugin_ports::PluginViewIdentity};

/// Return the read-only context of the current controlled workspace to the plugin.
///
/// All fields are masked logical identifiers or summaries of workspace directories. They do not
/// contain any references to the Vault, plaintext passwords, private keys, environment variables,
/// or view states of other plugins.
///
/// @author kongweiguang
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PluginWorkspaceContextSummary {
    pub active_tab_id: Option<String>,
    pub active_tab_title: Option<String>,
    pub bound_target_id: Option<String>,
    pub active_host_id: Option<String>,
    pub selected_directory: Option<String>,
    pub summary: Option<String>,
}

/// The workspace context read-only port injected by the composite root or UI state projector.
///
/// @author kongweiguang
#[async_trait]
pub trait PluginWorkspaceContextPort: Send + Sync + 'static {
    /// Read the read-only context of the controlled workspace at the time of the call; it will be terminated immediately after cancellation, without modifying the state of the workspace or session.
    async fn snapshot(
        &self,
        plugin: &PluginId,
        instance: Option<&PluginViewIdentity>,
        cancellation: CancellationToken,
    ) -> AppResult<PluginWorkspaceContextSummary>;
}
