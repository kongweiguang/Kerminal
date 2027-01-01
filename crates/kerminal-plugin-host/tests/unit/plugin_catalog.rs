//! Configurable directories, source isolation, and signature-free caching for regression purposes.
//! @author kongweiguang

use super::*;
use kerminal_domain::plugins::PluginId;
use serde_json::json;
use std::sync::atomic::{AtomicUsize, Ordering};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
    time::{Duration, timeout},
};

/// Filtering results using real directory caches and local HTTP response validation icons, with the ability to reuse these filters within the process.
#[tokio::test]
async fn catalog_icon_accepts_svg_and_rejects_html() -> Result<(), Box<dyn std::error::Error>> {
    for (body, accepted) in [("<svg></svg>", true), ("<html><svg></svg></html>", false)] {
        let (url, server) = serve_once("200 OK", body).await;
        let root = tempfile::tempdir()?;
        let client = CatalogClient::new(StorageCoordinator::new(root.path()), "")?;
        let mut cached = cache_with_readme("fixture", 1, &url);
        let mut raw: serde_json::Value = serde_json::from_str(&cached.raw)?;
        raw["plugins"][0]["icon_url"] = serde_json::Value::String(url);
        cached.raw = serde_json::to_string(&raw)?;
        client.persist(&state(&client), &cached)?;
        let id = PluginId::parse("acme.tool")?;
        let icon = client.icon(&id, CancellationToken::new()).await?;
        assert_eq!(icon.is_some(), accepted);
        server.await?;
        if accepted {
            assert_eq!(
                client.icon(&id, CancellationToken::new()).await?.as_deref(),
                Some(body.as_bytes())
            );
        }
    }
    Ok(())
}

/// When the icon’s URL is missing, no network requests will be sent, but the directory entries will still be displayed properly.
#[tokio::test]
async fn catalog_icon_missing_url_returns_none() -> Result<(), Box<dyn std::error::Error>> {
    let root = tempfile::tempdir()?;
    let client = CatalogClient::new(StorageCoordinator::new(root.path()), "")?;
    client.persist(
        &state(&client),
        &cache_with_readme("fixture", 1, "http://127.0.0.1/readme"),
    )?;
    let id = PluginId::parse("acme.tool")?;
    assert!(client.icon(&id, CancellationToken::new()).await?.is_none());
    Ok(())
}

/// The testing assembly retains the old three-parameter calling structure, thereby avoiding unnecessary changes to the calling points during installation process testing. This helps prevent issues related to the deletion of public keys.
///
/// It should be placed in the external testing module, not in the product implementation. The
/// architecture gate only allows the `cfg(test)` module to point to `tests/` as a reference. The
/// dedicated test constructors must remain in `tests/` along with the test implementations. This
/// module is only used during testing; it will not be included in the production binary.
impl CatalogClient {
    /// The "key" parameter in the old three-parameter format is no longer useful. Keeping this parameter is merely to avoid disturbing any calling points during the installation process.
    pub fn testing(storage: StorageCoordinator, url: String, _key: String) -> Self {
        Self::new(storage, &url).expect("测试目录地址必须有效")
    }
}

/// Current source snapshot; after switching the source, it must be re-obtained. Testing cannot reuse the old snapshot to write to the cache.
fn state(client: &CatalogClient) -> SourceState {
    client.source_snapshot().expect("source snapshot")
}

/// The cache path is determined by the source snapshot. During testing, we directly compare the persist to disk and isolated states using the same file name.
fn cache_path(root: &Path, source: &SourceState) -> PathBuf {
    root.join("plugins")
        .join("catalog-cache")
        .join(&source.cache_file)
}

/// The original text of the “minimum legal directory” is `spaced`. This name is used solely for formatting purposes, and serves to verify that the identity digest is indeed based on the original bytes.
fn raw_catalog(source_id: &str, sequence: u64, spaced: bool) -> String {
    if spaced {
        format!(
            "{{ \"schema\":1, \"source_id\":\"{source_id}\", \"sequence\":{sequence}, \"plugins\":[]}}"
        )
    } else {
        format!(
            "{{\"schema\":1,\"source_id\":\"{source_id}\",\"sequence\":{sequence},\"plugins\":[]}}"
        )
    }
}

/// No signatures will be generated for the new cache. `signature` can be left empty to ensure that the written format is compatible with the reading of the old cache.
fn cache(source_id: &str, sequence: u64, spaced: bool) -> Cache {
    Cache {
        raw: raw_catalog(source_id, sequence, spaced),
        signature: None,
        fetched_at: 1,
    }
}

/// Construct a directory for individual platform assets, and anchor the conclusions to the asset URL contract rather than other fields.
fn cache_with_assets(source_id: &str, sequence: u64, urls: &[&str]) -> Cache {
    let assets: Vec<String> = urls
        .iter()
        .map(|url| {
            format!(
                r#"{{"platform":"any","url":{url},"sha256":"{}","size":1}}"#,
                "0".repeat(64)
            )
        })
        .collect();
    let raw = format!(
        r#"{{"schema":1,"source_id":"{source_id}","sequence":{sequence},"plugins":[{{"id":"acme.tool","name":{{"en":"Tool"}},"description":{{"en":"Tool"}},"publisher":"acme","categories":["tool"],"icon_url":null,"readme_url":null,"repository":"https://github.com/acme/tool","permissions":[],"versions":[{{"version":"1.0.0","api":"*","published_at":"2026-01-01T00:00:00Z","changelog_url":null,"assets":[{}]}}]}}]}}"#,
        assets.join(",")
    );
    Cache {
        raw,
        signature: None,
        fetched_at: 1,
    }
}

