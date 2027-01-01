//! Updater's local validation criteria: actual SDK manifest files, HTTPS-based signature verification during download, and actual installation requirements on the platform.
//!
//! @author kongweiguang

#[cfg(target_os = "linux")]
use std::os::unix::fs::PermissionsExt;
#[cfg(any(target_os = "linux", windows))]
use std::path::PathBuf;
use std::time::Duration;
#[cfg(windows)]
use std::time::Instant;

use base64::{Engine, engine::general_purpose::STANDARD};
use cargo_packager_updater::reqwest::Url;
#[cfg(target_os = "linux")]
use kerminal_application::{UpdateInstallDisposition, UpdateInstallResult};
use kerminal_application::{
    UpdateService,
    updates::{UpdateAvailability, UpdateRecoveryId},
};
use serde_json::Value;
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    net::TcpStream,
    task::JoinHandle,
};
use tokio_rustls::server::TlsStream;
use tokio_util::sync::CancellationToken;

use super::super::{CargoPackagerUpdater, settings::UpdaterSettings};

use super::super::tls_test_support as tls;

const TEST_PUBLIC_KEY: &str = "RWR0ZXN0LWtleQOhB7/zzhC+HXDdGOdLwJln5NYwm6UNXx3chmQSVTG4";
const TEST_SIGNATURE: &str = concat!(
    "untrusted comment: signature from minisign secret key\n",
    "RUR0ZXN0LWtlefe9t+LANcw5cBELcaWPJFckYUNHmJo0W9h6q5HUdXv+xlCRoR6AkYK+HXGc1PpETr3NARBrxDJOoyfyO6j39wk=\n",
    "trusted comment: test fixture\n",
    "yuKKvfxMbqoUBJVT947R97M3qRRZLH7Tz2MOdk6AvpTmrVA1I8hPcxu+ZF8rlCP74HyfsvEs4pzq2KFeZA3UAg=="
);

/// The fixed-test package is a signed tar.gz file. The signature mechanism ensures that the compressed data remains intact, rather than being decompressed first.
fn test_artifact() -> Vec<u8> {
    STANDARD.decode("H4sIAAAAAAAC/+3NOwrCQBDG8dl4kZwgbMzDTjaFQiCXSBG0EaK7gp0ePctWogEfYCD4/zXz4GPGddYlVd/Xh3bXyW9ob1UUoXqPVed3fdinOluWEmuZwNm69uTfy3+6bpptpJRUdRTmhaxFjeTMU29Gc5/a26N9J3f78v7lBQEAAAAAAAAAAAAAAACAmRoAFhdIFAAoAAA=").expect("decode signed AppImage archive")
}

/// Separate the original AppImage from the signed archive to prevent re-inserting the compressed package into the target during regression.
#[cfg(target_os = "linux")]
fn expected_appimage() -> Vec<u8> {
    let mut bytes = vec![0_u8; 256];
    bytes[..7].copy_from_slice(b"\x7fELF\x02\x01\x01");
    bytes[8..11].copy_from_slice(b"AI\x02");
    bytes[18..20].copy_from_slice(&[0x3e, 0]);
    bytes[16] = 3;
    bytes[20] = 1;
    bytes[40] = 64;
    bytes[52] = 64;
    bytes[58] = 64;
    bytes[60] = 1;
    bytes[128..132].copy_from_slice(b"hsqs");
    bytes[168] = 128;
    bytes[224..].fill(b'x');
    bytes
}

