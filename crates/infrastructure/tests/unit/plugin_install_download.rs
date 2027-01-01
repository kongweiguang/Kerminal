//! Local transmission with recoverable downloads, secure network boundaries, and proactive cancellation will be restored.
//!
//! All use cases only connect to the temporarily launched server at 127.0.0.1, without accessing
//! the internet. Real public network/TLS, proxy environments, and cross-platform DNS behaviors
//! still require separate verification and cannot be inferred from the results of this document.
//! The timeout path is verified by injecting a short deadline through `download_until`, without
//! waiting for actual download operations to occur.
//!
//! The completion of transmission does not mean the integrity has been confirmed: The size and
//! SHA-256 hash will be verified by the installer at the end. This file only proves the contract at
//! the transmission layer (continuation determination, cancellation, policies, maximum retries, and
//! timing of persistence to disk).
//!
//! @author kongweiguang

use kerminal_application::{
    AppError, PublicErrorCode,
    extensions::{CatalogAsset, InstallProgress},
};
use kerminal_plugin_protocol::Platform;
use std::{
    pin::Pin,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    sync::{oneshot, watch},
};
use tokio_util::sync::CancellationToken;

use super::{
    EtagPresence, StagingCreate, await_sync_then_verify, classify_etag, download, download_until,
    drain_inflight, guard_staging_side_effect, open_verified_staging, sync_verified_complete,
};
use reqwest::header::{ETAG, HeaderMap, HeaderValue};

/// Injecting a slow runner margin for the deadline: Thread scheduling on the CI may pause by dozens
/// to hundreds of milliseconds. A 50ms window will expire before the use case assertion states that
/// “the deadline has not yet expired”, leading to misjudgment of the actual timeout path as
/// environmental jitter. These use cases then explicitly sleep until the deadline, only increasing
/// the waiting time limit without changing the assertion that “a timeout must be reported after
/// expiration”.
const INJECTED_DEADLINE_SLACK: Duration = Duration::from_secs(1);

/// According to the syntax defined in RFC 9110, the triple classification of `classify_etag` can be determined directly.
///
/// Regression, comma-containing values, and obs-text values are all considered strong anchors. Weak
/// values, internal quotation marks, long-tail values, and non-quotation mark values cannot be
/// considered strong anchors either. The reasons for each decision are clearly stated to prevent
/// misjudgment of commas or obs-text as illegal anchors during regression testing. The
/// implementation is placed within this test file, and the source code is referenced through the
/// `#[path]` sub-module. This ensures that private functions remain accessible while the source
/// code is not inline with the test body.
fn single(value: &[u8]) -> HeaderValue {
    HeaderValue::from_bytes(value).expect("header value")
}

/// Lock `classify_etag` to the contract for these three types of error-prone forms, preventing the judgment criteria from drifting back.
///
/// The "weak" value must remain under the category Suspicious:`W/"…"`. If misclassified as a
/// "strong" value, it will be treated as an If-Range anchor point. The server then uses this value
/// to determine the version, resulting in the transmission of the file with a weak verification
/// method. This has indeed happened in this task. The comma should be placed in the "Strong"
/// category, with the tag etagc having a byte range that includes 0x2C. `"a,b"` is a valid strong
/// value. If the request is rejected incorrectly, the available anchors will be used to re-download
/// the entire package. The obs-text should also be placed in the "Strong" category, with the
/// classification based on `HeaderValue::as_bytes` rather than `to_str`. Valid non-UTF-8 tags
/// cannot be rejected due to incorrect validation rules. All other possible states (internal
/// quotes, repeated headers, non-quoted characters, unclosed tags) are also considered as anchors.
/// This ensures that both the 200 response and the 206 response follow the same standards.
#[test]
fn classify_etag_follows_rfc_9110_entity_tag_syntax() {
    let strong = |value: &[u8]| {
        let mut headers = HeaderMap::new();
        headers.insert(ETAG, single(value));
        assert!(
            matches!(classify_etag(&headers), EtagPresence::Strong(_)),
            "{value:?} must be a strong etag"
        );
    };
    let suspicious = |headers: HeaderMap, why: &str| {
        assert!(
            matches!(classify_etag(&headers), EtagPresence::Suspicious),
            "{why} must be suspicious"
        );
    };
    // Basic strength values.
    strong(b"\"v1\"");
    // eTagC allows commas as separators. Values like “a,b” are valid strong values, and should not be rejected due to a comma being used incorrectly.
    strong(b"\"a,b\"");
    // obs-text (0x80..0xFF) is valid in etagc; the original bytes of HeaderValue must be allowed to
    // pass through, without any constraints related to UTF-8 encoding.
    strong(b"\"\xE4\xB8\xAD\"");
    // Empty quotation marks are still considered valid strong values.
    strong(b"\"\"");
    // The weak value is not a strong verification value; it must never be included in the If-Range.
    let mut weak = HeaderMap::new();
    weak.insert(ETAG, single(b"W/\"weak\""));
    suspicious(weak, "weak etag");
    // Inside DQUOTE makes “a” and “b” become invalid. Commas are valid, but quotes are not allowed.
    let mut internal_quote = HeaderMap::new();
    internal_quote.insert(ETAG, single(b"\"a\",\"b\""));
    suspicious(internal_quote, "internal dquote");
    // The repetition of the head element has no clear meaning.
    let mut duplicated = HeaderMap::new();
    duplicated.insert(ETAG, single(b"\"v1\""));
    duplicated.append(ETAG, single(b"\"v1\""));
    suspicious(duplicated, "duplicate headers");
    // Non-quoted forms and unclosed quotation marks.
    let mut unquoted = HeaderMap::new();
    unquoted.insert(ETAG, single(b"v1"));
    suspicious(unquoted, "unquoted");
    let mut unclosed = HeaderMap::new();
    unclosed.insert(ETAG, single(b"\"v1"));
    suspicious(unclosed, "unclosed quote");
}

/// When the ETag header is absent, it relies on status code 206 to determine whether the request should be processed.
#[test]
fn classify_etag_reports_absent_for_missing_header() {
    let headers = HeaderMap::new();
    assert!(matches!(classify_etag(&headers), EtagPresence::Absent));
}

/// Read until the end of the request headers and convert all characters to lowercase. This makes it easier to use assertion methods with Range/If-Range. The body is not within the testing scope.
async fn read_request_head(stream: &mut TcpStream) -> String {
    let mut request = [0u8; 4096];
    let mut read = 0;
    while !request[..read].ends_with(b"\r\n\r\n") {
        let count = stream.read(&mut request[read..]).await.expect("request");
        assert!(count > 0 && read + count < request.len());
        read += count;
    }
    String::from_utf8_lossy(&request[..read]).to_ascii_lowercase()
}

/// Accept connections with a timeout setting; a timeout indicates that the client no longer
/// initiates requests, and the server's tasks naturally end accordingly. This allows for assertions
/// such as "policy-based rejection without retrying" or "maximum retries of four" to be implemented
/// using the number of connections.
async fn accept_before(listener: &TcpListener, timeout: Duration) -> Option<TcpStream> {
    match tokio::time::timeout(timeout, listener.accept()).await {
        Ok(Ok((stream, _))) => Some(stream),
        _ => None,
    }
}

/// Assemble the minimum asset entries to avoid repeating irrelevant fields for each use case.
fn asset(url: String, size: u64) -> CatalogAsset {
    CatalogAsset {
        platform: Platform::Any,
        url,
        size,
        sha256: "0".repeat(64),
    }
}

/// Assets whose directories have been verified for signatures can come from the local network or loopback networks. Even when the old verification flag is set to “false”, the assets still must be downloadable.
///
/// Asset authorization has been completed in the signed directory. The downloader cannot use the
/// old allowlist to reject the initial source again. The actual network boundary is determined by
/// the shared session before the request, which categorizes URLs, DNS, and addresses.
#[tokio::test]
async fn signed_loopback_asset_downloads_without_acceptance_switch() {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("listener");
    let address = listener.local_addr().expect("address");
    let server = tokio::spawn(async move {
        let mut stream = listener.accept().await.expect("accept").0;
        read_request_head(&mut stream).await;
        stream
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 3\r\nConnection: close\r\n\r\nlan")
            .await
            .expect("response");
    });
    let root = tempfile::tempdir().expect("temporary root");
    let path = root.path().join("download");
    let (progress, _) = watch::channel(InstallProgress::Preparing);
    download(
        &asset(format!("http://{address}/plugin"), 3),
        &path,
        false,
        &progress,
        &CancellationToken::new(),
    )
    .await
    .expect("signed loopback asset");
    server.await.expect("server");
    assert_eq!(std::fs::read(path).expect("download bytes"), b"lan");
}

/// Policy-based rejections must occur before any network connections are established. URLs that are not of the HTTP(S) format, or those with the `userinfo` parameter, cannot be retried and ignored.
#[tokio::test]
async fn unsupported_or_credential_urls_are_rejected_before_connecting() {
    let root = tempfile::tempdir().expect("temporary root");
    let path = root.path().join("download");
    let (progress, _) = watch::channel(InstallProgress::Preparing);
    for url in [
        "ftp://127.0.0.1/plugin".to_owned(),
        "http://user:pass@127.0.0.1/plugin".to_owned(),
    ] {
        let error = download(
            &asset(url, 3),
            &path,
            true,
            &progress,
            &CancellationToken::new(),
        )
        .await
        .expect_err("invalid asset url");
        assert_eq!(error.public_code(), PublicErrorCode::Invalid);
        assert!(!path.exists(), "policy rejection must not create staging");
    }
}

/// Actual redirection requires per-hop authorization through the shared session. The final response is still written to the same temporary file.
#[tokio::test]
async fn follows_authorized_redirect_to_signed_asset() {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("listener");
    let address = listener.local_addr().expect("address");
    let server = tokio::spawn(async move {
        for index in 0..2 {
            let mut stream = listener.accept().await.expect("accept").0;
            let request = read_request_head(&mut stream).await;
            if index == 0 {
                assert!(request.starts_with("get /plugin "), "{request}");
                stream
                    .write_all(
                        b"HTTP/1.1 302 Found\r\nLocation: /mirror\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                    )
                    .await
                    .expect("redirect");
            } else {
                assert!(request.starts_with("get /mirror "), "{request}");
                stream
                    .write_all(
                        b"HTTP/1.1 200 OK\r\nContent-Length: 3\r\nConnection: close\r\n\r\ncdn",
                    )
                    .await
                    .expect("redirected body");
            }
        }
    });
    let root = tempfile::tempdir().expect("temporary root");
    let path = root.path().join("download");
    let (progress, _) = watch::channel(InstallProgress::Preparing);
    download(
        &asset(format!("http://{address}/plugin"), 3),
        &path,
        false,
        &progress,
        &CancellationToken::new(),
    )
    .await
    .expect("redirected download");
    server.await.expect("server");
    assert_eq!(std::fs::read(path).expect("download bytes"), b"cdn");
}

/// When redirecting to multicast or other prohibited targets, the process should be terminated directly by the policy. It cannot be treated as a retry for transmission jitter or a continuation of the connection.
#[tokio::test]
async fn prohibited_redirect_target_is_rejected_without_retry() {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("listener");
    let address = listener.local_addr().expect("address");
    let requests = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&requests);
    let server = tokio::spawn(async move {
        // The policy rejection occurs before the second hop connection, so only the first hop
        // request can be observed. The first-hop window serves as a margin for environmental
        // preparation: on slow runners, the time it takes for the client to complete URL
        // verification, pinning, and other processes may exceed 500ms. A too-short window can lead
        // to connection errors being misdiagnosed as policy rejections, turning use cases into
        // environmental fluctuations. Here, only the waiting time is relaxed. The guarantee of “no
        // retry for policy rejections” remains ensured by the number of requests, without any
        // consideration of timeout semantics.
        while let Some(mut stream) = accept_before(&listener, Duration::from_secs(5)).await {
            counter.fetch_add(1, Ordering::SeqCst);
            read_request_head(&mut stream).await;
            stream
                .write_all(
                    b"HTTP/1.1 302 Found\r\nLocation: http://224.0.0.1:9/asset\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                )
                .await
                .expect("redirect");
        }
    });
    let root = tempfile::tempdir().expect("temporary root");
    let path = root.path().join("download");
    let (progress, _) = watch::channel(InstallProgress::Preparing);
    let error = download(
        &asset(format!("http://{address}/plugin"), 3),
        &path,
        true,
        &progress,
        &CancellationToken::new(),
    )
    .await
    .expect_err("prohibited redirect");
    assert_eq!(error.public_code(), PublicErrorCode::Invalid);
    server.await.expect("server");
    assert_eq!(
        requests.load(Ordering::SeqCst),
        1,
        "policy rejection must not be retried"
    );
    assert!(!path.exists(), "policy rejection must not create staging");
}

/// The directory size represents a hard limit: any request whose declaration length exceeds the maximum allowed for the directory size will be rejected before even attempting to be read.
#[tokio::test]
async fn oversized_content_length_is_rejected_before_body_write() {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("listener");
    let address = listener.local_addr().expect("address");
    let server = tokio::spawn(async move {
        let mut stream = listener.accept().await.expect("accept").0;
        read_request_head(&mut stream).await;
        stream
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 9\r\nConnection: close\r\n\r\n")
            .await
            .expect("headers");
    });
    let root = tempfile::tempdir().expect("temporary root");
    let path = root.path().join("download");
    let (progress, _) = watch::channel(InstallProgress::Preparing);
    let error = download(
        &asset(format!("http://{address}/plugin"), 3),
        &path,
        true,
        &progress,
        &CancellationToken::new(),
    )
    .await
    .expect_err("oversized response");
    assert_eq!(error.public_code(), PublicErrorCode::Invalid);
    server.await.expect("server");
}

/// During the continuation of the transfer, it was detected that the ETag has changed on the server. Therefore, the new data cannot be appended after the old data.
#[tokio::test]
async fn changed_etag_on_resume_is_rejected() {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("listener");
    let address = listener.local_addr().expect("address");
    let requests = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&requests);
    let server = tokio::spawn(async move {
        while counter.load(Ordering::SeqCst) < 2 {
            let Some(mut stream) = accept_before(&listener, Duration::from_secs(2)).await else {
                break;
            };
            let index = counter.fetch_add(1, Ordering::SeqCst);
            let request = read_request_head(&mut stream).await;
            if index == 0 {
                stream
                    .write_all(
                        b"HTTP/1.1 200 OK\r\nContent-Length: 6\r\nETag: \"v1\"\r\nConnection: close\r\n\r\nabc",
                    )
                    .await
                    .expect("first response");
            } else {
                assert!(request.contains("if-range: \"v1\""), "{request}");
                // The client may disconnect immediately after reading the response header due to an
                // mismatch in the ETag. Therefore, a write-back failure is not considered a test
                // failure here. The assertion point is the error returned by the client and the
                // number of requests made.
                let _ = stream
                    .write_all(
                        b"HTTP/1.1 206 Partial Content\r\nContent-Length: 3\r\nContent-Range: bytes 3-5/6\r\nETag: \"v2\"\r\nConnection: close\r\n\r\ndef",
                    )
                    .await;
            }
        }
    });
    let root = tempfile::tempdir().expect("temporary root");
    let path = root.path().join("download");
    let (progress, _) = watch::channel(InstallProgress::Preparing);
    let error = download(
        &asset(format!("http://{address}/plugin"), 6),
        &path,
        true,
        &progress,
        &CancellationToken::new(),
    )
    .await
    .expect_err("changed etag");
    assert_eq!(error.public_code(), PublicErrorCode::Invalid);
    server.await.expect("server");
    assert_eq!(
        requests.load(Ordering::SeqCst),
        2,
        "must stop after the mismatch"
    );
    assert_eq!(std::fs::read(path).expect("partial bytes"), b"abc");
}

