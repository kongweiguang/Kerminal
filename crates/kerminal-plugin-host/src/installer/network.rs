//! A secure network boundary for downloading plugin assets.
//!
//! This module only handles signed asset URLs. Any HTTP(S) host is allowed, but URL authorization,
//! full DNS classification, and address fixation must be completed before requests are sent.
//! Redirection is handled at each step. The signature directory, size, and digest are managed by
//! the existing download mechanism. This module is integrated into the installer through a private
//! sub-module called `download.rs`. It only accepts assets that have passed the signature
//! verification process. Any ability to download resources from external URLs is not available.
//!
//! @author kongweiguang

use async_trait::async_trait;
use kerminal_application::AppError;
use kerminal_plugin_protocol::{
    AssetUrlRejection, validate_asset_url as shared_validate_asset_url,
    validate_redirect_target as shared_validate_redirect_target,
};
use reqwest::{
    Client, Response, Url,
    header::{HeaderMap, LOCATION},
    redirect,
};
use std::{
    collections::{BTreeMap, HashSet},
    fmt,
    future::Future,
    io,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, SocketAddrV6},
    sync::Arc,
    time::Duration,
};
use tokio::time::Instant;
use tokio_util::{bytes::Bytes, sync::CancellationToken};
use url::Host;

/// The strategy allows for a maximum of three follow-ups. The number of follow-ups cannot be increased by the caller, to avoid altering the already established boundaries regarding asset authorization.
const MAX_REDIRECTS: usize = 3;

/// Only these headers are included in each round of the request loop. The `Host` value is
/// calculated by reqwest using the authorized URL. Headers such as Referer and proxy credentials
/// are not sent at all, to prevent the caller from introducing transmission-layer details into the
/// redirect process.
const SANITIZED_REQUEST_HEADERS: [&str; 9] = [
    "host",
    "referer",
    "proxy-authorization",
    "connection",
    "te",
    "transfer-encoding",
    "upgrade",
    "proxy-connection",
    "keep-alive",
];

/// The Address Resolution Port allows the injection of static results. Testing can be conducted without triggering any actual DNS queries, thereby enabling mixed resolution mechanisms.
///
/// The result must include all A/AAAA records for that hostname. Returning only the first address
/// would fail to capture situations where public and private networks are both involved.
#[async_trait]
pub(super) trait AssetAddressResolver: Send + Sync {
    /// Returns all resolution results for the host name. The port value is provided by the caller, allowing for reuse of the same PIN across different ports.
    async fn resolve(&self, host: &str, port: u16) -> io::Result<Vec<SocketAddr>>;
}

/// The production parser directly reuses the system parsing of tokio; canceling only stops the
/// waiting side. The underlying blocking threads may still continue to run until the system parsing
/// returns. Therefore, neither errors nor documentation can claim that the thread has been
/// terminated.
pub(super) struct SystemAssetResolver;

#[async_trait]
impl AssetAddressResolver for SystemAssetResolver {
    /// Directly return all addresses resolved by the system. The port number is provided by the
    /// caller. It’s not sufficient to only use the first result; otherwise, a combination of
    /// public/private DNS entries could bypass security checks.
    async fn resolve(&self, host: &str, port: u16) -> io::Result<Vec<SocketAddr>> {
        Ok(tokio::net::lookup_host((host, port)).await?.collect())
    }
}

/// The network policy includes shared dependencies and connection timeouts; each download task has its own pin status.
pub(super) struct NetworkPolicy {
    resolver: Arc<dyn AssetAddressResolver>,
    connect_timeout: Duration,
}

impl NetworkPolicy {
    /// By injecting the parser into the system, both upper-level functionality and testing can reuse the same URL/address authorization logic.
    pub(super) fn new(resolver: Arc<dyn AssetAddressResolver>) -> Self {
        Self {
            resolver,
            connect_timeout: Duration::from_secs(10),
        }
    }

    /// By default, the system’s parsing mechanism is used for production purposes. However, the caller can still explicitly inject alternative implementations.
    pub(super) fn system() -> Self {
        Self::new(Arc::new(SystemAssetResolver))
    }
}

/// Reason for rejecting the URL syntax: Only a fixed message is displayed, without including the original URL, query parameters, or credentials.
///
/// The variants correspond one-to-one with the shared contracts at the protocol layer. The mapping only retains the error semantics of the transport layer, without re-implementing the decision-making process.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum UrlRejection {
    Malformed,
    UnsupportedScheme,
    MissingHost,
    UserInfo,
    Fragment,
    ZeroPort,
}