/// By reusing the SDK, it’s possible to modify the frozen manifest by using the target key. This prevents the need to expand the private metadata for testing purposes.
fn local_sdk_manifest(artifact_url: &Url, signature: &str) -> Vec<u8> {
    let fixture = std::fs::read(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../tests/fixtures/updater/cargo-packager-updater-0.2.3.json"
    ))
    .expect("read packaging-generated SDK manifest");
    let mut manifest: Value = serde_json::from_slice(&fixture).expect("parse SDK manifest JSON");
    let json_target = cargo_packager_updater::target().expect("read SDK target");
    let platform = manifest["platforms"][&json_target]
        .as_object_mut()
        .expect("packaging manifest contains current SDK target");
    platform.insert("url".to_owned(), Value::String(artifact_url.to_string()));
    platform.insert(
        "signature".to_owned(),
        Value::String(STANDARD.encode(signature)),
    );
    serde_json::to_vec(&manifest).expect("encode SDK-compatible local manifest")
}

/// Responding to SDK metadata and artifact requests while isolating the loopback HTTPS listener.
async fn local_feed_server(artifact: Vec<u8>) -> (Url, JoinHandle<()>) {
    local_feed_server_with_signature(artifact, TEST_SIGNATURE).await
}

/// It is allowed for fixed abnormal samples to use independent test signatures, while still following the entire HTTPS and signature verification process.
async fn local_feed_server_with_signature(
    artifact: Vec<u8>,
    signature: &str,
) -> (Url, JoinHandle<()>) {
    let (listener, address) = tls::bind_loopback().await;
    let acceptor = tls::test_tls_acceptor();
    let artifact_url = tls::https_url(address, "/candidate");
    let manifest = local_sdk_manifest(&artifact_url, signature);
    let server = tokio::spawn(async move {
        for _ in 0..2 {
            let Ok(Ok((stream, _))) =
                tokio::time::timeout(Duration::from_secs(3), listener.accept()).await
            else {
                break;
            };
            let Ok(stream) =
                tokio::time::timeout(Duration::from_secs(3), acceptor.accept(stream)).await
            else {
                break;
            };
            let Ok(stream) = stream else {
                break;
            };
            serve_local_request(stream, &manifest, &artifact).await;
        }
    });
    (tls::https_url(address, "/feed.json"), server)
}

/// Return the SDK feed or signed products of Minisign along with the specified path. No request headers or external identity data will be recorded.
async fn serve_local_request(stream: TlsStream<TcpStream>, manifest: &[u8], artifact: &[u8]) {
    let mut reader = BufReader::new(stream);
    let mut request_line = String::new();
    if reader.read_line(&mut request_line).await.is_err() || request_line.len() > 4096 {
        return;
    }
    loop {
        let mut header = String::new();
        if reader.read_line(&mut header).await.is_err() || header.len() > 4096 {
            return;
        }
        if header == "\r\n" || header.is_empty() {
            break;
        }
    }
    let Some(path) = request_line.split_whitespace().nth(1) else {
        return;
    };
    let (content_type, body) = match path {
        "/feed.json" => ("application/json", manifest),
        "/candidate" => ("application/octet-stream", artifact),
        _ => ("text/plain", b"not found".as_slice()),
    };
    let response = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    let mut stream = reader.into_inner();
    let _ = stream.write_all(response.as_bytes()).await;
    let _ = stream.write_all(body).await;
    let _ = stream.flush().await;
}

/// The test feed retains the production HTTPS and signature verification policies. Only the isolated public key and endpoints are injected into the feed.
fn local_settings(feed_url: Url) -> UpdaterSettings {
    local_settings_with_key(feed_url, TEST_PUBLIC_KEY)
}

/// The test key is used solely for isolating the feed, and cannot be used to alter the production trust root.
fn local_settings_with_key(feed_url: Url, key: &str) -> UpdaterSettings {
    let test_public_key = STANDARD.encode(format!(
        "untrusted comment: isolated updater acceptance key\n{key}"
    ));
    UpdaterSettings::new(
        "0.3.9",
        vec![feed_url],
        test_public_key,
        Duration::from_secs(5),
        1024 * 1024,
    )
    .expect("construct strict HTTPS updater settings")
}

