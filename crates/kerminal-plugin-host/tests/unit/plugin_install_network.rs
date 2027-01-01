//! Authorization for the plugin asset security network module, DNS fixation, redirection, and cancelation of regression.
//!
//! Only those policies that can be executed offline and involve local loopback connections are
//! covered in this document. Real-world public network/TLS interactions, proxy environments, and
//! cross-platform DNS operations still need to be tested during separate acceptance procedures, and
//! cannot be inferred from the results presented in this document.
//!
//! @author kongweiguang

use super::*;
use async_trait::async_trait;
use kerminal_application::PublicErrorCode;
use reqwest::{
    StatusCode, Url,
    header::{
        AUTHORIZATION, COOKIE, ETAG, HOST, HeaderMap, HeaderValue, IF_RANGE, PROXY_AUTHORIZATION,
        RANGE, REFERER,
    },
};
use std::{
    collections::HashMap,
    io,
    net::{IpAddr, SocketAddr},
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    task::JoinHandle,
    time::Instant,
};
use tokio_util::sync::CancellationToken;

/// Absolute duration for loopback network use cases: On macOS slow runners, establishing a
/// connection, reading response headers, or completing a three-hop redirection may take several
/// seconds. A delay of 5 seconds could lead to misreporting environmental jitter as a Timeout.
/// Here, only the waiting time limit is relaxed. The assertions regarding status codes, number of
/// redirections, body timeout, and rejection semantics remain unchanged across all use cases.
const SLOW_RUNNER_DEADLINE: Duration = Duration::from_secs(30);

/// Only the connection timeout constructor used for testing is involved: the connection timeout is
/// a one-time attempt limit rather than a security boundary. Testing requires reducing this value
/// to ensure that the connection phase timeout is definitely triggered. The production entry
/// remains fixed at 10 seconds. The constructor is defined in the test module, so that this entry
/// does not participate in compilation during production operations. This also prevents the src
/// file from retaining the cfg(test) entry.
impl NetworkPolicy {
    fn with_connect_timeout(
        resolver: Arc<dyn AssetAddressResolver>,
        connect_timeout: Duration,
    ) -> Self {
        Self {
            resolver,
            connect_timeout,
        }
    }
}

/// The static resolver keeps track of the number of calls made, thereby ensuring that retries and redirects to the same domain name are not processed again.
struct CountingResolver {
    answers: Mutex<HashMap<String, Vec<IpAddr>>>,
    calls: AtomicUsize,
}

impl CountingResolver {
    /// Only the IP addresses are saved, and the port numbers are determined through resolution. This ensures that tests can cover scenarios where the same resolution results are used for different ports.
    fn new(answers: Vec<(&str, Vec<IpAddr>)>) -> Arc<Self> {
        Arc::new(Self {
            answers: Mutex::new(
                answers
                    .into_iter()
                    .map(|(host, ips)| (host.to_owned(), ips))
                    .collect(),
            ),
            calls: AtomicUsize::new(0),
        })
    }
}

#[async_trait]
impl AssetAddressResolver for CountingResolver {
    /// Complete the configuration of the test IP address and target port. The call count will increase until actual results are returned.
    async fn resolve(&self, host: &str, port: u16) -> io::Result<Vec<SocketAddr>> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        let ips = self
            .answers
            .lock()
            .map_err(|_| io::Error::other("resolver poisoned"))?
            .get(host)
            .cloned()
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "missing host"))?;
        Ok(ips
            .into_iter()
            .map(|ip| SocketAddr::new(ip, port))
            .collect())
    }
}

/// A parser that never returns is used to verify that cancellations and absolute deadlines can interrupt DNS waiting.
struct PendingResolver;

#[async_trait]
impl AssetAddressResolver for PendingResolver {
    /// The never-ending parser places test control points on the DNS waiting queue, thereby avoiding interference from real-world networks or parsing caches.
    async fn resolve(&self, _host: &str, _port: u16) -> io::Result<Vec<SocketAddr>> {
        std::future::pending::<io::Result<Vec<SocketAddr>>>().await
    }
}

/// Read the entire request header to test whether the Range, credentials, and Host fields are correctly retained or discarded according to the assertion.
async fn read_request_head(stream: &mut TcpStream) -> String {
    let mut buffer = Vec::new();
    let mut chunk = [0u8; 1024];
    while !buffer.windows(4).any(|window| window == b"\r\n\r\n") {
        let count = stream.read(&mut chunk).await.expect("request read");
        assert!(count > 0, "client closed before sending a request head");
        buffer.extend_from_slice(&chunk[..count]);
        assert!(buffer.len() <= 16 * 1024, "request head unexpectedly large");
    }
    String::from_utf8(buffer).expect("request head is valid UTF-8")
}

/// Generate a complete HTTP/1.1 response and refresh the page. This ensures that the test server does not exit before it can be processed by the client.
async fn write_response(stream: &mut TcpStream, response: &[u8]) {
    stream.write_all(response).await.expect("response write");
    stream.flush().await.expect("response flush");
}

