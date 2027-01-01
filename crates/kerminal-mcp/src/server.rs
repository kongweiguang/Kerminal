//! MCP Streamable HTTP server host and desktop lifecycle interface.
//!
//! @author kongweiguang

use std::{
    net::{Ipv4Addr, SocketAddr},
    sync::Arc,
    time::Duration,
};

use axum::{
    Router,
    body::Body,
    extract::{ConnectInfo, Request, State},
    http::{
        HeaderMap, StatusCode,
        header::{AUTHORIZATION, ORIGIN},
    },
    middleware::{self, Next},
    response::{IntoResponse, Response},
    serve,
};
use kerminal_core::model::{agents::agent_mcp_endpoint, identity::AgentSessionId};
use kerminal_core::{
    AppError, AppResult, PublicErrorCode, agents::AgentService, mcp_runtime::McpAccessToken,
};
use rmcp::transport::streamable_http_server::{
    StreamableHttpServerConfig,
    session::{SessionManager, local::LocalSessionManager},
    tower::StreamableHttpService,
};
use subtle::ConstantTimeEq;
use tokio::{
    net::TcpListener,
    runtime::Handle,
    task::{JoinHandle, JoinSet},
    time::{Instant, timeout_at},
};
use tokio_util::{sync::CancellationToken, task::TaskTracker};

use crate::{McpServices, protocol::KerminalMcpHandler};

const DEFAULT_MCP_PORT: u16 = 37657;
const MCP_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(5);

/// MCP listen configuration. Port 0 means the caller explicitly requests a system-assigned
/// available port.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct McpServerConfig {
    bind_address: SocketAddr,
}

impl McpServerConfig {
    /// Accept only loopback or explicit LAN listening; arbitrary public addresses are not
    /// configurable targets.
    pub fn new(bind_address: SocketAddr) -> AppResult<Self> {
        if bind_address.ip() != Ipv4Addr::LOCALHOST && bind_address.ip() != Ipv4Addr::UNSPECIFIED {
            return Err(AppError::invalid(
                "MCP bind address must be loopback or all IPv4 interfaces",
            ));
        }
        Ok(Self { bind_address })
    }

    /// Return the explicitly configured bind address for host diagnostics, without writing it
    /// back to user configuration.
    pub const fn bind_address(self) -> SocketAddr {
        self.bind_address
    }
}

impl Default for McpServerConfig {
    /// Default to the local entry; do not silently change the port when the user-selected port conflicts.
    fn default() -> Self {
        Self {
            bind_address: SocketAddr::new(Ipv4Addr::LOCALHOST.into(), DEFAULT_MCP_PORT),
        }
    }
}

/// MCP server construction entry; holds the service lifecycle without occupying the GPUI thread.
pub struct McpServer;

impl McpServer {
    /// Reuse the application runtime and fixed tool catalog; each RMCP worker registers a
    /// lifecycle token for unified reclamation.
    pub async fn start(
        runtime: &Handle,
        services: McpServices,
        config: McpServerConfig,
    ) -> AppResult<McpServerHandle> {
        Self::start_authorized(runtime, services, config, None, None).await
    }

    /// A LAN listener must carry a token read from the vault; the local entry still allows
    /// token-less start.
    pub async fn start_with_token(
        runtime: &Handle,
        services: McpServices,
        config: McpServerConfig,
        token: McpAccessToken,
    ) -> AppResult<McpServerHandle> {
        Self::start_authorized(runtime, services, config, Some(token), None).await
    }

