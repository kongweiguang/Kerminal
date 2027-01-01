//! Host queue backpressure and host policy regressions for unknown install results.
//!
//! @author kongweiguang

use std::time::Duration;

use kerminal_core::{AppError, PublicErrorCode, updates::UpdateInstallResult};
use kerminal_ui::QuitIntent;
use single_application::{PrimaryInstanceShutdownHandle, SingleApplication};
use tokio::{
    sync::mpsc,
    time::{Instant, timeout},
};

use super::{
    HostCommand, HostCoordinatorSender, HostRequest, HostResponse, PrimaryListener,
    PrimaryListenerRecovery, UpdateCompletionPath, classify_install_result, macos_app_bundle_path,
    macos_bundle_restart_command, restart_arguments, restart_extensions_until,
    set_restart_config_root,
};
use crate::external_activation::{ActivationRequest, activation_queue, encode_message};

/// Verify senders wait for capacity when the queue is full, so Root's exit gate never silently drops requests.
#[tokio::test]
async fn bounded_host_sender_waits_for_queue_capacity() {
    let (sender, mut receiver) = mpsc::channel(1);
    let sender = HostCoordinatorSender { sender };
    let (first_reply, _first_receiver) = tokio::sync::oneshot::channel();
    assert!(
        sender
            .sender
            .send(HostRequest {
                command: HostCommand::Quit {
                    intent: QuitIntent::Exit,
                    deadline: Instant::now() + Duration::from_secs(1),
                },
                completion: first_reply,
            })
            .await
            .is_ok()
    );

    let pending_sender = sender.clone();
    let pending = tokio::spawn(async move {
        pending_sender
            .submit(HostCommand::Finalize {
                deadline: Instant::now() + Duration::from_secs(1),
            })
            .await
    });
    tokio::task::yield_now().await;
    assert!(!pending.is_finished(), "队列满时不应丢弃或提前完成请求");

    let _first_request = receiver
        .recv()
        .await
        .unwrap_or_else(|| panic!("预填请求应存在"));
    let queued_request = receiver
        .recv()
        .await
        .unwrap_or_else(|| panic!("等待后进入队列的请求应存在"));
    assert!(
        queued_request
            .completion
            .send(HostResponse::Finalized(Ok(())))
            .is_ok()
    );
    assert!(matches!(
        pending.await.expect("等待发送任务").expect("收到响应"),
        HostResponse::Finalized(Ok(()))
    ));
}

/// Unknown results must stay in Root's visible manual-verification state, preventing the host from exiting early and hiding recovery info.
#[test]
fn unknown_install_result_keeps_the_window_open() {
    let result = UpdateInstallResult::OutcomeUnknown(AppError::outcome_unknown(
        "更新安装调用的最终结果未知",
    ));
    assert_eq!(
        classify_install_result(&result),
        UpdateCompletionPath::KeepOpen
    );
}

/// Do not start the next process after resource reclaim exhausts the budget; this test only takes the reject branch, creating no desktop or reading user config.
#[test]
fn extensions_restart_rejects_an_expired_shutdown_deadline() {
    let error = restart_extensions_until(
        Instant::now() - Duration::from_millis(1),
        &crate::plugins::arguments::PluginStartupOptions::default(),
        None,
        None,
    )
    .expect_err("expired restart must not spawn");
    assert_eq!(error.public_code(), PublicErrorCode::Timeout);
}

/// Restart keeps only plugin switches, especially safe mode cannot restore original dev targets; tests modify no argv or start a real desktop.
#[test]
fn restart_arguments_preserve_only_valid_plugin_startup_options() {
    use crate::plugins::arguments::PluginStartupOptions;
    use std::ffi::OsString;

    assert!(
        restart_arguments(&PluginStartupOptions::default())
            .expect("plain restart")
            .is_empty()
    );
    let directory = std::env::temp_dir().join("kerminal-plugin-restart-中文");
    assert_eq!(
        restart_arguments(&PluginStartupOptions {
            safe_mode: false,
            dev_plugin: Some(directory.clone())
        })
        .expect("absolute dev path"),
        vec![
            OsString::from("--dev-plugin"),
            directory.as_os_str().to_owned()
        ]
    );
    assert_eq!(
        restart_arguments(&PluginStartupOptions {
            safe_mode: true,
            dev_plugin: Some(directory)
        })
        .expect("safe mode wins"),
        vec![OsString::from("--safe-mode")]
    );
    assert!(
        restart_arguments(&PluginStartupOptions {
            safe_mode: false,
            dev_plugin: Some("relative-plugin".into())
        })
        .is_err()
    );
}