impl From<AssetUrlRejection> for UrlRejection {
    /// The shared contract is the sole source of determination; here, the reasons are only
    /// translated as stable errors in network modules, ensuring that the installer and the future
    /// market side reach the same conclusion regarding the same URL.
    fn from(value: AssetUrlRejection) -> Self {
        match value {
            AssetUrlRejection::Malformed => Self::Malformed,
            AssetUrlRejection::UnsupportedScheme => Self::UnsupportedScheme,
            AssetUrlRejection::MissingHost => Self::MissingHost,
            AssetUrlRejection::UserInfo => Self::UserInfo,
            AssetUrlRejection::Fragment => Self::Fragment,
            AssetUrlRejection::ZeroPort => Self::ZeroPort,
        }
    }
}

/// Reason for rejecting the address policy; this is separate from transmission errors. The caller should not consider it as a situation that can be retried and succeeded in the future.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum PolicyRejection {
    UnspecifiedAddress,
    MulticastAddress,
    BroadcastAddress,
    MixedDns,
    PublicToNonPublicRedirect,
    HttpsDowngrade,
}

/// A stable classification of asset network errors, used by the upper layer to decide whether to cancel, set a timeout, terminate the policy, or retry the connection.
///
/// Due to `xtask architecture`, the use of the `#[cfg(test)]` item in `src/` is prohibited.
/// Therefore, only the individual `cfg_attr(not(test), allow(dead_code))` item is allowed; the
/// entire module on `download.rs` is no longer valid.
#[cfg_attr(not(test), allow(dead_code))]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum AssetNetworkErrorKind {
    InvalidUrl,
    InvalidRedirect,
    Policy,
    RedirectLimit,
    Resolve,
    Transport,
    Timeout,
    Cancelled,
}

/// Transmission errors are retained for internal debugging purposes. However, the Debug/Display
/// mode only outputs fixed messages, thereby preventing the entire URL (including any query
/// parameters) from being logged in the logs or displayed on the interface. This helps to avoid
/// potential security risks associated with sensitive information being exposed in log files or on
/// user interfaces.
pub(super) enum AssetNetworkError {
    InvalidUrl(UrlRejection),
    InvalidRedirect,
    PolicyDenied(PolicyRejection),
    RedirectLimit,
    Resolve {
        source: io::Error,
    },
    Transport {
        source: reqwest::Error,
        retryable: bool,
    },
    Timeout,
    Cancelled,
}

impl AssetNetworkError {
    /// For the upper levels, choose the "Stable" branch. There is no need to handle any error messages during the parsing process. Policy rejects will never be reported as retryable errors.
    ///
    /// Only for the `tests/unit/plugin_install_network.rs` assertion category, and synchronized with `AssetNetworkErrorKind` to narrow down the scope.
    #[cfg_attr(not(test), allow(dead_code))]
    pub(super) fn kind(&self) -> AssetNetworkErrorKind {
        match self {
            Self::InvalidUrl(_) => AssetNetworkErrorKind::InvalidUrl,
            Self::InvalidRedirect => AssetNetworkErrorKind::InvalidRedirect,
            Self::PolicyDenied(_) => AssetNetworkErrorKind::Policy,
            Self::RedirectLimit => AssetNetworkErrorKind::RedirectLimit,
            Self::Resolve { .. } => AssetNetworkErrorKind::Resolve,
            Self::Transport { .. } => AssetNetworkErrorKind::Transport,
            Self::Timeout => AssetNetworkErrorKind::Timeout,
            Self::Cancelled => AssetNetworkErrorKind::Cancelled,
        }
    }

    /// Only errors during the connection/request phase can be retried. Strategies, reallocation
    /// limits, cancellations, and exhausted deadlines should not be automatically replayed by the
    /// caller, otherwise it would bypass a clear security check. The `connect_timeout` during the
    /// connection phase is part of a single attempt budget and is handled as a retryable
    /// transmission error (see `map_reqwest_error`). `AssetNetworkError::Timeout` is reserved for
    /// absolute deadlines; the two have different meanings. DNS resolution failures (`Resolve`) are
    /// intentionally made non-retryable: under the pin semantics, retries must use the same
    /// session, and replaying the resolution process introduces the risk of additional rebinding
    /// issues.
    pub(super) fn is_retryable(&self) -> bool {
        match self {
            Self::Transport { retryable, .. } => *retryable,
            _ => false,
        }
    }