/// When there is no strong ETag, a Range request cannot be sent. After an interruption, the entire package must be re-downloaded. Old versions cannot be concatenated with other versions’ prefixes.
#[tokio::test]
async fn resume_without_strong_etag_refetches_whole_resource() {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("listener");
    let address = listener.local_addr().expect("address");
    let requests = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&requests);
    let server = tokio::spawn(async move {
        while counter.load(Ordering::SeqCst) < 2 {
            let Some(mut stream) = accept_before(&listener, Duration::from_secs(2)).await else {
                break;
            };
            let index = counter.fetch_add(1, Ordering::SeqCst);
            let request = read_request_head(&mut stream).await;
            if index == 0 {
                // The first response does not include any ETags, and the data is truncated before reaching the declared length.
                stream
                    .write_all(
                        b"HTTP/1.1 200 OK\r\nContent-Length: 6\r\nConnection: close\r\n\r\nabc",
                    )
                    .await
                    .expect("truncated response");
            } else {
                // Continued requests must not include a Range/If-Range header. Otherwise, the old prefix might belong to another version.
                assert!(!request.contains("range:"), "{request}");
                assert!(!request.contains("if-range:"), "{request}");
                stream
                    .write_all(
                        b"HTTP/1.1 200 OK\r\nContent-Length: 6\r\nConnection: close\r\n\r\nxyzdef",
                    )
                    .await
                    .expect("full refetch");
            }
        }
    });
    let root = tempfile::tempdir().expect("temporary root");
    let path = root.path().join("download");
    let (progress, _) = watch::channel(InstallProgress::Preparing);
    download(
        &asset(format!("http://{address}/plugin"), 6),
        &path,
        true,
        &progress,
        &CancellationToken::new(),
    )
    .await
    .expect("full refetch must succeed");
    server.await.expect("server");
    assert_eq!(
        requests.load(Ordering::SeqCst),
        2,
        "one truncated attempt plus one refetch"
    );
    assert_eq!(
        std::fs::read(path).expect("refetched bytes"),
        b"xyzdef",
        "stale prefix must be replaced, not appended to"
    );
}

/// When some files exist, but there is no valid ETag available for verification, it’s better to retrieve the data from scratch rather than using a Range request for unknown prefixes.
#[tokio::test]
async fn existing_partial_without_etag_refetches_from_zero() {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("listener");
    let address = listener.local_addr().expect("address");
    let server = tokio::spawn(async move {
        let mut stream = listener.accept().await.expect("accept").0;
        let request = read_request_head(&mut stream).await;
        assert!(!request.contains("range:"), "{request}");
        assert!(!request.contains("if-range:"), "{request}");
        stream
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 6\r\nConnection: close\r\n\r\nwhole!")
            .await
            .expect("response");
    });
    let root = tempfile::tempdir().expect("temporary root");
    let path = root.path().join("download");
    // Some files from the previous session remain unprocessed. There are no confirmed strong ETags for this download.
    std::fs::write(&path, b"old").expect("stale partial");
    let (progress, _) = watch::channel(InstallProgress::Preparing);
    download(
        &asset(format!("http://{address}/plugin"), 6),
        &path,
        true,
        &progress,
        &CancellationToken::new(),
    )
    .await
    .expect("refetch over stale partial");
    server.await.expect("server");
    assert_eq!(
        std::fs::read(path).expect("replaced bytes"),
        b"whole!",
        "unverifiable prefix must not survive as a suffix base"
    );
}

/// Mismatched or duplicate ETags cannot be used as a resume anchor point. After a 200 status code is returned, the entire package must be re-downloaded.
///
/// The single-head `"a","b"` (internal quotation marks) does not follow the valid strong value
/// syntax based on entity-tag byte grammar. Repeating the ETag header also lacks clarity in
/// semantics. If either of these conditions is allowed in the old implementation, the second
/// request will include an invalid If-Range header. The correct behavior should be consistent with
/// the anchorless path—that is, the second request should not include Range/If-Range headers, and
/// subsequent requests should successfully return a 200 status code without attempting to continue
/// the transfer from a suspected different version prefix.
#[tokio::test]
async fn malformed_or_duplicate_etag_anchor_does_not_send_range() {
    for (label, anchor) in [
        ("malformed internal quotes", "ETag: \"a\",\"b\"\r\n"),
        ("duplicate etag headers", "ETag: \"v1\"\r\nETag: \"v1\"\r\n"),
    ] {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("listener");
        let address = listener.local_addr().expect("address");
        let anchor = anchor.to_owned();
        let requests = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&requests);
        let server = tokio::spawn(async move {
            while counter.load(Ordering::SeqCst) < 2 {
                let Some(mut stream) = accept_before(&listener, Duration::from_secs(2)).await
                else {
                    break;
                };
                let index = counter.fetch_add(1, Ordering::SeqCst);
                let request = read_request_head(&mut stream).await;
                if index == 0 {
                    // The truncated response contains suspicious anchor points. The content is the same, but the version is different.
                    let response = format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: 6\r\n{anchor}Connection: close\r\n\r\nabc"
                    );
                    stream
                        .write_all(response.as_bytes())
                        .await
                        .expect("truncated response with suspicious anchor");
                } else {
                    assert!(!request.contains("range:"), "{label}: {request}");
                    assert!(!request.contains("if-range:"), "{label}: {request}");
                    stream
                        .write_all(
                            b"HTTP/1.1 200 OK\r\nContent-Length: 6\r\nETag: \"fresh\"\r\nConnection: close\r\n\r\nwhole!",
                        )
                        .await
                        .expect("clean full response");
                }
            }
        });
        let root = tempfile::tempdir().expect("temporary root");
        let path = root.path().join("download");
        let (progress, _) = watch::channel(InstallProgress::Preparing);
        let result = download(
            &asset(format!("http://{address}/plugin"), 6),
            &path,
            true,
            &progress,
            &CancellationToken::new(),
        )
        .await;
        assert!(
            result.is_ok(),
            "{label}: clean refetch must succeed, got {result:?}"
        );
        server.await.expect("server");
        assert_eq!(
            std::fs::read(&path).expect("refetched bytes"),
            b"whole!",
            "{label}: suspicious anchor must fall back to a full refetch"
        );
    }
}

/// Weak ETags (with the "W/" prefix) are not considered strong verification values. Even if such tags are encountered, it is not allowed to use the If-Range header for continued transmission.
#[tokio::test]
async fn weak_etag_is_not_used_for_conditional_resume() {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("listener");
    let address = listener.local_addr().expect("address");
    let requests = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&requests);
    let server = tokio::spawn(async move {
        while counter.load(Ordering::SeqCst) < 2 {
            let Some(mut stream) = accept_before(&listener, Duration::from_secs(2)).await else {
                break;
            };
            let index = counter.fetch_add(1, Ordering::SeqCst);
            let request = read_request_head(&mut stream).await;
            if index == 0 {
                stream
                    .write_all(
                        b"HTTP/1.1 200 OK\r\nContent-Length: 6\r\nETag: W/\"weak\"\r\nConnection: close\r\n\r\nabc",
                    )
                    .await
                    .expect("truncated response");
            } else {
                // Weak values cannot be used as anchors: Neither Range requests nor If-Range messages should be sent.
                assert!(!request.contains("range:"), "{request}");
                assert!(!request.contains("if-range:"), "{request}");
                stream
                    .write_all(
                        b"HTTP/1.1 200 OK\r\nContent-Length: 6\r\nConnection: close\r\n\r\nwhole!",
                    )
                    .await
                    .expect("full refetch");
            }
        }
    });
    let root = tempfile::tempdir().expect("temporary root");
    let path = root.path().join("download");
    let (progress, _) = watch::channel(InstallProgress::Preparing);
    download(
        &asset(format!("http://{address}/plugin"), 6),
        &path,
        true,
        &progress,
        &CancellationToken::new(),
    )
    .await
    .expect("weak etag must trigger full refetch");
    server.await.expect("server");
    assert_eq!(
        std::fs::read(path).expect("refetched bytes"),
        b"whole!",
        "weak etag must not validate the stale prefix"
    );
}

/// When there is a strong ETag, it’s necessary to include the Range and If-Range headers during the resumption of the transfer. The remaining bytes should be concatenated together to form a complete transfer.
#[tokio::test]
async fn interrupted_download_resumes_with_matching_range() {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("listener");
    let address = listener.local_addr().expect("address");
    let server = tokio::spawn(async move {
        for index in 0..2 {
            let mut stream = listener.accept().await.expect("accept").0;
            let request = read_request_head(&mut stream).await;
            if index == 0 {
                stream
                    .write_all(
                        b"HTTP/1.1 200 OK\r\nContent-Length: 6\r\nETag: \"test\"\r\nConnection: close\r\n\r\nabc",
                    )
                    .await
                    .expect("first response");
            } else {
                assert!(request.contains("range: bytes=3-"), "{request}");
                assert!(request.contains("if-range: \"test\""), "{request}");
                stream
                    .write_all(
                        b"HTTP/1.1 206 Partial Content\r\nContent-Length: 3\r\nContent-Range: bytes 3-5/6\r\nETag: \"test\"\r\nConnection: close\r\n\r\ndef",
                    )
                    .await
                    .expect("second response");
            }
        }
    });
    let root = tempfile::tempdir().expect("temporary root");
    let path = root.path().join("download");
    let (progress, receiver) = watch::channel(InstallProgress::Preparing);
    download(
        &asset(format!("http://{address}/plugin"), 6),
        &path,
        true,
        &progress,
        &CancellationToken::new(),
    )
    .await
    .expect("download");
    server.await.expect("server");
    assert_eq!(std::fs::read(path).expect("download bytes"), b"abcdef");
    assert_eq!(
        *receiver.borrow(),
        InstallProgress::Downloading {
            received: 6,
            total: 6
        }
    );
}

/// When the server responds to the continuation request with a 200 status code (which is a legitimate response), the old prefix must be overwritten entirely.
#[tokio::test]
async fn resume_answered_with_full_200_rewrites_from_zero() {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("listener");
    let address = listener.local_addr().expect("address");
    let server = tokio::spawn(async move {
        for index in 0..2 {
            let mut stream = listener.accept().await.expect("accept").0;
            let request = read_request_head(&mut stream).await;
            if index == 0 {
                stream
                    .write_all(
                        b"HTTP/1.1 200 OK\r\nContent-Length: 6\r\nETag: \"v1\"\r\nConnection: close\r\n\r\nabc",
                    )
                    .await
                    .expect("first response");
            } else {
                // The server returns a 200 status code for requests with the If-Range header. This
                // could indicate that the version has changed or that Range requests are not
                // supported currently. This is a legitimate response; the client must reissue the
                // request from scratch, rather than encountering an error.
                assert!(request.contains("range: bytes=3-"), "{request}");
                stream
                    .write_all(
                        b"HTTP/1.1 200 OK\r\nContent-Length: 6\r\nETag: \"v2\"\r\nConnection: close\r\n\r\nfresh!",
                    )
                    .await
                    .expect("full 200 response");
            }
        }
    });
    let root = tempfile::tempdir().expect("temporary root");
    let path = root.path().join("download");
    let (progress, _) = watch::channel(InstallProgress::Preparing);
    download(
        &asset(format!("http://{address}/plugin"), 6),
        &path,
        true,
        &progress,
        &CancellationToken::new(),
    )
    .await
    .expect("200 fallback must succeed");
    server.await.expect("server");
    assert_eq!(
        std::fs::read(path).expect("rewritten bytes"),
        b"fresh!",
        "200 answer must replace the stale prefix entirely"
    );
}

