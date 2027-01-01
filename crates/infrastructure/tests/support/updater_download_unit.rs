//! Updated the tests for private transmission and verification procedures related to download adapters.
//!
//! @author kongweiguang

use std::{error::Error as StdError, future::Future, time::Duration};

use cargo_packager_updater::reqwest::{Url, header::HeaderMap};
use kerminal_application::{AppError, UpdateProgress};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    net::TcpStream,
    task::JoinHandle,
};
use tokio_rustls::server::TlsStream;
use tokio_util::sync::CancellationToken;

use super::super::tls_test_support as tls;

const FIXTURE_PUBLIC_KEY: &str = "RWQf6LRCGA9i53mlYecO4IzT51TGPpvWucNSCh1CBM0QTaLn73Y7GFO3";
const FIXTURE_SIGNATURE: &str = concat!(
    "untrusted comment: signature from minisign secret key\n",
    "RUQf6LRCGA9i559r3g7V1qNyJDApGip8MfqcadIgT9CuhV3EMhHoN1mGTkUidF/",
    "z7SrlQgXdy8ofjb7bNJJylDOocrCo8KLzZwo=\n",
    "trusted comment: timestamp:1556193335\tfile:test\n",
    "y/rUw2y8/hOUYjZU71eHp/Wo1KZ40fGy2VJEDl34XMJM+TX48Ss/17u3IvIfbVR1FkZZSNCisQbuQY+bHwhEBg=="
);

/// Read the client’s request headers before invoking the handler, to prevent the server from closing the connection due to unread data.
///
/// When macOS closes a connection, if there is still unread data in the receive buffer, an RST will
/// be sent. An RST may cause the client to discard responses that have been received but not yet
/// read, resulting in occasional transport layer errors ("Update packet download failed"). It's
/// important to read all the requested data before closing the connection, which should result in a
/// normal FIN signal. If the reading fails or times out, the request should be returned
/// immediately, allowing the test to expose the problem through transmission errors rather than
/// causing it to hang.
async fn drain_request<S>(stream: &mut S)
where
    S: AsyncRead + Unpin,
{
    let mut buffer = [0_u8; 1024];
    let mut received = Vec::new();
    let _ = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            match stream.read(&mut buffer).await {
                Ok(0) => break,
                Ok(read) => {
                    received.extend_from_slice(&buffer[..read]);
                    if received.windows(4).any(|window| window == b"\r\n\r\n")
                        || received.len() > 16 * 1024
                    {
                        break;
                    }
                }
                Err(_) => break,
            }
        }
    })
    .await;
}

/// Create an HTTPS service that is only used for testing purposes. Keep the same TLS verification settings as the official product.
///
/// If the connection or TLS handshake fails, a diagnostic message will be printed and the test task will be terminated. The handler will only be called if the handshake succeeds.
async fn local_server<F, Fut>(handler: F) -> (Url, JoinHandle<()>)
where
    F: FnOnce(TlsStream<TcpStream>) -> Fut + Send + 'static,
    Fut: Future<Output = ()> + Send + 'static,
{
    let (listener, address) = tls::bind_loopback().await;
    let acceptor = tls::test_tls_acceptor();
    let task = tokio::spawn(async move {
        match listener.accept().await {
            Ok((stream, _)) => match acceptor.accept(stream).await {
                Ok(mut stream) => {
                    drain_request(&mut stream).await;
                    handler(stream).await;
                }
                Err(error) => eprintln!("updater test TLS handshake failed: {error}"),
            },
            Err(error) => eprintln!("updater test listener accept failed: {error}"),
        }
    });
    (tls::https_url(address, "/update"), task)
}