/// Return a relative 302 status code exactly the specified number of times, with the last request returning a 200 status code. This is used to verify that the allowed three-hop chain configuration is valid.
async fn serve_redirects_then_ok(listener: TcpListener, redirects: usize) {
    for index in 0..=redirects {
        let (mut stream, _) = listener.accept().await.expect("accept");
        let _ = read_request_head(&mut stream).await;
        if index < redirects {
            let location = format!("/hop/{index}");
            let response = format!(
                "HTTP/1.1 302 Found\r\nLocation: {location}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            );
            write_response(&mut stream, response.as_bytes()).await;
        } else {
            write_response(
                &mut stream,
                b"HTTP/1.1 200 OK\r\nContent-Length: 4\r\nConnection: close\r\n\r\ndone",
            )
            .await;
        }
    }
}

/// It only returns a 302 response; therefore, the fourth request must be rejected by the client. As a result, the server only needs to handle four requests in total.
async fn serve_only_redirects(listener: TcpListener, redirects: usize) {
    for index in 0..redirects {
        let (mut stream, _) = listener.accept().await.expect("accept");
        let _ = read_request_head(&mut stream).await;
        let location = format!("/hop/{index}");
        let response = format!(
            "HTTP/1.1 302 Found\r\nLocation: {location}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
        );
        write_response(&mut stream, response.as_bytes()).await;
    }
}

/// After sending the response header and part of the body, keep the connection open to ensure that
/// the body phase is still subject to cancellation and deadline constraints. `tokio::spawn` does
/// not require await; this must be a regular function. If it is declared as an async fn, the caller
/// will directly obtain the unexpanded future, causing the outer timeout to wait only for the
/// JoinHandle, thereby skipping the server.
fn serve_stalled_body(listener: TcpListener) -> JoinHandle<()> {
    tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.expect("accept");
        let _ = read_request_head(&mut stream).await;
        write_response(
            &mut stream,
            b"HTTP/1.1 200 OK\r\nContent-Length: 10\r\nConnection: close\r\n\r\nabc",
        )
        .await;
        let mut pending = [0u8; 1];
        let _ = stream.read(&mut pending).await;
    })
}

/// A server that maintains the TCP connection after accepting it, without returning any TLS bytes:
/// The client's TLS handshake can only wait for `connect_timeout` to expire after sending the
/// ClientHello. Since the server never participates in the handshake, it does not rely on
/// certificate trust or handshake completion. Therefore, the timeout during the connection phase is
/// determined by chance.
fn serve_stalled_tls_handshake(listener: TcpListener) -> JoinHandle<()> {
    tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.expect("accept");
        // Continuous reading, but never writing: Each read operation will immediately retrieve the
        // ClientHello bytes and return them. If the process exits prematurely, the stream will be
        // dropped and the connection will be closed. The client will thus receive an indication
        // that the connection has been closed, rather than continuing to wait for the handshake to
        // complete. The process only exits when EOF or an error occurs (i.e., the test ends or the
        // client aborts it). This ensures that the TLS connection remains in the establishment
        // phase until either the connect_timeout expires or a predefined deadline arrives.
        let mut pending = [0u8; 64];
        loop {
            match stream.read(&mut pending).await {
                Ok(0) | Err(_) => break,
                Ok(_) => continue,
            }
        }
    })
}

/// Test samples can only accept legal IP addresses. This prevents string classification tables from masking differences in URL parsing.
fn parse_ip(value: &str) -> IpAddr {
    value.parse().expect("valid IP literal")
}

/// The initial URL only allows for modifications to the protocol and host name. Credentials, segments, and missing hosts still need to be rejected before the request can be sent.
#[test]
fn asset_urls_require_http_scheme_and_reject_credentials_fragments_and_missing_hosts() {
    let accepted = validate_asset_url("https://[::1]:8443/asset?mirror=cn").expect("ipv6 asset");
    assert_eq!(accepted.query(), Some("mirror=cn"));
    assert!(validate_asset_url("http://127.0.0.1:8080/asset").is_ok());
    assert!(validate_asset_url("http://lan-host.local/asset").is_ok());

    assert!(matches!(
        validate_asset_url("ftp://example.com/asset"),
        Err(AssetNetworkError::InvalidUrl(
            UrlRejection::UnsupportedScheme
        ))
    ));
    assert!(matches!(
        validate_asset_url("data:text/plain,asset"),
        Err(AssetNetworkError::InvalidUrl(
            UrlRejection::UnsupportedScheme
        ))
    ));
    assert!(matches!(
        validate_asset_url("https://user:pass@example.com/asset"),
        Err(AssetNetworkError::InvalidUrl(UrlRejection::UserInfo))
    ));
    assert!(matches!(
        validate_asset_url("https://user@example.com/asset"),
        Err(AssetNetworkError::InvalidUrl(UrlRejection::UserInfo))
    ));
    assert!(matches!(
        validate_asset_url("https://example.com/asset#fragment"),
        Err(AssetNetworkError::InvalidUrl(UrlRejection::Fragment))
    ));
    assert!(validate_asset_url("").is_err());
    assert!(validate_asset_url("https:///missing").is_err());
    assert!(validate_asset_url("http:").is_err());
    // Port 0 will be closed at the syntax level due to issues with the shared contract. There is no fallback mechanism at the transport layer on the market registration side, so both ends must be consistent.
    assert!(matches!(
        validate_asset_url("http://example.com:0/asset"),
        Err(AssetNetworkError::InvalidUrl(UrlRejection::ZeroPort))
    ));
}

/// The parser will silently resolve ambiguous entries in the “authority” field, or discard any empty values in the “userinfo” field. Such changes must be made at the boundaries of the original text.
///
/// The `tests/unit.rs` of the URL 2.5.8 is locked. However, the `http:///mozilla.org` can still be
/// resolved. Additionally, `http://@emptyuser.com/` and `http://:@emptypass.com/` discard empty
/// credentials during serialization. Therefore, checking only the resolved
/// `username()`/`password()` is not sufficient to cover all possible scenarios.
#[test]
fn raw_authority_ambiguity_and_empty_userinfo_are_rejected() {
    for value in [
        "https:///missing",
        "https:////example.com/asset",
        "https:/example.com/asset",
        "http:example.com/asset",
        "http://@emptyuser.com/asset",
        "http://:@emptypass.com/asset",
        "http://user:@host.example/asset",
        "http://:pass@host.example/asset",
        "https://@/asset",
    ] {
        assert!(validate_asset_url(value).is_err(), "{value}");
    }
    assert!(matches!(
        validate_asset_url("http://@emptyuser.com/asset"),
        Err(AssetNetworkError::InvalidUrl(UrlRejection::UserInfo))
    ));
    assert!(matches!(
        validate_asset_url("http://:@emptypass.com/asset"),
        Err(AssetNetworkError::InvalidUrl(UrlRejection::UserInfo))
    ));

    // Control characters, DEL, and backslashes will be clipped by the parser, ignored, or treated as slashes. This constitutes a parsing ambiguity.
    for value in [
        "https://example.com/a\tb",
        " https://example.com/asset",
        "https://example.com/asset ",
        "https://exa\u{7f}mple.com/asset",
        "https://example.com/a\\b",
        "https://example.com\\asset",
    ] {
        assert!(validate_asset_url(value).is_err(), "{value:?}");
    }
}