/// The README address and assets share the same URL contract. It is constructed separately to cover directory-level verification.
fn cache_with_readme(source_id: &str, sequence: u64, readme: &str) -> Cache {
    let raw = format!(
        r#"{{"schema":1,"source_id":"{source_id}","sequence":{sequence},"plugins":[{{"id":"acme.tool","name":{{"en":"Tool"}},"description":{{"en":"Tool"}},"publisher":"acme","categories":["tool"],"icon_url":null,"readme_url":"{readme}","repository":"https://github.com/acme/tool","permissions":[],"versions":[{{"version":"1.0.0","api":"*","published_at":"2026-01-01T00:00:00Z","changelog_url":null,"assets":[{{"platform":"any","url":"https://github.com/acme/tool/releases/download/v1/tool.zip","sha256":"{}","size":1}}]}}]}}]}}"#,
        "0".repeat(64)
    );
    Cache {
        raw,
        signature: None,
        fetched_at: 1,
    }
}

/// Returns the entire request header upon processing. If the connection is disconnected prematurely or the limit is exceeded, the task will be explicitly failed.
async fn read_request(stream: &mut tokio::net::TcpStream) {
    let mut bytes = Vec::new();
    let mut part = [0u8; 1024];
    loop {
        let n = stream.read(&mut part).await.expect("read request");
        assert!(n > 0, "client disconnected before full request");
        bytes.extend_from_slice(&part[..n]);
        assert!(bytes.len() <= 64 * 1024, "request exceeds header bound");
        if bytes.windows(4).any(|window| window == b"\r\n\r\n") {
            break;
        }
    }
}

/// It acts as a loopback service that responds to requests only once. The success of the refresh operation indicates that the client did not request any additional signature files.
async fn serve_once(status: &str, body: &str) -> (String, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("listener");
    let address = listener.local_addr().expect("address");
    let status = status.to_owned();
    let body = body.to_owned();
    let handle = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.expect("accept");
        read_request(&mut stream).await;
        let response = format!(
            "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        stream
            .write_all(response.as_bytes())
            .await
            .expect("write response");
        stream.shutdown().await.ok();
    });
    (format!("http://{address}/catalog.json"), handle)
}

/// After receiving the request, keep the connection inactive to ensure that the test can reliably cancel the pending fetch operation.
async fn serve_pending() -> (
    String,
    tokio::sync::oneshot::Receiver<()>,
    tokio::task::JoinHandle<()>,
) {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("listener");
    let address = listener.local_addr().expect("address");
    let (seen_tx, seen_rx) = tokio::sync::oneshot::channel();
    let handle = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.expect("accept");
        read_request(&mut stream).await;
        let _ = seen_tx.send(());
        let mut part = [0u8; 1024];
        let _ = timeout(Duration::from_secs(10), stream.read(&mut part)).await;
    });
    (format!("http://{address}/catalog.json"), seen_rx, handle)
}

/// After the request arrives, it waits for the test to complete before responding. This mechanism helps to create a realistic sequence of events, simulating the situation where the source of the content changes during the download process.
async fn serve_after_release(
    body: &str,
) -> (
    String,
    tokio::sync::oneshot::Receiver<()>,
    tokio::sync::oneshot::Sender<()>,
    tokio::task::JoinHandle<()>,
) {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("listener");
    let address = listener.local_addr().expect("address");
    let (seen_tx, seen_rx) = tokio::sync::oneshot::channel();
    let (release_tx, release_rx) = tokio::sync::oneshot::channel();
    let body = body.to_owned();
    let handle = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.expect("accept");
        read_request(&mut stream).await;
        let _ = seen_tx.send(());
        release_rx.await.expect("release refresh");
        let response = format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        stream
            .write_all(response.as_bytes())
            .await
            .expect("write response");
        stream.shutdown().await.ok();
    });
    (
        format!("http://{address}/catalog.json"),
        seen_rx,
        release_tx,
        handle,
    )
}

/// A service that continuously returns a 302 status code; the count serves to indicate that the redirection mechanism ceased after three attempts.
async fn serve_redirects() -> (
    String,
    std::sync::Arc<AtomicUsize>,
    tokio::task::JoinHandle<()>,
) {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("listener");
    let address = listener.local_addr().expect("address");
    let count = std::sync::Arc::new(AtomicUsize::new(0));
    let handle = tokio::spawn({
        let count = std::sync::Arc::clone(&count);
        async move {
            for _ in 0..6 {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let index = count.fetch_add(1, Ordering::SeqCst);
                read_request(&mut stream).await;
                let location = format!("http://{address}/r{}", index + 1);
                let response = format!(
                    "HTTP/1.1 302 Found\r\nLocation: {location}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                );
                stream
                    .write_all(response.as_bytes())
                    .await
                    .expect("write redirect");
                stream.shutdown().await.ok();
            }
        }
    });
    (format!("http://{address}/r0"), count, handle)
}

/// Continuously respond to the specified number of requests over a single keep-alive connection, and count the actual number of connections received.
///
/// This is the server-side evidence for connection reuse in regression scenarios: If the client
/// creates a new `Client` every time it makes a request, the second request will open a new
/// connection and be counted as an accepted request. If the same connection is reused, only one
/// acceptance will occur. The response does not contain `Connection: close`. After reading the
/// entire message, the client returns the connection to the pool for use in the next `fetch`
/// request. If the first connection is closed by the other side before the second request, a new
/// connection is still opened to complete the remaining requests. This ensures that the assertion
/// depends solely on whether there is only one connection available, preventing failures from being
/// misdiagnosed as suspended due to timeout issues.
async fn serve_keep_alive_requests(
    requests: usize,
) -> (
    String,
    std::sync::Arc<AtomicUsize>,
    tokio::task::JoinHandle<()>,
) {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("listener");
    let address = listener.local_addr().expect("address");
    let accepted = std::sync::Arc::new(AtomicUsize::new(0));
    let handle = tokio::spawn({
        let accepted = std::sync::Arc::clone(&accepted);
        async move {
            let mut served = 0;
            'accept: while served < requests {
                let Ok(Ok((mut stream, _))) =
                    timeout(Duration::from_secs(10), listener.accept()).await
                else {
                    break;
                };
                accepted.fetch_add(1, Ordering::SeqCst);
                while served < requests {
                    let mut request = Vec::new();
                    let mut part = [0u8; 1024];
                    loop {
                        let n = match timeout(Duration::from_secs(5), stream.read(&mut part)).await
                        {
                            Ok(Ok(n)) => n,
                            _ => continue 'accept,
                        };
                        if n == 0 {
                            continue 'accept;
                        }
                        request.extend_from_slice(&part[..n]);
                        assert!(request.len() <= 64 * 1024, "request exceeds header bound");
                        if request.windows(4).any(|window| window == b"\r\n\r\n") {
                            break;
                        }
                    }
                    served += 1;
                    let body = raw_catalog("fixture", served as u64, false);
                    let response = format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: keep-alive\r\n\r\n{body}",
                        body.len()
                    );
                    stream
                        .write_all(response.as_bytes())
                        .await
                        .expect("write keep-alive response");
                }
            }
        }
    });
    (format!("http://{address}/catalog.json"), accepted, handle)
}