/// Check AppImage restart command entry and env, avoiding fork inheriting the listener during parallel single-instance tests.
#[cfg(target_os = "linux")]
#[test]
fn appimage_restart_targets_the_replaced_outer_file() {
    use kerminal_storage::os_env::appimage::restart_command;
    use std::{fs, path::Path};

    let sandbox = tempfile::tempdir().expect("创建隔离目录");
    let appdir = sandbox.path().join("old AppDir");
    let executable = appdir.join("usr/bin/kerminal");
    fs::create_dir_all(executable.parent().expect("bin 目录")).expect("创建 AppDir 布局");
    fs::write(appdir.join("AppRun"), "old").expect("写入 AppRun 标记");
    let appimage = sandbox.path().join("Kerminal 中文.AppImage");
    let command = restart_command(&executable, Some(appimage.as_os_str()), &appdir)
        .expect("合法重启入口")
        .expect("识别 AppImage");
    assert_eq!(command.get_program(), appimage.as_os_str());
    assert_eq!(command.get_current_dir(), Some(sandbox.path()));
    for name in ["APPIMAGE", "APPDIR", "ARGV0", "OWD"] {
        assert!(
            command
                .get_envs()
                .any(|(key, value)| key == name && value.is_none())
        );
    }
    assert!(
        restart_command(&executable, None, &appdir)
            .expect("无外层包")
            .is_none()
    );
    assert!(
        restart_command(
            Path::new("/usr/bin/kerminal"),
            Some(appimage.as_os_str()),
            &appdir
        )
        .expect("普通二进制")
        .is_none()
    );
    assert!(restart_command(&executable, Some(executable.as_os_str()), &appdir).is_err());
    assert!(
        restart_command(
            &executable,
            Some(Path::new("relative").as_os_str()),
            &appdir
        )
        .is_err()
    );
}

/// Restart after successful install must first release the single-instance entry, avoiding the new version exiting immediately as a second instance.
#[cfg(not(target_os = "windows"))]
#[tokio::test]
async fn update_restart_releases_the_listener_before_spawning() {
    use super::{UpdateHostAction, restart_after_install};
    use std::sync::Arc;
    use tokio::sync::Mutex;

    let instance_id = format!("kerminal-update-restart-test-{}", std::process::id());
    let SingleApplication::PrimaryInstance(primary) =
        SingleApplication::<String>::new(&instance_id)
    else {
        panic!("隔离测试实例必须能监听");
    };
    let (activation_sender, _activation_receiver) = activation_queue();
    let listener = Arc::new(Mutex::new(PrimaryListener::new(
        instance_id,
        activation_sender,
        tokio::runtime::Handle::current(),
        primary,
    )));
    let action = restart_after_install(&listener, || {
        let closed = listener.try_lock().expect("启动前应释放 listener 锁");
        assert!(closed.task.is_none());
        assert!(closed.package_listener.is_none());
        Ok(())
    })
    .await;
    assert!(matches!(action, UpdateHostAction::Quit));
}

/// Verify recovery timeout keeps its error category and recovers the delivery queue on the original instance ID without leaving an old listener in parallel.
///
/// @author kongweiguang
#[tokio::test]
async fn primary_listener_restores_same_instance_and_activation_queue() {
    let instance_id = format!(
        "kerminal-host-test-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("system clock should be after unix epoch")
            .as_nanos()
    );
    let primary = match SingleApplication::<String>::new(&instance_id) {
        SingleApplication::PrimaryInstance(primary) => primary,
        SingleApplication::SecondaryInstance(_) => {
            panic!("new test instance ID should not already be occupied")
        }
    };
    let (activation_sender, mut activation_receiver) = activation_queue();
    let mut listener = PrimaryListener::new(
        instance_id.clone(),
        activation_sender,
        tokio::runtime::Handle::current(),
        primary,
    );

    match listener
        .restore_until(Instant::now() - Duration::from_millis(1))
        .await
    {
        PrimaryListenerRecovery::Failed(error) => {
            assert_eq!(error.public_code(), PublicErrorCode::Timeout);
        }
        _ => panic!("已过期的恢复截止时间必须保留 Timeout 错误分类"),
    }

    let second_instance = match SingleApplication::<String>::new(&instance_id) {
        SingleApplication::SecondaryInstance(secondary) => secondary,
        SingleApplication::PrimaryInstance(_) => {
            panic!("the live listener should own the test instance ID")
        }
    };
    second_instance
        .send_message(encode_message(&ActivationRequest::FocusWindow).expect("encode focus"))
        .await;
    assert_eq!(
        timeout(Duration::from_secs(2), activation_receiver.recv())
            .await
            .expect("message should reach the original queue"),
        Some(ActivationRequest::FocusWindow)
    );

    listener
        .stop_until(Instant::now() + Duration::from_secs(2))
        .await
        .expect("old listener and consumer should join");
    assert!(matches!(
        listener
            .restore_until(Instant::now() + Duration::from_secs(2))
            .await,
        PrimaryListenerRecovery::Restored
    ));

    let second_instance = match SingleApplication::<String>::new(&instance_id) {
        SingleApplication::SecondaryInstance(secondary) => secondary,
        SingleApplication::PrimaryInstance(_) => {
            panic!("restored listener should reclaim the same instance ID")
        }
    };
    second_instance
        .send_message(encode_message(&ActivationRequest::FocusWindow).expect("encode focus"))
        .await;
    assert_eq!(
        timeout(Duration::from_secs(2), activation_receiver.recv())
            .await
            .expect("restored listener should use the original queue"),
        Some(ActivationRequest::FocusWindow)
    );

    listener
        .stop_until(Instant::now() + Duration::from_secs(2))
        .await
        .expect("restored listener should join cleanly");
}

