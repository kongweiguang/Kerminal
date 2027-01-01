//! It includes a bounded input mechanism and an absolute deadline concept, both of which are essential for working with RDP factories.
//!
//! @author kongweiguang

use std::{
    sync::Arc,
    time::{Duration, Instant},
};

use kerminal_application::{
    AppError,
    connections::management::RdpSharedFolder,
    connections::rdp_session::{
        RdpInputCommand, RdpSessionEvent, RdpSessionFactory, RdpSessionTarget,
    },
};
use kerminal_domain::{connections::HostEndpoint, identity::HostId};
use kerminal_infrastructure::connections::rdp_embedded::IronRdpSessionFactory;
use tokio_util::sync::CancellationToken;

/// Use loopback endpoints that do not affect the actual host configuration. Disable these endpoints before testing.
fn target() -> RdpSessionTarget {
    RdpSessionTarget {
        host_id: HostId::new(),
        host_name: "test".to_owned(),
        endpoint: HostEndpoint {
            host: "127.0.0.1".to_owned(),
            port: 9,
            username: String::new(),
        },
        password: None,
        initial_width: 640,
        initial_height: 480,
        scale_percent: 100,
        shared_folders: Vec::new(),
    }
}

/// All shared directories must be checked one by one, and any failures must be addressed. It is also necessary to allow both read-write and read-only directories to be mapped simultaneously.
#[tokio::test]
async fn rdp_factory_validates_shared_folder_roots_before_open() {
    let factory = IronRdpSessionFactory::new();
    let temp = tempfile::tempdir().expect("isolated root");
    let file = temp.path().join("file.txt");
    std::fs::write(&file, b"data").expect("file fixture");
    for path in [temp.path().join("missing"), file] {
        let mut request = target();
        request.shared_folders.push(RdpSharedFolder {
            name: "invalid".to_owned(),
            path,
            read_only: true,
        });
        assert!(
            factory
                .open(request, CancellationToken::new())
                .await
                .is_err()
        );
    }
    let writable = temp.path().join("writable");
    let readonly = temp.path().join("readonly");
    std::fs::create_dir_all(&writable).expect("writable root");
    std::fs::create_dir_all(&readonly).expect("readonly root");
    let mut request = target();
    request.shared_folders = vec![
        RdpSharedFolder {
            name: "write".to_owned(),
            path: writable,
            read_only: false,
        },
        RdpSharedFolder {
            name: "read".to_owned(),
            path: readonly,
            read_only: true,
        },
    ];
    let handle = factory
        .open(request, CancellationToken::new())
        .await
        .expect("valid roots");
    assert_ne!(handle.session_id(), uuid::Uuid::nil());
    assert_eq!(
        factory
            .shutdown_until(tokio::time::Instant::now() + Duration::from_secs(3))
            .await
            .expect("cleanup"),
        1
    );
}