    /// Accept a pre-bound socket and token so configuration replacement can check the new port
    /// first without releasing the old listener.
    pub(crate) async fn start_authorized(
        runtime: &Handle,
        services: McpServices,
        config: McpServerConfig,
        token: Option<McpAccessToken>,
        listener: Option<TcpListener>,
    ) -> AppResult<McpServerHandle> {
        let lan = config.bind_address.ip() == Ipv4Addr::UNSPECIFIED;
        if lan && token.is_none() {
            return Err(AppError::invalid("局域网 MCP 缺少访问令牌"));
        }
        let listener = match listener {
            Some(listener) => listener,
            None => bind_listener(config.bind_address).await?,
        };
        let local_address = listener.local_addr().map_err(|error| {
            tracing::error!(%error, "failed to read MCP listener address");
            AppError::infrastructure("MCP listener address unavailable")
        })?;
        let port = local_address.port();
        let lan_addresses = if lan {
            local_ipv4_addresses().await?
        } else {
            Vec::new()
        };
        let mut allowed_hosts = vec![
            "localhost".to_owned(),
            "127.0.0.1".to_owned(),
            "::1".to_owned(),
        ];
        allowed_hosts.extend(lan_addresses.iter().map(ToString::to_string));
        let mut allowed_origins = vec![format!("http://127.0.0.1:{port}")];
        allowed_origins.extend(lan_addresses.iter().map(|ip| format!("http://{ip}:{port}")));

        let cancellation = CancellationToken::new();
        let service_lifetimes = TaskTracker::new();
        let sessions = Arc::new(LocalSessionManager::default());
        let agent_service = services.agents.clone();
        let factory_services = services.clone();
        let factory_cancellation = cancellation.child_token();
        let factory_lifetimes = service_lifetimes.clone();
        let service = StreamableHttpService::new(
            move || {
                Ok(KerminalMcpHandler::new(
                    factory_services.clone(),
                    factory_cancellation.clone(),
                    factory_lifetimes.token(),
                ))
            },
            sessions.clone(),
            StreamableHttpServerConfig::default()
                .with_legacy_session_mode(true)
                .with_allowed_hosts(allowed_hosts)
                .with_allowed_origins(allowed_origins.clone())
                .with_cancellation_token(cancellation.child_token()),
        );
        let router = Router::new()
            .nest_service("/mcp", service)
            .layer(middleware::from_fn_with_state(
                agent_service,
                inject_agent_session_scope,
            ))
            .layer(middleware::from_fn_with_state(
                allowed_origins,
                validate_mcp_origin,
            ))
            .layer(middleware::from_fn_with_state(
                token.map(Arc::new),
                authorize_remote_peer,
            ));
        let shutdown = cancellation.clone();
        let task = runtime.spawn(async move {
            serve(
                listener,
                router.into_make_service_with_connect_info::<SocketAddr>(),
            )
            .with_graceful_shutdown(shutdown.cancelled_owned())
            .await
            .map_err(|error| {
                tracing::error!(%error, "MCP HTTP server stopped with an error");
                AppError::infrastructure("MCP HTTP server failed")
            })
        });

        Ok(McpServerHandle {
            endpoint: format!("http://127.0.0.1:{port}/mcp"),
            lan_addresses,
            cancellation,
            task: Some(task),
            sessions,
            service_lifetimes,
            shutdown_complete: false,
        })
    }
}

/// First reject malformed headers against the single listener origin, covering the status-code
/// difference where RMCP returns 400 for a malformed Origin.
async fn validate_mcp_origin(
    State(allowed_origins): State<Vec<String>>,
    request: Request<Body>,
    next: Next,
) -> Response {
    if is_allowed_origin_header(request.headers(), &allowed_origins) {
        return next.run(request).await;
    }
    StatusCode::FORBIDDEN.into_response()
}

/// Accept native clients without Origin; allow only a single exactly matching browser Origin and
/// reject duplicates and comma-joined values.
fn is_allowed_origin_header(headers: &HeaderMap, allowed_origins: &[String]) -> bool {
    let mut values = headers.get_all(ORIGIN).iter();
    match (values.next(), values.next()) {
        (None, None) => true,
        (Some(value), None) => allowed_origins
            .iter()
            .any(|allowed| value.as_bytes() == allowed.as_bytes()),
        _ => false,
    }
}

/// Trust only the TCP peer recorded by the transport layer; forwarding headers cannot disguise
/// a remote request as local.
async fn authorize_remote_peer(
    State(token): State<Option<Arc<McpAccessToken>>>,
    request: Request<Body>,
    next: Next,
) -> Response {
    let Some(ConnectInfo(peer)) = request.extensions().get::<ConnectInfo<SocketAddr>>() else {
        return StatusCode::FORBIDDEN.into_response();
    };
    if is_authorized_peer(peer.ip(), request.headers(), token.as_deref()) {
        next.run(request).await
    } else {
        StatusCode::UNAUTHORIZED.into_response()
    }
}

/// Only real loopback connections keep the existing token-less contract; remote peers must
/// present a single matching Bearer token.
fn is_authorized_peer(
    peer: std::net::IpAddr,
    headers: &HeaderMap,
    token: Option<&McpAccessToken>,
) -> bool {
    if peer.is_loopback() {
        return true;
    }
    token.is_some_and(|token| {
        let mut headers = headers.get_all(AUTHORIZATION).iter();
        match (headers.next(), headers.next()) {
            (Some(value), None) => value
                .to_str()
                .ok()
                .and_then(|value| value.split_once(' '))
                .is_some_and(|(scheme, candidate)| {
                    scheme.eq_ignore_ascii_case("Bearer")
                        && bool::from(candidate.as_bytes().ct_eq(token.secret().as_bytes()))
                }),
            _ => false,
        }
    })
}