/// Requests with an unvalidated Range field must be rejected when returning the 206 status code.
/// Without proper protection against If-Range requests, there is no point in using prefixes as
/// semantic markers; therefore, any remaining ranges should not be combined with those that have
/// not been verified yet.
///
/// Note: This use case only covers the gate branch where "Range is not sent but 206 is received".
/// The verification of the Content-Range, total amount/range/ETag within 206 is handled by the
/// `resume_206_*` series, which covers these verifications one by one when the Range+If-Range is
/// actually sent.
#[tokio::test]
async fn unexpected_206_without_range_request_is_rejected() {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("listener");
    let address = listener.local_addr().expect("address");
    let requests = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&requests);
    let server = tokio::spawn(async move {
        while counter.load(Ordering::SeqCst) < 2 {
            let Some(mut stream) = accept_before(&listener, Duration::from_secs(2)).await else {
                break;
            };
            let index = counter.fetch_add(1, Ordering::SeqCst);
            let request = read_request_head(&mut stream).await;
            if index == 0 {
                // This is the first time that truncation has occurred, and there is no ETag information available. In the next round, the client will have to obtain the entire package again.
                stream
                    .write_all(
                        b"HTTP/1.1 200 OK\r\nContent-Length: 6\r\nConnection: close\r\n\r\nabc",
                    )
                    .await
                    .expect("truncated response");
            } else {
                // The client did not send a Range header; the server responded with status 206. The
                // Content-Range header is deliberately set to match the expected value, thereby
                // proving that the refusal comes from those who did not send a Range header at all,
                // rather than due to a mismatch in ranges.
                assert!(!request.contains("range:"), "{request}");
                stream
                    .write_all(
                        b"HTTP/1.1 206 Partial Content\r\nContent-Length: 3\r\nContent-Range: bytes 3-5/6\r\nConnection: close\r\n\r\ndef",
                    )
                    .await
                    .expect("unexpected 206");
            }
        }
    });
    let root = tempfile::tempdir().expect("temporary root");
    let path = root.path().join("download");
    let (progress, _) = watch::channel(InstallProgress::Preparing);
    let error = download(
        &asset(format!("http://{address}/plugin"), 6),
        &path,
        true,
        &progress,
        &CancellationToken::new(),
    )
    .await
    .expect_err("206 without a Range request must be rejected");
    assert_eq!(error.public_code(), PublicErrorCode::Invalid);
    server.await.expect("server");
    assert_eq!(
        requests.load(Ordering::SeqCst),
        2,
        "rejection must not trigger another retry"
    );
    // Requests to retrieve from scratch never confirm the old prefixes. The persistence only retains the bytes that have already been persisted to disk during the first round.
    assert_eq!(std::fs::read(path).expect("stale prefix"), b"abc");
}

/// Canceled requests should not result in the establishment of network connections or the creation of download files.
#[tokio::test]
async fn cancelled_download_does_not_create_staging_file() {
    let root = tempfile::tempdir().expect("temporary root");
    let path = root.path().join("download");
    let (progress, _) = watch::channel(InstallProgress::Preparing);
    let cancellation = CancellationToken::new();
    cancellation.cancel();
    assert!(
        download(
            &asset("http://127.0.0.1:1/plugin".into(), 1),
            &path,
            true,
            &progress,
            &cancellation
        )
        .await
        .is_err()
    );
    assert!(!path.exists());
}

/// The server persists to disk without completing the process, ensuring that cancellations are processed in real-time. It also verifies that connections, retries, and persistence to disk are all completed properly.
#[tokio::test]
async fn cancellation_during_partial_response_closes_connection_and_stops_writes() {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("listener");
    let address = listener.local_addr().expect("address");
    let server = tokio::spawn(async move {
        let mut stream = listener.accept().await.expect("accept").0;
        read_request_head(&mut stream).await;
        stream
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 6\r\nETag: \"partial\"\r\nConnection: keep-alive\r\n\r\nabc")
            .await
            .expect("partial response");
        stream.flush().await.expect("partial response flush");

        let mut pending = [0u8; 1];
        let closed = tokio::time::timeout(Duration::from_secs(2), stream.read(&mut pending))
            .await
            .expect("cancelled download must close its connection");
        match closed {
            Ok(0) => {}
            Err(error) if error.kind() == std::io::ErrorKind::ConnectionReset => {}
            result => panic!("cancelled connection remained active: {result:?}"),
        }
        assert!(
            tokio::time::timeout(Duration::from_millis(200), listener.accept())
                .await
                .is_err(),
            "cancellation must not start a resumed request"
        );
    });
    let root = tempfile::tempdir().expect("temporary root");
    let path = root.path().join("download");
    let (progress, mut receiver) = watch::channel(InstallProgress::Preparing);
    let cancellation = CancellationToken::new();
    let task_path = path.clone();
    let task_cancellation = cancellation.clone();
    let task = tokio::spawn(async move {
        download(
            &asset(format!("http://{address}/plugin"), 6),
            &task_path,
            true,
            &progress,
            &task_cancellation,
        )
        .await
    });
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            receiver.changed().await.expect("download progress");
            if matches!(
                *receiver.borrow_and_update(),
                InstallProgress::Downloading {
                    received: 3,
                    total: 6
                }
            ) {
                break;
            }
        }
    })
    .await
    .expect("download must consume the partial body before cancellation");

    cancellation.cancel();
    let error = tokio::time::timeout(Duration::from_secs(2), task)
        .await
        .expect("active stream cancellation must return promptly")
        .expect("download task")
        .expect_err("cancelled download");
    assert_eq!(
        error.public_code(),
        PublicErrorCode::Cancelled,
        "cancellation must not be reported as success"
    );
    let bytes_after_cancel = tokio::fs::read(&path)
        .await
        .expect("cancelled partial bytes");
    assert_eq!(bytes_after_cancel, b"abc");
    assert_eq!(
        *receiver.borrow(),
        InstallProgress::Downloading {
            received: 3,
            total: 6
        }
    );
    tokio::time::timeout(Duration::from_secs(3), server)
        .await
        .expect("server must observe closed connection")
        .expect("server");
    assert_eq!(
        tokio::fs::read(&path).await.expect("stable partial bytes"),
        bytes_after_cancel,
        "no further writes may occur after cancellation"
    );
}

/// The persisted to disk data that has not been synced yet will not send any network requests.
/// After a final persistence to disk synchronization, the process is considered complete. The
/// ultimate integrity is still verified by the installer’s SHA gate verification. The cancellation
/// semantics are guaranteed by another use case.
#[tokio::test]
async fn complete_staging_syncs_without_any_request() {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("listener");
    let server = tokio::spawn(async move {
        // Any connection indicates that the complete temporary storage path was incorrectly transmitted to the network.
        if let Some(mut stream) = accept_before(&listener, Duration::from_millis(300)).await {
            let request = read_request_head(&mut stream).await;
            panic!("complete staging must not send requests: {request}");
        }
    });
    let root = tempfile::tempdir().expect("temporary root");
    let path = root.path().join("download");
    std::fs::write(&path, b"abcdef").expect("complete staging");
    let (progress, _) = watch::channel(InstallProgress::Preparing);
    download(
        &asset("http://127.0.0.1:1/plugin".into(), 6),
        &path,
        true,
        &progress,
        &CancellationToken::new(),
    )
    .await
    .expect("complete staging only needs a local sync");
    server.await.expect("server");
    assert_eq!(std::fs::read(path).expect("unchanged bytes"), b"abcdef");
}

/// Canceling takes precedence over the shortcut of “completely saving and then completing directly”. Canceled calls cannot be claimed as successful.
#[tokio::test]
async fn cancelled_call_rejects_even_complete_staging() {
    let root = tempfile::tempdir().expect("temporary root");
    let path = root.path().join("download");
    std::fs::write(&path, b"abcdef").expect("complete staging");
    let (progress, _) = watch::channel(InstallProgress::Preparing);
    let cancellation = CancellationToken::new();
    cancellation.cancel();
    let error = download(
        &asset("http://127.0.0.1:1/plugin".into(), 6),
        &path,
        true,
        &progress,
        &cancellation,
    )
    .await
    .expect_err("cancellation must win over the early-return shortcut");
    assert_eq!(error.public_code(), PublicErrorCode::Cancelled);
    // Cancel only determines the result of this call, without destroying any existing complete caches.
    assert_eq!(std::fs::read(path).expect("staging untouched"), b"abcdef");
}

/// Expired deadlines should also not be falsely reported as successful using the “full temporary storage shortcut”.
#[tokio::test]
async fn expired_deadline_rejects_complete_staging_shortcut() {
    let root = tempfile::tempdir().expect("temporary root");
    let path = root.path().join("download");
    std::fs::write(&path, b"abcdef").expect("complete staging");
    let (progress, _) = watch::channel(InstallProgress::Preparing);
    let error = download_until(
        &asset("http://127.0.0.1:1/plugin".into(), 6),
        &path,
        &progress,
        &CancellationToken::new(),
        // The deadline that has already passed cannot be bypassed. There is no way to skip this critical deadline.
        tokio::time::Instant::now() - Duration::from_millis(1),
    )
    .await
    .expect_err("expired deadline must reject the shortcut");
    assert_eq!(error.public_code(), PublicErrorCode::Timeout);
}

/// The file is deleted after metadata verification: The handle-level review must fail, and zero-byte files should never be recreated after a successful false positive.
///
/// By using `sync_verified_complete`, it is possible to reproduce the two possible outcomes of the
/// race condition window under certain conditions. The full-link window still executes in a
/// sequential manner within the downloader, and cannot be determined from an external perspective.
#[tokio::test]
async fn complete_staging_deleted_before_open_fails_without_recreating() {
    let root = tempfile::tempdir().expect("temporary root");
    let path = root.path().join("download");
    // The file has been confirmed to have been deleted after being checked at the entrance: It no longer exists when opened.
    let error = sync_verified_complete(&path, 6)
        .await
        .expect_err("missing staging must fail instead of being recreated");
    assert_eq!(error.public_code(), PublicErrorCode::Infrastructure);
    assert!(
        !path.exists(),
        "sync shortcut must never recreate a deleted staging file"
    );
}

/// After metadata checking, the file is replaced with files of different sizes. The handling evidence indicates failure, so the old length will not be used anymore.
#[tokio::test]
async fn complete_staging_replaced_with_wrong_size_is_rejected() {
    let root = tempfile::tempdir().expect("temporary root");
    let path = root.path().join("download");
    std::fs::write(&path, b"xy").expect("replacement of different size");
    let error = sync_verified_complete(&path, 6)
        .await
        .expect_err("size mismatch between handle and expectation must fail");
    assert_eq!(error.public_code(), PublicErrorCode::Invalid);
    assert_eq!(
        std::fs::read(path).expect("replacement untouched"),
        b"xy",
        "mismatched replacement must not be synced as a download result"
    );
}

/// The verification entry must allow access to all files that are in the correct state. These files
/// should not have any “no-follow” tags, and their lengths should match the expected values.
/// Additionally, they should not contain any alias links. These files serve as common prerequisites
/// for subsequent uploads and complete shortcut paths.
#[tokio::test]
async fn open_verified_staging_accepts_regular_file_of_expected_length() {
    let root = tempfile::tempdir().expect("temporary root");
    let path = root.path().join("download");
    std::fs::write(&path, b"abc").expect("existing partial");
    open_verified_staging(&path, 3, StagingCreate::Existing)
        .await
        .expect("regular staging file must pass the verified open");
}

/// When it comes to temporary storage paths, these are symbolic links. In cases where “no-follow” is enabled, such paths must be completely rejected and never written to the target location.
///
/// On Windows, opening a file by name without using OPEN_REPARSE_POINT will result in obtaining the
/// target handle. However, metadata at the handle level cannot be accessed, and links are not
/// visible. This use case demonstrates that the no-follow flag during the opening phase actually
/// takes effect. Creating symbolic links requires privileges (SeCreateSymbolicLink). If this
/// privilege is not available, it should be skipped instead of causing an error.
#[cfg(unix)]
#[tokio::test]
async fn open_verified_staging_rejects_symlink_without_touching_target() {
    let root = tempfile::tempdir().expect("temporary root");
    let target = root.path().join("target");
    std::fs::write(&target, b"precious").expect("victim file");
    let link = root.path().join("download");
    std::os::unix::fs::symlink(&target, &link).expect("symlink available on unix");
    let error = open_verified_staging(&link, 0, StagingCreate::Existing)
        .await
        .expect_err("symlinked staging must be rejected by no-follow open");
    assert_eq!(error.public_code(), PublicErrorCode::Infrastructure);
    assert_eq!(
        std::fs::read(&target).expect("target untouched"),
        b"precious",
        "no-follow open must never write through the link"
    );
}

/// Windows junction points/symbol links are also blocked due to the no-follow policy.
///
/// Creating a junction/symlink usually requires administrator or developer privileges. If the
/// attempt fails, this use case will be skipped. When permissions are available, OPEN_REPARSE_POINT
/// can be used to make the link's own properties visible and enable rejection of the link.
#[cfg(windows)]
#[tokio::test]
async fn open_verified_staging_rejects_windows_reparse_points() {
    let root = tempfile::tempdir().expect("temporary root");
    let target_dir = root.path().join("reparse-target");
    std::fs::create_dir(&target_dir).expect("target directory");
    let link = root.path().join("download");
    let created = std::process::Command::new("cmd")
        .args(["/C", "mklink", "/J"])
        .arg(&link)
        .arg(&target_dir)
        .output()
        .expect("spawn mklink");
    if !created.status.success() {
        // Environment without permissions to create redirection points: Such environments will be simply skipped, and no attempt will be made to overwrite them.
        return;
    }
    let error = open_verified_staging(&link, 0, StagingCreate::Existing)
        .await
        .expect_err("reparse-point staging must be rejected");
    // If the reparable point is successfully opened using OPEN_REPARSE_POINT, the handle properties
    // will be reported as Invalid. If Windows refuses to open the handle of a directory with write
    // permissions (ERROR_ACCESS_DENIED), it will be indicated as Infrastructure. Both outcomes must
    // fail before writing can occur; platform differences cannot be ruled out using a single error
    // category.
    assert!(
        matches!(
            error.public_code(),
            PublicErrorCode::Invalid | PublicErrorCode::Infrastructure
        ),
        "reparse point must be rejected before any write: {error:?}"
    );
}