/// Expand the underlying source chain of AppError, so that CI can distinguish between timeouts, TLS certificates, and connection resets.
///
/// The Display/Debug of AppError only outputs masked messages. When an assertion fails, only
/// “Update package download failed” is displayed, making it impossible to determine the root cause.
/// In testing assertions, the source data is read layer by layer, without changing the way
/// production errors are displayed.
fn error_chain(error: &(dyn StdError + 'static)) -> String {
    let mut chain = vec![error.to_string()];
    let mut current = error.source();
    while let Some(source) = current {
        chain.push(source.to_string());
        current = source.source();
    }
    chain.join(" <- ")
}

/// Prepare the public test key according to the double-layer Base64 format of the cargo-packager-updater, without including private key materials.
fn signature_material() -> (String, String) {
    use base64::{Engine, engine::general_purpose::STANDARD};

    let public_key = format!("untrusted comment: test key\n{FIXTURE_PUBLIC_KEY}");
    (
        STANDARD.encode(public_key),
        STANDARD.encode(FIXTURE_SIGNATURE),
    )
}

/// A complete and valid HTTPS/HTTP response is written; the header section is explicitly terminated to prevent the client from continuing to process the response as if it were an incomplete request.
async fn write_response<S>(mut stream: S, status: &str, headers: &str, body: &[u8])
where
    S: AsyncWrite + Unpin,
{
    let head = format!("HTTP/1.1 {status}\r\n{headers}\r\n\r\n");
    let _ = stream.write_all(head.as_bytes()).await;
    let _ = stream.write_all(body).await;
    let _ = stream.flush().await;
}

/// Map the fixed test parameters to the production private input structure. Keep the same transmission and signature verification processes, as well as the original test constraints.
///
/// The timeout is only used as a margin in the test environment: on slow runners running on macOS,
/// the TLS handshake and the first packet may take more than 10 seconds. If the upper limit is set
/// too low, the client will report a transport layer error before receiving a 302 response, thereby
/// masking the semantic meaning of the degraded rejection. By setting the timeout to 30 seconds,
/// sufficient time is allowed for slow runners to complete their tasks. For the remaining use
/// cases, where assertions are related to protocol or verification errors, these errors are
/// reported immediately after the first packet is sent. Lifting the upper limit does not affect the
/// conclusions drawn from these use cases.
///
/// @author kongweiguang
fn start_download(
    url: Url,
    cancellation: CancellationToken,
    max_bytes: u64,
) -> (
    JoinHandle<Result<Vec<u8>, AppError>>,
    tokio::sync::watch::Receiver<UpdateProgress>,
) {
    start_download_with_timeout(url, cancellation, max_bytes, Duration::from_secs(30))
}

/// Specify a short timeout for the retransmission transmission. Other download tests should continue to reserve enough time for the TLS handshake.
fn start_download_with_timeout(
    url: Url,
    cancellation: CancellationToken,
    max_bytes: u64,
    timeout: Duration,
) -> (
    JoinHandle<Result<Vec<u8>, AppError>>,
    tokio::sync::watch::Receiver<UpdateProgress>,
) {
    use super::{DownloadControl, VerifiedDownloadRequest, download_verified};

    let (public_key, signature) = signature_material();
    let (progress, receiver) = tokio::sync::watch::channel(UpdateProgress::default());
    let trust_roots = vec![tls::trusted_test_root()];
    let task = tokio::spawn(async move {
        download_verified(
            VerifiedDownloadRequest {
                url,
                public_key,
                signature,
                headers: HeaderMap::new(),
                timeout: Some(timeout),
                max_bytes,
                additional_trust_roots: &trust_roots,
            },
            DownloadControl {
                cancellation,
                progress,
            },
        )
        .await
    });
    (task, receiver)
}

/// Wait for the single isolated download task to complete, then unlink the JoinHandle used for testing.
async fn download(
    url: Url,
    cancellation: CancellationToken,
    max_bytes: u64,
) -> Result<Vec<u8>, AppError> {
    let (task, _) = start_download(url, cancellation, max_bytes);
    task.await.expect("join local download task")
}

/// Only those test signatures that fully cover the expected range of bytes can be downloaded through the download adapter. The same applies to all versions of the Minisign SDK.
#[tokio::test]
async fn verifies_complete_download_with_sdk_compatible_signature() {
    let (url, server) = local_server(|stream| async move {
        write_response(
            stream,
            "200 OK",
            "Content-Length: 4\r\nConnection: close",
            b"test",
        )
        .await;
    })
    .await;

    let bytes = download(url, CancellationToken::new(), 16)
        .await
        .expect("verify known Minisign vector");
    server.await.expect("join local server");
    assert_eq!(bytes, b"test");
}

/// Any changes to the bytes must be detected and blocked through signature verification, before the candidate file can be installed.
#[tokio::test]
async fn rejects_tampered_update_bytes() {
    let (url, server) = local_server(|stream| async move {
        write_response(
            stream,
            "200 OK",
            "Content-Length: 3\r\nConnection: close",
            b"bad",
        )
        .await;
    })
    .await;

    let error = download(url, CancellationToken::new(), 16)
        .await
        .expect_err("tampered payload must fail Minisign verification");
    server.await.expect("join local server");
    assert_eq!(error.public_message(), "更新包签名校验失败");
}

/// The real HTTPS client will retain the original 302 response when encountering a downgrade redirect, avoiding connecting to the plaintext target.
#[tokio::test]
async fn https_download_client_does_not_follow_loopback_http_redirect() {
    let (url, server) = local_server(|stream| async move {
        write_response(
            stream,
            "302 Found",
            "Location: http://127.0.0.1:1/file\r\nContent-Length: 0\r\nConnection: close",
            b"",
        )
        .await;
    })
    .await;

    let error = download(url, CancellationToken::new(), 16)
        .await
        .expect_err("HTTP downgrade redirect must not return a package");
    server.await.expect("join downgrade redirect server");
    assert_eq!(
        error.public_message(),
        "更新服务器未能提供安装包",
        "unexpected download error chain: {}",
        error_chain(&error)
    );
}

/// When the Content-Length field exceeds the allowed limit, requests will be rejected before reading the response body. This prevents unnecessary reservations or cache updates due to exceeding the limit.
#[tokio::test]
async fn rejects_oversized_declared_body_before_reading_it() {
    let (url, server) = local_server(|stream| async move {
        write_response(
            stream,
            "200 OK",
            "Content-Length: 1024\r\nConnection: close",
            b"",
        )
        .await;
    })
    .await;

    let error = download(url, CancellationToken::new(), 16)
        .await
        .expect_err("declared oversized body must fail");
    server.await.expect("join local server");
    assert_eq!(error.public_message(), "更新包超过允许的大小限制");
}

/// Even when the total length is not specified, a hard limit will still be applied, and the limit will be calculated by adding up the lengths of individual chunks.
#[tokio::test]
async fn rejects_chunked_body_when_cumulative_bytes_exceed_limit() {
    let (url, server) = local_server(|mut stream| async move {
        let head = "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n";
        let _ = stream.write_all(head.as_bytes()).await;
        let _ = stream.write_all(b"3\r\nabc\r\n3\r\ndef\r\n0\r\n\r\n").await;
        let _ = stream.flush().await;
    })
    .await;

    let error = download(url, CancellationToken::new(), 4)
        .await
        .expect_err("cumulative chunked body must fail");
    server.await.expect("join local server");
    assert_eq!(error.public_message(), "更新包超过允许的大小限制");
}

/// The network should respond to the cancellation token instead of waiting for the server to finish reading or facing a global SDK timeout.
#[tokio::test]
async fn cancels_while_waiting_for_next_body_chunk() {
    let (url, server) = local_server(|mut stream| async move {
        let head = "HTTP/1.1 200 OK\r\nContent-Length: 8\r\nConnection: close\r\n\r\n";
        let _ = stream.write_all(head.as_bytes()).await;
        let _ = stream.write_all(b"test").await;
        let _ = stream.flush().await;
        tokio::time::sleep(Duration::from_secs(2)).await;
        let _ = stream.write_all(b"test").await;
    })
    .await;
    let cancellation = CancellationToken::new();
    let (download_task, mut progress) = start_download(url, cancellation.clone(), 16);
    // Here, we only wait for the local TLS handshake and the arrival of the first block. This is
    // part of the environment preparation, and it does not participate in canceling semantic
    // assertions. On high-load CI runners, 300ms is not enough to establish a connection.
    // Therefore, the time limit should be extended to 5 seconds to avoid false positives.
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if progress.borrow_and_update().received_bytes > 0 {
                break;
            }
            progress
                .changed()
                .await
                .expect("observe first response chunk");
        }
    })
    .await
    .expect("receive first chunk before testing cancellation");
    cancellation.cancel();

    let result = tokio::time::timeout(Duration::from_millis(300), download_task)
        .await
        .expect("cancellation must not wait for server timeout")
        .expect("join canceled downloader");
    server.abort();
    assert_eq!(
        result
            .expect_err("canceled response must not produce installable bytes")
            .public_message(),
        "更新下载已取消"
    );
}