    /// When connecting to existing downloaders, all such operations are treated as application errors. Only the dynamic reasons are retained in the “source” section.
    pub(super) fn into_app_error(self) -> AppError {
        match self {
            Self::InvalidUrl(_) => AppError::invalid("插件资产地址无效"),
            Self::InvalidRedirect => AppError::invalid("插件资产重定向地址无效"),
            Self::PolicyDenied(_) => AppError::invalid("插件资产地址被安全策略拒绝"),
            Self::RedirectLimit => AppError::invalid("插件资产重定向次数超限"),
            Self::Resolve { source } => {
                AppError::infrastructure_with_source("解析插件资产主机失败", source)
            }
            Self::Transport { source, .. } => {
                AppError::infrastructure_with_source("插件资产网络请求失败", source)
            }
            Self::Timeout => AppError::timeout("插件资产下载"),
            Self::Cancelled => AppError::cancelled("插件资产下载已取消"),
        }
    }
}

impl UrlRejection {
    /// The reason parameter is a constant in the source code. It should not be concatenated with the caller’s URL, to prevent any potential exposure of query parameters or user information.
    fn describe(self) -> &'static str {
        match self {
            Self::Malformed => "格式无效",
            Self::UnsupportedScheme => "协议不受支持",
            Self::MissingHost => "缺少主机",
            Self::UserInfo => "包含用户信息",
            Self::Fragment => "包含片段",
            Self::ZeroPort => "端口为 0",
        }
    }
}

impl PolicyRejection {
    /// Only the categories of addresses that were rejected are listed, without displaying the specific IP addresses or domain names.
    fn describe(self) -> &'static str {
        match self {
            Self::UnspecifiedAddress => "目标为未指定地址",
            Self::MulticastAddress => "目标为组播地址",
            Self::BroadcastAddress => "目标为广播地址",
            Self::MixedDns => "DNS 同时包含公网与非公网地址",
            Self::PublicToNonPublicRedirect => "重定向从公网进入非公网地址",
            Self::HttpsDowngrade => "禁止 HTTPS 降级到 HTTP",
        }
    }
}

impl fmt::Display for AssetNetworkError {
    /// The Display function only outputs fixed security-related messages, preventing errors from being displayed directly in the UI or logs. This helps to avoid the risk of revealing sensitive URLs in such cases.
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidUrl(reason) => {
                write!(formatter, "插件资产地址无效（{}）", reason.describe())
            }
            Self::InvalidRedirect => formatter.write_str("插件资产重定向地址无效"),
            Self::PolicyDenied(reason) => {
                write!(
                    formatter,
                    "插件资产地址被安全策略拒绝（{}）",
                    reason.describe()
                )
            }
            Self::RedirectLimit => formatter.write_str("插件资产重定向次数超限"),
            Self::Resolve { .. } => formatter.write_str("解析插件资产主机失败"),
            Self::Transport { .. } => formatter.write_str("插件资产网络请求失败"),
            Self::Timeout => formatter.write_str("插件资产下载超时"),
            Self::Cancelled => formatter.write_str("插件资产下载已取消"),
        }
    }
}

impl fmt::Debug for AssetNetworkError {
    /// Custom Debug information is part of the sensitive information protection mechanism. Errors
    /// from the underlying React/IO layer may contain URLs; however, only stable error categories
    /// and whether the error is retryable or not are exposed here.
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidUrl(reason) => formatter.debug_tuple("InvalidUrl").field(reason).finish(),
            Self::InvalidRedirect => formatter.write_str("InvalidRedirect"),
            Self::PolicyDenied(reason) => {
                formatter.debug_tuple("PolicyDenied").field(reason).finish()
            }
            Self::RedirectLimit => formatter.write_str("RedirectLimit"),
            Self::Resolve { .. } => formatter.write_str("Resolve"),
            Self::Transport { retryable, .. } => formatter
                .debug_struct("Transport")
                .field("retryable", retryable)
                .finish(),
            Self::Timeout => formatter.write_str("Timeout"),
            Self::Cancelled => formatter.write_str("Cancelled"),
        }
    }
}

impl std::error::Error for AssetNetworkError {
    /// The “source” field is intended only for auditing internal error chains. Public documents and debug logs will not contain this field, to prevent token leaks.
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Resolve { source } => Some(source),
            Self::Transport { source, .. } => Some(source),
            _ => None,
        }
    }
}

/// Whether it can serve as a target for cross-boundary redirects depends on whether the network is public or private. In the case of a private network, it can still be used as the initial source for signatures.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum AddressNature {
    Public,
    NonPublic,
}

/// The final classification of each address. Unpecified, multicast, and broadcast addresses are not allowed, even in the initial source configuration.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum IpClass {
    Public,
    NonPublic,
    Prohibited(ProhibitedAddress),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ProhibitedAddress {
    Unspecified,
    Multicast,
    Broadcast,
}

impl From<ProhibitedAddress> for PolicyRejection {
    /// The reason for converging the internal classification into stable strategies is that the caller does not need to understand the details of specific address determinations.
    fn from(value: ProhibitedAddress) -> Self {
        match value {
            ProhibitedAddress::Unspecified => Self::UnspecifiedAddress,
            ProhibitedAddress::Multicast => Self::MulticastAddress,
            ProhibitedAddress::Broadcast => Self::BroadcastAddress,
        }
    }
}