/// Hard link aliases: It is necessary to reject any attempts to use another name that points to the same inode.
///
/// The alias path allows external parties to continue modifying the "verified" inode beyond this
/// downloader. Creating hard links does not require any special privileges. This use case can be
/// reliably executed in the default testing environment (same semantics for Windows and Unix).
#[tokio::test]
async fn open_verified_staging_rejects_hardlink_aliases() {
    let root = tempfile::tempdir().expect("temporary root");
    let original = root.path().join("original");
    std::fs::write(&original, b"abc").expect("original file");
    let alias = root.path().join("alias");
    #[cfg(unix)]
    std::fs::hard_link(&original, &alias).expect("hard link available on unix");
    #[cfg(windows)]
    {
        let linked = std::process::Command::new("cmd")
            .args(["/C", "mklink", "/H"])
            .arg(&alias)
            .arg(&original)
            .output()
            .expect("spawn mklink");
        assert!(linked.status.success(), "hard links need no privilege");
    }
    let error = open_verified_staging(&alias, 3, StagingCreate::Existing)
        .await
        .expect_err("multi-link staging must be rejected");
    assert_eq!(error.public_code(), PublicErrorCode::Invalid);
    // The original file has not been modified at all: no changes are made during the verification process, and no bytes are written to it at all.
    assert_eq!(std::fs::read(&original).expect("original"), b"abc");
}

/// The entry was confirmed to exist, but it disappeared once it was opened. It’s essential to acknowledge this failure clearly; no attempt should be made to restore the temporary state.
///
/// Directly call the entry point and pass in `Existing`. In a confirmed state, reproduce the
/// "disappearing after checking" outcome: The reconstruction will bind the downloaded results to
/// paths that have been modified by third parties, and also mask failures as new sessions that can
/// be started from scratch. The full-link window is ensured by observing the same entry point and
/// delaying the opening sequence. It is impossible to determine the interleaving from the outside.
/// Therefore, only the confirmed behavior of opening the entry point under this outcome is
/// considered here.
#[tokio::test]
async fn existing_staging_vanished_before_open_fails_without_recreating() {
    let root = tempfile::tempdir().expect("temporary root");
    let path = root.path().join("download");
    let error = open_verified_staging(&path, 3, StagingCreate::Existing)
        .await
        .expect_err("staging observed at entry must not be recreated when missing");
    assert_eq!(error.public_code(), PublicErrorCode::Infrastructure);
    assert!(
        !path.exists(),
        "vanished staging must never be recreated by the downloader"
    );
}

/// After confirming that the entry point does not exist, the path is occupied concurrently by multiple processes. Exclusive creation must fail, and no other processes are allowed to occupy the same path.
///
/// To overcome the race condition where "the file appears first" scenario occurs: `Fresh` is
/// created before any writes are made according to the name. If the path is already occupied at
/// this time (due to concurrent creation or link replacement), `create_new` / `O_EXCL` will return
/// that the file already exists, causing the downloader to fail explicitly. It is absolutely
/// unacceptable to fall back to opening the file by name and then truncating it, treating an
/// unknown object as one's own temporary storage. Keeping the content unchanged is crucial for
/// ensuring assertion: there is no opportunity for any writes during the failure.
#[tokio::test]
async fn fresh_creation_never_overwrites_concurrently_appeared_file() {
    let root = tempfile::tempdir().expect("temporary root");
    let path = root.path().join("download");
    std::fs::write(&path, b"attacker").expect("concurrently appeared object");
    let error = open_verified_staging(&path, 0, StagingCreate::Fresh)
        .await
        .expect_err("exclusive creation must reject an existing path");
    assert_eq!(error.public_code(), PublicErrorCode::Invalid);
    assert_eq!(
        error.public_message(),
        "插件下载暂存被并发创建",
        "error must identify the concurrent creation conflict"
    );
    assert_eq!(
        std::fs::read(&path).expect("object untouched"),
        b"attacker",
        "exclusive creation must never truncate or overwrite the existing object"
    );
}

/// First-time market installation: When the entry point does not exist, a dedicated file is created to store the data, and the initial download is completed.
///
/// The `stage` for generating the installer only creates directories. The `pkg.kplugin` does not
/// exist before the first download. The old implementation uses `create(false)`, resulting in all
/// first-time downloads failing before making network requests. This use case starts from an empty
/// directory and completes the entire download process. The assertion checks that the request is
/// for the entire package, that bytes and progress are correct, and that the final file is a
/// regular file. This proves that the Fresh mode restores the path of the first installation,
/// rather than just returning a handle after opening the entry point.
#[tokio::test]
async fn missing_staging_supports_first_download_end_to_end() {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("listener");
    let address = listener.local_addr().expect("address");
    let server = tokio::spawn(async move {
        let mut stream = listener.accept().await.expect("accept").0;
        let request = read_request_head(&mut stream).await;
        assert!(!request.contains("range:"), "{request}");
        assert!(!request.contains("if-range:"), "{request}");
        stream
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 6\r\nConnection: close\r\n\r\nwhole!")
            .await
            .expect("response");
    });
    let root = tempfile::tempdir().expect("temporary root");
    let path = root.path().join("download");
    assert!(
        !path.exists(),
        "first market install starts without a staging file"
    );
    let (progress, receiver) = watch::channel(InstallProgress::Preparing);
    download(
        &asset(format!("http://{address}/plugin"), 6),
        &path,
        false,
        &progress,
        &CancellationToken::new(),
    )
    .await
    .expect("first download must create its own staging file");
    server.await.expect("server");
    assert_eq!(std::fs::read(&path).expect("download bytes"), b"whole!");
    assert!(
        std::fs::symlink_metadata(&path).expect("staging").is_file(),
        "exclusive creation must produce a regular staging file"
    );
    assert_eq!(
        *receiver.borrow(),
        InstallProgress::Downloading {
            received: 6,
            total: 6
        }
    );
}

/// The continued transmission still uses the already verified handle. In scenarios with a prefix and strong ETag, the transmission still succeeds after reinforcement.
#[tokio::test]
async fn verified_handle_resume_completes_from_existing_prefix() {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("listener");
    let address = listener.local_addr().expect("address");
    let server = tokio::spawn(async move {
        for index in 0..2 {
            let mut stream = listener.accept().await.expect("accept").0;
            let request = read_request_head(&mut stream).await;
            if index == 0 {
                stream
                    .write_all(
                        b"HTTP/1.1 200 OK\r\nContent-Length: 6\r\nETag: \"hard\"\r\nConnection: close\r\n\r\nabc",
                    )
                    .await
                    .expect("first response");
            } else {
                assert!(request.contains("range: bytes=3-"), "{request}");
                assert!(request.contains("if-range: \"hard\""), "{request}");
                stream
                    .write_all(
                        b"HTTP/1.1 206 Partial Content\r\nContent-Length: 3\r\nContent-Range: bytes 3-5/6\r\nConnection: close\r\n\r\ndef",
                    )
                    .await
                    .expect("second response");
            }
        }
    });
    let root = tempfile::tempdir().expect("temporary root");
    let path = root.path().join("download");
    let (progress, receiver) = watch::channel(InstallProgress::Preparing);
    download(
        &asset(format!("http://{address}/plugin"), 6),
        &path,
        true,
        &progress,
        &CancellationToken::new(),
    )
    .await
    .expect("resume through the verified handle");
    server.await.expect("server");
    assert_eq!(
        std::fs::read(path).expect("download bytes"),
        b"abcdef",
        "verified handle must preserve resume semantics"
    );
    assert_eq!(
        *receiver.borrow(),
        InstallProgress::Downloading {
            received: 6,
            total: 6
        }
    );
}

/// Canceling occurs just when the “Chunk Returned, Writing Not Started” window appears: Writing cannot start, and the prefix remains unchanged.
///
/// The production write cycle is validated by `await_sync_then_verify` (flush and pre-check) before
/// each chunk is written. In this use case, the sequence is replicated using a controlled future
/// mechanism: first, it is proven that the flush operation has entered the waiting state; then, the
/// cancel operation occurs before the writing process starts, followed by the release of the
/// resource. The assertion “Cancelled” is satisfied. Whether the actual production cycle also uses
/// the same validation mechanism is ensured by the code structure (there is only one pre-check
/// point for writing).
#[tokio::test]
async fn cancellation_between_chunk_and_write_prevents_the_write() {
    use std::task::Poll;
    let (flush_released, flush_gate) = oneshot::channel::<()>();
    let cancellation = CancellationToken::new();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(60);
    // Controlled sequence = The actual call at the pre-check point during production: after
    // flushing (here, the suspension of the write operation indicates that the in-transit write is
    // cleared), and before the writing process starts, the cancel/termination is reviewed.
    let mut check = std::pin::pin!(await_sync_then_verify(
        async {
            let _ = flush_gate.await;
            Ok(())
        },
        &cancellation,
        deadline,
    ));
    let mut context = std::task::Context::from_waker(std::task::Waker::noop());
    assert!(
        matches!(check.as_mut().poll(&mut context), Poll::Pending),
        "flush must be entered before the cancellation is observed"
    );
    // Cancel during the flush waiting period: The post-review must be marked as canceled; writing will not proceed.
    cancellation.cancel();
    flush_released.send(()).expect("release flush");
    let error = check
        .await
        .expect_err("cancellation before the next write must stop the loop");
    assert_eq!(error.public_code(), PublicErrorCode::Cancelled);
}

/// The chunk has been obtained, but the budget has expired. Writing cannot be initiated at this time.
///
/// At the same pre-check point as the cancel use case, the deadline dimension: first prove that the
/// check has entered the waiting state and the deadline has not yet passed. Then wait for the
/// actual expiration and release the flush operation. Assert a Timeout instead of continuing to
/// write data.
#[tokio::test]
async fn expired_deadline_between_chunk_and_write_prevents_the_write() {
    use std::task::Poll;
    let (flush_released, flush_gate) = oneshot::channel::<()>();
    let cancellation = CancellationToken::new();
    let deadline = tokio::time::Instant::now() + INJECTED_DEADLINE_SLACK;
    let mut check = std::pin::pin!(await_sync_then_verify(
        async {
            let _ = flush_gate.await;
            Ok(())
        },
        &cancellation,
        deadline,
    ));
    let mut context = std::task::Context::from_waker(std::task::Waker::noop());
    assert!(
        matches!(check.as_mut().poll(&mut context), Poll::Pending),
        "flush must be entered before the deadline expires"
    );
    assert!(
        tokio::time::Instant::now() < deadline,
        "deadline must still be in the future when flush starts waiting"
    );
    tokio::time::sleep_until(deadline).await;
    flush_released.send(()).expect("release flush");
    let error = check
        .await
        .expect_err("expired budget must stop before the next write");
    assert_eq!(error.public_code(), PublicErrorCode::Timeout);
}

/// Full-link: Cancellations between chunks must not trigger subsequent writes. The already written prefixes are retained, and any ongoing writes have been canceled.
///
/// The server first persists 3 bytes to disk (triggering a real write_all operation; the OS write
/// may still be in progress when write_all returns). Then, it waits for the client to cancel before
/// confirming the connection’s cleanup. The client is canceled while waiting for the second chunk
/// of `chunk()` to be suspended. After cancellation, the file is strictly asserted to have a prefix
/// of `abc`: reaching 3/6 only proves that `write_all` was returned, but does not prove that the
/// data has been persisted to disk. If the return path is completed prematurely without any empty
/// handling (handle not waiting for pending blocking tasks), this assertion will compete with
/// background writing tasks, and an empty file or missing prefix will be observed on slow disks.
/// Honest boundaries: Testing cannot control the exact moment when "write_all has been returned,
/// but OS write is still in progress" (real disk I/O cannot be injected). Whether the emptying
/// process takes effect is constrained by the code structure (the only exit point is through
/// `drain_inflight`) and this strong assertion. There may still be windows where nothing can be
/// observed theoretically. Once OS write starts, it cannot be stopped; testing only asserts
/// observable states.
#[tokio::test]
async fn cancellation_between_chunks_writes_no_further_bytes_and_drains_inflight() {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("listener");
    let address = listener.local_addr().expect("address");
    let server = tokio::spawn(async move {
        let mut stream = listener.accept().await.expect("accept").0;
        read_request_head(&mut stream).await;
        stream
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 6\r\nConnection: close\r\n\r\nabc")
            .await
            .expect("partial body");
        stream.flush().await.expect("flush");
        // After the client cancels the operation, the connection must be closed: Reading an EOF (Ok(0)) or resetting can be considered as a cleanup.
        let mut pending = [0u8; 1];
        let closed = tokio::time::timeout(Duration::from_secs(2), stream.read(&mut pending)).await;
        match closed {
            Ok(Ok(0)) | Ok(Err(_)) => {}
            other => panic!("cancelled download kept the connection open: {other:?}"),
        }
    });
    let root = tempfile::tempdir().expect("temporary root");
    let path = root.path().join("download");
    let (progress, mut receiver) = watch::channel(InstallProgress::Preparing);
    let cancellation = CancellationToken::new();
    let task = tokio::spawn({
        let cancellation = cancellation.clone();
        let path = path.clone();
        async move {
            download(
                &asset(format!("http://{address}/plugin"), 6),
                &path,
                true,
                &progress,
                &cancellation,
            )
            .await
        }
    });
    // Cancel: When the progress reaches 3/6, it means that the first segment has been written_all and returned. At this point, the cancel operation can be performed.
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            receiver.changed().await.expect("download progress");
            if matches!(
                *receiver.borrow_and_update(),
                InstallProgress::Downloading {
                    received: 3,
                    total: 6
                }
            ) {
                break;
            }
        }
    })
    .await
    .expect("first chunk must be written before cancellation");
    cancellation.cancel();
    let error = tokio::time::timeout(Duration::from_secs(2), task)
        .await
        .expect("cancellation must resolve promptly")
        .expect("download task")
        .expect_err("cancelled download must not report success");
    assert_eq!(error.public_code(), PublicErrorCode::Cancelled);
    server.await.expect("server");
    // Strict assertion: The `write_all` function has successfully returned, and the path to which
    // it was sent has been cleared. After that, the disk must contain a definite prefix, such as
    // “abc”. If the clearing process fails, the `drop` handle will cause the pending tasks to
    // compete for completion with an Arc<File>. In slow environments, empty files or partially
    // empty bytes may be observed.
    assert_eq!(
        std::fs::read(&path).expect("staging readable after cancel"),
        b"abc",
        "the written prefix must be fully observable after cancellation"
    );
}

