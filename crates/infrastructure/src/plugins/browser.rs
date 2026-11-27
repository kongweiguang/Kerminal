//! 受控外部浏览器打开适配器：复用应用层统一 URL 安全策略，并通过无 shell 参数传递交给系统打开器。
//!
//! @author kongweiguang

use std::{ffi::OsString, fmt, process::Stdio, sync::Arc};

use async_trait::async_trait;
use kerminal_application::{
    AppError, AppResult,
    mcp_runtime::McpRuntimeControl,
    plugin_host_api::{parse_endpoint_port, validate_external_browser_url as validate_policy_url},
    plugin_ports::ExternalBrowserPort,
};
use tokio_util::sync::CancellationToken;

/// 使用操作系统默认浏览器打开受信任链接的基础设施适配器。
///
/// 仅放行 `https://` 与安全内网/回环 `http://`，并可注入宿主 MCP HTTP 监听端口或运行时控制器
/// 以实时查询并阻断 SSRF 回环探测。
///
/// @author kongweiguang
#[derive(Clone, Default)]
pub struct SystemExternalBrowserAdapter {
    blocked_mcp_port: Option<u16>,
    mcp_runtime: Option<Arc<dyn McpRuntimeControl>>,
}

impl fmt::Debug for SystemExternalBrowserAdapter {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("SystemExternalBrowserAdapter")
            .field("blocked_mcp_port", &self.blocked_mcp_port)
            .field("has_mcp_runtime", &self.mcp_runtime.is_some())
            .finish()
    }
}

impl SystemExternalBrowserAdapter {
    /// 创建无状态外部浏览器适配器；每次调用仅依赖传入 URL 与取消令牌。
    ///
    /// @author kongweiguang
    pub const fn new() -> Self {
        Self {
            blocked_mcp_port: None,
            mcp_runtime: None,
        }
    }

    /// 注入宿主 MCP HTTP 监听端口，防止插件诱导系统浏览器打开宿主 MCP 端点。
    ///
    /// @author kongweiguang
    pub const fn with_blocked_mcp_port(mut self, port: Option<u16>) -> Self {
        self.blocked_mcp_port = port;
        self
    }

    /// 注入 MCP 运行时控制器，在每次校验前实时读取最新监听端口（适配延迟启动或端口重绑定）。
    ///
    /// @author kongweiguang
    pub fn with_mcp_runtime(mut self, mcp_runtime: Arc<dyn McpRuntimeControl>) -> Self {
        self.mcp_runtime = Some(mcp_runtime);
        self
    }

    /// 实时计算当前需要拦截的宿主 MCP 监听端口，优先采用动态运行时绑定端口，缺省回退静态端口。
    ///
    /// @author kongweiguang
    fn effective_blocked_mcp_port(&self) -> Option<u16> {
        self.mcp_runtime
            .as_ref()
            .and_then(|runtime| {
                runtime
                    .snapshot()
                    .endpoint
                    .as_deref()
                    .and_then(parse_endpoint_port)
            })
            .or(self.blocked_mcp_port)
    }
}

/// 严格校验外部链接：对齐应用层策略，仅允许 `https://` 与安全内网/回环 `http://`，
/// 拒绝云元数据 `169.254.0.0/16`、`0.0.0.0`、内嵌凭据、控制字符及其它危险协议。
///
/// @author kongweiguang
pub fn validate_external_browser_url(raw: &str) -> AppResult<url::Url> {
    validate_policy_url(raw, None)
}

/// 构造无 shell 解释的跨平台系统浏览器启动参数；URL 作为独立 OS 参数传递。
///
/// @author kongweiguang
pub fn browser_opener_invocation(url: &url::Url) -> AppResult<(OsString, Vec<OsString>)> {
    let target = OsString::from(url.as_str());
    if cfg!(windows) {
        Ok((
            OsString::from("rundll32.exe"),
            vec![OsString::from("url.dll,FileProtocolHandler"), target],
        ))
    } else if cfg!(target_os = "macos") {
        Ok((OsString::from("open"), vec![target]))
    } else if cfg!(target_os = "linux") {
        Ok((OsString::from("xdg-open"), vec![target]))
    } else {
        Err(AppError::unsupported("当前平台不支持打开外部浏览器"))
    }
}

#[async_trait]
impl ExternalBrowserPort for SystemExternalBrowserAdapter {
    /// 在启动前核对取消与 URL 安全性；短命启动器进程由后台任务回收，避免僵尸进程残留。
    ///
    /// @author kongweiguang
    async fn open_external(&self, url: &str, cancellation: CancellationToken) -> AppResult<()> {
        if cancellation.is_cancelled() {
            return Err(AppError::cancelled("打开外部链接已取消"));
        }
        let validated = validate_policy_url(url, self.effective_blocked_mcp_port())?;
        let (program, arguments) = browser_opener_invocation(&validated)?;
        if cancellation.is_cancelled() {
            return Err(AppError::cancelled("打开外部链接已取消"));
        }
        let mut command = tokio::process::Command::new(&program);
        command
            .args(&arguments)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        #[cfg(windows)]
        {
            command.creation_flags(0x08000000);
        }
        let mut child = command.spawn().map_err(|source| {
            AppError::infrastructure_with_source("操作系统未能启动外部浏览器", source)
        })?;
        tokio::spawn(async move {
            let _ = child.wait().await;
        });
        Ok(())
    }
}