/// The host key of "pin" does not include the port information. As a result, DNS responses are independent of ports. Redirection of requests to the same domain across different ports still yields the same results.
#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
enum HostId {
    Domain(String),
    Ip(IpAddr),
}

/// It represents the fixed resolution result of a particular host. Subsequent requests will only
/// use this address to construct the SocketAddr, avoiding any need for additional resolution
/// processes. The IPv6 scope_id is retained to ensure that link-local addresses can still be
/// identified during port reallocation or duplicate elimination processes.
#[derive(Clone, Debug)]
struct PinnedHost {
    addresses: Vec<SocketAddr>,
    nature: AddressNature,
}

/// The URL host information after authorization; the domain name is also kept as a standardized text for further resolution by React.
struct HostInfo {
    id: HostId,
    domain: Option<String>,
    port: u16,
}

/// It represents a collection of PINS that can be shared during asset downloads. Retries must use
/// the same session; otherwise, the system will have to re-parse the addresses, thereby losing the
/// DNS rebinding protection. Redirections are also stored here, along with the fixed addresses for
/// each hop.
pub(super) struct AssetNetworkSession {
    policy: NetworkPolicy,
    pins: BTreeMap<HostId, PinnedHost>,
}

impl AssetNetworkSession {
    /// Each download task is created independently, and the pin’s lifecycle remains consistent with the caller’s retry cycle.
    pub(super) fn new(policy: NetworkPolicy) -> Self {
        Self {
            policy,
            pins: BTreeMap::new(),
        }
    }

    /// The production entry only uses the default system resolver and fixed connection timeout.
    pub(super) fn system() -> Self {
        Self::new(NetworkPolicy::system())
    }

    /// Send assets using the GET method. Also, manually configure the URLs, DNS settings, and network boundary authorizations for each hop in the process.
    ///
    /// The returned response is still subject to the same absolute deadline and cancel token
    /// constraints. The body must be read through `AssetResponse::chunk` so that DNS, requests, and
    /// the body can use the same contract.
    pub(super) async fn get(
        &mut self,
        value: &str,
        headers: HeaderMap,
        deadline: Instant,
        cancellation: &CancellationToken,
    ) -> Result<AssetResponse, AssetNetworkError> {
        ensure_live(deadline, cancellation)?;
        let mut current = validate_asset_url(value)?;
        let mut headers = sanitize_headers(headers);
        let mut redirects = 0usize;

        loop {
            ensure_live(deadline, cancellation)?;
            let pinned = self.pin_for(&current, deadline, cancellation).await?;
            let client = self.build_client(&current, &pinned, deadline)?;
            let request = client.get(current.clone()).headers(headers.clone());
            let response = with_control(
                async move { request.send().await.map_err(map_reqwest_error) },
                deadline,
                cancellation,
            )
            .await?;

            if is_followable_redirect(response.status()) {
                if redirects >= MAX_REDIRECTS {
                    return Err(AssetNetworkError::RedirectLimit);
                }
                let location = response
                    .headers()
                    .get(LOCATION)
                    .and_then(|value| value.to_str().ok())
                    .ok_or(AssetNetworkError::InvalidRedirect)?;
                let next = redirect_target(&current, location)?;
                let next_pinned = self.pin_for(&next, deadline, cancellation).await?;
                authorize_redirect(pinned.nature, next_pinned.nature)?;
                strip_headers_for_redirect(&mut headers, &current, &next);
                redirects += 1;
                current = next;
                continue;
            }

            return Ok(AssetResponse {
                response,
                deadline,
                cancellation: cancellation.clone(),
            });
        }
    }

    /// First check the PIN number, then perform the resolution. The same domain name can only be
    /// resolved once during its lifecycle—whether through downloading, retrying, or redirection
    /// processes. Authorized addresses will not be replaced due to repeated resolutions.
    async fn pin_for(
        &mut self,
        url: &Url,
        deadline: Instant,
        cancellation: &CancellationToken,
    ) -> Result<PinnedHost, AssetNetworkError> {
        let info = host_info(url)?;
        if let Some(pinned) = self.pins.get(&info.id) {
            return Ok(pinned.clone());
        }

        let addresses = match &info.id {
            // The IP literals are directly connected by React. Resolvers’ overrides do not affect
            // the filtering process, so it’s necessary to classify them manually before sending
            // requests. This is precisely why there’s no need to rely on peer address-based
            // validation.
            HostId::Ip(ip) => vec![SocketAddr::new(*ip, info.port)],
            HostId::Domain(_) => {
                let host = info
                    .domain
                    .as_deref()
                    .ok_or(AssetNetworkError::InvalidUrl(UrlRejection::MissingHost))?
                    .to_owned();
                let resolver = Arc::clone(&self.policy.resolver);
                let port = info.port;
                let addresses = with_control(
                    async move {
                        resolver
                            .resolve(&host, port)
                            .await
                            .map_err(|source| AssetNetworkError::Resolve { source })
                    },
                    deadline,
                    cancellation,
                )
                .await?;
                unique_addresses(addresses)
            }
        };

        let pinned = classify_resolved(&addresses)?;
        self.pins.insert(info.id, pinned.clone());
        Ok(pinned)
    }