/// Even if the package signature is valid, any parts of the package that aren’t part of the AppImage must be rejected before they can be replaced in the target.
#[cfg(target_os = "linux")]
#[test]
fn signed_invalid_appimage_preserves_target() {
    use std::process::Command;
    let root = tempfile::tempdir().expect("create isolated test root");
    let target = root.path().join("invalid-test.AppImage");
    std::fs::write(&target, b"original").expect("seed target");
    std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o755)).expect("set mode");
    let status = Command::new(std::env::current_exe().expect("test executable"))
        .args([
            "--exact",
            "platform::updater::runtime::acceptance_tests::signed_invalid_appimage_child",
            "--nocapture",
        ])
        .env("APPIMAGE", &target)
        .env("KERMINAL_TEST_UPDATER_ROOT", root.path())
        .status()
        .expect("start child");
    assert!(status.success());
    assert_eq!(
        std::fs::read(target).expect("read retained target"),
        b"original"
    );
}

/// The content of the old public signature verification sample is “test”. Only after the signature is confirmed to be valid will the format validation process be completed.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn signed_invalid_appimage_child() {
    let Some(root) = std::env::var_os("KERMINAL_TEST_UPDATER_ROOT") else {
        return;
    };
    let signature = concat!(
        "untrusted comment: signature from minisign secret key\n",
        "RUQf6LRCGA9i559r3g7V1qNyJDApGip8MfqcadIgT9CuhV3EMhHoN1mGTkUidF/",
        "z7SrlQgXdy8ofjb7bNJJylDOocrCo8KLzZwo=\n",
        "trusted comment: timestamp:1556193335\tfile:test\n",
        "y/rUw2y8/hOUYjZU71eHp/Wo1KZ40fGy2VJEDl34XMJM+TX48Ss/17u3IvIfbVR1FkZZSNCisQbuQY+bHwhEBg=="
    );
    let (url, server) = local_feed_server_with_signature(b"test".to_vec(), signature).await;
    let settings = local_settings_with_key(
        url,
        "RWQf6LRCGA9i53mlYecO4IzT51TGPpvWucNSCh1CBM0QTaLn73Y7GFO3",
    );
    let adapter = CargoPackagerUpdater::from_settings(
        Some(settings),
        PathBuf::from(root).join("recovery"),
        vec![tls::trusted_test_root()],
    )
    .expect("construct updater");
    let service = UpdateService::new(std::sync::Arc::new(adapter));
    let candidate = service
        .check(CancellationToken::new())
        .await
        .expect("check feed")
        .expect("candidate");
    let (reporter, _) = UpdateService::progress_channel();
    let downloaded = service
        .download_with_cancellation(
            candidate.id,
            CancellationToken::new(),
            CancellationToken::new(),
            reporter,
        )
        .await
        .expect("verify signed invalid artifact");
    assert!(matches!(
        service.install(downloaded.id).await,
        UpdateInstallResult::NotStarted(_)
    ));
    server.await.expect("join fixture server");
}

/// Damaged receipts that still exist after the session start cannot be prevented from being used in the latest signed package. Repeated downloads within the same session are still protected by the handle.
#[tokio::test]
async fn latest_signed_download_ignores_previous_receipt() {
    let root = tempfile::tempdir().expect("create isolated recovery root");
    let (feed_url, server) = local_feed_server(test_artifact()).await;
    let mut adapter = CargoPackagerUpdater::from_settings(
        Some(local_settings(feed_url)),
        root.path().join("recovery"),
        vec![tls::trusted_test_root()],
    )
    .expect("initialize strict updater for the download-only fixture");
    adapter.availability = UpdateAvailability::Configured;
    let recovery_id = UpdateRecoveryId::new();
    let target = adapter.current_target.as_deref().expect("SDK target");
    let previous_record = adapter
        .recovery
        .persist_pending_bytes(recovery_id, "0.3.9", target, b"previous package")
        .expect("seed old package remaining after startup");
    adapter
        .recovery
        .mark_installing(recovery_id)
        .expect("mark old handoff");
    std::fs::write(
        previous_record.join("receipt.installing.json"),
        b"interrupted",
    )
    .expect("simulate a damaged old receipt");

    let service = UpdateService::new(std::sync::Arc::new(adapter));
    let candidate = service
        .check(CancellationToken::new())
        .await
        .expect("read latest feed")
        .expect("new version is available");
    let (reporter, _) = UpdateService::progress_channel();
    let downloaded = service
        .download_with_cancellation(
            candidate.id,
            CancellationToken::new(),
            CancellationToken::new(),
            reporter,
        )
        .await
        .expect("download and verify the latest version despite stale cache");
    assert_eq!(downloaded.version, candidate.version);
    let (reporter, _) = UpdateService::progress_channel();
    assert!(matches!(
        service
            .download_with_cancellation(
                candidate.id,
                CancellationToken::new(),
                CancellationToken::new(),
                reporter,
            )
            .await,
        Err(kerminal_application::AppError::Conflict { .. })
    ));
    service
        .discard(downloaded.id)
        .await
        .expect("discard the isolated downloaded fixture");
    server.await.expect("join local HTTPS feed");
}