/// The normal path will wait for the service task to complete before proceeding, thereby avoiding any lingering connections during testing.
async fn join_server(server: tokio::task::JoinHandle<()>) {
    timeout(Duration::from_secs(10), server)
        .await
        .expect("server must finish in time")
        .expect("server task must not panic");
}

/// When caching reads are suspended, switching the source to ensure that the "old source result cannot be used as the new source" race condition is reproduced.
///
/// Hold the storage lock before performing the first poll: The readme will synchronize and freeze
/// the old source, causing blocking of the read operation. As a result, it will inevitably return
/// to the Pending state. At this point, switch the source and release the lock, without relying on
/// sleep or scheduling order. If the blocking read operation is completed before the first poll,
/// the JoinHandle may become ready immediately, making it impossible for the test to stabilize at
/// the race condition point.
fn switch_source_mid_read(
    client: &CatalogClient,
    future: std::pin::Pin<&mut impl std::future::Future>,
    url: &str,
) {
    let guard = client.storage.lock().expect("hold storage lock");
    let mut context = std::task::Context::from_waker(std::task::Waker::noop());
    assert!(
        std::future::Future::poll(future, &mut context).is_pending(),
        "readme must suspend while the storage lock is held"
    );
    client.set_source_url(url).expect("switch source");
    drop(guard);
}

/// After binding, the loopback port is released immediately. You will receive a README file indicating that the connection was successfully rejected.
///
/// It is used to distinguish between two situations: when the request should never be made after
/// changing the source, and when the request fails. Before the fix, the system would first attempt
/// to access that URL and receive an infrastructure-related error. After the fix, the system should
/// directly return a “Conflict” message when searching for the desired information.
async fn closed_loopback_readme_url() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("listener");
    let address = listener.local_addr().expect("address");
    drop(listener);
    format!("http://{address}/readme.md")
}

/// Empty configurations are folded into official addresses. Custom addresses are represented as cache names derived from stable hashes, to prevent URLs from directly affecting the path.
#[test]
fn source_state_normalizes_default_and_derives_isolated_cache_names() {
    let official = SourceState::new("").expect("empty config");
    assert_eq!(official.url, DEFAULT_PLUGIN_CATALOG_URL);
    assert_eq!(official.cache_file, "official.json");
    assert_eq!(
        SourceState::new("   ").expect("blank config").url,
        DEFAULT_PLUGIN_CATALOG_URL
    );
    assert_eq!(
        SourceState::new(DEFAULT_PLUGIN_CATALOG_URL)
            .expect("official url")
            .cache_file,
        "official.json"
    );

    let first = SourceState::new("http://127.0.0.1:8080/catalog.json").expect("loopback");
    assert_eq!(first.url, "http://127.0.0.1:8080/catalog.json");
    assert!(first.cache_file.starts_with("catalog-"));
    assert!(first.cache_file.ends_with(".json"));
    assert_eq!(
        first.cache_file.len(),
        "catalog-".len() + 64 + ".json".len()
    );
    let second = SourceState::new("https://downloads.example.com/catalog.json").expect("custom");
    assert_ne!(first.cache_file, second.cache_file);
    assert_eq!(
        first,
        SourceState::new(" http://127.0.0.1:8080/catalog.json ").expect("trimmed")
    );

    let root = tempfile::tempdir().expect("root");
    let storage = StorageCoordinator::new(root.path());
    assert_eq!(
        CatalogClient::official(storage.clone()).source_url(),
        DEFAULT_PLUGIN_CATALOG_URL
    );
    assert_eq!(
        CatalogClient::new(storage, "  ")
            .expect("blank")
            .source_url(),
        DEFAULT_PLUGIN_CATALOG_URL
    );
    assert_eq!(
        CatalogClient::new(
            StorageCoordinator::new(root.path()),
            "ftp://example.com/catalog.json"
        )
        .err()
        .expect("ftp rejected")
        .public_code(),
        kerminal_application::PublicErrorCode::Invalid
    );
    let long = format!("https://example.com/{}", "a".repeat(2048));
    assert_eq!(
        CatalogClient::new(StorageCoordinator::new(root.path()), &long)
            .err()
            .expect("too long")
            .public_code(),
        kerminal_application::PublicErrorCode::Invalid
    );
}