    /// For each connection, a separate client is built, with the fixed address only for the domain
    /// name of this connection. `no_proxy` prevents the environment proxy from bypassing the local
    /// address verification after remote resolution. `Policy::none` prohibits automatic redirection
    /// by reqwest. No APIs that skip TLS certificates or hostname verification are called. The
    /// connection to the target is fixed to authorized IPs, but SNI and certificate verification
    /// still rely on the URL hostname. `connect_timeout` restricts only single connection attempts;
    /// no overall constraint is applied. `.timeout()` ensures that the absolute deadline is
    /// determined at `with_control`, avoiding conflicting timeout semantics between the two
    /// systems.
    fn build_client(
        &self,
        url: &Url,
        pinned: &PinnedHost,
        deadline: Instant,
    ) -> Result<Client, AssetNetworkError> {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(AssetNetworkError::Timeout);
        }
        kerminal_storage::ensure_rustls_ring_provider();
        let mut builder = Client::builder()
            .no_proxy()
            .referer(false)
            .redirect(redirect::Policy::none())
            .connect_timeout(self.policy.connect_timeout.min(remaining));

        if let Some(Host::Domain(domain)) = url.host() {
            let port = url
                .port_or_known_default()
                .ok_or(AssetNetworkError::InvalidUrl(UrlRejection::Malformed))?;
            let addresses = pinned
                .addresses
                .iter()
                .map(|address| with_port(*address, port))
                .collect::<Vec<_>>();
            builder = builder.resolve_to_addrs(domain, &addresses);
        }

        builder.build().map_err(map_reqwest_error)
    }
}

/// The security packaging of `reqwest::Response`; the body that has not been read is also included within the same deadline and cancel token.
pub(super) struct AssetResponse {
    response: Response,
    deadline: Instant,
    cancellation: CancellationToken,
}

impl AssetResponse {
    /// The status code is returned as it is. Decisions regarding success, retrying, and errors are still up to the downloader.
    pub(super) fn status(&self) -> reqwest::StatusCode {
        self.response.status()
    }

    /// Response headers are used to reuse the existing ETag/Content-Range mechanisms. The read headers will not bypass the body portion of the request.
    pub(super) fn headers(&self) -> &HeaderMap {
        self.response.headers()
    }

    /// Currently, downloaders determine the maximum size based on the response length. This approach remains unchanged here.
    pub(super) fn content_length(&self) -> Option<u64> {
        self.response.content_length()
    }

    /// Every time the body is read, both the cancel and the absolute expiration time must be
    /// respected. The caller cannot bypass this contract and directly obtain the underlying
    /// response. Otherwise, the timeout and cancel conditions for the body stage will no longer
    /// apply.
    pub(super) async fn chunk(&mut self) -> Result<Option<Bytes>, AssetNetworkError> {
        let deadline = self.deadline;
        let cancellation = self.cancellation.clone();
        let response = &mut self.response;
        with_control(
            async move { response.chunk().await.map_err(map_reqwest_error) },
            deadline,
            &cancellation,
        )
        .await
    }
}

/// Only HTTP(S) requests are accepted. Requests containing userinfo, fragment, port 0, or missing host information will be rejected. The query parameters remain unchanged but are not recorded.
///
/// It is determined that the sharing of contracts is entrusted to the protocol layer. Therefore,
/// this module no longer maintains a second set of URL syntax implementations. In this way, both
/// the market registration side and the installer will have the same acceptance/rejection decisions
/// regarding the same URL, along with the corresponding reasons.
pub(super) fn validate_asset_url(value: &str) -> Result<Url, AssetNetworkError> {
    shared_validate_asset_url(value).map_err(|reason| AssetNetworkError::InvalidUrl(reason.into()))
}