/// Use the actual APPIMAGE environment variables to determine the installation path during the sub-process verification. Do not modify the environment of the testing process.
#[cfg(target_os = "linux")]
#[test]
fn linux_appimage_upgrade_uses_real_runtime_path_in_subprocess() {
    use std::process::Command;

    for case in ["success", "preflight-retry"] {
        let root = tempfile::tempdir().expect("create isolated updater acceptance directory");
        let install_path = root.path().join("Kerminal-test.AppImage");
        std::fs::write(&install_path, b"previous test payload").expect("seed test AppImage target");
        std::fs::set_permissions(&install_path, std::fs::Permissions::from_mode(0o755))
            .expect("make isolated target executable");
        let test_binary = std::env::current_exe().expect("locate current Rust test binary");
        let status = Command::new(test_binary)
            .args([
                "--exact",
                "platform::updater::runtime::acceptance_tests::linux_appimage_install_child",
                "--nocapture",
            ])
            .env("APPIMAGE", &install_path)
            .env("KERMINAL_TEST_UPDATER_CASE", case)
            .env("KERMINAL_TEST_UPDATER_ROOT", root.path())
            .status()
            .expect("start isolated AppImage updater child");
        assert!(status.success(), "isolated updater child failed for {case}");
        assert_eq!(
            std::fs::read(&install_path).expect("read child-updated temporary target"),
            expected_appimage(),
            "SDK should replace only the child's APPIMAGE target"
        );
    }
}