/// When another primary preempts the old ID it must return Occupied, keeping no "recovered" state or parallel accept-loop.
#[tokio::test]
async fn primary_listener_reports_occupied_instance_without_claiming_recovery() {
    let instance_id = format!(
        "kerminal-host-test-occupied-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("system clock should be after unix epoch")
            .as_nanos()
    );
    let primary = match SingleApplication::<String>::new(&instance_id) {
        SingleApplication::PrimaryInstance(primary) => primary,
        SingleApplication::SecondaryInstance(_) => {
            panic!("new test instance ID should not already be occupied")
        }
    };
    let (activation_sender, _activation_receiver) = activation_queue();
    let mut listener = PrimaryListener::new(
        instance_id.clone(),
        activation_sender,
        tokio::runtime::Handle::current(),
        primary,
    );
    listener
        .stop_until(Instant::now() + Duration::from_secs(2))
        .await
        .expect("old listener and consumer should join");

    let competing_primary = match SingleApplication::<String>::new(&instance_id) {
        SingleApplication::PrimaryInstance(primary) => primary,
        SingleApplication::SecondaryInstance(_) => {
            panic!("old listener should have released the instance ID")
        }
    };
    assert!(matches!(
        listener
            .restore_until(Instant::now() + Duration::from_secs(2))
            .await,
        PrimaryListenerRecovery::Occupied
    ));

    let shutdown: PrimaryInstanceShutdownHandle = competing_primary.shutdown_handle();
    drop(competing_primary);
    shutdown
        .shutdown_until(Instant::now() + Duration::from_secs(2))
        .await
        .expect("competing test listener should stop");
}

/// Recognize standard macOS `.app` bundle layout and exclude bare binary paths, avoiding handing ordinary dev builds to `open`.
///
/// @author kongweiguang
#[test]
fn macos_app_bundle_path_matches_only_standard_app_bundles() {
    use std::path::{Path, PathBuf};

    assert_eq!(
        macos_app_bundle_path(Path::new(
            "/Applications/Kerminal.app/Contents/MacOS/kerminal"
        )),
        Some(PathBuf::from("/Applications/Kerminal.app"))
    );
    assert_eq!(
        macos_app_bundle_path(Path::new("/Users/test/target/debug/kerminal")),
        None
    );
    assert_eq!(
        macos_app_bundle_path(Path::new("/Applications/Kerminal/Contents/MacOS/kerminal")),
        None
    );
}

/// macOS `.app` restart commands must launch the bundle root via `/usr/bin/open -n` and pass the absolutized relative config root via `--env`.
///
/// @author kongweiguang
#[test]
fn macos_bundle_restart_command_preserves_env_and_args() {
    use std::ffi::{OsStr, OsString};
    use std::path::Path;

    let command = macos_bundle_restart_command(
        Path::new("/Applications/Kerminal.app"),
        &[OsString::from("--safe-mode")],
        Some(OsStr::new("isolated-root")),
        Path::new("/work/kerminal"),
    )
    .expect("应成功构造 macOS 重启命令");

    assert_eq!(command.get_program(), OsStr::new("/usr/bin/open"));
    let expected_env = format!(
        "{}={}",
        kerminal_storage::config_root::CONFIG_ROOT_ENV,
        Path::new("/work/kerminal").join("isolated-root").display()
    );
    let args: Vec<OsString> = command.get_args().map(OsStr::to_os_string).collect();
    assert_eq!(
        args,
        vec![
            OsString::from("-n"),
            OsString::from("--env"),
            OsString::from(expected_env),
            OsString::from("/Applications/Kerminal.app"),
            OsString::from("--args"),
            OsString::from("--safe-mode"),
        ]
    );
}

/// Isolated workbench restart must explicitly carry the active root and not inherit the original protected or default root.
///
/// @author kongweiguang
#[test]
fn restart_command_carries_active_isolated_config_root() {
    use std::{ffi::OsStr, path::Path, process::Command};

    let root = std::env::current_dir()
        .expect("test working directory")
        .join("isolated-restart-root");
    let mut command = Command::new("kerminal-restart-test");
    set_restart_config_root(&mut command, &root, Path::new("unused-working-directory"));
    assert!(
        command.get_envs().any(|(key, value)| {
            key == OsStr::new(kerminal_storage::config_root::CONFIG_ROOT_ENV)
                && value == Some(root.as_os_str())
        }),
        "restart command must contain KERMINAL_CONFIG_ROOT=<isolated_root>"
    );

    #[cfg(windows)]
    {
        let command = super::restart_command(
            &crate::plugins::arguments::PluginStartupOptions::default(),
            Some(Path::new("kerminal-restart-test.exe")),
            Some(&root),
        )
        .expect("build Windows restart command without spawning");
        assert!(
            command.get_envs().any(|(key, value)| {
                key == OsStr::new(kerminal_storage::config_root::CONFIG_ROOT_ENV)
                    && value == Some(root.as_os_str())
            }),
            "Windows restart must preserve the isolated root"
        );
    }
}