/// The original text check is only applicable to the “authority” field. It cannot accidentally affect values like `@`, Unicode, and IDN in the “path/query” field.
#[test]
fn raw_authority_check_keeps_legitimate_paths_queries_and_idn() {
    for value in [
        "https://example.com/@user/asset",
        "https://example.com/a?x=@y&mirror=cn",
        "https://example.com/路径@名/asset",
        "https://example.com/a b/asset",
        "https://例子.测试/asset",
        "https://example.com:8443/asset",
        "https://[2001:db8::1]:8443/asset",
        "HTTPS://example.com/asset",
    ] {
        // The fragment must be rejected by the unified verification after parsing. Here, it is only asserted that the original text check did not result in any false positives in advance.
        let result = validate_asset_url(value);
        assert!(
            !matches!(
                result,
                Err(AssetNetworkError::InvalidUrl(
                    UrlRejection::Malformed | UrlRejection::UserInfo
                ))
            ),
            "{value}"
        );
    }
    // Standardized IDN values can be processed by URL Crate for IDNA conversion. This method ensures that IDs containing Unicode characters are not rejected.
    let idn = validate_asset_url("https://例子.测试/asset").expect("idn asset");
    assert!(
        idn.host_str().is_some_and(|host| host.starts_with("xn--")),
        "{idn}"
    );
    assert!(validate_asset_url("https://example.com/路径@名/asset").is_ok());
    // Host idna 1.1.0, the confirmed A-label must be consistent with the shared contract to prevent
    // further errors in market registration (for example, xn--2ba decoded as ¿).
    assert!(validate_asset_url("https://xn--2ba.tv/asset").is_ok());
    assert!(validate_asset_url("https://xn--fsq.tv/path").is_ok());
}

/// The classification table covers various mapping methods, including public networks, private networks, loop addresses, local links, CGNAT scenarios, reserved addresses, transitional addresses, and IPv4 mappings.
#[test]
fn ip_classification_is_conservative_for_special_and_transition_ranges() {
    let cases: &[(&str, IpClass)] = &[
        ("8.8.8.8", IpClass::Public),
        ("1.1.1.1", IpClass::Public),
        ("10.0.0.1", IpClass::NonPublic),
        ("172.16.0.1", IpClass::NonPublic),
        ("172.31.255.255", IpClass::NonPublic),
        ("172.32.0.1", IpClass::Public),
        ("192.168.1.1", IpClass::NonPublic),
        ("127.0.0.1", IpClass::NonPublic),
        ("169.254.1.1", IpClass::NonPublic),
        ("100.64.0.1", IpClass::NonPublic),
        ("192.0.0.1", IpClass::NonPublic),
        ("192.0.2.1", IpClass::NonPublic),
        ("192.88.99.1", IpClass::NonPublic),
        ("198.18.0.1", IpClass::NonPublic),
        ("198.51.100.1", IpClass::NonPublic),
        ("203.0.113.1", IpClass::NonPublic),
        ("240.0.0.1", IpClass::NonPublic),
        (
            "0.0.0.0",
            IpClass::Prohibited(ProhibitedAddress::Unspecified),
        ),
        (
            "224.0.0.1",
            IpClass::Prohibited(ProhibitedAddress::Multicast),
        ),
        (
            "255.255.255.255",
            IpClass::Prohibited(ProhibitedAddress::Broadcast),
        ),
        ("::ffff:127.0.0.1", IpClass::NonPublic),
        ("::ffff:8.8.8.8", IpClass::Public),
        ("::ffff:100.64.0.1", IpClass::NonPublic),
        ("::ffff:169.254.1.1", IpClass::NonPublic),
        (
            "::ffff:224.0.0.1",
            IpClass::Prohibited(ProhibitedAddress::Multicast),
        ),
        (
            "::ffff:255.255.255.255",
            IpClass::Prohibited(ProhibitedAddress::Broadcast),
        ),
        ("::1", IpClass::NonPublic),
        ("::", IpClass::Prohibited(ProhibitedAddress::Unspecified)),
        ("ff02::1", IpClass::Prohibited(ProhibitedAddress::Multicast)),
        ("fe80::1", IpClass::NonPublic),
        ("fc00::1", IpClass::NonPublic),
        ("64:ff9b::808:808", IpClass::NonPublic),
        ("2002:0808:0808::1", IpClass::NonPublic),
        ("2001:0:4136:e378::1", IpClass::NonPublic),
        ("2001:db8::1", IpClass::NonPublic),
        ("3fff::1", IpClass::NonPublic),
        ("5f00::1", IpClass::NonPublic),
        ("2606:4700:4700::1111", IpClass::Public),
        // The reviewed sections have been confirmed to be problematic: the end parts of these sections were originally set to be public, which can lead to breaking the conservative boundaries.
        ("::ffff:0:10.0.0.1", IpClass::NonPublic),
        ("::1:0:0:0:1", IpClass::NonPublic),
        ("fe00::1", IpClass::NonPublic),
        ("febf::1", IpClass::NonPublic),
        ("4000::1", IpClass::NonPublic),
        ("4000::ffff", IpClass::NonPublic),
        ("8000::1", IpClass::NonPublic),
        ("c000::1", IpClass::NonPublic),
        ("3ffe::1", IpClass::NonPublic),
        ("::ffff:0:8.8.8.8", IpClass::NonPublic),
        // Normal public network addresses for global unicast services on the 2000::/3 range are not subject to excessive blocking.
        ("2000::1", IpClass::Public),
        ("2606:4700::1", IpClass::Public),
        ("2a00::1", IpClass::Public),
        ("3f00::1", IpClass::Public),
    ];

    for (value, expected) in cases {
        assert_eq!(classify_ip(parse_ip(value)), *expected, "{value}");
    }
}

