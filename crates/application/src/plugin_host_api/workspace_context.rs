//! 插件受控工作区只读上下文端口；仅暴露非敏感标识与摘要，严禁泄露 Vault 凭据或其它插件私有状态。
//!
//! @author kongweiguang

use async_trait::async_trait;
use kerminal_domain::plugins::PluginId;
use serde::Serialize;
use tokio_util::sync::CancellationToken;

use crate::{AppResult, plugin_ports::PluginViewIdentity};

/// 返回给插件的当前受控工作区只读上下文投影。
///
/// 所有字段均为脱敏后的逻辑标识或工作区目录摘要，绝不包含 Vault 引用、明文密码、
/// 私钥、环境变量或其它插件的视图状态。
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

/// 组合根或 UI 状态投影器注入的工作区上下文只读端口。
///
/// @author kongweiguang
#[async_trait]
pub trait PluginWorkspaceContextPort: Send + Sync + 'static {
    /// 读取调用时刻的受控工作区只读上下文；取消后立即中止，不修改工作区或会话状态。
    async fn snapshot(
        &self,
        plugin: &PluginId,
        instance: Option<&PluginViewIdentity>,
        cancellation: CancellationToken,
    ) -> AppResult<PluginWorkspaceContextSummary>;
}