/// Relative location is determined based on the current URL. Downgrading, abnormal addresses, as well as URLs using the userinfo/fragment/0 port, are not allowed.
///
/// Grammar and ambiguity determination (including the authority check in the original Location) are
/// all delegated to the shared contract. HTTPS downgrading is a transport layer boundary policy and
/// does not belong to URL grammar. It remains within this module.
fn redirect_target(previous: &Url, location: &str) -> Result<Url, AssetNetworkError> {
    let next = shared_validate_redirect_target(previous, location)
        .map_err(|_| AssetNetworkError::InvalidRedirect)?;
    if previous.scheme() == "https" && next.scheme() == "http" {
        return Err(AssetNetworkError::PolicyDenied(
            PolicyRejection::HttpsDowngrade,
        ));
    }
    Ok(next)
}

/// Connecting from the public network to a non-public network bypasses the network boundaries
/// associated with initial source authorization. Redirecting from a non-public network to the
/// public network or within the same private network is still allowed, as the initial local source
/// may be redirected to a CDN or an image within the same local area network.
fn authorize_redirect(
    previous: AddressNature,
    next: AddressNature,
) -> Result<(), AssetNetworkError> {
    match (previous, next) {
        (AddressNature::Public, AddressNature::NonPublic) => Err(AssetNetworkError::PolicyDenied(
            PolicyRejection::PublicToNonPublicRedirect,
        )),
        _ => Ok(()),
    }
}

/// Extract the host identity and port information. The domain names should all be written in lowercase letters. This ensures that the PIN key is consistent with the override key used by Requwest.
fn host_info(url: &Url) -> Result<HostInfo, AssetNetworkError> {
    let host = url
        .host()
        .ok_or(AssetNetworkError::InvalidUrl(UrlRejection::MissingHost))?;
    let port = url
        .port_or_known_default()
        .ok_or(AssetNetworkError::InvalidUrl(UrlRejection::Malformed))?;
    match host {
        Host::Ipv4(ip) => Ok(HostInfo {
            id: HostId::Ip(IpAddr::V4(ip)),
            domain: None,
            port,
        }),
        Host::Ipv6(ip) => Ok(HostInfo {
            id: HostId::Ip(IpAddr::V6(ip)),
            domain: None,
            port,
        }),
        Host::Domain(domain) => {
            let domain = domain.to_ascii_lowercase();
            Ok(HostInfo {
                id: HostId::Domain(domain.clone()),
                domain: Some(domain),
                port,
            })
        }
    }
}

/// The results are deduplicated based on their appearance order. The priority order provided by the
/// system, as well as the IPv6 scope_id, are also retained. Set operations are used to avoid
/// duplicate entries, preventing issues that arise when the DNS returns a large number of duplicate
/// addresses, which would otherwise result in quadratic complexity.
fn unique_addresses(addresses: Vec<SocketAddr>) -> Vec<SocketAddr> {
    let mut unique = Vec::with_capacity(addresses.len());
    let mut seen = HashSet::with_capacity(addresses.len());
    for address in addresses {
        if seen.insert((address.ip(), ipv6_scope(&address))) {
            unique.push(address);
        }
    }
    unique
}

/// IPv4 has no scope setting. The scope_id parameter in IPv6 is used to distinguish between different interfaces that share the same local address.
fn ipv6_scope(address: &SocketAddr) -> u32 {
    match address {
        SocketAddr::V4(_) => 0,
        SocketAddr::V6(address) => address.scope_id(),
    }
}

/// When switching ports on the same pin, it is necessary to retain the scope_id value. Otherwise, the link-local IPv6 connection will lose its interface.
fn with_port(address: SocketAddr, port: u16) -> SocketAddr {
    match address {
        SocketAddr::V4(address) => SocketAddr::new(IpAddr::V4(*address.ip()), port),
        SocketAddr::V6(address) => SocketAddr::V6(SocketAddrV6::new(
            *address.ip(),
            port,
            address.flowinfo(),
            address.scope_id(),
        )),
    }
}

/// First, classify all A/AAAA records, and then decide on the pin. Any addresses that are not
/// specified as multicast or broadcast will be rejected directly. Mixed public and non-public
/// network connections will also be rejected to prevent connection failures from crossing security
/// boundaries.
fn classify_resolved(addresses: &[SocketAddr]) -> Result<PinnedHost, AssetNetworkError> {
    if addresses.is_empty() {
        return Err(AssetNetworkError::Resolve {
            source: io::Error::new(io::ErrorKind::NotFound, "asset host has no address"),
        });
    }

    let mut public = false;
    let mut non_public = false;
    for address in addresses {
        match classify_ip(address.ip()) {
            IpClass::Prohibited(reason) => {
                return Err(AssetNetworkError::PolicyDenied(reason.into()));
            }
            IpClass::Public => public = true,
            IpClass::NonPublic => non_public = true,
        }
    }
    if public && non_public {
        return Err(AssetNetworkError::PolicyDenied(PolicyRejection::MixedDns));
    }

    Ok(PinnedHost {
        addresses: addresses.to_vec(),
        nature: if public {
            AddressNature::Public
        } else {
            AddressNature::NonPublic
        },
    })
}