/// DNS entries that combine public and private networks must be rejected before they are used in establishing connections, and should be resolved only once.
#[tokio::test]
async fn mixed_public_and_private_dns_is_rejected_before_connecting() {
    let resolver = CountingResolver::new(vec![(
        "mixed.test",
        vec![parse_ip("127.0.0.1"), parse_ip("8.8.8.8")],
    )]);
    let mut session = AssetNetworkSession::new(NetworkPolicy::new(resolver.clone()));
    let error = match session
        .get(
            "http://mixed.test:9/asset",
            HeaderMap::new(),
            Instant::now() + SLOW_RUNNER_DEADLINE,
            &CancellationToken::new(),
        )
        .await
    {
        Ok(_) => panic!("mixed DNS must be rejected"),
        Err(error) => error,
    };

    assert_eq!(error.kind(), AssetNetworkErrorKind::Policy);
    assert!(
        !error.is_retryable(),
        "policy rejection must not be retried"
    );
    assert!(matches!(
        error,
        AssetNetworkError::PolicyDenied(PolicyRejection::MixedDns)
    ));
    assert_eq!(resolver.calls.load(Ordering::SeqCst), 1);
}

/// When the analysis results indicate that certain targets are prohibited from use (such as those involving multicast), the entire connection attempt is rejected. It’s not possible to select any “safe” addresses to continue the connection with.
#[tokio::test]
async fn prohibited_dns_answers_are_rejected_before_connecting() {
    let resolver = CountingResolver::new(vec![(
        "prohibited.test",
        vec![parse_ip("8.8.8.8"), parse_ip("224.0.0.1")],
    )]);
    let mut session = AssetNetworkSession::new(NetworkPolicy::new(resolver));
    let error = match session
        .get(
            "http://prohibited.test:9/asset",
            HeaderMap::new(),
            Instant::now() + SLOW_RUNNER_DEADLINE,
            &CancellationToken::new(),
        )
        .await
    {
        Ok(_) => panic!("prohibited DNS answer must be rejected"),
        Err(error) => error,
    };

    assert!(matches!(
        error,
        AssetNetworkError::PolicyDenied(PolicyRejection::MulticastAddress)
    ));
}

/// The parsing result indicates that there are no restrictions at all. Instead, the parsing failed, and it is not possible to continue establishing the connection.
#[tokio::test]
async fn empty_dns_answer_is_a_resolve_failure() {
    let resolver = CountingResolver::new(vec![("empty.test", Vec::new())]);
    let mut session = AssetNetworkSession::new(NetworkPolicy::new(resolver));
    let error = match session
        .get(
            "http://empty.test:9/asset",
            HeaderMap::new(),
            Instant::now() + SLOW_RUNNER_DEADLINE,
            &CancellationToken::new(),
        )
        .await
    {
        Ok(_) => panic!("empty DNS answer must fail"),
        Err(error) => error,
    };
    assert!(matches!(error, AssetNetworkError::Resolve { .. }));
    assert!(!error.is_retryable());
}

/// The initial source for signing allows communication over loopback/local networks. When retrying using the same session, it is not possible to re-parse the address or change the destination.
#[tokio::test]
async fn signed_loopback_source_is_allowed_and_resolution_stays_pinned_across_retries() {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("listener");
    let port = listener.local_addr().expect("address").port();
    let server = tokio::spawn(async move {
        for _ in 0..2 {
            let (mut stream, _) = listener.accept().await.expect("accept");
            let _ = read_request_head(&mut stream).await;
            write_response(
                &mut stream,
                b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nETag: \"v1\"\r\nConnection: close\r\n\r\nok",
            )
            .await;
        }
    });

    let resolver = CountingResolver::new(vec![("pin.test", vec![parse_ip("127.0.0.1")])]);
    let mut session = AssetNetworkSession::new(NetworkPolicy::new(resolver.clone()));
    let url = format!("http://pin.test:{port}/asset");
    for _ in 0..2 {
        let mut response = session
            .get(
                &url,
                HeaderMap::new(),
                Instant::now() + SLOW_RUNNER_DEADLINE,
                &CancellationToken::new(),
            )
            .await
            .expect("pinned loopback request");
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.content_length(), Some(2));
        assert_eq!(
            response
                .headers()
                .get(ETAG)
                .and_then(|value| value.to_str().ok()),
            Some("\"v1\"")
        );
        let chunk = response.chunk().await.unwrap().unwrap();
        assert_eq!(&chunk[..], &b"ok"[..]);
    }

    server.await.expect("server");
    assert_eq!(
        resolver.calls.load(Ordering::SeqCst),
        1,
        "retry must reuse the pinned resolution"
    );
}

/// The third redirection with the same domain name should be successful, and only once. The fourth redirection response must be terminated.
#[tokio::test]
async fn three_redirects_are_followed_and_a_fourth_is_rejected() {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("listener");
    let port = listener.local_addr().expect("address").port();
    let server = tokio::spawn(serve_redirects_then_ok(listener, 3));
    let resolver = CountingResolver::new(vec![("redirect.test", vec![parse_ip("127.0.0.1")])]);
    let mut session = AssetNetworkSession::new(NetworkPolicy::new(resolver.clone()));
    let mut response = session
        .get(
            &format!("http://redirect.test:{port}/start"),
            HeaderMap::new(),
            Instant::now() + SLOW_RUNNER_DEADLINE,
            &CancellationToken::new(),
        )
        .await
        .expect("three redirects");
    let chunk = response.chunk().await.unwrap().unwrap();
    assert_eq!(&chunk[..], &b"done"[..]);
    server.await.expect("server");
    assert_eq!(
        resolver.calls.load(Ordering::SeqCst),
        1,
        "same-domain redirects must reuse the pinned resolution"
    );

    let listener = TcpListener::bind("127.0.0.1:0").await.expect("listener");
    let port = listener.local_addr().expect("address").port();
    let server = tokio::spawn(serve_only_redirects(listener, 4));
    let error = match session
        .get(
            &format!("http://redirect.test:{port}/start"),
            HeaderMap::new(),
            Instant::now() + SLOW_RUNNER_DEADLINE,
            &CancellationToken::new(),
        )
        .await
    {
        Ok(_) => panic!("fourth redirect must be rejected"),
        Err(error) => error,
    };
    assert!(matches!(error, AssetNetworkError::RedirectLimit));
    server.await.expect("server");
    assert_eq!(
        resolver.calls.load(Ordering::SeqCst),
        1,
        "retry must reuse the pinned resolution"
    );
}

