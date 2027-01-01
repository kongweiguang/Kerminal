//! Adapter opened by controlled external browsers: Utilizes a unified URL security policy at the application layer, and sends the request to the system opener without using shell parameters.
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

/// Open the Infrastructure Adapter via the default browser of the operating system, using the trusted link.
///
/// Only `https://` and the secure internal network/loopback interface `http://` are allowed. The
/// host's MCP HTTP listening port or runtime controller can be used to query and block SSRF
/// loopback detections in real time.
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
    /// Create a stateless external browser adapter; each call relies only on the provided URL and cancel token.
    ///
    /// @author kongweiguang
    pub const fn new() -> Self {
        Self {
            blocked_mcp_port: None,
            mcp_runtime: None,
        }
    }

    /// Inject the host's MCP HTTP listening port to prevent plugins from inducing the system browser to open the host's MCP endpoint.
    ///
    /// @author kongweiguang
    pub const fn with_blocked_mcp_port(mut self, port: Option<u16>) -> Self {
        self.blocked_mcp_port = port;
        self
    }

    /// Inject the MCP runtime controller. Read the latest listening port in real time before each verification process (to handle cases where ports need to be rebind during startup).
    ///
    /// @author kongweiguang
    pub fn with_mcp_runtime(mut self, mcp_runtime: Arc<dyn McpRuntimeControl>) -> Self {
        self.mcp_runtime = Some(mcp_runtime);
        self
    }

    /// Real-timely determine the MCP listening port that needs to be blocked for the host. Prioritize using the dynamically bound port during runtime; otherwise, use the static port as a fallback.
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

/// Strict verification of external links: Enforces application-level policies. Only `https://` and
/// secure internal networks/loopback addresses `http://` are allowed. Cloud metadata such as
/// `169.254.0.0/16`, `0.0.0.0`, embedded credentials, control characters, and other dangerous
/// protocols are rejected.
///
/// @author kongweiguang
pub fn validate_external_browser_url(raw: &str) -> AppResult<url::Url> {
    validate_policy_url(raw, None)
}

/// Construct a cross-platform system browser startup parameter without the need for a shell. The URL is passed as a separate OS parameter.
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
    /// Before starting, ensure that the cancel and URL security are properly handled. Short-lived launcher processes should be reclaimed by background tasks to prevent zombie processes from remaining.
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