/// Short body length, normal EOF status, but insufficient length: The EOF exit point must first empty any pending writes, and then a refusal due to mismatch in length can be issued.
///
/// The server sends a 3-byte chunk using `Transfer-Encoding: chunked`, and terminates the block
/// with a clean 0-length (actual `Ok(None)` EOF). For responses with Content-Length, the
/// termination in hyper is `IncompleteBody` due to transmission errors (verified in hyper-1.12.0
/// decode.rs). This is not a normal EOF, so a clean chunked termination is required to generate a
/// `chunk() == Ok(None)` for a definite path. When EOF occurs, offset=3 and response_end=6: If the
/// EOF exit directly breaks and returns without flushing, dropping the handle will cause the last
/// pending write_all task to complete silently in the background, resulting in errors being lost.
/// When returning “length mismatch”, the disk status is unknown. In this use case, the file is read
/// immediately after an error return. The assertion ensures that all 3 bytes are visible (emptying
/// takes effect); the error is due to length mismatch, indicating that the issue lies with length
/// determination rather than writing to the disk or transmission errors.
#[tokio::test]
async fn short_body_eof_length_mismatch_drains_inflight_before_returning() {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("listener");
    let address = listener.local_addr().expect("address");
    let server = tokio::spawn(async move {
        let mut stream = listener.accept().await.expect("accept").0;
        read_request_head(&mut stream).await;
        stream
            .write_all(
                b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n3\r\nabc\r\n0\r\n\r\n",
            )
            .await
            .expect("short chunked body with clean terminator");
        stream.flush().await.expect("flush");
        // After the termination block, execute drop(): chunk() returns Ok(None) at the end of the clean frame.
    });
    let root = tempfile::tempdir().expect("temporary root");
    let path = root.path().join("download");
    let (progress, _) = watch::channel(InstallProgress::Preparing);
    let error = download(
        &asset(format!("http://{address}/plugin"), 6),
        &path,
        true,
        &progress,
        &CancellationToken::new(),
    )
    .await
    .expect_err("short body must not be accepted as complete");
    assert_eq!(
        error.public_message(),
        "插件下载响应长度不匹配",
        "clean EOF with fewer bytes must fail at the length gate after draining"
    );
    server.await.expect("server");
    // Direct evidence that the empty operation takes effect: After a failure to complete the write
    // operation, what is read is actually the fully filled 3-byte value, rather than the uncertain
    // state that would normally be used for competing with background write operations.
    assert_eq!(
        std::fs::read(&path).expect("drained prefix"),
        b"abc",
        "every written byte must be observable once the error path drained inflight writes"
    );
}

/// Legal 206: After the cleanup, the next round will immediately fail. The handle must be emptied before being returned to the slot.
///
/// Three-wheeled structure, following all real production processes:
/// 1. Persist to disk with a prefix "abc" resulted in abnormal truncation (no termination block).
///    In Hyper, this is considered an IncompleteBody transmission error. It’s possible to retry the
///    process by recording the last_error and retaining the prefix. The first round of writes can be
///    confirmed after being emptied and then persisted to disk.
/// 2. Range+If-Range request. The response is valid (`bytes 3-4/6`). Only 2 bytes need to be
///    padded. In this round, offset(3) equals response_end(5), and the size is not less than the
///    directory size. Proceed to the next round normally. The handle is returned to the slot after
///    being marked as emptied.
/// 3. The resume request received a 404 error, triggering an non-retryable "plugin resume response
///    invalid" condition, resulting in immediate failure. Confirm the assertion: after a failure is
///    returned, all prefixes abcde will be visible. Instead of connection reset, the reset may be
///    classified as a retryable transmission error by Reqwest during the fourth round of testing, with
///    uncertain timing. All connections and joins have limited timeouts to avoid server crashes during
///    testing.
#[tokio::test]
async fn resume_round_with_immediate_failure_keeps_prefix_observable() {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("listener");
    let address = listener.local_addr().expect("address");
    let server = tokio::spawn(async move {
        // First round: 6 bytes of declaration, only 3 bytes are sent before the process is terminated. This error can be retried. → IncompleteBody
        let mut first = tokio::time::timeout(Duration::from_secs(2), listener.accept())
            .await
            .expect("first accept in time")
            .expect("first connection")
            .0;
        read_request_head(&mut first).await;
        first
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 6\r\nETag: \"keep\"\r\nConnection: close\r\n\r\nabc")
            .await
            .expect("truncated first response");
        first.flush().await.expect("first flush");
        drop(first);
        // Second round: Legal. 206 items, with an additional 2 bytes added (3..5). Cleanup completed.
        let mut second = tokio::time::timeout(Duration::from_secs(2), listener.accept())
            .await
            .expect("second accept in time")
            .expect("second connection")
            .0;
        let request = read_request_head(&mut second).await;
        assert!(request.contains("range: bytes=3-"), "{request}");
        assert!(request.contains("if-range: \"keep\""), "{request}");
        second
            .write_all(
                b"HTTP/1.1 206 Partial Content\r\nContent-Length: 2\r\nContent-Range: bytes 3-4/6\r\nConnection: close\r\n\r\nde",
            )
            .await
            .expect("partial 206 response");
        second.flush().await.expect("second flush");
        drop(second);
        // Third round: The continue request results in a 404 error. No retrying is possible; the request fails immediately.
        let mut third = tokio::time::timeout(Duration::from_secs(2), listener.accept())
            .await
            .expect("third accept in time")
            .expect("third connection")
            .0;
        let request = read_request_head(&mut third).await;
        assert!(request.contains("range: bytes=5-"), "{request}");
        assert!(request.contains("if-range: \"keep\""), "{request}");
        third
            .write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
            .await
            .expect("rejecting third response");
    });
    let root = tempfile::tempdir().expect("temporary root");
    let path = root.path().join("download");
    let (progress, _) = watch::channel(InstallProgress::Preparing);
    let error = tokio::time::timeout(
        Duration::from_secs(10),
        download(
            &asset(format!("http://{address}/plugin"), 6),
            &path,
            true,
            &progress,
            &CancellationToken::new(),
        ),
    )
    .await
    .expect("download must not hang")
    .expect_err("rejected resume round must fail");
    assert_eq!(
        error.public_message(),
        "插件续传响应无效",
        "404 on a resume request must fail immediately without retry"
    );
    tokio::time::timeout(Duration::from_secs(2), server)
        .await
        .expect("server must finish in time")
        .expect("server task");
    assert_eq!(
        std::fs::read(&path).expect("drained prefix"),
        b"abcde",
        "all writes from earlier rounds must be drained and observable before the failure returns"
    );
}

/// Controlled AsyncWrite stubs: `poll_flush` is attached to the latch, directly triggering the generation of `drain_inflight`.
///
/// The production entry has been generalized to `AsyncWrite + Unpin`. Therefore, the test can
/// proceed without going through another layer of helpers. The flushing of this entry is only
/// considered ready when a release signal is received (successful path), or an error is returned
/// upon the first poll (failed path). This directly demonstrates that the contract itself involves
/// unconditional waiting for the initiated IO operations, followed by a review of
/// cancellations/cancellations.
struct GatedFlush {
    gate: oneshot::Receiver<()>,
    /// Preset flush error: In some cases, the first poll results in an failure. The failure path does not depend on whether the door is locked or not.
    flush_error: Option<std::io::Error>,
    /// Marked as a first poll: It proves that the cancel/expiration did not skip the flush. Using a
    /// shared atom instead of a regular field: `pin!(drain_inflight(&mut stub, ..))` exclusively
    /// holds `stub` throughout the entire future lifecycle. Direct reading of `stub.polled` from
    /// outside will trigger E0503 (borrow conflict). The atomic design ensures that both the test
    /// and the stager each hold a handle, without borrowing from each other.
    polled: Arc<AtomicBool>,
}

impl tokio::io::AsyncWrite for GatedFlush {
    /// The empty path does not trigger any writes; only the “flush” operation is observed. Any misuse will cause an immediate panic, thereby preventing silent false positives.
    fn poll_write(
        self: Pin<&mut Self>,
        _cx: &mut std::task::Context<'_>,
        _buf: &[u8],
    ) -> std::task::Poll<std::io::Result<usize>> {
        panic!("GatedFlush must never be written to");
    }

    /// Cleanup: The first poll records that the process is in a waiting state; if a preset error
    /// occurs, the error is immediately returned (for contracts with failure priority). Otherwise,
    /// it waits for the release signal. Locking `oneshot::error::TryRecvError` in Tokio 1.53.1 has
    /// only two variants: `Empty` (not yet sent) and `Closed` (sent by the sender but discarded).
    /// The latter variant is processed after cleanup to avoid testing issues that could cause the
    /// system to crash.
    fn poll_flush(
        self: Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        let this = self.get_mut();
        this.polled.store(true, Ordering::SeqCst);
        if let Some(error) = this.flush_error.take() {
            return std::task::Poll::Ready(Err(error));
        }
        match this.gate.try_recv() {
            Ok(()) => std::task::Poll::Ready(Ok(())),
            Err(tokio::sync::oneshot::error::TryRecvError::Empty) => {
                cx.waker().wake_by_ref();
                std::task::Poll::Pending
            }
            Err(tokio::sync::oneshot::error::TryRecvError::Closed) => {
                std::task::Poll::Ready(Ok(()))
            }
        }
    }

    /// Close the reuse flush latch: The production of `drain_inflight` only calls flush, never
    /// shutdown. Therefore, it is necessary to delegate the shutdown task to the same latch, to
    /// avoid introducing a second “completion” semantics for test stubs, which could obscure the
    /// meaning of the empty operation. If in the future, the production method is changed to
    /// shutdown, the behavior of this stub will still be consistent with flush.
    fn poll_shutdown(
        self: Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        self.poll_flush(cx)
    }
}

/// After cancellation, call the production empty entry: You must still wait for the unfinished flush before canceling the report.
///
/// Directly trigger production `drain_inflight` (AsyncWrite generic injection controlled stubs):
/// The stub is still polled as Pending under the canceled token, waiting for the lock to be
/// released. After that, the entry first accepts the empty result (successful), then checks if the
/// cancelation was successful, returning Cancelled. If a pre-cancelation check is added again at
/// the outer layer in the future, the stub’s flush will not be polled (`polled == false`).
/// `Poll::Pending` assertion fails, and the regression is directly captured by this use case.
#[tokio::test]
async fn drain_inflight_with_cancelled_token_still_awaits_flush_before_reporting() {
    use std::task::Poll;
    let (flush_released, gate) = oneshot::channel::<()>();
    let polled = Arc::new(AtomicBool::new(false));
    let mut stub = GatedFlush {
        gate,
        flush_error: None,
        polled: Arc::clone(&polled),
    };
    let cancellation = CancellationToken::new();
    cancellation.cancel();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(60);
    let mut check = std::pin::pin!(drain_inflight(&mut stub, &cancellation, deadline));
    let mut context = std::task::Context::from_waker(std::task::Waker::noop());
    assert!(
        matches!(check.as_mut().poll(&mut context), Poll::Pending),
        "cancelled token must not skip the flush wait"
    );
    assert!(
        polled.load(Ordering::SeqCst),
        "flush must have been polled despite cancellation"
    );
    flush_released.send(()).expect("release controlled flush");
    let error = check
        .await
        .expect_err("drain must report the cancellation after the flush settled");
    assert_eq!(error.public_code(), PublicErrorCode::Cancelled);
}

/// The budget has expired during the call. It is still necessary to perform an empty operation first: wait for the operation to complete, then report a timeout error.
///
/// The deadline is considered to have expired **before the first poll**, and this assumption is
/// asserted before the poll: if the production entry checks for timeout first and then flushes,
/// this use case will directly return "Timeout", and the flush operation will never be polled. Both
/// `Poll::Pending` and `polled` assertions fail simultaneously. When the latch is not released, the
/// future remains pending (indicating that it has entered a real flush wait state, rather than
/// immediately returning). After the latch is released, the empty result is accepted first,
/// followed by a report of "Timeout". No fixed sleep is required; the timing is controlled by the
/// latch, not the clock.
#[tokio::test]
async fn drain_inflight_with_expired_deadline_still_awaits_flush_before_reporting() {
    use std::task::Poll;
    let (flush_released, gate) = oneshot::channel::<()>();
    let polled = Arc::new(AtomicBool::new(false));
    let mut stub = GatedFlush {
        gate,
        flush_error: None,
        polled: Arc::clone(&polled),
    };
    let cancellation = CancellationToken::new();
    // Called after it has expired: This condition is met immediately upon the first poll, rather than waiting until the expiration period has passed.
    let deadline = tokio::time::Instant::now() - Duration::from_millis(1);
    assert!(
        tokio::time::Instant::now() >= deadline,
        "deadline must already be expired before the first poll"
    );
    let mut check = std::pin::pin!(drain_inflight(&mut stub, &cancellation, deadline));
    let mut context = std::task::Context::from_waker(std::task::Waker::noop());
    assert!(
        matches!(check.as_mut().poll(&mut context), Poll::Pending),
        "an already-expired deadline must not skip the flush wait"
    );
    assert!(
        polled.load(Ordering::SeqCst),
        "flush must have been polled even though the deadline had expired"
    );
    flush_released.send(()).expect("release controlled flush");
    let error = check
        .await
        .expect_err("drain must report the timeout after the flush settled");
    assert_eq!(error.public_code(), PublicErrorCode::Timeout);
}