/// The custom source identifier only needs to be a non-empty, bounded value. The identity is also bound to an actual address, preventing cross-source reuse of the identifier.
#[tokio::test]
async fn custom_source_id_is_bounded_and_identity_binds_actual_url() {
    let root = tempfile::tempdir().expect("root");
    let url = "http://127.0.0.1:8080/catalog.json";
    let client = CatalogClient::new(StorageCoordinator::new(root.path()), url).expect("client");
    let source = state(&client);
    let expected = cache("fixture", 1, false);
    let verified = client
        .persist(&source, &expected)
        .expect("custom source id");
    assert_eq!(verified.identity().source_id, "fixture");
    assert_eq!(verified.identity().source_url, url);
    assert_eq!(
        verified.identity().raw_sha256,
        sha256_hex(expected.raw.as_bytes())
    );

    let long = "x".repeat(129);
    for source_id in ["", "   ", "bad\nid", long.as_str()] {
        assert_eq!(
            client
                .persist(&source, &cache(source_id, 2, false))
                .expect_err("invalid source id")
                .public_code(),
            kerminal_application::PublicErrorCode::Invalid
        );
    }
    let cached = client
        .cached_verified()
        .await
        .expect("read cache")
        .expect("cache present");
    assert_eq!(cached.identity().sequence, 1);
}

/// The official signature cache from before the upgrade can still be accessed. Any new files written to the system will not generate a signature, and old files will not be considered corrupted.
#[tokio::test]
async fn old_signed_official_cache_remains_readable_and_new_writes_omit_signature() {
    let root = tempfile::tempdir().expect("root");
    let storage = StorageCoordinator::new(root.path());
    let directory = root.path().join("plugins/catalog-cache");
    fs::create_dir_all(&directory).expect("cache directory");
    let old = json!({
        "raw": raw_catalog("official", 1, false),
        "signature": "untrusted comment: old\nAAAA\ntrusted comment: old\nBBBB\n",
        "fetched_at": 7,
    });
    fs::write(
        directory.join("official.json"),
        serde_json::to_vec(&old).expect("encode old cache"),
    )
    .expect("seed old cache");

    let client = CatalogClient::official(storage);
    let cached = client
        .cached_verified()
        .await
        .expect("read old cache")
        .expect("cache present");
    assert_eq!(cached.identity().source_id, "official");
    assert_eq!(cached.identity().source_url, DEFAULT_PLUGIN_CATALOG_URL);
    assert_eq!(cached.snapshot.fetched_at, 7);

    let source = state(&client);
    client
        .persist(&source, &cache("official", 2, false))
        .expect("new write");
    let written = fs::read_to_string(directory.join("official.json")).expect("read new cache");
    assert!(
        !written.contains("\"signature\""),
        "new cache must omit signature"
    );
    let value: serde_json::Value = serde_json::from_str(&written).expect("new cache json");
    assert_eq!(value["fetched_at"], 1);
    assert_eq!(
        client
            .cached_verified()
            .await
            .expect("read new cache")
            .expect("cache present")
            .identity()
            .sequence,
        2
    );
}

/// The sequence represents merely identity metadata. New content within the same sequence can be added, but existing entries must be updated due to changes in the summary information.
#[tokio::test]
async fn same_sequence_new_content_refreshes_and_changes_identity() {
    let root = tempfile::tempdir().expect("root");
    let client = CatalogClient::new(
        StorageCoordinator::new(root.path()),
        "http://127.0.0.1:8080/catalog.json",
    )
    .expect("client");
    let source = state(&client);
    let first = client
        .persist(&source, &cache("fixture", 1, false))
        .expect("first");
    let first_identity = first.identity().clone();
    let second = client
        .persist(&source, &cache("fixture", 1, true))
        .expect("same sequence refresh");
    assert_ne!(first_identity.raw_sha256, second.identity().raw_sha256);
    assert_eq!(second.identity().sequence, 1);
    assert_eq!(
        client
            .cached_matching(&first_identity)
            .await
            .expect_err("stale selection")
            .public_code(),
        kerminal_application::PublicErrorCode::Conflict
    );
    assert!(client.cached_matching(second.identity()).await.is_ok());

    let lower = client
        .persist(&source, &cache("fixture", 0, false))
        .expect("sequence is metadata");
    assert_eq!(lower.identity().sequence, 0);
    assert_eq!(
        client
            .cached_matching(second.identity())
            .await
            .expect_err("stale selection")
            .public_code(),
        kerminal_application::PublicErrorCode::Conflict
    );
}

/// After switching the source, both the old cache and the old confirmation entries become invisible. The current source remains unchanged; no effective switching occurs, and the original source is retained.
#[tokio::test]
async fn source_switch_isolates_caches_and_rejects_old_identity() {
    let root = tempfile::tempdir().expect("root");
    let url_a = "http://127.0.0.1:8080/a.json";
    let url_b = "https://downloads.example.com/b.json";
    let client = CatalogClient::new(StorageCoordinator::new(root.path()), url_a).expect("client");
    let source_a = state(&client);
    let identity_a = client
        .persist(&source_a, &cache("fixture-a", 1, false))
        .expect("seed a")
        .identity()
        .clone();
    assert!(cache_path(root.path(), &source_a).is_file());

    let clone = client.clone();
    client.set_source_url(url_b).expect("switch to b");
    assert_eq!(client.source_url(), url_b);
    assert_eq!(clone.source_url(), url_b, "clones share current source");
    let source_b = state(&client);
    assert!(!cache_path(root.path(), &source_b).exists());
    assert!(client.cached_verified().await.expect("read b").is_none());
    assert_eq!(
        client
            .cached_matching(&identity_a)
            .await
            .expect_err("old source identity")
            .public_code(),
        kerminal_application::PublicErrorCode::Conflict
    );

    let identity_b = client
        .persist(&source_b, &cache("fixture-b", 2, false))
        .expect("seed b")
        .identity()
        .clone();
    assert_eq!(
        client
            .cached_verified()
            .await
            .expect("read b")
            .expect("cache present")
            .identity()
            .sequence,
        2
    );
    client.set_source_url(url_a).expect("switch back to a");
    assert_eq!(
        client
            .cached_verified()
            .await
            .expect("read a")
            .expect("cache present")
            .identity()
            .sequence,
        1
    );
    assert_eq!(
        client
            .cached_matching(&identity_b)
            .await
            .expect_err("other source identity")
            .public_code(),
        kerminal_application::PublicErrorCode::Conflict
    );

    assert_eq!(
        client
            .set_source_url("https://user:pass@example.com/catalog.json")
            .expect_err("invalid switch")
            .public_code(),
        kerminal_application::PublicErrorCode::Invalid
    );
    assert_eq!(
        client.source_url(),
        url_a,
        "invalid switch keeps old source"
    );
}