/// The complete batch of sessions that have been closed can still be pasted before exiting the factory. It is necessary to clean up their isolated caches during shutdown.
#[tokio::test(flavor = "current_thread")]
async fn rdp_factory_shutdown_cleans_closed_session_clipboard_cache() {
    let temp = tempfile::tempdir().expect("isolated root");
    let root = temp.path().join("rdp-clipboard");
    let factory = IronRdpSessionFactory::with_cache_root(root.clone()).expect("factory");
    let handle = factory
        .open(target(), CancellationToken::new())
        .await
        .expect("open");
    let session_dir = root.join(handle.session_id().to_string());
    let batch_dir = session_dir.join(format!("batch-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&batch_dir).expect("batch");
    let file = batch_dir.join("file.txt");
    std::fs::write(&file, b"cached").expect("file");
    handle
        .close_until(Instant::now() + Duration::from_secs(3))
        .await
        .expect("close");
    assert!(file.exists());
    factory
        .shutdown_until(tokio::time::Instant::now() + Duration::from_secs(3))
        .await
        .expect("shutdown");
    assert!(!session_dir.exists());
}

/// When cleaning, it is necessary to reject sessions that contain links to the session directory. After removing these links, you can retry the original registration without deleting the external targets.
#[tokio::test(flavor = "current_thread")]
async fn rdp_factory_cache_cleanup_rejects_junction_and_retries() {
    let temp = tempfile::tempdir().expect("isolated root");
    let root = temp.path().join("cache");
    let outside = temp.path().join("outside");
    std::fs::create_dir_all(&root).expect("cache");
    std::fs::create_dir(&outside).expect("outside");
    std::fs::write(outside.join("keep.txt"), b"keep").expect("sentinel");
    let factory = IronRdpSessionFactory::with_cache_root(root.clone()).expect("factory");
    let handle = factory
        .open(target(), CancellationToken::new())
        .await
        .expect("open");
    let link = root.join(handle.session_id().to_string());
    handle
        .close_until(Instant::now() + Duration::from_secs(3))
        .await
        .expect("close");
    #[cfg(unix)]
    std::os::unix::fs::symlink(&outside, &link).expect("symlink");
    #[cfg(windows)]
    if std::os::windows::fs::symlink_dir(&outside, &link).is_err() {
        let output = std::process::Command::new("cmd.exe")
            .args(["/C", "mklink", "/J"])
            .arg(&link)
            .arg(&outside)
            .output()
            .expect("junction");
        assert!(output.status.success());
    }
    assert!(
        factory
            .shutdown_until(tokio::time::Instant::now() + Duration::from_secs(3))
            .await
            .is_err()
    );
    assert!(outside.join("keep.txt").exists());
    #[cfg(unix)]
    std::fs::remove_file(&link).expect("remove symlink");
    #[cfg(windows)]
    std::fs::remove_dir(&link).expect("remove junction");
    factory
        .shutdown_until(tokio::time::Instant::now() + Duration::from_secs(3))
        .await
        .expect("retry");
    assert!(outside.join("keep.txt").exists());
}

/// When the unscheduled actors are not processed, the input queue will definitely be filled. It can be confirmed that pressing any button will not result in silent loss of operations.
#[tokio::test(flavor = "current_thread")]
async fn rdp_factory_bounded_input_and_shutdown_gate() {
    let factory = Arc::new(IronRdpSessionFactory::new());
    let handle = factory
        .open(target(), CancellationToken::new())
        .await
        .expect("open");
    let oversized =
        vec![0; kerminal_infrastructure::platform::rdp_clipboard::image::MAX_IMAGE_BYTES + 1];
    assert!(matches!(
        handle.try_send_input(RdpInputCommand::SetClipboardImagePng(Arc::from(oversized))),
        Err(AppError::Invalid { .. })
    ));
    assert!(matches!(
        handle.try_send_input(RdpInputCommand::SetClipboardFiles(Vec::new())),
        Err(AppError::Invalid { .. })
    ));
    for _ in 0..256 {
        handle
            .try_send_input(RdpInputCommand::MouseMove { x: 1, y: 2 })
            .expect("bounded input");
    }
    assert!(matches!(
        handle.try_send_input(RdpInputCommand::ReleaseAllModifiers),
        Err(AppError::Conflict { .. })
    ));
    assert_eq!(
        factory
            .shutdown_until(tokio::time::Instant::now() + Duration::from_secs(3))
            .await
            .expect("shutdown"),
        1
    );
    assert!(
        factory
            .open(target(), CancellationToken::new())
            .await
            .is_err()
    );
    assert!(
        handle
            .try_send_input(RdpInputCommand::ReleaseAllModifiers)
            .is_err()
    );
}

/// Do not claim that unscheduled tasks have been reclaimed by the deadline; the next wait must be able to retrieve them from the original owner.
#[tokio::test(flavor = "current_thread")]
async fn rdp_factory_shutdown_timeout_retains_owner_for_retry() {
    let factory = Arc::new(IronRdpSessionFactory::new());
    let (handle_sender, handle_receiver) = tokio::sync::oneshot::channel();
    let (release_sender, release_receiver) = std::sync::mpsc::channel();
    let (finish_sender, finish_receiver) = tokio::sync::oneshot::channel();
    let runtime_factory = factory.clone();
    let runtime_thread = std::thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("isolated runtime");
        runtime.block_on(async move {
            let handle = runtime_factory
                .open(target(), CancellationToken::new())
                .await
                .expect("open");
            handle_sender
                .send(handle)
                .unwrap_or_else(|_| panic!("send handle"));
            // When performing isolated testing, ensure that the actor is not yet scheduled for execution when the process is closed for the first time.
            release_receiver.recv().expect("release actor runtime");
            let _ = finish_receiver.await;
        });
    });
    let handle = handle_receiver.await.expect("receive handle");
    let mut stream = handle.subscribe();
    assert!(matches!(
        stream
            .recv(CancellationToken::new())
            .await
            .expect("initial"),
        Some(RdpSessionEvent::PhaseChanged { .. })
    ));
    let result = factory
        .shutdown_until(tokio::time::Instant::now() - Duration::from_secs(1))
        .await;
    assert!(matches!(result, Err(AppError::Timeout { .. })));
    assert!(
        handle
            .try_send_input(RdpInputCommand::ReleaseAllModifiers)
            .is_err()
    );
    assert!(
        factory
            .open(target(), CancellationToken::new())
            .await
            .is_err()
    );
    release_sender.send(()).expect("resume actor runtime");
    assert_eq!(
        factory
            .shutdown_until(tokio::time::Instant::now() + Duration::from_secs(3))
            .await
            .expect("retry shutdown"),
        1
    );
    handle
        .close_until(Instant::now() + Duration::from_secs(1))
        .await
        .expect("idempotent close");
    let mut saw_closed = false;
    while let Some(event) = stream
        .recv(CancellationToken::new())
        .await
        .expect("terminal event")
    {
        if matches!(event, RdpSessionEvent::Closed { .. }) {
            saw_closed = true;
        }
    }
    assert!(saw_closed);
    let _ = finish_sender.send(());
    runtime_thread.join().expect("join actor runtime");
}