/// When the flush operation fails, writing to the disk will take precedence over cancellation/cancellation: faulty disks cannot be falsely reported as canceled by the user.
///
/// The flush operation of the pile results in a real io::Error. This occurs in the worst-case
/// scenario where the operation has been canceled or has expired. The empty result must still be
/// accepted and processed using the Infrastructure method.
#[tokio::test]
async fn drain_inflight_reports_flush_failure_over_cancellation() {
    let (flush_released, gate) = oneshot::channel::<()>();
    let mut stub = GatedFlush {
        gate,
        flush_error: Some(std::io::Error::other("simulated flush failure")),
        polled: Arc::new(AtomicBool::new(false)),
    };
    let cancellation = CancellationToken::new();
    cancellation.cancel();
    let error = drain_inflight(&mut stub, &cancellation, tokio::time::Instant::now())
        .await
        .expect_err("flush failure must surface even when cancelled");
    assert_eq!(
        error.public_code(),
        PublicErrorCode::Infrastructure,
        "real write failure must outrank cancellation"
    );
    // The failure path is reported during the first poll: The lock has never been consumed, and the sender still holds it.
    assert!(
        flush_released.send(()).is_ok(),
        "the flush error path must not wait for the gate release"
    );
}

/// The cleanup process for production indeed involves post-review: cancellations that occur during the sync suspension must not be falsely reported as successful.
///
/// Use a controlled future to establish a deterministic sequence of actions: First, poll the
/// `await_sync_then_verify` pin to check if it is in the Pending state (indicating that the
/// synchronization has been initiated but not yet completed). Then, cancel the token and release
/// the synchronization process so that it can complete properly. If the cleanup step lacks
/// cancellation verification, this step will incorrectly return an OK result. The test-assisted
/// controlled future does not actually perform any disk I/O operations. Whether the two production
/// branches actually call the same synchronization function is ensured by the code structure (both
/// cleanup steps call `await_sync_then_verify`). If this function is removed, this use case will
/// fail directly.
#[tokio::test]
async fn cancellation_arriving_during_sync_is_reported_after_completion() {
    use std::task::Poll;
    let (release, gate) = oneshot::channel::<()>();
    // Borrowing the token within the `future` context is necessary. The token must be bound to a variable, and its lifecycle covers the entire `await` period.
    let cancellation = CancellationToken::new();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(60);
    let mut check = std::pin::pin!(await_sync_then_verify(
        async {
            // Controlled sync: The process remains suspended until the release signal is received, simulating an uncancelable disk call.
            let _ = gate.await;
            Ok(())
        },
        &cancellation,
        deadline,
    ));
    // First, it is driven to Pending: The review entry is indeed waiting for synchronization. Canceling now occurs before it is completed.
    let mut context = std::task::Context::from_waker(std::task::Waker::noop());
    assert!(
        matches!(check.as_mut().poll(&mut context), Poll::Pending),
        "controlled sync must still be pending before cancellation"
    );
    cancellation.cancel();
    release.send(()).expect("release controlled sync");
    let error = check
        .await
        .expect_err("cancellation during sync must not report success");
    assert_eq!(error.public_code(), PublicErrorCode::Cancelled);
}

/// During the controlled sync wait period, the deadline expires: The review must report a timeout after the sync returns.
///
/// The deadline is set for the future. Only after it has been confirmed by the assertion as not yet
/// reached will it enter the waiting state. Then, the real clock will sleep until the deadline
/// arrives, and the controlled sync will be released. The sequence is “Pending → deadline arrives →
/// sync completed”. This ensures that everything is properly sequenced. If there is no confirmation
/// of the deadline during the cleanup process, the successful sync will be mistakenly considered as
/// a successful download.
#[tokio::test]
async fn deadline_expiring_during_sync_is_reported_after_completion() {
    use std::task::Poll;
    let (release, gate) = oneshot::channel::<()>();
    let cancellation = CancellationToken::new();
    let deadline = tokio::time::Instant::now() + INJECTED_DEADLINE_SLACK;
    let mut check = std::pin::pin!(await_sync_then_verify(
        async {
            let _ = gate.await;
            Ok(())
        },
        &cancellation,
        deadline,
    ));
    let mut context = std::task::Context::from_waker(std::task::Waker::noop());
    assert!(
        matches!(check.as_mut().poll(&mut context), Poll::Pending),
        "controlled sync must still be pending before the deadline"
    );
    assert!(
        tokio::time::Instant::now() < deadline,
        "deadline must still be in the future when sync starts waiting"
    );
    // Wait until the deadline actually arrives before releasing the sync state: Expiration occurs during the sync waiting period.
    tokio::time::sleep_until(deadline).await;
    release.send(()).expect("release controlled sync");
    let error = check
        .await
        .expect_err("deadline expiring during sync must not report success");
    assert_eq!(error.public_code(), PublicErrorCode::Timeout);
}

/// If the sync itself fails, the error will be passed through as is. The review will not either swallow or rewrite the reason for the failure.
#[tokio::test]
async fn sync_failure_is_passed_through_before_any_success() {
    let error = await_sync_then_verify(
        async { Err(kerminal_application::AppError::infrastructure("同步失败")) },
        &CancellationToken::new(),
        tokio::time::Instant::now() + Duration::from_secs(60),
    )
    .await
    .expect_err("sync failure must surface as-is");
    assert_eq!(error.public_code(), PublicErrorCode::Infrastructure);
}

/// Normal synchronization, with no cancellation allowed unless it is necessary. Only successful operations will be accepted when the cancellation and deadline conditions are met. In such cases, cancellation takes precedence over other considerations.
#[tokio::test]
async fn successful_sync_with_live_token_and_future_deadline_succeeds() {
    await_sync_then_verify(
        async { Ok(()) },
        &CancellationToken::new(),
        tokio::time::Instant::now() + Duration::from_secs(60),
    )
    .await
    .expect("live token and future deadline pass");
    let cancelled = CancellationToken::new();
    cancelled.cancel();
    assert_eq!(
        await_sync_then_verify(async { Ok(()) }, &cancelled, tokio::time::Instant::now())
            .await
            .expect_err("cancelled plus expired must still report cancellation")
            .public_code(),
        PublicErrorCode::Cancelled
    );
}

/// Cancel comes before side effects: The exclusive creation of the first path must be intercepted before it starts.
///
/// The pre-check occurs before `CREATE_NEW`; when the token is canceled, opening the “future” will
/// not be polled, and the path remains non-existent. Deleting the pre-check will result in an empty
/// temporary storage that is still created even after the cancelation. This use case reflects this
/// flaw.
#[tokio::test]
async fn cancelled_staging_creation_never_starts() {
    let root = tempfile::tempdir().expect("temporary root");
    let path = root.path().join("download");
    let cancellation = CancellationToken::new();
    cancellation.cancel();
    let error = guard_staging_side_effect(
        &cancellation,
        tokio::time::Instant::now() + Duration::from_secs(5),
        open_verified_staging(&path, 0, StagingCreate::Fresh),
    )
    .await
    .expect_err("pre-cancelled creation must not start");
    assert_eq!(error.public_code(), PublicErrorCode::Cancelled);
    assert!(
        !path.exists(),
        "creation must not start once cancellation was already observed"
    );
}

/// Canceling should occur before any side effects: Prefixes cannot be truncated even after a cancelation is issued.
///
/// After the verification is passed, directly call the guarded `set_len`: When the token is
/// canceled, a pre-check will occur before truncation. The file content must be retained as it is.
/// Deleting the guard will cause the cancellation at the body reading point to occur later than a
/// real truncation. The assertion involves two steps: first, use the **handle itself** to confirm
/// that the length remains unchanged, then explicitly drop the handle and read the entire
/// prefix—the exclusive handle of `share_mode(0)`. When Windows reads by name during this process,
/// it will throw an ERROR_SHARING_VIOLATION error. It’s important not to mistake this borrowing
/// conflict for a production truncation.
#[tokio::test]
async fn cancelled_staging_truncation_never_starts() {
    let root = tempfile::tempdir().expect("temporary root");
    let path = root.path().join("download");
    std::fs::write(&path, b"abc").expect("existing prefix");
    let file = open_verified_staging(&path, 3, StagingCreate::Existing)
        .await
        .expect("verified existing staging");
    let cancellation = CancellationToken::new();
    cancellation.cancel();
    let error = guard_staging_side_effect(
        &cancellation,
        tokio::time::Instant::now() + Duration::from_secs(5),
        async {
            file.set_len(0)
                .await
                .map_err(|e| AppError::infrastructure_with_source("重置插件下载暂存失败", e))
        },
    )
    .await
    .expect_err("pre-cancelled truncation must not start");
    assert_eq!(error.public_code(), PublicErrorCode::Cancelled);
    // Metadata uses handle information for queries rather than opening files by name. It can still be accessed in exclusive sharing mode.
    assert_eq!(
        file.metadata().await.expect("prefix via handle").len(),
        3,
        "cancelled truncation must leave the prefix length untouched"
    );
    drop(file);
    assert_eq!(
        std::fs::read(&path).expect("prefix bytes"),
        b"abc",
        "an existing prefix must survive cancellation observed before truncation"
    );
}

/// Deadline has passed: The creation of the first path cannot be initiated either.
#[tokio::test]
async fn expired_deadline_blocks_staging_creation_before_it_starts() {
    let root = tempfile::tempdir().expect("temporary root");
    let path = root.path().join("download");
    let cancellation = CancellationToken::new();
    let error = guard_staging_side_effect(
        &cancellation,
        tokio::time::Instant::now() - Duration::from_millis(1),
        open_verified_staging(&path, 0, StagingCreate::Fresh),
    )
    .await
    .expect_err("expired budget must not start creation");
    assert_eq!(error.public_code(), PublicErrorCode::Timeout);
    assert!(
        !path.exists(),
        "expired deadline must be reported before any staging side effect"
    );
}

/// Cancel will be received during the waiting period for creation: Report the cancelation, but do not disguise it as “no creation has occurred”.
///
/// The oneshot mechanism fixes the timing as follows: "Operation has entered a waiting state →
/// Cancel → Release and actually open": Post-review must report any successful openings as
/// Cancelled. At the same time, it should assert that empty temporary storage indeed exists, and
/// honestly present the fact that `CREATE_NEW` this OS side effect has been activated and cannot be
/// atomically revoked. It is not allowed to delete or discard running futures in order to pretend
/// to reclaim them.
#[tokio::test]
async fn cancellation_during_staging_creation_is_reported_after_side_effect() {
    let root = tempfile::tempdir().expect("temporary root");
    let path = root.path().join("download");
    let cancellation = CancellationToken::new();
    let (release, gate) = oneshot::channel::<()>();
    let (started_sender, started) = oneshot::channel::<()>();
    let guarded = tokio::spawn({
        let cancellation = cancellation.clone();
        let path = path.clone();
        async move {
            let operation = async move {
                let _ = started_sender.send(());
                let _ = gate.await;
                open_verified_staging(&path, 0, StagingCreate::Fresh).await
            };
            guard_staging_side_effect(
                &cancellation,
                tokio::time::Instant::now() + Duration::from_secs(5),
                operation,
            )
            .await
        }
    });
    started.await.expect("operation must reach its await point");
    cancellation.cancel();
    release.send(()).expect("release creation");
    let error = guarded
        .await
        .expect("join guarded creation")
        .expect_err("post-await check must report the cancellation");
    assert_eq!(error.public_code(), PublicErrorCode::Cancelled);
    assert!(
        path.exists(),
        "the OS creation already ran; it must not be reported as never having happened"
    );
    assert_eq!(
        std::fs::metadata(&path).expect("created staging").len(),
        0,
        "no bytes may be written into staging after cancellation"
    );
}

/// Cancel will be applied during the waiting period for truncation: Reports of cancellation will be honored, and any previously executed prefix truncations will be retained as is.
///
/// Symmetric to the creation of use cases: `set_len(0)` is only released after cancellation.
/// Post-processing will result in a "Cancelled" report. If the file is empty, it’s an OS-side issue
/// that cannot be recovered atomically, nor can the old prefix be reconstructed based on its name.
/// All timing is controlled by the “latch” and a single “poll” operation (without sleep). “Pending”
/// indicates that the file is not released yet; it remains unstarted. “Future” is held by the
/// ownership of `Pin<Box<_>>`, and when awaited, it drops along with the “future”. The internal
/// exclusive handle is then used to read `pin!`’s temporary value until the end of the function.
/// Under `share_mode(0)`, Windows will attempt to read the value, resulting in an
/// ERROR_SHARING_VIOLATION error.
#[tokio::test]
async fn cancellation_during_staging_truncation_is_reported_after_side_effect() {
    use std::task::Poll;
    let root = tempfile::tempdir().expect("temporary root");
    let path = root.path().join("download");
    std::fs::write(&path, b"abc").expect("existing prefix");
    let file = open_verified_staging(&path, 3, StagingCreate::Existing)
        .await
        .expect("verified existing staging");
    let cancellation = CancellationToken::new();
    // This use case only verifies the cancel dimension scenario. Provide sufficient budget to avoid
    // being preempted by timeout branches on slow machines (without sleep, the normal path will not
    // approach this budget).
    let deadline = tokio::time::Instant::now() + Duration::from_secs(60);
    let (release, gate) = oneshot::channel::<()>();
    let (started_sender, started) = oneshot::channel::<()>();
    let guarded_cancellation = cancellation.clone();
    // Owned future: The ownership of the internal `file` is released along with the future. The
    // exclusive handle is closed when the await operation ends. Using `pin!` is not necessary, as
    // it would prolong the temporary value until the end of the function.
    let mut guarded = Box::pin(async move {
        let operation = async move {
            let _ = started_sender.send(());
            let _ = gate.await;
            file.set_len(0)
                .await
                .map_err(|e| AppError::infrastructure_with_source("重置插件下载暂存失败", e))
        };
        guard_staging_side_effect(&guarded_cancellation, deadline, operation).await
    });
    let mut context = std::task::Context::from_waker(std::task::Waker::noop());
    assert!(
        matches!(guarded.as_mut().poll(&mut context), Poll::Pending),
        "truncation must be parked at the gate before it is released"
    );
    started.await.expect("operation must reach its await point");
    // The lock is not released yet: The “Pending” status above has proven that `set_len` has not
    // been initiated. The entry length of 3 has been checked against the expected_offset of
    // `open_verified_staging` during opening. Therefore, it will not be read by name again (the
    // exclusive handle is still held by future).
    cancellation.cancel();
    release.send(()).expect("release truncation");
    let error = guarded
        .await
        .expect_err("post-await check must report the cancellation");
    assert_eq!(error.public_code(), PublicErrorCode::Cancelled);
    // The handle used to hold the consumed ownership-based future has been dropped. At this point,
    // reading the path will not conflict with the handle used to test itself. This side effect that
    // has already occurred is simply retained as it is.
    assert_eq!(
        std::fs::read(&path).expect("truncated staging").len(),
        0,
        "the OS truncation already ran and must be reported as such"
    );
}