/// If the cache is damaged, it must be reported as such, and the original file should be retained. The cache cannot be silently overwritten during subsequent refreshes.
#[tokio::test]
async fn corrupt_cache_reports_error_and_blocks_overwrite() {
    let root = tempfile::tempdir().expect("root");
    let client = CatalogClient::new(
        StorageCoordinator::new(root.path()),
        "http://127.0.0.1:8080/catalog.json",
    )
    .expect("client");
    let source = state(&client);
    client
        .persist(&source, &cache("fixture", 1, false))
        .expect("seed cache");
    let path = cache_path(root.path(), &source);
    fs::write(&path, b"not json").expect("corrupt cache");

    assert_eq!(
        client
            .cached_verified()
            .await
            .expect_err("corrupt cache must fail")
            .public_code(),
        kerminal_application::PublicErrorCode::Invalid
    );
    assert_eq!(
        client
            .persist(&source, &cache("fixture", 2, false))
            .expect_err("corrupt cache blocks persist")
            .public_code(),
        kerminal_application::PublicErrorCode::Invalid
    );
    assert_eq!(
        fs::read(&path).expect("cache remains"),
        b"not json".to_vec()
    );
}

/// The directory, README, and assets share the same URL. Contract: Enables local area networks and loops, avoiding any ambiguity in the original text.
#[test]
fn catalog_and_asset_urls_use_shared_contract() {
    for url in [
        "http://127.0.0.1:8080/catalog.json",
        "http://192.168.1.10:8443/catalog.json",
        "https://downloads.example.com/catalog.json",
    ] {
        assert!(SourceState::new(url).is_ok(), "accept {url}");
    }
    for url in [
        "https://user:pass@example.com/catalog.json",
        "https://example.com/catalog.json#frag",
        "https://example.com:0/catalog.json",
        "ftp://example.com/catalog.json",
        "https://example.com\\catalog.json",
    ] {
        assert!(SourceState::new(url).is_err(), "reject {url}");
    }

    let root = tempfile::tempdir().expect("root");
    let client = CatalogClient::new(
        StorageCoordinator::new(root.path()),
        "http://127.0.0.1:8080/catalog.json",
    )
    .expect("client");
    let source = state(&client);
    assert!(
        client
            .persist(
                &source,
                &cache_with_assets(
                    "fixture",
                    1,
                    &["\"http://192.168.1.10:8443/acme/tool.zip\""],
                )
            )
            .is_ok()
    );
    for url in [
        "\"https://user@downloads.example.com/acme/tool.zip\"",
        "\"https://downloads.example.com/acme/tool.zip#frag\"",
        "\"https://downloads.example.com:0/acme/tool.zip\"",
    ] {
        assert_eq!(
            client
                .persist(&source, &cache_with_assets("fixture", 2, &[url]))
                .expect_err("bad asset url")
                .public_code(),
            kerminal_application::PublicErrorCode::Invalid
        );
    }
    assert!(
        client
            .persist(
                &source,
                &cache_with_readme("fixture", 3, "http://127.0.0.1:8080/readme.md")
            )
            .is_ok()
    );
    assert_eq!(
        client
            .persist(
                &source,
                &cache_with_readme("fixture", 4, "https://user@example.com/readme.md")
            )
            .expect_err("bad readme url")
            .public_code(),
        kerminal_application::PublicErrorCode::Invalid
    );
}

/// The refresh only requests the directory JSON; after successful completion, it writes the data to the current source cache and returns a non-stale snapshot.
#[tokio::test]
async fn refresh_success_uses_only_json_and_writes_current_source_cache() {
    let body = raw_catalog("fixture", 1, false);
    let (url, server) = serve_once("200 OK", &body).await;
    let root = tempfile::tempdir().expect("root");
    let client = CatalogClient::new(StorageCoordinator::new(root.path()), &url).expect("client");
    let snapshot = client
        .refresh_verified(CancellationToken::new())
        .await
        .expect("refresh");
    assert!(!snapshot.snapshot.stale);
    assert_eq!(snapshot.identity().source_id, "fixture");
    assert_eq!(snapshot.identity().source_url, url);
    assert!(cache_path(root.path(), &state(&client)).is_file());
    join_server(server).await;
}

/// Continuously reusing the same HTTP connection proves that the network client only establishes a connection during the first request.
///
/// In the old implementation, each time `fetch` is called, a new `Client` instance is created. The
/// connection pool is cleared as the instance is discarded. Therefore, the second request must
/// undergo a re-handshake. After the client moves to `CatalogClient` and delays initialization, the
/// loopback service only needs to accept the request once to complete both fetches. It’s important
/// to assert the number of connections rather than just asserting success, so that we can
/// distinguish between "true reuse" and "success twice by chance". Additionally, verifying the
/// contents of the two directories ensures that reuse does not result in repeated responses.
#[tokio::test]
async fn repeated_fetch_reuses_keep_alive_connection() {
    let (url, accepted, server) = serve_keep_alive_requests(2).await;
    let root = tempfile::tempdir().expect("root");
    let client = CatalogClient::new(StorageCoordinator::new(root.path()), &url).expect("client");
    for expected in 1..=2 {
        let body = timeout(
            Duration::from_secs(10),
            client.fetch(&url, MAX_CATALOG, &CancellationToken::new()),
        )
        .await
        .expect("fetch must finish in time")
        .expect("fetch succeeds");
        assert_eq!(
            parse_catalog(&body).expect("catalog body").sequence,
            expected,
            "each response must match its own request"
        );
    }
    assert_eq!(
        accepted.load(Ordering::SeqCst),
        1,
        "keep-alive connection must be reused across fetches"
    );
    join_server(server).await;
}