/// Publish only the actual IPv4 addresses of local interfaces, deduplicated in stable order for
/// Host validation and copying.
pub(crate) async fn local_ipv4_addresses() -> AppResult<Vec<Ipv4Addr>> {
    tokio::task::spawn_blocking(|| {
        let networks = sysinfo::Networks::new_with_refreshed_list()
            .map_err(|error| AppError::infrastructure_with_source("MCP 网卡地址读取失败", error))?;
        let mut addresses = networks
            .values()
            .flat_map(|network| network.ip_networks())
            .filter_map(|network| match network.addr {
                std::net::IpAddr::V4(ip) if !ip.is_loopback() && !ip.is_unspecified() => Some(ip),
                _ => None,
            })
            .collect::<Vec<_>>();
        addresses.sort_unstable();
        addresses.dedup();
        Ok(addresses)
    })
    .await
    .map_err(|error| AppError::infrastructure_with_source("MCP 网卡地址读取失败", error))?
}

/// Handle to the running MCP server; explicit shutdown waits for connections and the listener
/// to stop in order.
pub struct McpServerHandle {
    endpoint: String,
    lan_addresses: Vec<Ipv4Addr>,
    cancellation: CancellationToken,
    task: Option<JoinHandle<AppResult<()>>>,
    sessions: Arc<LocalSessionManager>,
    service_lifetimes: TaskTracker,
    shutdown_complete: bool,
}

impl McpServerHandle {
    /// Return the actually bound global MCP endpoint for this run, including the real
    /// system-assigned port.
    pub fn endpoint(&self) -> &str {
        &self.endpoint
    }

    /// Expose only the actual interface addresses that this listener added to the Host allowlist.
    pub fn lan_addresses(&self) -> &[Ipv4Addr] {
        &self.lan_addresses
    }

    /// Return a copy of the listener's cancellation signal so the external resource owner can
    /// stop intake synchronously while this handle still waits for join.
    pub(crate) fn shutdown_signal(&self) -> CancellationToken {
        self.cancellation.clone()
    }

    /// Build the endpoint for a managed Agent that injects only the preferred-target context,
    /// keeping approval with the MCP host.
    pub fn agent_endpoint(&self, agent_session_id: &AgentSessionId) -> String {
        agent_mcp_endpoint(&self.endpoint, agent_session_id)
    }

    /// The convenience shutdown entry uses a short local budget; on failure keep the handle so
    /// the composition root can retry with the shared deadline.
    pub async fn shutdown(&mut self) -> AppResult<()> {
        self.shutdown_until(Instant::now() + MCP_SHUTDOWN_TIMEOUT)
            .await
    }

    /// Synchronously stop accepting new requests and notify all HTTP streams to start cleanup.
    pub fn begin_shutdown(&self) {
        self.cancellation.cancel();
    }

    /// Advance cleanup within a single deadline; on timeout the listener/tracker owner is not
    /// consumed, allowing the caller to keep retrying.
    pub async fn shutdown_until(&mut self, deadline: Instant) -> AppResult<()> {
        self.begin_shutdown();
        if self.shutdown_complete {
            return Ok(());
        }
        let mut first_failure = None;

        if let Err(error) = close_sessions_once(&self.sessions, deadline).await {
            first_failure = Some(error);
        }

        if let Err(error) = join_server_task(&mut self.task, deadline).await {
            first_failure.get_or_insert(error);
        }

        if let Err(error) = close_sessions_once(&self.sessions, deadline).await {
            first_failure.get_or_insert(error);
        }

        // RMCP 2.1 internally spawned workers return no JoinHandle; the service factory holds a
        // token per handler, and the tracker only completes after the handler is actually dropped.
        self.service_lifetimes.close();
        if let Err(error) = wait_service_lifetimes(&self.service_lifetimes, deadline).await {
            first_failure.get_or_insert(error);
        }

        if let Some(error) = first_failure {
            return Err(error);
        }
        self.shutdown_complete = true;
        Ok(())
    }
}

/// Close all current RMCP sessions; join sending tasks concurrently so shutdown leaves no new
/// detached tasks.
async fn close_sessions_once(
    sessions: &Arc<LocalSessionManager>,
    deadline: Instant,
) -> AppResult<()> {
    let session_ids = timeout_at(deadline, async {
        sessions
            .sessions
            .read()
            .await
            .keys()
            .cloned()
            .collect::<Vec<_>>()
    })
    .await
    .map_err(|error| {
        AppError::infrastructure_with_source("MCP session cleanup timed out", error)
    })?;

    let mut closing = JoinSet::new();
    for session_id in session_ids {
        let sessions = Arc::clone(sessions);
        closing.spawn(async move { sessions.close_session(&session_id).await });
    }

    let mut first_failure = None;
    while !closing.is_empty() {
        match timeout_at(deadline, closing.join_next()).await {
            Ok(Some(Ok(Ok(())))) | Ok(None) => {}
            Ok(Some(Ok(Err(error)))) => {
                tracing::warn!(%error, "MCP session close request failed");
                first_failure
                    .get_or_insert_with(|| AppError::infrastructure("MCP session close failed"));
            }
            Ok(Some(Err(error))) => {
                tracing::warn!(%error, "MCP session close task failed");
                first_failure
                    .get_or_insert_with(|| AppError::infrastructure("MCP session close failed"));
            }
            Err(error) => {
                closing.abort_all();
                while closing.join_next().await.is_some() {}
                return Err(AppError::infrastructure_with_source(
                    "MCP session cleanup timed out",
                    error,
                ));
            }
        }
    }

    first_failure.map_or(Ok(()), Err)
}