/// The deadline expired during the waiting period for truncation: According to the timeout report, no rollback will occur if the truncation happens.
#[tokio::test]
async fn expired_deadline_during_staging_truncation_is_reported_after_side_effect() {
    let root = tempfile::tempdir().expect("temporary root");
    let path = root.path().join("download");
    std::fs::write(&path, b"abc").expect("existing prefix");
    let file = open_verified_staging(&path, 3, StagingCreate::Existing)
        .await
        .expect("verified existing staging");
    let cancellation = CancellationToken::new();
    let deadline = tokio::time::Instant::now() + INJECTED_DEADLINE_SLACK;
    let (release, gate) = oneshot::channel::<()>();
    let (started_sender, started) = oneshot::channel::<()>();
    let guarded = tokio::spawn({
        let cancellation = cancellation.clone();
        async move {
            let operation = async move {
                let _ = started_sender.send(());
                let _ = gate.await;
                file.set_len(0)
                    .await
                    .map_err(|e| AppError::infrastructure_with_source("重置插件下载暂存失败", e))
            };
            guard_staging_side_effect(&cancellation, deadline, operation).await
        }
    });
    started.await.expect("operation must reach its await point");
    assert!(
        tokio::time::Instant::now() < deadline,
        "deadline must still be in the future when truncation starts waiting"
    );
    // Let the deadline actually expire during the waiting period, then allow the actual OS termination to occur.
    tokio::time::sleep_until(deadline).await;
    release.send(()).expect("release truncation");
    let error = guarded
        .await
        .expect("join guarded truncation")
        .expect_err("expired budget must be reported after the truncation ran");
    assert_eq!(error.public_code(), PublicErrorCode::Timeout);
    assert_eq!(
        std::fs::read(&path).expect("truncated staging").len(),
        0,
        "truncation already ran; timeout must not pretend nothing happened"
    );
}

/// After the malicious server fails to declare that it cannot receive requests with the specified
/// range, it will still attempt to send the request. However, any request that does not meet the
/// specified range will be rejected.
#[tokio::test]
async fn mismatched_content_range_is_rejected() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let mut stream = listener.accept().await.unwrap().0;
        read_request_head(&mut stream).await;
        stream
            .write_all(
                b"HTTP/1.1 206 Partial Content\r\nContent-Length: 3\r\nContent-Range: bytes 2-4/6\r\nConnection: close\r\n\r\ndef",
            )
            .await
            .unwrap();
    });
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("download");
    std::fs::write(&path, b"abc").unwrap();
    let (progress, _) = watch::channel(InstallProgress::Preparing);
    assert!(
        download(
            &asset(format!("http://{address}/plugin"), 6),
            &path,
            true,
            &progress,
            &CancellationToken::new()
        )
        .await
        .is_err()
    );
    server.await.unwrap();
    assert_eq!(std::fs::read(path).unwrap(), b"abc");
}

/// Legal. 206. No need to display ETag. If it is indeed missing, continuous transmission is allowed as long as the range validation fails.
///
/// Truncate 200 to establish a strong ETag anchor point. After the second request sends a
/// Range+If-Range header, the server returns a 206 status code without any ETag headers. The old
/// implementation would terminate the process as an error due to the missing ETag. Ultimately, the
/// integrity is still guaranteed by the installer's SHA/size and gate control mechanisms. This use
/// case only demonstrates that the transport layer accepts this legitimate format.
#[tokio::test]
async fn resume_206_without_echoed_etag_succeeds() {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("listener");
    let address = listener.local_addr().expect("address");
    let server = tokio::spawn(async move {
        for index in 0..2 {
            let mut stream = listener.accept().await.expect("accept").0;
            let request = read_request_head(&mut stream).await;
            if index == 0 {
                stream
                    .write_all(
                        b"HTTP/1.1 200 OK\r\nContent-Length: 6\r\nETag: \"keep\"\r\nConnection: close\r\n\r\nabc",
                    )
                    .await
                    .expect("first response");
            } else {
                // Confirmed that the subsequent transfer of the anchor point was successful. Additionally, the 206 response does not include any ETag information.
                assert!(request.contains("range: bytes=3-"), "{request}");
                assert!(request.contains("if-range: \"keep\""), "{request}");
                stream
                    .write_all(
                        b"HTTP/1.1 206 Partial Content\r\nContent-Length: 3\r\nContent-Range: bytes 3-5/6\r\nConnection: close\r\n\r\ndef",
                    )
                    .await
                    .expect("second response without etag");
            }
        }
    });
    let root = tempfile::tempdir().expect("temporary root");
    let path = root.path().join("download");
    let (progress, _) = watch::channel(InstallProgress::Preparing);
    download(
        &asset(format!("http://{address}/plugin"), 6),
        &path,
        true,
        &progress,
        &CancellationToken::new(),
    )
    .await
    .expect("206 without echoed etag is legal");
    server.await.expect("server");
    assert_eq!(
        std::fs::read(path).expect("download bytes"),
        b"abcdef",
        "resume must complete when the range check passes without an etag"
    );
}

/// 206 returned a weak ETag: It has a header, but the value is not strong. This indicates that the status is suspicious, and it’s necessary to reject the request conservatively.
#[tokio::test]
async fn resume_206_with_weak_echoed_etag_is_rejected() {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("listener");
    let address = listener.local_addr().expect("address");
    let server = tokio::spawn(async move {
        for index in 0..2 {
            let mut stream = listener.accept().await.expect("accept").0;
            let request = read_request_head(&mut stream).await;
            if index == 0 {
                stream
                    .write_all(
                        b"HTTP/1.1 200 OK\r\nContent-Length: 6\r\nETag: \"v1\"\r\nConnection: close\r\n\r\nabc",
                    )
                    .await
                    .expect("first response");
            } else {
                assert!(request.contains("if-range: \"v1\""), "{request}");
                let _ = stream
                    .write_all(
                        b"HTTP/1.1 206 Partial Content\r\nContent-Length: 3\r\nContent-Range: bytes 3-5/6\r\nETag: W/\"v1\"\r\nConnection: close\r\n\r\ndef",
                    )
                    .await;
            }
        }
    });
    let root = tempfile::tempdir().expect("temporary root");
    let path = root.path().join("download");
    let (progress, _) = watch::channel(InstallProgress::Preparing);
    let error = download(
        &asset(format!("http://{address}/plugin"), 6),
        &path,
        true,
        &progress,
        &CancellationToken::new(),
    )
    .await
    .expect_err("weak echoed etag must not pass as missing");
    assert_eq!(error.public_code(), PublicErrorCode::Invalid);
    server.await.expect("server");
    assert_eq!(
        std::fs::read(path).expect("prefix untouched"),
        b"abc",
        "suspicious echo must not extend the staging prefix"
    );
}

/// 206 Invalid response or multiple ETags: Parsing failure indicates suspicious response status. Such cases cannot be allowed to pass without proper handling.
#[tokio::test]
async fn resume_206_with_malformed_or_multiple_etags_is_rejected() {
    // Two suspicious output formats were observed using the same parameterization framework: invalid quotation marks and duplicate ETag headers.
    for (label, echo) in [
        ("malformed", "ETag: v1\r\n"),
        ("multiple", "ETag: \"v1\"\r\nETag: \"v1\"\r\n"),
    ] {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("listener");
        let address = listener.local_addr().expect("address");
        let echo = echo.to_owned();
        let server = tokio::spawn(async move {
            for index in 0..2 {
                let mut stream = listener.accept().await.expect("accept").0;
                let request = read_request_head(&mut stream).await;
                if index == 0 {
                    stream
                        .write_all(
                            b"HTTP/1.1 200 OK\r\nContent-Length: 6\r\nETag: \"v1\"\r\nConnection: close\r\n\r\nabc",
                        )
                        .await
                        .expect("first response");
                } else {
                    assert!(request.contains("if-range: \"v1\""), "{request}");
                    let response = format!(
                        "HTTP/1.1 206 Partial Content\r\nContent-Length: 3\r\nContent-Range: bytes 3-5/6\r\n{echo}Connection: close\r\n\r\ndef"
                    );
                    let _ = stream.write_all(response.as_bytes()).await;
                }
            }
        });
        let root = tempfile::tempdir().expect("temporary root");
        let path = root.path().join("download");
        std::fs::write(&path, b"abc").expect("seed partial");
        let (progress, _) = watch::channel(InstallProgress::Preparing);
        // Starting from a state where there are offsets and strong ETags as anchors requires a
        // complete two-step handshake process. In this case, we reuse the same mechanism used for
        // establishing anchors by truncating the request parameters. This ensures that the second
        // request actually includes both Range and If-Range headers.
        let error = tokio::time::timeout(
            Duration::from_secs(5),
            download(
                &asset(format!("http://{address}/plugin"), 6),
                &path,
                true,
                &progress,
                &CancellationToken::new(),
            ),
        )
        .await
        .expect("download must not hang")
        .expect_err(&format!(
            "{label} echoed etag must be rejected, not treated as missing"
        ));
        assert_eq!(error.public_code(), PublicErrorCode::Invalid);
        server.await.expect("server");
        // Old prefixes cannot be concatenated with suspicious responses; the first set of truncated bytes remains intact.
        let prefix = std::fs::read(&path).expect("staging bytes");
        assert!(
            prefix.starts_with(b"abc") && prefix.len() <= 6,
            "{label}: suspicious echo must not extend staging: {prefix:?}"
        );
    }
}

/// 206 displayed different strong ETags: the version has changed, and it is rejected as it conflicts with existing use cases.
#[tokio::test]
async fn resume_206_with_explicitly_different_etag_is_rejected() {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("listener");
    let address = listener.local_addr().expect("address");
    let server = tokio::spawn(async move {
        for index in 0..2 {
            let mut stream = listener.accept().await.expect("accept").0;
            let request = read_request_head(&mut stream).await;
            if index == 0 {
                stream
                    .write_all(
                        b"HTTP/1.1 200 OK\r\nContent-Length: 6\r\nETag: \"v1\"\r\nConnection: close\r\n\r\nabc",
                    )
                    .await
                    .expect("first response");
            } else {
                assert!(request.contains("if-range: \"v1\""), "{request}");
                let _ = stream
                    .write_all(
                        b"HTTP/1.1 206 Partial Content\r\nContent-Length: 3\r\nContent-Range: bytes 3-5/6\r\nETag: \"v2\"\r\nConnection: close\r\n\r\ndef",
                    )
                    .await;
            }
        }
    });
    let root = tempfile::tempdir().expect("temporary root");
    let path = root.path().join("download");
    let (progress, _) = watch::channel(InstallProgress::Preparing);
    let error = download(
        &asset(format!("http://{address}/plugin"), 6),
        &path,
        true,
        &progress,
        &CancellationToken::new(),
    )
    .await
    .expect_err("different strong etag must be rejected");
    assert_eq!(error.public_code(), PublicErrorCode::Invalid);
    server.await.expect("server");
    assert_eq!(
        std::fs::read(path).expect("prefix untouched"),
        b"abc",
        "mismatched echo must not extend the staging prefix"
    );
}

/// When the “Range” is actually sent out, it is necessary to reject any requests where the starting point of the 206 range does not match the request prefix.
///
/// The start of use case `bytes 1-5/6` does not match the request `bytes=3-`, resulting in a
/// failure at the prefix matching stage. End=5 is not less than offset=3. This use case only covers
/// the starting point and does not connect to any branches. The endpoint validation is handled by
/// `resume_206_with_*`, while other use cases are validated separately.
#[tokio::test]
async fn resume_206_with_mismatched_range_start_is_rejected() {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("listener");
    let address = listener.local_addr().expect("address");
    let requests = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&requests);
    let server = tokio::spawn(async move {
        while counter.load(Ordering::SeqCst) < 2 {
            let Some(mut stream) = accept_before(&listener, Duration::from_secs(2)).await else {
                break;
            };
            let index = counter.fetch_add(1, Ordering::SeqCst);
            let request = read_request_head(&mut stream).await;
            if index == 0 {
                stream
                    .write_all(
                        b"HTTP/1.1 200 OK\r\nContent-Length: 6\r\nETag: \"v1\"\r\nConnection: close\r\n\r\nabc",
                    )
                    .await
                    .expect("first response");
            } else {
                assert!(request.contains("range: bytes=3-"), "{request}");
                // The request continues from byte 3, but the response claims to start from byte 1. The starting points are not consistent.
                let _ = stream
                    .write_all(
                        b"HTTP/1.1 206 Partial Content\r\nContent-Length: 5\r\nContent-Range: bytes 1-5/6\r\nConnection: close\r\n\r\ndef",
                    )
                    .await;
            }
        }
    });
    let root = tempfile::tempdir().expect("temporary root");
    let path = root.path().join("download");
    let (progress, _) = watch::channel(InstallProgress::Preparing);
    let error = download(
        &asset(format!("http://{address}/plugin"), 6),
        &path,
        true,
        &progress,
        &CancellationToken::new(),
    )
    .await
    .expect_err("range start disconnected from the confirmed prefix must be rejected");
    assert_eq!(error.public_code(), PublicErrorCode::Invalid);
    // For the public_message case, there is a distinction between rejected requests and those that
    // fail due to incorrect prefix matching. In such cases, the error message will be “Invalid
    // range”. Additionally, checks for response length consistency (offset!= response_end) will
    // also result in an Invalid error. However, since the error message is clear enough, it’s
    // possible to distinguish between these errors and those caused by other issues. Therefore,
    // using a fixed error message can help differentiate between these errors more effectively.
    assert_eq!(error.public_message(), "插件续传范围无效");
    server.await.expect("server");
    assert_eq!(
        requests.load(Ordering::SeqCst),
        2,
        "header-level rejection must not trigger further requests; the count is a \
         sanity signal, the distinguishing proof is the message above"
    );
    assert_eq!(
        std::fs::read(path).expect("prefix untouched"),
        b"abc",
        "disconnected range must not be appended"
    );
}

