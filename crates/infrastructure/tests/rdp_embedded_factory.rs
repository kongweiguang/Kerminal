//! 内置 RDP 工厂的有界输入与绝对截止时间语义。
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

/// 使用不会触及真实主机配置的回环端点；测试在建连前关闭。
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

/// 共享目录预检必须逐项失败关闭，并允许同时映射有效读写与只读目录。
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

/// 已关闭会话的完整批次在工厂退出前仍可粘贴，shutdown 必须清理其隔离缓存。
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

/// 清理遇到会话目录链接必须拒绝，移除链接后仍可按原登记重试且不删除外部目标。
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

/// 未调度 actor 时输入队列可确定地填满，验证按键不会静默丢失。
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

/// 过期 deadline 不得冒称未调度任务已回收；下一次等待必须能够收拢原 owner。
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
            // 只阻塞隔离的测试运行时，确保第一次关闭时 actor 尚未被调度。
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