/// The processes of downgrading the location information, verifying credentials, and checking fragments must be completed after the target is resolved, but before a connection is established.
#[test]
fn redirect_target_rejects_downgrades_and_credentials_fragments() {
    let secure = Url::parse("https://public.example/asset").expect("url");
    assert!(matches!(
        redirect_target(&secure, "http://public.example/asset"),
        Err(AssetNetworkError::PolicyDenied(
            PolicyRejection::HttpsDowngrade
        ))
    ));
    assert!(matches!(
        redirect_target(&secure, "http://user:pass@public.example/asset"),
        Err(AssetNetworkError::InvalidRedirect)
    ));
    assert!(matches!(
        redirect_target(&secure, "#fragment"),
        Err(AssetNetworkError::InvalidRedirect)
    ));
    assert!(matches!(
        redirect_target(&secure, "http:///missing"),
        Err(AssetNetworkError::InvalidRedirect)
    ));
    assert!(matches!(
        redirect_target(&secure, "ftp://public.example/asset"),
        Err(AssetNetworkError::InvalidRedirect)
    ));
    assert!(redirect_target(&secure, "/next").is_ok());
    assert!(redirect_target(&secure, "https://cdn.example/asset").is_ok());

    // Network path references also undergo an authority check at the source. Empty userinfo values cannot be discarded after joining the network.
    for location in [
        "//@host/path",
        "//:@host/path",
        "///host/path",
        "//host\\path",
    ] {
        assert!(redirect_target(&secure, location).is_err(), "{location}");
    }
    // Normal relative paths, paths/queries with @ symbols, and secure network path references must remain accessible.
    assert_eq!(
        redirect_target(&secure, "//cdn.example/asset")
            .expect("network path reference")
            .as_str(),
        "https://cdn.example/asset"
    );
    assert_eq!(
        redirect_target(&secure, "/@user/asset")
            .expect("path with at sign")
            .as_str(),
        "https://public.example/@user/asset"
    );
    assert_eq!(
        redirect_target(&secure, "?token=@value")
            .expect("query with at sign")
            .as_str(),
        "https://public.example/asset?token=@value"
    );
}

/// When the redirection status is valid but lacks information about the destination location, the request cannot be considered “successful”, and the current request will not continue.
#[tokio::test]
async fn redirect_without_location_is_rejected() {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("listener");
    let port = listener.local_addr().expect("address").port();
    let server = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.expect("accept");
        let _ = read_request_head(&mut stream).await;
        write_response(
            &mut stream,
            b"HTTP/1.1 302 Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
        )
        .await;
    });

    let mut session = AssetNetworkSession::system();
    let error = match session
        .get(
            &format!("http://127.0.0.1:{port}/start"),
            HeaderMap::new(),
            Instant::now() + SLOW_RUNNER_DEADLINE,
            &CancellationToken::new(),
        )
        .await
    {
        Ok(_) => panic!("redirect without Location must be rejected"),
        Err(error) => error,
    };
    assert!(matches!(error, AssetNetworkError::InvalidRedirect));
    server.await.expect("server");
}

/// Boundary rules for allowing access from the public network to private networks, as well as directions in which traffic can flow from private networks to the public network/backward.
#[test]
fn public_to_non_public_redirects_are_rejected() {
    assert!(matches!(
        authorize_redirect(AddressNature::Public, AddressNature::NonPublic),
        Err(AssetNetworkError::PolicyDenied(
            PolicyRejection::PublicToNonPublicRedirect
        ))
    ));
    assert!(authorize_redirect(AddressNature::NonPublic, AddressNature::Public).is_ok());
    assert!(authorize_redirect(AddressNature::NonPublic, AddressNature::NonPublic).is_ok());
    assert!(authorize_redirect(AddressNature::Public, AddressNature::Public).is_ok());
}

/// IPv6 targets that were previously misclassified as “Public” must be rejected during the
/// redirection to targets using the same scheme. They cannot use the HTTPS downgrade path; instead,
/// they must directly use HTTP to verify their address classification.
#[test]
fn public_to_misclassified_v6_ranges_is_rejected_as_non_public() {
    for target in [
        "::ffff:0:10.0.0.1",
        "::1:0:0:0:1",
        "fe00::1",
        "febf::1",
        "4000::1",
        "8000::1",
        "c000::1",
    ] {
        // First, confirm that the classification layer has marked the target as non-public network. Only then can we assert that the redirect authorization will be rejected.
        assert_eq!(
            classify_ip(parse_ip(target)),
            IpClass::NonPublic,
            "{target}"
        );
        let url = Url::parse(&format!("http://[{target}]/asset")).expect("target url");
        let info = host_info(&url).expect("host info");
        let pinned =
            classify_resolved(&[SocketAddr::new(info_id_ip(&info), 80)]).expect("resolved address");
        assert_eq!(pinned.nature, AddressNature::NonPublic, "{target}");
        assert!(matches!(
            authorize_redirect(AddressNature::Public, pinned.nature),
            Err(AssetNetworkError::PolicyDenied(
                PolicyRejection::PublicToNonPublicRedirect
            ))
        ));
    }
}

/// Extract the IP address from HostInfo. This is for testing purposes; domain names do not directly correspond to IP addresses.
fn info_id_ip(info: &HostInfo) -> IpAddr {
    match &info.id {
        HostId::Ip(ip) => *ip,
        HostId::Domain(domain) => panic!("unexpected domain host: {domain}"),
    }
}