/// The child process uses the normal runtime to detect connections to the same HTTPS/signature verification paths. All test data is stored in the parent process’s temporary directory.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn linux_appimage_install_child() {
    let Some(case) = std::env::var_os("KERMINAL_TEST_UPDATER_CASE") else {
        return;
    };
    let root = PathBuf::from(
        std::env::var_os("KERMINAL_TEST_UPDATER_ROOT").expect("isolated test root is provided"),
    );
    let install_path = PathBuf::from(std::env::var_os("APPIMAGE").expect("child APPIMAGE path"));
    let original = b"previous test payload";
    let (feed_url, server) = local_feed_server(test_artifact()).await;
    let adapter = CargoPackagerUpdater::from_settings(
        Some(local_settings(feed_url)),
        root.join("recovery"),
        vec![tls::trusted_test_root()],
    )
    .expect("initialize strict updater with an isolated trust root");
    let service = UpdateService::new(std::sync::Arc::new(adapter));
    let candidate = service
        .check(CancellationToken::new())
        .await
        .expect("check local SDK feed")
        .expect("new SDK release is available");
    assert_eq!(candidate.version, "0.4.0-dev.0");

    let (reporter, progress) = UpdateService::progress_channel();
    let downloaded = service
        .download_with_cancellation(
            candidate.id,
            CancellationToken::new(),
            CancellationToken::new(),
            reporter,
        )
        .await
        .expect("download and verify signed test candidate");
    let pending = service
        .recoveries()
        .await
        .expect("read durable pending update recovery");
    assert_eq!(pending.len(), 1);
    assert_eq!(
        pending[0].state,
        kerminal_application::updates::UpdateRecoveryState::PendingConfirmation
    );
    let current_cache = pending[0].recovery_path.clone();
    let unrelated = root.join("recovery").join("unrelated-cache");
    std::fs::create_dir(&unrelated).expect("seed unrelated cache directory");
    std::fs::write(unrelated.join("sentinel"), b"preserve").expect("seed unrelated cache sentinel");
    let malformed_history = root.join("recovery").join(uuid::Uuid::new_v4().to_string());
    std::fs::create_dir(&malformed_history).expect("seed malformed historical directory");
    assert_eq!(
        progress
            .next(CancellationToken::new())
            .await
            .expect("observe completed download progress")
            .received_bytes,
        test_artifact().len() as u64
    );

    if case == "preflight-retry" {
        std::fs::remove_file(&install_path).expect("simulate a missing AppImage target");
        assert!(matches!(
            service.install(downloaded.id).await,
            UpdateInstallResult::NotStarted(_)
        ));
        std::fs::write(&install_path, original).expect("restore isolated target for retry");
        std::fs::set_permissions(&install_path, std::fs::Permissions::from_mode(0o755))
            .expect("restore executable permission for retry");
    } else {
        assert_eq!(case, "success", "child case must be known");
    }

    let disposition = service.install(downloaded.id).await;
    server.await.expect("join local SDK HTTPS feed");
    assert!(matches!(
        disposition,
        UpdateInstallResult::Installed(UpdateInstallDisposition::RestartRequired)
    ));
    assert_eq!(
        std::fs::read(&install_path).expect("read isolated SDK install target"),
        expected_appimage()
    );
    assert!(
        !current_cache.exists(),
        "successful install releases its own cache"
    );
    assert_eq!(
        std::fs::read(unrelated.join("sentinel")).expect("read sentinel"),
        b"preserve"
    );
    assert!(
        malformed_history.is_dir(),
        "successful cleanup must not scan history"
    );
}
/// After the host verifies the return of the SDK, it can exit in an orderly manner. Additionally, the inert installer is only launched after the child process exits.
#[cfg(windows)]
#[test]
fn windows_sdk_install_waits_for_child_exit_before_launching_installer() {
    use std::{process::Command, thread};

    const POLL_INTERVAL: Duration = Duration::from_millis(20);
    const OBSERVATION_WINDOW: Duration = Duration::from_millis(400);
    const CHILD_DEADLINE: Duration = Duration::from_secs(20);
    const INSTALLER_DEADLINE: Duration = Duration::from_secs(20);

    let root = tempfile::tempdir().expect("create isolated Windows SDK test directory");
    let installer = compile_noop_windows_installer(root.path());
    let shutdown_marker = root.path().join("executor-shutdown.marker");
    let install_started_marker = root.path().join("installer-started.marker");
    let child_returned_marker = root.path().join("child-returned-ok.marker");
    let child_exit_approval = root.path().join("child-exit-approval.marker");
    let test_binary = std::env::current_exe().expect("locate current Rust test binary");
    let mut child = Command::new(test_binary)
        .args([
            "--exact",
            "platform::updater::runtime::acceptance_tests::windows_sdk_install_exit_child",
            "--nocapture",
        ])
        .env("KERMINAL_TEST_UPDATER_CHILD_SHUTDOWN", &shutdown_marker)
        .env("KERMINAL_TEST_UPDATER_CHILD_INSTALLER", &installer)
        .env(
            "KERMINAL_TEST_UPDATER_INSTALLER_MARKER",
            &install_started_marker,
        )
        .env(
            "KERMINAL_TEST_UPDATER_CHILD_RETURNED_OK",
            &child_returned_marker,
        )
        .env(
            "KERMINAL_TEST_UPDATER_CHILD_EXIT_APPROVAL",
            &child_exit_approval,
        )
        .spawn()
        .expect("start isolated SDK child test");

    // Subprocesses cannot exit until they receive an indication that permission to proceed has been
    // granted. If there are any response messages from the installer during this period, it
    // indicates that the waiting logic has failed. There is no need to rely on the scheduling
    // sequence of the parent process or PowerShell commands. All waiting processes have their own
    // separate deadlines.
    let deadline = Instant::now() + CHILD_DEADLINE;
    let mut returned_at = None;
    let mut exit_approved = false;
    let status = loop {
        if let Some(status) = child.try_wait().expect("poll isolated SDK child") {
            break status;
        }
        if !exit_approved && install_started_marker.exists() {
            let _ = child.kill();
            let _ = child.wait();
            panic!("NSIS installer started before the child was allowed to exit");
        }
        if returned_at.is_none() && child_returned_marker.exists() {
            returned_at = Some(Instant::now());
        }
        if !exit_approved
            && returned_at.is_some_and(|returned| returned.elapsed() >= OBSERVATION_WINDOW)
        {
            if let Err(error) = std::fs::write(&child_exit_approval, b"exit") {
                let _ = child.kill();
                let _ = child.wait();
                panic!("failed to release SDK child: {error}");
            }
            exit_approved = true;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            panic!("timed out waiting for isolated SDK child");
        }
        thread::sleep(POLL_INTERVAL);
    };

    assert!(
        returned_at.is_some(),
        "SDK child exited before update.install returned Ok(())"
    );
    assert!(
        exit_approved,
        "SDK child exited before the parent completed its pre-exit observation"
    );
    assert_eq!(
        status.code(),
        Some(0),
        "SDK child should exit normally after Ok(())"
    );
    assert_eq!(
        std::fs::read(&shutdown_marker).expect("read pre-install shutdown marker"),
        b"executor-shutdown"
    );
    assert_eq!(
        std::fs::read(&child_returned_marker).expect("read SDK return marker"),
        b"sdk-returned-ok"
    );

    // The maximum waiting time for the parent process of the SDK is 15 seconds. Therefore, sufficient time must be allocated for both initialization and scheduling processes during the backoff period.
    let installer_deadline = Instant::now() + INSTALLER_DEADLINE;
    let args = loop {
        match std::fs::read_to_string(&install_started_marker) {
            Ok(args) => break args,
            Err(error)
                if error.kind() == std::io::ErrorKind::NotFound
                    && Instant::now() < installer_deadline =>
            {
                thread::sleep(POLL_INTERVAL);
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                panic!("timed out waiting for inert installer arguments: {error}");
            }
            Err(error) => panic!("SDK did not record the inert installer's arguments: {error}"),
        }
    };
    assert_eq!(args.lines().collect::<Vec<_>>(), ["/P", "/R"]);
}