/// When the directory format is incorrect, any existing cached data will be retained. Only the current refresh operation will be marked as “stale”.
#[tokio::test]
async fn invalid_catalog_body_preserves_cache() {
    let (url, server) = serve_once("200 OK", "not json").await;
    let root = tempfile::tempdir().expect("root");
    let client = CatalogClient::new(StorageCoordinator::new(root.path()), &url).expect("client");
    let source = state(&client);
    client
        .persist(&source, &cache("fixture", 1, false))
        .expect("seed cache");
    let path = cache_path(root.path(), &source);
    let before = fs::read(&path).expect("read cache");

    let snapshot = client
        .refresh_verified(CancellationToken::new())
        .await
        .expect("stale fallback");
    assert!(snapshot.snapshot.stale);
    assert_eq!(snapshot.identity().sequence, 1);
    assert_eq!(fs::read(&path).expect("cache remains"), before);
    join_server(server).await;
}

/// If the download fails, it will still only fall back to the cache from the same source. The user's existing directories will not be cleared due to HTTP errors.
#[tokio::test]
async fn http_error_preserves_cache() {
    let (url, server) = serve_once("500 Internal Server Error", "").await;
    let root = tempfile::tempdir().expect("root");
    let client = CatalogClient::new(StorageCoordinator::new(root.path()), &url).expect("client");
    let source = state(&client);
    client
        .persist(&source, &cache("fixture", 1, false))
        .expect("seed cache");

    let snapshot = client
        .refresh_verified(CancellationToken::new())
        .await
        .expect("stale fallback");
    assert!(snapshot.snapshot.stale);
    assert_eq!(snapshot.identity().sequence, 1);
    join_server(server).await;
}

/// If the cancel operation occurs during the waiting period for a response, it must be raised immediately. Existing cached data cannot be considered as successfully refreshed.
#[tokio::test]
async fn cancellation_during_pending_fetch_stays_cancelled() {
    let (url, seen, server) = serve_pending().await;
    let root = tempfile::tempdir().expect("root");
    let client = CatalogClient::new(StorageCoordinator::new(root.path()), &url).expect("client");
    let source = state(&client);
    client
        .persist(&source, &cache("fixture", 1, false))
        .expect("seed cache");

    let cancellation = CancellationToken::new();
    let token = cancellation.clone();
    let (result, ()) = tokio::join!(async { client.refresh_verified(token).await }, async {
        timeout(Duration::from_secs(10), seen)
            .await
            .expect("server must see the request in time")
            .expect("oneshot sender alive");
        cancellation.cancel();
    });
    assert_eq!(
        result
            .expect_err("cancel during pending fetch")
            .public_code(),
        kerminal_application::PublicErrorCode::Cancelled
    );
    assert_eq!(
        client
            .cached_verified()
            .await
            .expect("read cache")
            .expect("cache present")
            .identity()
            .sequence,
        1
    );
    join_server(server).await;
}

/// The number of redirection links has a maximum limit: the initial request plus two subsequent redirections will stop, to prevent the page from being redirected indefinitely.
#[tokio::test]
async fn redirect_limit_stops_after_two_follows() {
    let (url, count, server) = serve_redirects().await;
    let root = tempfile::tempdir().expect("root");
    let client = CatalogClient::new(StorageCoordinator::new(root.path()), &url).expect("client");
    let result = timeout(
        Duration::from_secs(10),
        client.fetch(&url, MAX_CATALOG, &CancellationToken::new()),
    )
    .await
    .expect("fetch must be bounded");
    assert!(result.is_err());
    assert_eq!(count.load(Ordering::SeqCst), 3);
    server.abort();
    let _ = server.await;
}

/// The fallback entry is driven directly by the canceled token: When both errors and cancellations are present, it is necessary to return cancel.
#[tokio::test]
async fn stale_fallback_yields_to_ready_cancellation() {
    let root = tempfile::tempdir().expect("root");
    let client = CatalogClient::new(
        StorageCoordinator::new(root.path()),
        "http://127.0.0.1:8080/catalog.json",
    )
    .expect("client");
    let source = state(&client);
    client
        .persist(&source, &cache("fixture", 1, false))
        .expect("seed cache");

    let cancellation = CancellationToken::new();
    cancellation.cancel();
    let error = client
        .stale_fallback(
            &source,
            &cancellation,
            AppError::invalid("插件目录响应无效"),
        )
        .await
        .expect_err("ready cancellation must win the fallback");
    assert_eq!(
        error.public_code(),
        kerminal_application::PublicErrorCode::Cancelled
    );
    assert_eq!(
        client
            .cached_verified()
            .await
            .expect("read cache")
            .expect("cache present")
            .identity()
            .sequence,
        1
    );
}