/// Two types of mixed DNS scenarios: combinations of IPv4 public/private network addresses, along with those IPv6 addresses that are not covered by any other networks. All such addresses must be rejected.
#[tokio::test]
async fn mixed_dns_including_misclassified_v6_ranges_is_rejected() {
    for (host, answers) in [
        (
            "mixed-v4.test",
            vec![parse_ip("127.0.0.1"), parse_ip("8.8.8.8")],
        ),
        (
            "mixed-v6.test",
            vec![parse_ip("2606:4700::1"), parse_ip("::ffff:0:10.0.0.1")],
        ),
        (
            "mixed-reserved.test",
            vec![parse_ip("2606:4700::1"), parse_ip("4000::1")],
        ),
    ] {
        let resolver = CountingResolver::new(vec![(host, answers)]);
        let mut session = AssetNetworkSession::new(NetworkPolicy::new(resolver.clone()));
        let error = match session
            .get(
                &format!("http://{host}:9/asset"),
                HeaderMap::new(),
                Instant::now() + SLOW_RUNNER_DEADLINE,
                &CancellationToken::new(),
            )
            .await
        {
            Ok(_) => panic!("mixed DNS on {host} must be rejected"),
            Err(error) => error,
        };
        assert!(
            matches!(
                error,
                AssetNetworkError::PolicyDenied(PolicyRejection::MixedDns)
            ),
            "{host}"
        );
        assert_eq!(
            resolver.calls.load(Ordering::SeqCst),
            1,
            "{host} must resolve exactly once"
        );
    }
}

/// Same-origin redirects still retain the Authorization/Cookie and Range/If-Range headers, but never include the Referer header.
#[tokio::test]
async fn same_origin_redirect_keeps_authorization_cookie_and_range() {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("listener");
    let port = listener.local_addr().expect("address").port();
    let server = tokio::spawn(async move {
        let (mut first, _) = listener.accept().await.expect("accept");
        let head = read_request_head(&mut first).await.to_ascii_lowercase();
        assert!(head.contains("range: bytes=2-"), "{head}");
        assert!(head.contains("if-range: \"v1\""), "{head}");
        assert!(head.contains("authorization: bearer secret"), "{head}");
        assert!(head.contains("cookie: session=secret"), "{head}");
        assert!(!head.contains("referer:"), "{head}");
        assert!(!head.contains("host: evil.example"), "{head}");
        write_response(
            &mut first,
            b"HTTP/1.1 302 Found\r\nLocation: /final\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
        )
        .await;

        let (mut second, _) = listener.accept().await.expect("accept");
        let head = read_request_head(&mut second).await.to_ascii_lowercase();
        assert!(head.contains("range: bytes=2-"), "{head}");
        assert!(head.contains("if-range: \"v1\""), "{head}");
        assert!(head.contains("authorization: bearer secret"), "{head}");
        assert!(head.contains("cookie: session=secret"), "{head}");
        write_response(
            &mut second,
            b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok",
        )
        .await;
    });

    let mut headers = HeaderMap::new();
    headers.insert(RANGE, HeaderValue::from_static("bytes=2-"));
    headers.insert(IF_RANGE, HeaderValue::from_static("\"v1\""));
    headers.insert(AUTHORIZATION, HeaderValue::from_static("Bearer secret"));
    headers.insert(COOKIE, HeaderValue::from_static("session=secret"));
    headers.insert(
        REFERER,
        HeaderValue::from_static("http://origin/secret?token=x"),
    );
    headers.insert(HOST, HeaderValue::from_static("evil.example"));

    let mut session = AssetNetworkSession::system();
    let mut response = session
        .get(
            &format!("http://127.0.0.1:{port}/start"),
            headers,
            Instant::now() + SLOW_RUNNER_DEADLINE,
            &CancellationToken::new(),
        )
        .await
        .expect("same-origin redirect");
    let chunk = response.chunk().await.unwrap().unwrap();
    assert_eq!(&chunk[..], &b"ok"[..]);
    server.await.expect("server");
}

/// Cross-origin requests only allow the transmission of secure headers. Fields such as Authorization/Cookie/Referer and proxy credentials must be cleared.
#[tokio::test]
async fn cross_origin_redirect_strips_credentials_but_keeps_range() {
    let target = TcpListener::bind("127.0.0.1:0").await.expect("target");
    let target_port = target.local_addr().expect("address").port();
    let target_server = tokio::spawn(async move {
        let (mut stream, _) = target.accept().await.expect("accept");
        let head = read_request_head(&mut stream).await.to_ascii_lowercase();
        assert!(head.contains("range: bytes=2-"), "{head}");
        assert!(head.contains("if-range: \"v1\""), "{head}");
        let expected_host = format!("host: 127.0.0.1:{target_port}");
        assert!(head.contains(expected_host.as_str()), "{head}");
        assert!(!head.contains("authorization:"), "{head}");
        assert!(!head.contains("cookie:"), "{head}");
        assert!(!head.contains("referer:"), "{head}");
        assert!(!head.contains("proxy-authorization:"), "{head}");
        write_response(
            &mut stream,
            b"HTTP/1.1 200 OK\r\nContent-Length: 1\r\nConnection: close\r\n\r\nz",
        )
        .await;
    });

    let origin = TcpListener::bind("127.0.0.1:0").await.expect("origin");
    let origin_port = origin.local_addr().expect("address").port();
    let redirect_server = tokio::spawn(async move {
        let (mut stream, _) = origin.accept().await.expect("accept");
        let head = read_request_head(&mut stream).await.to_ascii_lowercase();
        assert!(head.contains("authorization: bearer secret"), "{head}");
        assert!(head.contains("cookie: session=secret"), "{head}");
        let response = format!(
            "HTTP/1.1 302 Found\r\nLocation: http://127.0.0.1:{target_port}/final\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
        );
        write_response(&mut stream, response.as_bytes()).await;
    });

    let mut headers = HeaderMap::new();
    headers.insert(RANGE, HeaderValue::from_static("bytes=2-"));
    headers.insert(IF_RANGE, HeaderValue::from_static("\"v1\""));
    headers.insert(AUTHORIZATION, HeaderValue::from_static("Bearer secret"));
    headers.insert(COOKIE, HeaderValue::from_static("session=secret"));
    headers.insert(
        REFERER,
        HeaderValue::from_static("http://origin/secret?token=x"),
    );
    headers.insert(
        PROXY_AUTHORIZATION,
        HeaderValue::from_static("Basic secret"),
    );

    let mut session = AssetNetworkSession::system();
    let mut response = session
        .get(
            &format!("http://127.0.0.1:{origin_port}/start"),
            headers,
            Instant::now() + SLOW_RUNNER_DEADLINE,
            &CancellationToken::new(),
        )
        .await
        .expect("cross-origin redirect");
    let chunk = response.chunk().await.unwrap().unwrap();
    assert_eq!(&chunk[..], &b"z"[..]);

    redirect_server.await.expect("redirect server");
    target_server.await.expect("target server");
}