/// Stalled content should be mapped to a timeout category that allows for retrying. Content that has not completed the verification process cannot be stored in the cache.
#[tokio::test]
async fn reports_timeout_while_waiting_for_update_body() {
    let (url, server) = local_server(|mut stream| async move {
        let head = b"HTTP/1.1 200 OK\r\nContent-Length: 4\r\nConnection: close\r\n\r\nt";
        stream.write_all(head).await.expect("发送部分正文");
        stream.flush().await.expect("提交部分正文");
        std::future::pending::<()>().await;
    })
    .await;
    let (download_task, _) =
        start_download_with_timeout(url, CancellationToken::new(), 16, Duration::from_secs(1));
    let error = download_task
        .await
        .expect("等待下载任务")
        .expect_err("不完整的响应不能用于安装");
    server.abort();
    assert_eq!(
        error.public_code(),
        kerminal_application::PublicErrorCode::Timeout
    );
}

/// Initial HTTPS and HTTPS redirection functions are available. However, downgrading to older protocols, handling URL credentials, and cross-source redirects with authentication headers will be blocked.
#[test]
fn rejects_unsafe_redirect_targets_and_authenticated_cross_origin_redirects() {
    let source = Url::parse("https://updates.example.com/file").expect("parse source URL");
    let https_target = Url::parse("https://assets.example.net/file").expect("parse HTTPS target");
    let http_target = Url::parse("http://127.0.0.1:8080/file").expect("parse loopback HTTP target");
    let credential_target =
        Url::parse("https://user:secret@assets.example.net/file").expect("parse credential URL");
    let same_origin_target =
        Url::parse("https://updates.example.com/next").expect("parse same-origin target");

    assert!(super::redirect_allowed(
        std::slice::from_ref(&source),
        &https_target,
        false
    ));
    assert!(!super::redirect_allowed(
        std::slice::from_ref(&source),
        &http_target,
        false
    ));
    assert!(!super::redirect_allowed(
        std::slice::from_ref(&source),
        &credential_target,
        false
    ));
    assert!(!super::redirect_allowed(
        std::slice::from_ref(&source),
        &https_target,
        true
    ));
    assert!(super::redirect_allowed(
        std::slice::from_ref(&source),
        &same_origin_target,
        false
    ));
}

/// The canceled task will be terminated immediately before parsing the signature, establishing a client connection, or opening a network connection.
#[tokio::test]
async fn honors_cancellation_before_network_setup() {
    let url = Url::parse("https://updates.example.com/file").expect("parse update URL");
    let cancellation = CancellationToken::new();
    cancellation.cancel();

    let error = download(url, cancellation, 16)
        .await
        .expect_err("canceled update must not start");
    assert_eq!(error.public_message(), "更新下载已取消");
}