/// Borrow only the listener handle in the owner across awaits; timeout or outer cancellation
/// keeps reclamation responsibility and clears it only after completion.
///
/// @author kongweiguang
async fn join_server_task(
    owner: &mut Option<JoinHandle<AppResult<()>>>,
    deadline: Instant,
) -> AppResult<()> {
    let Some(task) = owner.as_mut() else {
        return Ok(());
    };
    let completed = match timeout_at(deadline, task).await {
        Ok(completed) => completed,
        Err(error) => {
            return Err(AppError::infrastructure_with_source(
                "MCP server shutdown timed out",
                error,
            ));
        }
    };
    *owner = None;
    match completed {
        Ok(result) => result,
        Err(error) => Err(AppError::infrastructure_with_source(
            "MCP server task failed",
            error,
        )),
    }
}

/// Wait for all RMCP handler lifecycle tokens to be released, ensuring internal detached
/// workers no longer hold service objects.
async fn wait_service_lifetimes(tracker: &TaskTracker, deadline: Instant) -> AppResult<()> {
    timeout_at(deadline, tracker.wait()).await.map_err(|error| {
        tracing::warn!("RMCP service workers remained alive at shutdown deadline");
        AppError::infrastructure_with_source("MCP service shutdown timed out", error)
    })
}

/// Inject the explicit Agent ID from the session-scoped URL, avoiding the MCP handler guessing
/// from a Tab or client default.
async fn inject_agent_session_scope(
    State(agent_service): State<Option<Arc<dyn AgentService>>>,
    mut request: Request<Body>,
    next: Next,
) -> Response {
    let path = request.uri().path();
    if let Some(agent_id) = path.strip_prefix("/mcp/agents/") {
        if agent_id.is_empty() || agent_id.contains('/') || agent_id.contains('\\') {
            return axum::http::StatusCode::BAD_REQUEST.into_response();
        }
        let agent_id = match AgentSessionId::parse(agent_id) {
            Ok(agent_id) => agent_id,
            Err(_) => return axum::http::StatusCode::BAD_REQUEST.into_response(),
        };
        let Some(agent_service) = agent_service else {
            return axum::http::StatusCode::SERVICE_UNAVAILABLE.into_response();
        };
        let session = match agent_service
            .get(agent_id.clone(), CancellationToken::new())
            .await
        {
            Ok(session) => session,
            Err(error) if error.public_code() == PublicErrorCode::NotFound => {
                return axum::http::StatusCode::NOT_FOUND.into_response();
            }
            Err(error) => {
                tracing::debug!(
                    code = error.public_code().as_str(),
                    "Agent endpoint session lookup failed"
                );
                return axum::http::StatusCode::SERVICE_UNAVAILABLE.into_response();
            }
        };
        if session.session.status != kerminal_core::model::agents::AgentSessionStatus::Active
            || !session.terminal.as_ref().is_some_and(|terminal| {
                terminal.lifecycle == kerminal_core::model::sessions::SessionLifecycle::Running
            })
        {
            return axum::http::StatusCode::CONFLICT.into_response();
        }
        request.extensions_mut().insert(agent_id);
    }
    next.run(request).await
}

impl Drop for McpServerHandle {
    /// Drop aborts the listener only when the owner is finally released; normal shutdown joins
    /// via the async API first.
    fn drop(&mut self) {
        self.cancellation.cancel();
        if let Some(task) = &self.task {
            task.abort();
        }
    }
}

/// Bind the user-selected port exactly; zero is only for isolated tests requesting a
/// system-assigned port.
pub(crate) async fn bind_listener(bind_address: SocketAddr) -> AppResult<TcpListener> {
    TcpListener::bind(bind_address).await.map_err(|error| {
        if error.kind() == std::io::ErrorKind::AddrInUse {
            AppError::conflict("MCP 端口已被占用")
        } else {
            AppError::infrastructure_with_source("MCP listener bind failed", error)
        }
    })
}

#[cfg(test)]
#[path = "../tests/unit/server.rs"]
mod tests;