/// Since the IP literals are not covered by the Request Resolver, any addresses that are prohibited must be rejected by this module before the request can be processed.
#[tokio::test]
async fn prohibited_ip_literal_targets_are_rejected_without_connecting() {
    for (url, expected) in [
        (
            "http://224.0.0.1:9/asset",
            PolicyRejection::MulticastAddress,
        ),
        (
            "http://0.0.0.0:9/asset",
            PolicyRejection::UnspecifiedAddress,
        ),
        (
            "http://255.255.255.255:9/asset",
            PolicyRejection::BroadcastAddress,
        ),
        ("http://[::]:9/asset", PolicyRejection::UnspecifiedAddress),
    ] {
        let mut session = AssetNetworkSession::system();
        let error = match session
            .get(
                url,
                HeaderMap::new(),
                Instant::now() + Duration::from_secs(1),
                &CancellationToken::new(),
            )
            .await
        {
            Ok(_) => panic!("prohibited literal {url} must be rejected"),
            Err(error) => error,
        };
        assert!(
            matches!(error, AssetNetworkError::PolicyDenied(reason) if reason == expected),
            "{url}"
        );
    }
}

/// DNS waits for responses to both the cancel and absolute expiration times. It cannot establish a connection first before checking the conditions.
#[tokio::test]
async fn dns_wait_observes_cancellation_and_absolute_deadline() {
    let mut session = AssetNetworkSession::new(NetworkPolicy::new(Arc::new(PendingResolver)));
    let error = match session
        .get(
            "http://pending.test/asset",
            HeaderMap::new(),
            Instant::now() + Duration::from_millis(100),
            &CancellationToken::new(),
        )
        .await
    {
        Ok(_) => panic!("deadline must expire during DNS"),
        Err(error) => error,
    };
    assert!(matches!(error, AssetNetworkError::Timeout));

    let mut session = AssetNetworkSession::new(NetworkPolicy::new(Arc::new(PendingResolver)));
    let cancellation = CancellationToken::new();
    let cancel = cancellation.clone();
    let canceller = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(30)).await;
        cancel.cancel();
    });
    let error = match session
        .get(
            "http://pending.test/asset",
            HeaderMap::new(),
            Instant::now() + SLOW_RUNNER_DEADLINE,
            &cancellation,
        )
        .await
    {
        Ok(_) => panic!("cancellation must stop DNS wait"),
        Err(error) => error,
    };
    assert!(matches!(error, AssetNetworkError::Cancelled));
    canceller.await.expect("canceller");
}

/// Even if the response headers have been returned, but the body still hasn’t been completed, it must still be subject to the same absolute deadline constraint.
#[tokio::test]
async fn body_read_observes_absolute_deadline() {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("listener");
    let port = listener.local_addr().expect("address").port();
    let server = serve_stalled_body(listener);

    let mut session = AssetNetworkSession::system();
    // The relaxed budget only provides enough resources for the macOS slow runner to establish
    // loopback connections and read response headers. The verified semantics still require the body
    // to be read within the same absolute time limit, rather than relaxing the timeout judgment.
    let mut response = session
        .get(
            &format!("http://127.0.0.1:{port}/stalled"),
            HeaderMap::new(),
            Instant::now() + SLOW_RUNNER_DEADLINE,
            &CancellationToken::new(),
        )
        .await
        .expect("headers");
    let chunk = response.chunk().await.unwrap().unwrap();
    assert_eq!(&chunk[..], &b"abc"[..]);
    let error = match response.chunk().await {
        Ok(_) => panic!("body deadline must expire"),
        Err(error) => error,
    };
    assert_eq!(error.kind(), AssetNetworkErrorKind::Timeout);
    assert!(matches!(error, AssetNetworkError::Timeout));

    drop(response);
    tokio::time::timeout(Duration::from_secs(2), server)
        .await
        .expect("server must observe closed connection")
        .expect("server");
}

/// The cancellation must take effect immediately during the body reading wait period. The connection should be closed instead of continuing to buffer data.
#[tokio::test]
async fn body_read_observes_cancellation() {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("listener");
    let port = listener.local_addr().expect("address").port();
    let server = serve_stalled_body(listener);

    let cancellation = CancellationToken::new();
    let mut session = AssetNetworkSession::system();
    let mut response = session
        .get(
            &format!("http://127.0.0.1:{port}/stalled"),
            HeaderMap::new(),
            Instant::now() + SLOW_RUNNER_DEADLINE,
            &cancellation,
        )
        .await
        .expect("headers");
    let chunk = response.chunk().await.unwrap().unwrap();
    assert_eq!(&chunk[..], &b"abc"[..]);

    let cancel = cancellation.clone();
    let canceller = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(30)).await;
        cancel.cancel();
    });
    let error = match response.chunk().await {
        Ok(_) => panic!("body cancellation must stop reads"),
        Err(error) => error,
    };
    assert!(matches!(error, AssetNetworkError::Cancelled));
    canceller.await.expect("canceller");

    drop(response);
    tokio::time::timeout(Duration::from_secs(2), server)
        .await
        .expect("server must observe closed connection")
        .expect("server");
}