/// The fallback reading process is only complete when the cancel operation is successful: The cancel operation must succeed while handling both read errors and stale conditions.
#[tokio::test]
async fn cancellation_during_read_beats_read_error_and_stale_success() {
    let root = tempfile::tempdir().expect("root");
    let client = CatalogClient::new(
        StorageCoordinator::new(root.path()),
        "http://127.0.0.1:8080/catalog.json",
    )
    .expect("client");
    let source = state(&client);
    client
        .persist(&source, &cache("fixture", 1, false))
        .expect("seed cache");

    let cancellation = CancellationToken::new();
    let read_during = cancellation.clone();
    let read = async move {
        tokio::task::yield_now().await;
        read_during.cancel();
        Err::<Option<VerifiedCatalog>, _>(AppError::infrastructure("读取目录缓存失败"))
    };
    let error = client
        .stale_fallback_with(&cancellation, AppError::invalid("插件目录响应无效"), read)
        .await
        .expect_err("mid-read cancellation must beat the read error");
    assert_eq!(
        error.public_code(),
        kerminal_application::PublicErrorCode::Cancelled
    );

    let cancellation = CancellationToken::new();
    let read_during = cancellation.clone();
    let cached = client.cached_verified().await.expect("read cache");
    let read = async move {
        tokio::task::yield_now().await;
        read_during.cancel();
        Ok::<_, AppError>(cached)
    };
    let error = client
        .stale_fallback_with(&cancellation, AppError::invalid("插件目录响应无效"), read)
        .await
        .expect_err("mid-read cancellation must beat stale success");
    assert_eq!(
        error.public_code(),
        kerminal_application::PublicErrorCode::Cancelled
    );
    assert_eq!(
        client
            .cached_verified()
            .await
            .expect("read cache")
            .expect("cache present")
            .identity()
            .sequence,
        1
    );
}

/// Final ruling for the fallback: Success does not override the cancel operation. Unknown submissions and cancellations will not be cached in the fallback.
#[tokio::test]
async fn settle_refresh_keeps_commit_success_and_unknown_outcome_out_of_fallback() {
    let root = tempfile::tempdir().expect("root");
    let client = CatalogClient::new(
        StorageCoordinator::new(root.path()),
        "http://127.0.0.1:8080/catalog.json",
    )
    .expect("client");
    let source = state(&client);
    let fresh = client
        .persist(&source, &cache("fixture", 2, false))
        .expect("first");

    let cancellation = CancellationToken::new();
    cancellation.cancel();
    let settled = client
        .settle_refresh(&source, &cancellation, Ok(fresh))
        .await
        .expect("committed result must survive cancellation");
    assert_eq!(settled.identity().sequence, 2);
    assert!(!settled.snapshot.stale);

    let unknown = || {
        AppError::outcome_unknown_with_source(
            "目录缓存提交结果未知",
            std::io::Error::other("join lost"),
        )
    };
    for cancelled in [false, true] {
        let cancellation = CancellationToken::new();
        if cancelled {
            cancellation.cancel();
        }
        let error = client
            .settle_refresh(&source, &cancellation, Err(unknown()))
            .await
            .expect_err("unknown outcome must never become stale success");
        assert_eq!(
            error.public_code(),
            kerminal_application::PublicErrorCode::OutcomeUnknown
        );
        assert!(std::error::Error::source(&error).is_some());
    }

    let empty_root = tempfile::tempdir().expect("empty root");
    let empty = CatalogClient::new(
        StorageCoordinator::new(empty_root.path()),
        "http://127.0.0.1:8080/catalog.json",
    )
    .expect("empty client");
    let error = empty
        .settle_refresh(
            &state(&empty),
            &CancellationToken::new(),
            Err(AppError::invalid("插件目录响应无效")),
        )
        .await
        .expect_err("fallback without cache returns the original error");
    assert_eq!(
        error.public_code(),
        kerminal_application::PublicErrorCode::Invalid
    );
}

/// If the persistence task becomes disconnected, it must be reported with an unknown result. It should not fall back into the cache.
#[tokio::test]
async fn lost_persist_task_reports_unknown_outcome_instead_of_stale_fallback() {
    let root = tempfile::tempdir().expect("root");
    let client = CatalogClient::new(
        StorageCoordinator::new(root.path()),
        "http://127.0.0.1:8080/catalog.json",
    )
    .expect("client");
    let source = state(&client);
    client
        .persist(&source, &cache("fixture", 1, false))
        .expect("seed cache");

    let join = tokio::task::spawn_blocking(|| -> AppResult<VerifiedCatalog> {
        panic!("persist task lost");
    });
    let join_error = join.await.expect_err("panicking task must yield JoinError");
    assert!(join_error.is_panic());
    let mapped = super::persist_result_lost(join_error);
    assert_eq!(
        mapped.public_code(),
        kerminal_application::PublicErrorCode::OutcomeUnknown
    );
    assert!(std::error::Error::source(&mapped).is_some());

    let join = tokio::spawn(async { std::future::pending::<AppResult<VerifiedCatalog>>().await });
    join.abort();
    let join_error = join.await.expect_err("aborted task must yield JoinError");
    assert!(join_error.is_cancelled());
    let mapped = super::persist_result_lost(join_error);
    assert_eq!(
        mapped.public_code(),
        kerminal_application::PublicErrorCode::OutcomeUnknown
    );

    assert_eq!(
        client
            .cached_verified()
            .await
            .expect("read cache")
            .expect("cache present")
            .identity()
            .sequence,
        1
    );
}

/// During the download process, switching between sources is allowed. However, data from the new source cannot be written into the cache, and any existing data from the old source cannot be overwritten.
#[tokio::test]
async fn refresh_during_source_switch_does_not_pollute_new_source() {
    let body = raw_catalog("fixture", 2, false);
    let (url_a, seen, release, server) = serve_after_release(&body).await;
    let url_b = "https://downloads.example.com/b.json";
    let root = tempfile::tempdir().expect("root");
    let client = CatalogClient::new(StorageCoordinator::new(root.path()), &url_a).expect("client");
    let source_a = state(&client);
    client
        .persist(&source_a, &cache("fixture", 1, false))
        .expect("seed cache");
    let before = fs::read(cache_path(root.path(), &source_a)).expect("read cache");

    let (result, ()) = tokio::join!(
        async { client.refresh_verified(CancellationToken::new()).await },
        async {
            timeout(Duration::from_secs(10), seen)
                .await
                .expect("server must see the request in time")
                .expect("oneshot sender alive");
            client.set_source_url(url_b).expect("switch source");
            release.send(()).expect("release server");
        }
    );
    assert_eq!(
        result
            .expect_err("switch during refresh must conflict")
            .public_code(),
        kerminal_application::PublicErrorCode::Conflict
    );
    assert_eq!(client.source_url(), url_b);
    assert!(
        !cache_path(root.path(), &state(&client)).exists(),
        "old refresh must not write new source cache"
    );
    assert_eq!(
        fs::read(cache_path(root.path(), &source_a)).expect("old cache remains"),
        before,
        "old refresh must not rewrite old cache"
    );
    join_server(server).await;
}