/// IPv4-to-Ipv6 mapping uses the same IPv4 rules, thereby preventing the use of mapped addresses to disguise private networks or multicast traffic as IPv6 traffic.
fn classify_ip(ip: IpAddr) -> IpClass {
    match ip {
        IpAddr::V4(ip) => classify_ipv4(ip),
        IpAddr::V6(ip) => classify_ipv6(ip),
    }
}

/// Classified according to IANA’s guidelines for special-purpose segments. Reserved, documentation-related, and transitional segments are not considered part of the public network.
fn classify_ipv4(ip: Ipv4Addr) -> IpClass {
    let octets = ip.octets();
    if ip.is_unspecified() {
        return IpClass::Prohibited(ProhibitedAddress::Unspecified);
    }
    if ip.is_multicast() {
        return IpClass::Prohibited(ProhibitedAddress::Multicast);
    }
    if ip.is_broadcast() {
        return IpClass::Prohibited(ProhibitedAddress::Broadcast);
    }

    if ip.is_loopback()
        || octets[0] == 10
        || (octets[0] == 172 && (16..=31).contains(&octets[1]))
        || (octets[0] == 192 && octets[1] == 168)
    {
        return IpClass::NonPublic;
    }
    // CGNAT shares the address range with others.
    if octets[0] == 100 && (64..=127).contains(&octets[1]) {
        return IpClass::NonPublic;
    }
    // IPv4 link-local address.
    if octets[0] == 169 && octets[1] == 254 {
        return IpClass::NonPublic;
    }
    // IETF protocols, TEST-NET-1/2/3, 6to4 relay and benchmark testing segments.
    if (octets[0] == 192 && octets[1] == 0 && matches!(octets[2], 0 | 2))
        || (octets[0] == 192 && octets[1] == 88 && octets[2] == 99)
        || (octets[0] == 198 && matches!(octets[1], 18 | 19))
        || (octets[0] == 198 && octets[1] == 51 && octets[2] == 100)
        || (octets[0] == 203 && octets[1] == 0 && octets[2] == 113)
    {
        return IpClass::NonPublic;
    }
    // 0/8 “This network” and 240/4 reserved segments (the broadcast address has been rejected in the previous private address determination process).
    if octets[0] == 0 || octets[0] >= 240 {
        return IpClass::NonPublic;
    }

    IpClass::Public
}

/// For IPv6 transition, tunnels, and documentation segments, it cannot be proven that the outbound
/// connection uses the public network. Therefore, they are all treated as non-public networks.
/// Additionally, `::/96` contains elements that are no longer supported in IPv4 format; thus, these
/// elements are also classified as non-public networks.
fn classify_ipv6(ip: Ipv6Addr) -> IpClass {
    if let Some(mapped) = ip.to_ipv4_mapped() {
        return classify_ipv4(mapped);
    }
    if ip.is_unspecified() {
        return IpClass::Prohibited(ProhibitedAddress::Unspecified);
    }
    if ip.is_loopback() {
        return IpClass::NonPublic;
    }
    if ip.is_multicast() {
        return IpClass::Prohibited(ProhibitedAddress::Multicast);
    }

    let segments = ip.segments();
    if segments[..6].iter().all(|segment| *segment == 0) {
        return IpClass::NonPublic;
    }
    // NAT64 (64:ff9b::/96 and local 64:ff9b:1::/48) cannot be confirmed to belong to the public network as the final outbound address is not specified.
    if segments[0] == 0x0064 && segments[1] == 0xff9b {
        return IpClass::NonPublic;
    }
    // 100::/64: Prefixes are discarded.
    if segments[0] == 0x0100 && segments[1..4].iter().all(|segment| *segment == 0) {
        return IpClass::NonPublic;
    }
    // 2001::/23 IETF protocol assignments (including Teredo, benchmark tests, and ORCHID).
    if segments[0] == 0x2001 && segments[1] < 0x0200 {
        return IpClass::NonPublic;
    }
    // 2001:db8::/32 documentation page.
    if segments[0] == 0x2001 && segments[1] == 0x0db8 {
        return IpClass::NonPublic;
    }
    // 2002::/16 – 6to4 addressing; 3ffe::/16 – old format; 6bone::/20 – new format; 5f00::/16 – reserved segments.
    if segments[0] == 0x2002
        || segments[0] == 0x3ffe
        || (segments[0] == 0x3fff && (segments[1] & 0xf000) == 0)
        || segments[0] == 0x5f00
    {
        return IpClass::NonPublic;
    }
    // fc00::/7 – Unique local address; fe80::/10 – Link-local address; fec0::/10 – Deprecated address, now no longer used.
    if (segments[0] & 0xfe00) == 0xfc00
        || (segments[0] & 0xffc0) == 0xfe80
        || (segments[0] & 0xffc0) == 0xfec0
    {
        return IpClass::NonPublic;
    }

    // The global unicast range only includes 2000::/3. Re reviewers have confirmed that the
    // remaining unallocated addresses include IPv4-translated `::ffff:0:0:0/96` and `::1:0:0:0:1`
    // (remaining in loopback format), fe00::/9, as well as the reserved spaces for 4000::/3,
    // 8000::/3, and c000::/3. All these addresses are classified as non-public networks to prevent
    // them from being mistakenly identified as public networks, thereby avoiding potential issues
    // related to mixed DNS determinations.
    if segments[0] & 0xe000 == 0x2000 {
        IpClass::Public
    } else {
        IpClass::NonPublic
    }
}