/// When the network error is converted into an application error, it is necessary to retain information such as cancel, timeout, and policy boundaries, so that the downloader can use this information directly in the future.
#[test]
fn network_errors_map_to_stable_application_codes() {
    let cases = [
        (
            AssetNetworkError::InvalidUrl(UrlRejection::Malformed),
            PublicErrorCode::Invalid,
        ),
        (
            AssetNetworkError::PolicyDenied(PolicyRejection::MixedDns),
            PublicErrorCode::Invalid,
        ),
        (AssetNetworkError::RedirectLimit, PublicErrorCode::Invalid),
        (AssetNetworkError::Timeout, PublicErrorCode::Timeout),
        (AssetNetworkError::Cancelled, PublicErrorCode::Cancelled),
        (
            AssetNetworkError::Resolve {
                source: io::Error::new(io::ErrorKind::NotFound, "missing"),
            },
            PublicErrorCode::Infrastructure,
        ),
    ];
    for (error, expected) in cases {
        assert_eq!(error.into_app_error().public_code(), expected);
    }
}

/// Transmission errors only reveal fixed strings of text, and cannot retrieve the query token carried in the error message and send it back to the upper level.
#[tokio::test]
async fn transport_errors_do_not_expose_query_tokens() {
    let mut session = AssetNetworkSession::system();
    let error = match session
        .get(
            "http://127.0.0.1:1/asset?token=topsecret",
            HeaderMap::new(),
            Instant::now() + Duration::from_secs(2),
            &CancellationToken::new(),
        )
        .await
    {
        Ok(_) => panic!("connection to port 1 unexpectedly succeeded"),
        Err(error) => error,
    };
    let rendered = format!("{error:?} {error}");
    assert!(!rendered.contains("topsecret"), "{rendered}");
    assert!(!rendered.contains("token="), "{rendered}");
    let mut source: Option<&(dyn std::error::Error + 'static)> = Some(&error);
    while let Some(current) = source {
        let rendered = format!("{current}");
        assert!(!rendered.contains("topsecret"), "{rendered}");
        assert!(!rendered.contains("token="), "{rendered}");
        source = std::error::Error::source(current);
    }
}

/// When the `connect_timeout` in the connection phase expires, but there is still some time left
/// until the absolute deadline, the error must be a retryable transmission error. It should not be
/// misreported as a timeout for the entire download process during a single attempt.
///
/// Source of certainty: After the server accepts the TCP connection, it suspends the TLS handshake.
/// `connect_timeout` covers the entire connection establishment process (the `with_timeout` packets
/// in reqwest connect.rs encapsulate the calls made by the connector). Therefore, the 300ms
/// connection timeout will inevitably expire before the 10-second deadline. HTTPS response headers
/// will never be returned; any errors must occur during the connection phase. There is no ambiguity
/// regarding the category to which these errors belong.
#[tokio::test]
async fn connect_phase_timeout_is_a_retryable_transport_error() {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("listener");
    let address = listener.local_addr().expect("address");
    let server = serve_stalled_tls_handshake(listener);

    let mut session = AssetNetworkSession::new(NetworkPolicy::with_connect_timeout(
        Arc::new(SingleAddressResolver {
            address: SocketAddr::new(address.ip(), address.port()),
        }),
        Duration::from_millis(300),
    ));
    let error = match session
        .get(
            &format!("https://stalled-tls.test:{}/asset", address.port()),
            HeaderMap::new(),
            Instant::now() + Duration::from_secs(10),
            &CancellationToken::new(),
        )
        .await
    {
        Ok(_) => panic!("stalled TLS handshake must hit connect timeout"),
        Err(error) => error,
    };

    let AssetNetworkError::Transport { retryable, .. } = &error else {
        panic!("connect timeout must map to Transport, got {error:?}");
    };
    assert_eq!(error.kind(), AssetNetworkErrorKind::Transport);
    assert!(retryable, "connect-phase timeout must remain retryable");
    assert!(error.is_retryable());

    server.abort();
    let _ = server.await;
}

/// When the absolute deadline occurs before the connection phase is exhausted, the Timeout of
/// `with_control` must be prioritized and passed up to higher levels. It cannot be overridden by
/// subsequent request timeouts. This represents the boundary between the cancel/cancellation time
/// and the budget for a single attempt.
///
/// Using the same TLS stalemate server: The deadline of 100ms is much shorter than the 5-second
/// connect_timeout. Therefore, the biased select mechanism will definitely trigger first.
#[tokio::test]
async fn absolute_deadline_still_wins_over_connect_phase() {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("listener");
    let address = listener.local_addr().expect("address");
    let server = serve_stalled_tls_handshake(listener);

    let mut session = AssetNetworkSession::new(NetworkPolicy::with_connect_timeout(
        Arc::new(SingleAddressResolver {
            address: SocketAddr::new(address.ip(), address.port()),
        }),
        Duration::from_secs(5),
    ));
    let error = match session
        .get(
            &format!("https://stalled-tls.test:{}/asset", address.port()),
            HeaderMap::new(),
            Instant::now() + Duration::from_millis(100),
            &CancellationToken::new(),
        )
        .await
    {
        Ok(_) => panic!("expired deadline must surface as Timeout"),
        Err(error) => error,
    };

    assert_eq!(error.kind(), AssetNetworkErrorKind::Timeout);
    assert!(matches!(error, AssetNetworkError::Timeout));
    assert!(
        !error.is_retryable(),
        "deadline exhaustion is not retryable"
    );

    server.abort();
    let _ = server.await;
}

/// It returns a resolver that only responds to a single fixed address. This allows the TLS test to
/// assign the loopback address to any domain name, ensuring that the path matches that of the
/// production `resolve_to_addrs` pin. This prevents any real DNS queries from being triggered.
struct SingleAddressResolver {
    address: SocketAddr,
}

#[async_trait]
impl AssetAddressResolver for SingleAddressResolver {
    async fn resolve(&self, _host: &str, port: u16) -> io::Result<Vec<SocketAddr>> {
        Ok(vec![SocketAddr::new(self.address.ip(), port)])
    }
}