/// During cache retrieval, it’s important to switch sources properly. When there is no cache available for the old source, do not assume that “not yet loaded” represents the new source’s result.
#[tokio::test]
async fn readme_switch_during_cache_read_conflicts_instead_of_missing_cache() {
    let root = tempfile::tempdir().expect("root");
    let url_a = "http://127.0.0.1:8080/a.json";
    let url_b = "https://downloads.example.com/b.json";
    let client = CatalogClient::new(StorageCoordinator::new(root.path()), url_a).expect("client");
    let id = PluginId::parse("acme.tool").expect("plugin id");
    let mut readme = std::pin::pin!(client.readme(&id, CancellationToken::new()));
    switch_source_mid_read(&client, readme.as_mut(), url_b);
    assert_eq!(
        readme
            .await
            .expect_err("old source has no cache")
            .public_code(),
        kerminal_application::PublicErrorCode::Conflict
    );
}

/// Even if the old source has cached data, it still cannot claim that “the entry does not exist” when there is a shortage of target entries.
#[tokio::test]
async fn readme_switch_during_cache_read_conflicts_instead_of_missing_entry() {
    let root = tempfile::tempdir().expect("root");
    let url_a = "http://127.0.0.1:8080/a.json";
    let url_b = "https://downloads.example.com/b.json";
    let client = CatalogClient::new(StorageCoordinator::new(root.path()), url_a).expect("client");
    let source_a = state(&client);
    client
        .persist(
            &source_a,
            &cache_with_readme("fixture", 1, "http://127.0.0.1:8080/readme.md"),
        )
        .expect("seed cache");
    let id = PluginId::parse("other.tool").expect("plugin id");
    let mut readme = std::pin::pin!(client.readme(&id, CancellationToken::new()));
    switch_source_mid_read(&client, readme.as_mut(), url_b);
    assert_eq!(
        readme
            .await
            .expect_err("old source has no such entry")
            .public_code(),
        kerminal_application::PublicErrorCode::Conflict
    );
}

/// After switching the source, no network requests should be sent to the old README file location.
#[tokio::test]
async fn readme_switch_during_cache_read_skips_old_readme_fetch() {
    let readme_url = closed_loopback_readme_url().await;
    let root = tempfile::tempdir().expect("root");
    let url_a = "http://127.0.0.1:8080/a.json";
    let url_b = "https://downloads.example.com/b.json";
    let client = CatalogClient::new(StorageCoordinator::new(root.path()), url_a).expect("client");
    let source_a = state(&client);
    client
        .persist(&source_a, &cache_with_readme("fixture", 1, &readme_url))
        .expect("seed cache");
    let id = PluginId::parse("acme.tool").expect("plugin id");
    let mut readme = std::pin::pin!(client.readme(&id, CancellationToken::new()));
    switch_source_mid_read(&client, readme.as_mut(), url_b);
    assert_eq!(
        readme
            .await
            .expect_err("old readme must not be fetched")
            .public_code(),
        kerminal_application::PublicErrorCode::Conflict
    );
}

/// When Windows replacement is blocked by an external handle, the temporary storage and original cache are retained. The caller can first perform a read-back before deciding on subsequent actions.
#[cfg(windows)]
#[test]
fn blocked_replacement_preserves_staging_for_unknown_commit() {
    use std::os::windows::fs::OpenOptionsExt;

    let root = tempfile::tempdir().expect("root");
    let client = CatalogClient::new(
        StorageCoordinator::new(root.path()),
        "http://127.0.0.1:8080/catalog.json",
    )
    .expect("client");
    let source = state(&client);
    client
        .persist(&source, &cache("fixture", 1, false))
        .expect("first");
    let directory = root.path().join("plugins/catalog-cache");
    let path = cache_path(root.path(), &source);
    let _external_reader = fs::OpenOptions::new()
        .read(true)
        .share_mode(3)
        .open(&path)
        .expect("reader without delete sharing");

    let error = client
        .persist(&source, &cache("fixture", 2, false))
        .expect_err("blocked replacement");
    assert_eq!(
        error.public_code(),
        kerminal_application::PublicErrorCode::OutcomeUnknown
    );
    let platform = std::error::Error::source(&error)
        .and_then(std::error::Error::source)
        .and_then(|source| source.downcast_ref::<std::io::Error>())
        .expect("platform error remains available");
    assert_eq!(platform.raw_os_error(), Some(32));
    let current = client
        .read_cache_at(&path)
        .expect("readback")
        .expect("cache");
    assert_eq!(parse_catalog(&current.raw).expect("current").sequence, 1);

    let staged: Vec<_> = fs::read_dir(&directory)
        .expect("cache directory")
        .map(|entry| entry.expect("entry").path())
        .filter(|entry| entry != &path)
        .collect();
    assert_eq!(
        staged.len(),
        1,
        "unknown commit must retain one staging file"
    );
    let pending = client
        .read_cache_at(&staged[0])
        .expect("staged readback")
        .expect("staged cache");
    assert_eq!(parse_catalog(&pending.raw).expect("staged").sequence, 2);
}