/// After the Range is actually sent out, any end point within the range of 206 should be rejected, as they contain prefixes that have already been confirmed to be invalid.
///
/// Sample `bytes 3-2/6`: The start part is connected to the request, but end=2 < offset=3. It
/// matches `end < offset` validation criteria. Total=6 is consistent with the directory structure,
/// so it will not be rejected due to excessive quantity checks. The request count assertion
/// distinguishes between immediate rejections due to header range errors and errors in the
/// body/transmission (which will be retried).
#[tokio::test]
async fn resume_206_with_end_below_confirmed_offset_is_rejected() {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("listener");
    let address = listener.local_addr().expect("address");
    let requests = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&requests);
    let server = tokio::spawn(async move {
        while counter.load(Ordering::SeqCst) < 2 {
            let Some(mut stream) = accept_before(&listener, Duration::from_secs(2)).await else {
                break;
            };
            let index = counter.fetch_add(1, Ordering::SeqCst);
            let request = read_request_head(&mut stream).await;
            if index == 0 {
                stream
                    .write_all(
                        b"HTTP/1.1 200 OK\r\nContent-Length: 6\r\nETag: \"v1\"\r\nConnection: close\r\n\r\nabc",
                    )
                    .await
                    .expect("first response");
            } else {
                assert!(request.contains("range: bytes=3-"), "{request}");
                let _ = stream
                    .write_all(
                        b"HTTP/1.1 206 Partial Content\r\nContent-Length: 0\r\nContent-Range: bytes 3-2/6\r\nConnection: close\r\n\r\n",
                    )
                    .await;
            }
        }
    });
    let root = tempfile::tempdir().expect("temporary root");
    let path = root.path().join("download");
    let (progress, _) = watch::channel(InstallProgress::Preparing);
    let error = download(
        &asset(format!("http://{address}/plugin"), 6),
        &path,
        true,
        &progress,
        &CancellationToken::new(),
    )
    .await
    .expect_err("range end below the confirmed prefix must be rejected");
    assert_eq!(error.public_code(), PublicErrorCode::Invalid);
    // Error occurred during header verification at the <offset> position, resulting in an “Invalid
    // Range” error message. After removing this verification mechanism, an empty response will be
    // returned during subsequent length checks, leading to another Invalid error message.
    // Therefore, the fixed code needs to distinguish between these two situations.
    assert_eq!(error.public_message(), "插件续传范围不匹配");
    server.await.expect("server");
    assert_eq!(
        requests.load(Ordering::SeqCst),
        2,
        "header-level rejection must not trigger further requests; the count is a \
         sanity signal, the distinguishing proof is the message above"
    );
    assert_eq!(
        std::fs::read(path).expect("prefix untouched"),
        b"abc",
        "end below the confirmed prefix must not be appended"
    );
}

/// After the Range is actually issued, any end point within the 206 range that exceeds the total limit must be rejected.
///
/// Sample `bytes 3-6/6`: The start boundary is consistent with the total of 6 bytes, which matches
/// the directory structure. However, the valid end point for 6-byte resources is at most 5 bytes.
/// `end >= total` must reject such requests. The response body contains no data, and any errors
/// must originate from the header verification. The request count assertion also excludes false
/// positives due to errors in the body or transmission process.
#[tokio::test]
async fn resume_206_with_end_at_or_beyond_total_is_rejected() {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("listener");
    let address = listener.local_addr().expect("address");
    let requests = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&requests);
    let server = tokio::spawn(async move {
        while counter.load(Ordering::SeqCst) < 2 {
            let Some(mut stream) = accept_before(&listener, Duration::from_secs(2)).await else {
                break;
            };
            let index = counter.fetch_add(1, Ordering::SeqCst);
            let request = read_request_head(&mut stream).await;
            if index == 0 {
                stream
                    .write_all(
                        b"HTTP/1.1 200 OK\r\nContent-Length: 6\r\nETag: \"v1\"\r\nConnection: close\r\n\r\nabc",
                    )
                    .await
                    .expect("first response");
            } else {
                assert!(request.contains("range: bytes=3-"), "{request}");
                let _ = stream
                    .write_all(
                        b"HTTP/1.1 206 Partial Content\r\nContent-Length: 0\r\nContent-Range: bytes 3-6/6\r\nConnection: close\r\n\r\n",
                    )
                    .await;
            }
        }
    });
    let root = tempfile::tempdir().expect("temporary root");
    let path = root.path().join("download");
    let (progress, _) = watch::channel(InstallProgress::Preparing);
    let error = download(
        &asset(format!("http://{address}/plugin"), 6),
        &path,
        true,
        &progress,
        &CancellationToken::new(),
    )
    .await
    .expect_err("range end at or beyond the total must be rejected");
    assert_eq!(error.public_code(), PublicErrorCode::Invalid);
    // If end >= total is true at the header validation step, it will result in an "range mismatch"
    // error. In cases where there is no such validation, the issue will be handled during
    // subsequent length checks, and a separate Invalid message will be generated to distinguish
    // between these two situations.
    assert_eq!(error.public_message(), "插件续传范围不匹配");
    server.await.expect("server");
    assert_eq!(
        requests.load(Ordering::SeqCst),
        2,
        "header-level rejection must not trigger further requests; the count is a \
         sanity signal, the distinguishing proof is the message above"
    );
    assert_eq!(
        std::fs::read(path).expect("prefix untouched"),
        b"abc",
        "end beyond the total must not be appended"
    );
}

/// After the actual range is determined, the total amount claimed by 206 does not match the directory size specified. Therefore, this request must be rejected.
#[tokio::test]
async fn resume_206_with_wrong_total_is_rejected() {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("listener");
    let address = listener.local_addr().expect("address");
    let server = tokio::spawn(async move {
        for index in 0..2 {
            let mut stream = listener.accept().await.expect("accept").0;
            let request = read_request_head(&mut stream).await;
            if index == 0 {
                stream
                    .write_all(
                        b"HTTP/1.1 200 OK\r\nContent-Length: 6\r\nETag: \"v1\"\r\nConnection: close\r\n\r\nabc",
                    )
                    .await
                    .expect("first response");
            } else {
                assert!(request.contains("range: bytes=3-"), "{request}");
                // The intervals between sections are consistent, but the total amount does not match the information in the signature directory. There seems to be another version of the document, or perhaps the statements are falsified.
                let _ = stream
                    .write_all(
                        b"HTTP/1.1 206 Partial Content\r\nContent-Length: 7\r\nContent-Range: bytes 3-9/10\r\nConnection: close\r\n\r\ndefghij",
                    )
                    .await;
            }
        }
    });
    let root = tempfile::tempdir().expect("temporary root");
    let path = root.path().join("download");
    let (progress, _) = watch::channel(InstallProgress::Preparing);
    let error = download(
        &asset(format!("http://{address}/plugin"), 6),
        &path,
        true,
        &progress,
        &CancellationToken::new(),
    )
    .await
    .expect_err("total mismatch against the signed size must be rejected");
    assert_eq!(error.public_code(), PublicErrorCode::Invalid);
    // The total value does not match the values at the header verification step, resulting in an
    // “Invalid Range” error message. After removing this verification step, any response that is
    // truncated will be flagged as an “Invalid” entry. The fixed format allows for a clear
    // distinction between these two types of errors.
    assert_eq!(error.public_message(), "插件续传范围不匹配");
    server.await.expect("server");
    assert_eq!(
        std::fs::read(path).expect("prefix untouched"),
        b"abc",
        "wrong-total range must not be appended"
    );
}

/// ETAGC allows commas as part of the value. A valid strong value like “a,b” must be sent as an If-Range request, and the transfer must succeed.
///
/// If the classification mistakenly treats commas as invalid characters, this use case will
/// degenerate into re-fetching the entire package. The second request will no longer carry an
/// If-Range parameter, resulting in an assertion failure—this prevents commas from being wrongly
/// rejected during regression.
#[tokio::test]
async fn comma_inside_etag_is_a_valid_strong_anchor() {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("listener");
    let address = listener.local_addr().expect("address");
    let server = tokio::spawn(async move {
        for index in 0..2 {
            let mut stream = listener.accept().await.expect("accept").0;
            let request = read_request_head(&mut stream).await;
            if index == 0 {
                stream
                    .write_all(
                        b"HTTP/1.1 200 OK\r\nContent-Length: 6\r\nETag: \"a,b\"\r\nConnection: close\r\n\r\nabc",
                    )
                    .await
                    .expect("first response");
            } else {
                // The anchor point is indeed sent in the form of a valid constant value. The number 206 is displayed as part of this constant value.
                assert!(request.contains("range: bytes=3-"), "{request}");
                assert!(request.contains("if-range: \"a,b\""), "{request}");
                stream
                    .write_all(
                        b"HTTP/1.1 206 Partial Content\r\nContent-Length: 3\r\nContent-Range: bytes 3-5/6\r\nETag: \"a,b\"\r\nConnection: close\r\n\r\ndef",
                    )
                    .await
                    .expect("second response");
            }
        }
    });
    let root = tempfile::tempdir().expect("temporary root");
    let path = root.path().join("download");
    let (progress, _) = watch::channel(InstallProgress::Preparing);
    download(
        &asset(format!("http://{address}/plugin"), 6),
        &path,
        true,
        &progress,
        &CancellationToken::new(),
    )
    .await
    .expect("comma etag is a valid strong anchor");
    server.await.expect("server");
    assert_eq!(
        std::fs::read(path).expect("download bytes"),
        b"abcdef",
        "valid comma etag must resume, not refetch"
    );
}

/// When the cleanup is completed due to transmission errors, even if all declared bytes have been processed, the exceptions cannot be ignored as if they were successful.
///
/// Using a chunked response without sending the termination block can lead to error certainty: The
/// data that has been sent is exactly equal to the declared length, but there is a missing
/// termination block (a block of length 0). As a result, the receiver can only detect transmission
/// errors or deadline timeouts. It is impossible to correctly determine the normal end of the
/// stream.
#[tokio::test]
async fn body_error_at_full_size_is_a_failure_not_success() {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("listener");
    let address = listener.local_addr().expect("address");
    let server = tokio::spawn(async move {
        let mut stream = listener.accept().await.expect("accept").0;
        read_request_head(&mut stream).await;
        // It indicates a chunked frame with 6 bytes remaining to be read, but no termination block
        // of length 0 is sent. The 6 data bytes match the directory size, allowing for successful
        // storage of all data in memory.
        stream
            .write_all(
                b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: keep-alive\r\n\r\n6\r\nabcdef\r\n",
            )
            .await
            .expect("chunked body without terminator");
        stream.flush().await.expect("flush");
        // Keep the connection open: The client will either encounter a timeout when trying to
        // terminate the process, or receive a transmission error due to the connection being closed
        // by external factors. Both scenarios must lead to failure, not success.
        let mut pending = [0u8; 1];
        let _ = tokio::time::timeout(Duration::from_secs(10), stream.read(&mut pending)).await;
    });
    let root = tempfile::tempdir().expect("temporary root");
    let path = root.path().join("download");
    let (progress, _) = watch::channel(InstallProgress::Preparing);
    // Inject a timeout path for the deadline verification, without waiting for the actual download
    // budget to complete. A 5-second delay is the remaining time for the slow runner environment
    // (on macOS CI, the client may disconnect before the request headers are fully sent, causing
    // the server to miss the entire request). The server does not send a termination block, but the
    // deadline will still expire during the body reading phase. The assertion remains unchanged.
    // The outer window also reserves a 5-second cleanup period.
    let error = tokio::time::timeout(
        Duration::from_secs(10),
        download_until(
            &asset(format!("http://{address}/plugin"), 6),
            &path,
            &progress,
            &CancellationToken::new(),
            tokio::time::Instant::now() + Duration::from_secs(5),
        ),
    )
    .await
    .expect("download must not hang past the injected deadline")
    .expect_err("missing terminal chunk must not report success");
    assert_eq!(
        error.public_code(),
        PublicErrorCode::Timeout,
        "deterministic path is the injected deadline expiring during body read"
    );
    server.await.expect("server");
    assert_eq!(
        std::fs::read(path).expect("received bytes").len(),
        6,
        "all declared bytes arrived; only the framing failed"
    );
}

/// Once the number of retries reaches zero, a failure must be reported. Additionally, the server can only handle up to four requests at a time; further retries are not allowed.
#[tokio::test]
async fn exhausted_attempts_return_failure_after_four_requests() {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("listener");
    let address = listener.local_addr().expect("address");
    let requests = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&requests);
    let server = tokio::spawn(async move {
        while counter.load(Ordering::SeqCst) < 4 {
            let Some(mut stream) = accept_before(&listener, Duration::from_secs(2)).await else {
                break;
            };
            counter.fetch_add(1, Ordering::SeqCst);
            read_request_head(&mut stream).await;
            // Every time, the connection is terminated before the declaration of the length,
            // allowing the client to continue only through further uploads. When ETag is not
            // available, the entire package needs to be re-downloaded each time. The total number
            // of requests remains four.
            stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 6\r\nConnection: close\r\n\r\nabc")
                .await
                .expect("truncated response");
        }
    });
    let root = tempfile::tempdir().expect("temporary root");
    let path = root.path().join("download");
    let (progress, _) = watch::channel(InstallProgress::Preparing);
    assert!(
        download(
            &asset(format!("http://{address}/plugin"), 6),
            &path,
            true,
            &progress,
            &CancellationToken::new()
        )
        .await
        .is_err(),
        "exhausted retries must not report success"
    );
    server.await.expect("server");
    assert_eq!(
        requests.load(Ordering::SeqCst),
        4,
        "retry cap must stay at four attempts"
    );
}