/// The child process only runs after the parent process has set up the isolation path. After the SDK returns a “Ok” response, the child process remains active for a while, then sleeps until it is allowed to exit by the parent process.
///
/// The fixture only covers the Passive installation options that need to be verified. All other SDK settings remain at their default values to avoid coupling with irrelevant fields.
#[cfg(windows)]
#[test]
fn windows_sdk_install_exit_child() {
    use cargo_packager_updater::{
        Config, Update, UpdateFormat, WindowsConfig, WindowsUpdateInstallMode,
        reqwest::header::HeaderMap,
    };
    use kerminal_application::ApplicationTaskExecutor;
    use std::time::Duration;

    let (
        Some(shutdown_marker),
        Some(installer_path),
        Some(installer_marker),
        Some(child_returned_marker),
        Some(child_exit_approval),
    ) = (
        std::env::var_os("KERMINAL_TEST_UPDATER_CHILD_SHUTDOWN"),
        std::env::var_os("KERMINAL_TEST_UPDATER_CHILD_INSTALLER"),
        std::env::var_os("KERMINAL_TEST_UPDATER_INSTALLER_MARKER"),
        std::env::var_os("KERMINAL_TEST_UPDATER_CHILD_RETURNED_OK"),
        std::env::var_os("KERMINAL_TEST_UPDATER_CHILD_EXIT_APPROVAL"),
    )
    else {
        return;
    };
    let child_returned_marker = PathBuf::from(child_returned_marker);
    let child_exit_approval = PathBuf::from(child_exit_approval);

    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("build isolated app runtime");
    let executor = ApplicationTaskExecutor::new(runtime.handle().clone());
    runtime.block_on(async {
        executor
            .begin_shutdown()
            .expect("close application task intake");
        executor
            .shutdown_until(tokio::time::Instant::now() + Duration::from_secs(2))
            .await
            .expect("join application tasks before SDK install");
    });
    std::fs::write(&shutdown_marker, b"executor-shutdown")
        .expect("record completed application executor shutdown");

    assert!(PathBuf::from(&installer_marker).is_absolute());
    let installer_path = PathBuf::from(installer_path);
    let installer_bytes = std::fs::read(&installer_path).expect("read inert installer stub");
    let config = Config {
        windows: Some(WindowsConfig {
            installer_args: None,
            install_mode: Some(WindowsUpdateInstallMode::Passive),
        }),
        ..Config::default()
    };
    let update = Update {
        config,
        body: None,
        current_version: "0.3.9".to_owned(),
        version: "0.4.0-dev.0".to_owned(),
        date: None,
        target: "windows".to_owned(),
        extract_path: PathBuf::from("unused-test-extract-path"),
        download_url: Url::parse("https://updates.invalid/test.exe").expect("test URL"),
        signature: String::new(),
        timeout: None,
        headers: HeaderMap::new(),
        format: UpdateFormat::Nsis,
    };
    update
        .install(installer_bytes)
        .expect("SDK should return after spawning the waiting launcher");
    std::fs::write(&child_returned_marker, b"sdk-returned-ok")
        .expect("record that the SDK returned Ok(())");
    std::thread::sleep(Duration::from_millis(300));

    // The file is created only after the installer has been confirmed to have not started yet. The fallback mechanism is used to prevent orphan processes from becoming permanently stuck due to timeouts.
    let approval_deadline = Instant::now() + Duration::from_secs(30);
    while !child_exit_approval.exists() {
        if Instant::now() >= approval_deadline {
            panic!("parent did not approve the SDK child exit before its deadline");
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// The installer stub is generated using the current Windows Rust toolchain. The sub-process does not modify the installation directory or registry settings.
#[cfg(windows)]
fn compile_noop_windows_installer(root: &std::path::Path) -> PathBuf {
    use std::process::Command;

    let source = root.join("inert_installer.rs");
    let binary = root.join("inert_installer.exe");
    std::fs::write(
        &source,
        r#"// @author kongweiguang
// 先写同目录临时文件，避免父测读到尚未写完的安装参数。
fn main() -> std::io::Result<()> {
    let path = std::path::PathBuf::from(
        std::env::var_os("KERMINAL_TEST_UPDATER_INSTALLER_MARKER").expect("test receipt path"),
    );
    let staged = path.with_extension("tmp");
    let args = std::env::args().skip(1).collect::<Vec<_>>().join("\n");
    std::fs::write(&staged, args)?;
    std::fs::rename(staged, path)
}
"#,
    )
    .expect("write inert installer source");
    let compiler = std::env::var_os("RUSTC").unwrap_or_else(|| "rustc".into());
    let result = Command::new(compiler)
        .arg("--edition=2024")
        .arg(&source)
        .arg("-o")
        .arg(&binary)
        .status()
        .expect("run current Rust compiler for inert installer");
    assert!(result.success(), "inert test installer compilation failed");
    binary
}