/// Before sending the request, any headers that may be recalculated by the REQUEST method or those
/// that could potentially reveal sensitive information should be removed. Headers such as Range and
/// If-Range should be retained, so that they can be used in subsequent logic related to size,
/// digest, and further requests.
fn sanitize_headers(mut headers: HeaderMap) -> HeaderMap {
    for name in SANITIZED_REQUEST_HEADERS {
        headers.remove(name);
    }
    headers
}

/// Authorization and Cookies cannot be carried across origins. Headers such as Referer, proxy
/// credentials, and Host remain unchanged, regardless of whether they are transferred across
/// origins or not. Secure headers like Range/If-Range are also retained.
fn strip_headers_for_redirect(headers: &mut HeaderMap, previous: &Url, next: &Url) {
    if previous.origin() != next.origin() {
        headers.remove("authorization");
        headers.remove("cookie");
    }
    for name in ["host", "referer", "proxy-authorization"] {
        headers.remove(name);
    }
}

/// Only those standard redirect status codes will proceed to the hop-by-hop process. Responses such as 304 should be passed directly to the upper layers for processing.
fn is_followable_redirect(status: reqwest::StatusCode) -> bool {
    matches!(status.as_u16(), 301 | 302 | 303 | 307 | 308)
}

/// Unify the cancellation of waits, absolute deadlines, and actual futures; ensure that
/// canceled/timeout events are not re-executed, avoiding any side effects on DNS or connections.
async fn with_control<F, T>(
    future: F,
    deadline: Instant,
    cancellation: &CancellationToken,
) -> Result<T, AssetNetworkError>
where
    F: Future<Output = Result<T, AssetNetworkError>>,
{
    tokio::select! {
        biased;
        _ = cancellation.cancelled() => Err(AssetNetworkError::Cancelled),
        _ = tokio::time::sleep_until(deadline) => Err(AssetNetworkError::Timeout),
        result = future => result,
    }
}

/// Quick checks are performed at the beginning of each iteration and before each “await” operation, to prevent any expired attempts from continuing to be processed by the client.
fn ensure_live(
    deadline: Instant,
    cancellation: &CancellationToken,
) -> Result<(), AssetNetworkError> {
    if cancellation.is_cancelled() {
        Err(AssetNetworkError::Cancelled)
    } else if Instant::now() >= deadline {
        Err(AssetNetworkError::Timeout)
    } else {
        Ok(())
    }
}

/// The reqwest error may contain the entire URL, including any query parameters. It is recommended
/// to call `without_url` first, then retain the source information. This helps prevent tokens from
/// being exposed again during the processing of the error chain.
///
/// Timeout classification: The builder in this module only has `connect_timeout`, never having an
/// overall `.timeout()` or read timeout. Therefore, the `TimedOut` that occurs at the reqwest layer
/// can only be a single attempt during the connection phase (or DNS). The exhaustion of the overall
/// absolute deadline is determined solely by `with_control`. Connection timeout and exhausted
/// absolute deadlines have different meanings—the former may succeed on the next attempt.
/// Therefore, it should be returned as a retryable transmission error, while keeping `is_connect()`
/// for differentiation between layers. The absolute deadline and cancel operations are prioritized
/// by biased select and will not be falsely reported here.
fn map_reqwest_error(error: reqwest::Error) -> AssetNetworkError {
    let error = error.without_url();
    if error.is_timeout() {
        return AssetNetworkError::Transport {
            source: error,
            retryable: true,
        };
    }
    let retryable = error.is_connect() || error.is_request() || error.is_body();
    AssetNetworkError::Transport {
        source: error,
        retryable,
    }
}

#[cfg(test)]
#[path = "../../tests/unit/plugin_install_network.rs"]
mod tests;
