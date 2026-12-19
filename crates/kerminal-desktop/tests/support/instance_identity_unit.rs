//! 单实例身份必须与隔离配置根一一对应。
//!
//! @author kongweiguang

use std::{
    cell::RefCell,
    future::Future,
    path::{Path, PathBuf},
    rc::Rc,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    task::{Context, Poll, Wake, Waker},
    time::Duration,
};

use kerminal_application::{
    AppError, AppResult, ApplicationTaskExecutor,
    connections::host_types::HostConfigurationCatalog,
    data_migration::{
        DataMigrationInspection, DataMigrationReport, DataMigrationRepository,
        DataMigrationService, RecoveryAction,
    },
};
use single_application::SingleApplication;
use tokio::time::Instant;

use super::{
    APPLICATION_ID, ApplicationRuntime, DesktopLaunchState, HostCommand, RootViewEvent, UiShared,
    activate_existing_instance, activation_queue, commit_workbench_instance,
    finalize_desktop_launch, perform_recovery_action, single_instance_id, spawn_window_state_flush,
    try_host_command_from_root_event,
};
use crate::{
    config_root::{ConfigRoot, normalize_path},
    startup_coordinator::{DesktopStartupCoordinator, StartupContext},
};

/// 宿主测试只构造有关闭截止时间的事件，遇到其它事件应在断言处失败。
///
/// @author kongweiguang
fn host_command_from_root_event(event: &RootViewEvent) -> (HostCommand, Instant) {
    try_host_command_from_root_event(event).expect("test fixture must be a host event")
}

static NEXT_TEST_INSTANCE: AtomicU64 = AtomicU64::new(1);

struct ThreadUnparker(std::thread::Thread);

impl Wake for ThreadUnparker {
    /// Tokio oneshot 通知外部测试线程恢复轮询，不要求调用线程进入 Tokio runtime。
    fn wake(self: Arc<Self>) {
        self.0.unpark();
    }

    /// 引用式唤醒保留同一测试线程句柄，避免额外的 runtime 或 executor 依赖。
    fn wake_by_ref(self: &Arc<Self>) {
        self.0.unpark();
    }
}

/// 在纯 std future executor 上等待，回归 GPUI 一类调用线程不具备 Tokio context 的边界。
fn block_on_without_tokio<F: Future>(future: F) -> F::Output {
    let waker = Waker::from(Arc::new(ThreadUnparker(std::thread::current())));
    let mut context = Context::from_waker(&waker);
    let mut future = Box::pin(future);
    loop {
        match future.as_mut().poll(&mut context) {
            Poll::Ready(output) => return output,
            Poll::Pending => std::thread::park(),
        }
    }
}

/// 生成独立测试 socket 身份，不会连接或探测正式产品实例。
fn unique_test_instance_id() -> String {
    let sequence = NEXT_TEST_INSTANCE.fetch_add(1, Ordering::Relaxed);
    format!(
        "{APPLICATION_ID}.runtime-context-test-{}-{sequence}",
        std::process::id()
    )
}

/// 只持有当前测试独占的目录，避免 Windows 真实目录解析接触正式配置或共享静态 fixture。
struct InstanceConfigRoot {
    absolute: PathBuf,
    #[cfg(windows)]
    relative: PathBuf,
}

impl InstanceConfigRoot {
    /// 在当前测试工作目录下生成独占的相对根，同时保留绝对写法用于验证真实别名。
    ///
    /// @author kongweiguang
    fn new() -> Self {
        let sequence = NEXT_TEST_INSTANCE.fetch_add(1, Ordering::Relaxed);
        let relative = PathBuf::from("target").join(format!(
            "instance-identity-unit-{}-{sequence}",
            std::process::id()
        ));
        let absolute = std::env::current_dir()
            .expect("test working directory should resolve")
            .join(&relative);
        assert!(!absolute.exists(), "test root must be exclusively owned");
        std::fs::create_dir_all(&absolute).expect("owned config fixture should be created");
        Self {
            absolute,
            #[cfg(windows)]
            relative,
        }
    }
}

impl Drop for InstanceConfigRoot {
    /// 仅清理本测试唯一生成的根；失败回归已经 panic 时不再制造 double panic。
    ///
    /// @author kongweiguang
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.absolute);
    }
}

/// 两种构建模式都必须按目录隔离，不能与旧版固定产品身份或另一测试根互发激活消息。
/// 首次身份计算只读解析路径，缺失根仍由后续迁移屏障创建。
///
/// @author kongweiguang
#[test]
fn different_config_roots_have_distinct_instance_ids() {
    let fixture = InstanceConfigRoot::new();
    let first_root = fixture.absolute.join("first");
    let second_root = fixture.absolute.join("second");
    let first =
        single_instance_id(&first_root).expect("first test root should produce an instance id");
    let second =
        single_instance_id(&second_root).expect("second test root should produce an instance id");
    assert!(!first_root.exists());
    assert!(!second_root.exists());
    assert_eq!(
        first,
        single_instance_id(&first_root).expect("repeat first identity")
    );
    assert_eq!(
        second,
        single_instance_id(&second_root).expect("repeat second identity")
    );

    assert_ne!(first, second);
    assert_ne!(first, APPLICATION_ID);
    assert_ne!(second, APPLICATION_ID);
    assert!(first.starts_with(APPLICATION_ID));
    assert!(second.starts_with(APPLICATION_ID));
}

/// 消除点段后保持实例身份稳定，避免相同配置根意外启动第二个主实例。
#[test]
fn path_normalization_collapses_parent_components() {
    assert_eq!(
        normalize_path(Path::new("target/acceptance/first/../shared")),
        normalize_path(Path::new("target/acceptance/shared")),
    );
}

/// Windows 的同目录别名必须投递给同一个真实 named-pipe owner，不能只比较两个计算值。
/// 测试先验证缺失根只读身份，再显式创建fixture；大小写别名仍由真实文件系统决定。
///
/// @author kongweiguang
#[cfg(windows)]
#[test]
fn windows_config_root_aliases_reuse_primary_and_focus_queue() {
    let fixture = InstanceConfigRoot::new();
    let root = fixture.absolute.join("MiXeDConfig");
    assert!(!root.exists());
    let missing_id = single_instance_id(&root).expect("read missing config identity");
    assert!(
        !root.exists(),
        "identity calculation must not create the root"
    );
    std::fs::create_dir(&root).expect("explicitly create alias fixture");
    let instance_id = single_instance_id(&root).expect("read existing config identity");
    assert_eq!(
        missing_id, instance_id,
        "creating the same leaf must not change identity"
    );
    let canonical_root = std::fs::canonicalize(&root).expect("real config root should resolve");
    let verbatim_root = PathBuf::from(format!(r"\\?\{}", root.display()));
    let mut aliases = vec![
        (root.clone(), true),
        (fixture.relative.join("MiXeDConfig"), true),
        (canonical_root.clone(), true),
        (verbatim_root, true),
    ];
    let root_text = root.to_str().expect("owned fixture path should be Unicode");
    if root_text.as_bytes().get(1) == Some(&b':') {
        let mut drive_case_alias = root_text.to_owned();
        let drive = if root_text[..1]
            .chars()
            .next()
            .is_some_and(char::is_uppercase)
        {
            root_text[..1].to_ascii_lowercase()
        } else {
            root_text[..1].to_ascii_uppercase()
        };
        drive_case_alias.replace_range(..1, &drive);
        aliases.push((PathBuf::from(drive_case_alias), true));
    }
    let directory_case_alias = fixture.absolute.join("mixedconfig");
    let directory_case_is_same_root = match std::fs::canonicalize(&directory_case_alias) {
        Ok(path) => path == canonical_root,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
        Err(error) => panic!("case alias probe failed: {error}"),
    };
    aliases.push((directory_case_alias, directory_case_is_same_root));

    let runtime = ApplicationRuntime::new().expect("application runtime should start");
    let mut primary =
        match runtime.block_on(async { SingleApplication::<String>::new(&instance_id) }) {
            SingleApplication::PrimaryInstance(primary) => primary,
            SingleApplication::SecondaryInstance(_) => {
                panic!("owned root must acquire its first listener")
            }
        };
    for (alias, same_root) in aliases {
        let alias_id = single_instance_id(&alias).expect("config alias identity should resolve");
        if !same_root {
            assert_ne!(
                instance_id, alias_id,
                "distinct real directories must not merge"
            );
            let other_primary =
                match runtime.block_on(async { SingleApplication::<String>::new(&alias_id) }) {
                    SingleApplication::PrimaryInstance(primary) => primary,
                    SingleApplication::SecondaryInstance(_) => {
                        panic!("distinct directory must own a distinct listener")
                    }
                };
            runtime
                .block_on(
                    other_primary
                        .shutdown_handle()
                        .shutdown_until(Instant::now() + Duration::from_secs(2)),
                )
                .expect("distinct case-sensitive listener must join");
            continue;
        }
        assert_eq!(
            instance_id, alias_id,
            "one real directory must share its instance ID"
        );
        let secondary =
            match runtime.block_on(async { SingleApplication::<String>::new(&alias_id) }) {
                SingleApplication::SecondaryInstance(secondary) => secondary,
                SingleApplication::PrimaryInstance(_) => {
                    panic!("same config root must reuse its live primary")
                }
            };
        activate_existing_instance(&runtime, secondary, None)
            .expect("alias activation must reach the live primary");
        let wire = runtime.block_on(async {
            tokio::time::timeout(Duration::from_secs(2), primary.recv())
                .await
                .expect("primary should receive bounded alias activation")
                .expect("primary activation channel must remain open")
        });
        assert_eq!(
            super::external_activation::decode_message(&wire).expect("alias message should decode"),
            super::external_activation::ActivationRequest::FocusWindow,
        );
    }
    runtime
        .block_on(
            primary
                .shutdown_handle()
                .shutdown_until(Instant::now() + Duration::from_secs(2)),
        )
        .expect("aliased primary listener must join");
}

/// 隔离根切换必须同时换身份：新根拒绝重复主实例，旧根只在提交后释放。
///
/// @author kongweiguang
#[test]
fn isolated_instance_switch_retires_old_root_and_rejects_duplicate() {
    let fixture = tempfile::tempdir().expect("isolated instance switch fixture");
    let original_root = fixture.path().join("original");
    let isolated_root = fixture.path().join("isolated");
    let original_id = single_instance_id(&original_root).expect("original root identity");
    let isolated_id = single_instance_id(&isolated_root).expect("isolated root identity");
    assert_ne!(original_id, isolated_id);

    let runtime = ApplicationRuntime::new().expect("application runtime");
    let original_primary =
        match runtime.block_on(async { SingleApplication::<String>::new(&original_id) }) {
            SingleApplication::PrimaryInstance(primary) => primary,
            SingleApplication::SecondaryInstance(_) => panic!("original root must be primary"),
        };
    let isolated_primary =
        match runtime.block_on(async { SingleApplication::<String>::new(&isolated_id) }) {
            SingleApplication::PrimaryInstance(primary) => primary,
            SingleApplication::SecondaryInstance(_) => panic!("isolated root must be primary"),
        };
    let (activation_sender, activation_receiver) = activation_queue();
    let shared = UiShared {
        runtime_handle: runtime.handle(),
        launch_state: Rc::new(RefCell::new(DesktopLaunchState {
            instance_id: original_id.clone(),
            primary: Some(original_primary),
            activation_sender,
            activation_receiver: Some(activation_receiver),
            activation_target: None,
            activation_listener_started: false,
            pending_activations: Vec::new(),
            initial_activation: None,
            host: None,
            cleanup_tasks: super::CleanupTaskQueue::default(),
            cleanup_deadline: None,
        })),
        logging: Arc::new(Mutex::new(None)),
        startup_error: Arc::new(Mutex::new(None)),
        coordinator: Rc::new(RefCell::new(DesktopStartupCoordinator::new())),
        #[cfg(target_os = "macos")]
        reopen_window_handle: Arc::new(Mutex::new(None)),
        #[cfg(target_os = "macos")]
        macos_quit_root: Rc::new(RefCell::new(None)),
        #[cfg(all(feature = "acceptance-metrics", feature = "right-rail-acceptance"))]
        host_list_acceptance: false,
    };

    commit_workbench_instance(&shared, &isolated_id, true);
    assert!(
        shared.launch_state.borrow().cleanup_deadline.is_none(),
        "retiring the old listener must not consume the active Workbench shutdown deadline"
    );
    assert_eq!(shared.launch_state.borrow().instance_id, isolated_id);
    assert!(shared.launch_state.borrow().primary.is_none());
    assert!(matches!(
        runtime.block_on(async { SingleApplication::<String>::new(&isolated_id) }),
        SingleApplication::SecondaryInstance(_)
    ));

    finalize_desktop_launch(&shared, &runtime).expect("retired listener cleanup");
    let original_primary =
        match runtime.block_on(async { SingleApplication::<String>::new(&original_id) }) {
            SingleApplication::PrimaryInstance(primary) => primary,
            SingleApplication::SecondaryInstance(_) => {
                panic!("original root listener must be released after commit cleanup")
            }
        };
    assert!(matches!(
        runtime.block_on(async { SingleApplication::<String>::new(&isolated_id) }),
        SingleApplication::SecondaryInstance(_)
    ));

    for primary in [original_primary, isolated_primary] {
        runtime
            .block_on(
                primary
                    .shutdown_handle()
                    .shutdown_until(Instant::now() + Duration::from_secs(2)),
            )
            .expect("test listener shutdown");
    }
}

/// 规范路径的前缀转换保持普通磁盘及 UNC 的旧 hash 表示，避免本次修复无谓迁移全部隔离实例名。
///
/// @author kongweiguang
#[cfg(windows)]
#[test]
fn windows_instance_path_normalization_preserves_ordinary_prefixes() {
    assert_eq!(
        normalize_path(Path::new(r"\\?\C:\owned\config")),
        Path::new(r"C:\owned\config"),
    );
    assert_eq!(
        normalize_path(Path::new(r"\\?\UNC\server\share\owned\config")),
        Path::new(r"\\server\share\owned\config"),
    );
}

/// 文件根不在单实例阶段被拒绝或改写；身份计算成功后由原生迁移恢复窗口处理。
///
/// @author kongweiguang
#[cfg(windows)]
#[test]
fn windows_file_backed_root_identity_is_read_only_and_defers_to_recovery() {
    let fixture = InstanceConfigRoot::new();
    let occupied = fixture.absolute.join("occupied");
    let witness = b"KERMINAL_INSTANCE_ROOT_FILE_WITNESS";
    std::fs::write(&occupied, witness).expect("owned occupied-path witness should be written");

    let first = single_instance_id(&occupied).expect("file root identity is deferred to recovery");
    let second = single_instance_id(&occupied).expect("repeat file root identity");
    assert_eq!(first, second);
    assert!(occupied.is_file());
    assert_eq!(
        std::fs::read(&occupied)
            .expect("witness remains readable")
            .as_slice(),
        witness.as_slice()
    );
    assert_eq!(
        std::fs::read_dir(&fixture.absolute)
            .expect("read isolated fixture")
            .count(),
        1,
        "identity calculation must not create lock or migration files"
    );
}

/// 从普通测试线程调用真实二次实例发送路径，确保 Tokio timeout 在 block_on runtime 内创建。
#[test]
fn secondary_instance_send_works_without_caller_tokio_context() {
    let runtime = ApplicationRuntime::new().expect("application runtime should start");
    let instance_id = unique_test_instance_id();
    let mut primary = match runtime
        .block_on(async { SingleApplication::<String>::new(&instance_id) })
    {
        SingleApplication::PrimaryInstance(primary) => primary,
        SingleApplication::SecondaryInstance(_) => panic!("isolated test identity must be free"),
    };
    let secondary = match runtime.block_on(async { SingleApplication::<String>::new(&instance_id) })
    {
        SingleApplication::SecondaryInstance(secondary) => secondary,
        SingleApplication::PrimaryInstance(_) => panic!("existing test listener must be reused"),
    };

    activate_existing_instance(&runtime, secondary, None)
        .expect("secondary send must work from a non-Tokio thread");
    let wire = runtime.block_on(async {
        tokio::time::timeout(Duration::from_secs(2), primary.recv())
            .await
            .expect("primary should receive the bounded message")
            .expect("primary channel remains open")
    });
    assert_eq!(
        super::external_activation::decode_message(&wire).expect("message should decode"),
        super::external_activation::ActivationRequest::FocusWindow
    );

    runtime
        .block_on(
            primary
                .shutdown_handle()
                .shutdown_until(Instant::now() + Duration::from_secs(2)),
        )
        .expect("test listener must be joined");
}

/// 证明 GPUI 外部 future executor 可以 await 共享 Tokio 执行器的 oneshot 回执。
#[test]
fn application_task_executor_accepts_non_tokio_waiter() {
    let runtime = ApplicationRuntime::new().expect("application runtime should start");
    let executor = ApplicationTaskExecutor::new(runtime.handle());
    let result = block_on_without_tokio(executor.run(|_| async { Ok::<_, AppError>(42_u8) }));

    assert_eq!(result.expect("background task should finish"), 42);
    runtime
        .block_on(executor.shutdown())
        .expect("tracked task must be joined before runtime shutdown");
}

/// 验证 UI 风格 executor 等待窗口 flush 回执时，Tokio deadline 由共享 runtime 内部驱动。
#[test]
fn window_state_flush_bridge_accepts_non_tokio_waiter() {
    let runtime = ApplicationRuntime::new().expect("application runtime should start");
    let receipt = spawn_window_state_flush(
        runtime.handle(),
        async { Ok::<(), AppError>(()) },
        Instant::now() + Duration::from_secs(2),
    );

    assert_eq!(
        block_on_without_tokio(receipt).expect("runtime task should return a receipt"),
        None
    );
}

/// 通过桌面驱动实际使用的步骤核对 A 确认后直接继续主窗口退出，无需再访问 B 的原生句柄。
///
/// @author kongweiguang
#[test]
fn desktop_finishes_quit_after_queued_window_closed_independently() {
    use super::{DesktopWindowQuit, DesktopWindows, QuitIntent, WindowCloseStep};
    let mut windows = DesktopWindows {
        coordinator: Default::default(),
        primary: None,
        secondary: Default::default(),
        pending_quit: None,
    };
    let a = windows
        .coordinator
        .borrow_mut()
        .reserve_secondary()
        .expect("A");
    let b = windows
        .coordinator
        .borrow_mut()
        .reserve_secondary()
        .expect("B");
    let (round_id, _) = windows
        .coordinator
        .borrow_mut()
        .begin_global_close()
        .expect("退出轮次");
    windows.pending_quit = Some(DesktopWindowQuit {
        round_id,
        intent: QuitIntent::Exit,
    });
    assert_eq!(
        windows.next_close_step(),
        Some(WindowCloseStep::Confirm {
            round_id,
            window_id: a
        })
    );
    assert!(windows.coordinator.borrow_mut().remove_secondary(b));
    assert!(
        windows
            .coordinator
            .borrow_mut()
            .secondary_close_ready(round_id, a)
    );
    assert!(windows.coordinator.borrow_mut().remove_secondary(a));
    assert_eq!(
        windows.next_close_step(),
        Some(WindowCloseStep::Finish { round_id })
    );
}

/// 退出、扩展重启和安装重试均复用 Root 的截止时间，不能绕过同一个资源收尾预算。
///
/// @author kongweiguang
#[test]
fn root_events_preserve_the_shared_shutdown_deadline() {
    use kerminal_application::updates::DownloadedUpdateId;
    use kerminal_ui::QuitIntent;

    let deadline = std::time::Instant::now() + Duration::from_secs(3);
    let expected = Instant::from_std(deadline);
    let (command, flush_deadline) = host_command_from_root_event(&RootViewEvent::QuitReady {
        intent: QuitIntent::Exit,
        deadline,
    });
    assert_eq!(flush_deadline, expected);
    assert!(
        matches!(command, HostCommand::Quit { intent: QuitIntent::Exit, deadline } if deadline == expected)
    );
    let (command, flush_deadline) = host_command_from_root_event(&RootViewEvent::QuitReady {
        intent: QuitIntent::RestartForExtensions,
        deadline,
    });
    assert_eq!(flush_deadline, expected);
    assert!(matches!(command, HostCommand::Restart { deadline } if deadline == expected));

    let update_id = DownloadedUpdateId::new();
    for retry in [false, true] {
        let event = if retry {
            RootViewEvent::RetryInstallReady {
                update_id,
                version: "1.2.3".into(),
                deadline,
            }
        } else {
            RootViewEvent::InstallReady {
                update_id,
                version: "1.2.3".into(),
                deadline,
            }
        };
        let (command, flush_deadline) = host_command_from_root_event(&event);
        assert_eq!(flush_deadline, expected);
        assert!(matches!(command, HostCommand::Install {
            update_id: actual_id,
            version,
            deadline,
            retry: actual_retry,
        } if actual_id == update_id && version == "1.2.3" && deadline == expected && actual_retry == retry));
    }
}

/// 缺失叶子不能让大小写别名在首次创建前后分裂成两个单实例身份。
///
/// @author kongweiguang
#[cfg(windows)]
#[test]
fn windows_missing_leaf_identity_is_stable_across_creation() {
    let fixture = tempfile::tempdir().expect("isolated missing-leaf fixture");
    let parent = fixture.path().join("MiXeDParent");
    std::fs::create_dir(&parent).expect("create isolated parent");
    let leaf = parent.join("Leaf");
    let case_alias = parent.join("leaf");
    let parent_alias = fixture.path().join("mixedparent");
    let case_insensitive_parent = std::fs::canonicalize(&parent_alias).is_ok();
    let verbatim = PathBuf::from(format!(r"\\?\{}", leaf.display()));
    let nested_missing = parent.join("MissingParent").join("Leaf");
    let nested_case_alias = parent.join("missingparent").join("leaf");
    let cancelled_missing = fixture
        .path()
        .join("missing component")
        .join("..")
        .join("MiXeDParent")
        .join("Leaf");

    let before = single_instance_id(&leaf).expect("read missing leaf identity");
    assert!(!leaf.exists());
    assert_eq!(
        before,
        single_instance_id(&verbatim).expect("verbatim alias")
    );
    assert_eq!(
        before,
        single_instance_id(&cancelled_missing).expect("cancelled missing component alias")
    );
    if let Some(root_text) = leaf.to_str()
        && root_text.as_bytes().get(1) == Some(&b':')
    {
        let mut drive_case = root_text.to_owned();
        let drive = root_text[..1].to_ascii_lowercase();
        drive_case.replace_range(..1, &drive);
        assert_eq!(
            before,
            single_instance_id(Path::new(&drive_case)).expect("drive-case alias")
        );
    }
    if case_insensitive_parent {
        assert_eq!(
            single_instance_id(&nested_missing).expect("nested missing identity"),
            single_instance_id(&nested_case_alias).expect("nested case alias"),
            "the complete missing suffix must inherit case-insensitive identity"
        );
    } else {
        assert_ne!(
            single_instance_id(&nested_missing).expect("nested missing identity"),
            single_instance_id(&nested_case_alias).expect("nested case alias")
        );
    }
    if case_insensitive_parent {
        assert_eq!(
            before,
            single_instance_id(&case_alias).expect("case-insensitive missing alias"),
            "missing case aliases must share an identity before creation"
        );
    } else {
        assert_ne!(
            before,
            single_instance_id(&case_alias).expect("case-sensitive missing alias"),
            "case-sensitive parents must keep distinct potential leaves apart"
        );
    }

    std::fs::create_dir(&leaf).expect("create isolated leaf");
    assert_eq!(
        before,
        single_instance_id(&leaf).expect("existing leaf identity")
    );
    assert_eq!(
        before,
        single_instance_id(&verbatim).expect("existing verbatim alias")
    );
    if case_insensitive_parent {
        assert_eq!(
            before,
            single_instance_id(&case_alias).expect("existing case alias"),
            "creating the leaf must not change its aliased identity"
        );
    }
}

/// 身份折叠必须跟真实文件系统一致：真别名合并，完整大小写映射候选不能被误合并。
///
/// @author kongweiguang
#[cfg(windows)]
#[test]
fn windows_identity_matches_filesystem_case_aliases() {
    let fixture = tempfile::tempdir().expect("isolated Unicode identity fixture");
    for (index, (left, right)) in [
        ("Léaf", "LÉAF"),
        ("ß", "SS"),
        ("ß", "ẞ"),
        ("ς", "σ"),
        ("İ", "i"),
    ]
    .into_iter()
    .enumerate()
    {
        let parent = fixture.path().join(format!("Pair{index}"));
        std::fs::create_dir(&parent).expect("create isolated pair parent");
        let first = parent.join(left);
        let second = parent.join(right);
        let first_id = single_instance_id(&first).expect("first pair identity");
        let second_id = single_instance_id(&second).expect("second pair identity");
        std::fs::create_dir(&first).expect("create first pair entry");
        let canonical_first = std::fs::canonicalize(&first).expect("canonical first pair entry");

        match std::fs::canonicalize(&second) {
            Ok(canonical_second) if canonical_second == canonical_first => {
                assert_eq!(
                    first_id, second_id,
                    "real filesystem alias: {left} / {right}"
                );
                assert_eq!(
                    first_id,
                    single_instance_id(&second).expect("existing alias identity")
                );
            }
            Ok(_) => panic!("unexpected pre-existing pair entry: {left} / {right}"),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                assert_ne!(
                    first_id, second_id,
                    "distinct filesystem entry: {left} / {right}"
                );
                std::fs::create_dir(&second).expect("create distinct pair entry");
                assert_ne!(
                    first_id,
                    single_instance_id(&second).expect("existing distinct identity")
                );
            }
            Err(error) => panic!("case alias probe failed for {left} / {right}: {error}"),
        }
    }
}

/// 与配置根测试相同的无窗口 junction 创建方式，仅操作当前测试的临时目录。
///
/// @author kongweiguang
#[cfg(windows)]
fn create_directory_alias(link: &Path, target: &Path) -> std::io::Result<()> {
    use std::os::windows::process::CommandExt;
    use std::process::Command;

    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    const SCRIPT: &str = "$ErrorActionPreference = 'Stop'; try { New-Item -ItemType Junction -Path $env:KERMINAL_TEST_ALIAS -Target $env:KERMINAL_TEST_SOURCE | Out-Null; exit 0 } catch { [Console]::Error.WriteLine($_.ToString()); exit 1 }";
    let run = |shell: &str| {
        let mut command = Command::new(shell);
        command
            .args(["-NoProfile", "-NonInteractive", "-Command", SCRIPT])
            .env("KERMINAL_TEST_ALIAS", link)
            .env("KERMINAL_TEST_SOURCE", target)
            .creation_flags(CREATE_NO_WINDOW);
        command.output()
    };
    let output = match run("pwsh") {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => run("powershell.exe")?,
        Err(error) => return Err(error),
        Ok(output) => output,
    };
    if output.status.success() {
        Ok(())
    } else {
        Err(std::io::Error::other(format!(
            "PowerShell failed to create isolated directory junction: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        )))
    }
}

/// 父目录 junction 必须在叶子尚不存在时也解析到同一目标身份，不能等首次创建后才收敛。
///
/// @author kongweiguang
#[cfg(windows)]
#[test]
fn windows_missing_leaf_junction_identity_matches_target() {
    let fixture = tempfile::tempdir().expect("isolated junction identity fixture");
    let target = fixture.path().join("TargetParent");
    std::fs::create_dir(&target).expect("create junction target");
    let alias = fixture.path().join("AliasParent");
    create_directory_alias(&alias, &target).expect("create isolated junction");

    let direct = target.join("Leaf");
    let through_alias = alias.join("Leaf");
    let direct_case_alias = target.join("leaf");
    let alias_case_alias = alias.join("LEAF");
    let case_insensitive_parent =
        std::fs::canonicalize(fixture.path().join("targetparent")).is_ok();
    let before = single_instance_id(&direct).expect("direct missing identity");
    assert!(!direct.exists());
    assert_eq!(
        before,
        single_instance_id(&through_alias).expect("junction missing identity"),
        "a missing leaf below a junction must use the target identity"
    );
    let verbatim_alias = PathBuf::from(format!(r"\\?\{}", through_alias.display()));
    assert_eq!(
        before,
        single_instance_id(&verbatim_alias).expect("verbatim junction identity")
    );
    if case_insensitive_parent {
        assert_eq!(
            before,
            single_instance_id(&direct_case_alias).expect("direct case alias")
        );
        assert_eq!(
            before,
            single_instance_id(&alias_case_alias).expect("junction case alias")
        );
    } else {
        assert_ne!(
            before,
            single_instance_id(&direct_case_alias).expect("direct case alias")
        );
        assert_ne!(
            before,
            single_instance_id(&alias_case_alias).expect("junction case alias")
        );
    }

    std::fs::create_dir(&direct).expect("create target leaf");
    assert_eq!(
        before,
        single_instance_id(&direct).expect("existing direct identity")
    );
    assert_eq!(
        before,
        single_instance_id(&through_alias).expect("existing junction identity")
    );
    if case_insensitive_parent {
        assert_eq!(
            before,
            single_instance_id(&direct_case_alias).expect("existing direct case alias")
        );
        assert_eq!(
            before,
            single_instance_id(&alias_case_alias).expect("existing junction case alias")
        );
    }
}

/// 显式 case-sensitive 父目录不能被全局小写归一误合并；需要权限，故默认不进入普通测试。
///
/// @author kongweiguang
#[cfg(windows)]
#[test]
#[ignore = "requires permission to change an isolated directory case flag"]
fn windows_case_sensitive_parent_keeps_missing_leaf_identities_distinct() {
    use std::process::Command;

    let fixture = tempfile::tempdir().expect("isolated case-sensitive fixture");
    let parent = fixture.path().join("CaseSensitiveParent");
    std::fs::create_dir(&parent).expect("create case-sensitive parent");
    let output = Command::new("fsutil")
        .args(["file", "setCaseSensitiveInfo"])
        .arg(&parent)
        .arg("enable")
        .output()
        .expect("run fsutil on isolated parent");
    assert!(
        output.status.success(),
        "fsutil could not enable the isolated case flag: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let alias = fixture.path().join("CaseSensitiveAlias");
    create_directory_alias(&alias, &parent).expect("create case-sensitive junction");
    let upper = parent.join("Leaf");
    let lower = parent.join("leaf");
    let upper_id = single_instance_id(&upper).expect("upper missing identity");
    let lower_id = single_instance_id(&lower).expect("lower missing identity");
    assert!(!upper.exists() && !lower.exists());
    assert_ne!(upper_id, lower_id);
    assert_eq!(
        upper_id,
        single_instance_id(&alias.join("Leaf")).expect("upper junction identity")
    );
    assert_eq!(
        lower_id,
        single_instance_id(&alias.join("leaf")).expect("lower junction identity")
    );

    std::fs::create_dir(&upper).expect("create upper case-sensitive leaf");
    std::fs::create_dir(&lower).expect("create lower case-sensitive leaf");
    assert_ne!(upper_id, lower_id);
    assert_eq!(
        upper_id,
        single_instance_id(&upper).expect("upper existing identity")
    );
    assert_eq!(
        lower_id,
        single_instance_id(&lower).expect("lower existing identity")
    );
}

/// 清理等待必须可在没有 Tokio context 的 GPUI 线程发起，不能在首次 poll 时 panic。
///
/// @author kongweiguang
#[test]
fn cleanup_join_runs_without_tokio_context() {
    let runtime = ApplicationRuntime::new().expect("application runtime");
    let task = runtime.handle().spawn(async { Ok(()) });
    let queue = super::CleanupTaskQueue::default();
    let outcome = block_on_without_tokio(super::join_cleanup_tasks(
        &runtime.handle(),
        queue,
        vec![task],
        None,
        Instant::now() + Duration::from_secs(1),
    ))
    .expect("cleanup join task should complete");
    assert!(outcome.failure.is_none());
    assert!(outcome.tasks.is_empty());
}

/// GPUI 回执取消时，gate 和超时 worker 仍须有 owner，不能 detached 后静默丢失。
///
/// @author kongweiguang
#[test]
fn cancelled_cleanup_receiver_keeps_gate_and_unfinished_tasks() {
    let runtime = ApplicationRuntime::new().expect("application runtime");
    let (sender, receiver) = tokio::sync::oneshot::channel::<()>();
    let pending = runtime.handle().spawn(async move {
        let _ = receiver.await;
        Ok(())
    });
    let queue = super::CleanupTaskQueue::default();
    queue.push(pending);
    let (cleanup_receiver, gate_id) = super::spawn_cleanup_gate(
        &runtime.handle(),
        queue.clone(),
        Instant::now() + Duration::from_millis(20),
    );
    drop(cleanup_receiver);

    let mut queued = queue.take(None);
    let gate_index = queued
        .iter()
        .position(|task| task.id() == gate_id)
        .expect("cancelled receiver must not drop the gate handle");
    let gate = queued.remove(gate_index);
    queue.requeue(queued);
    let gate_error = block_on_without_tokio(gate)
        .expect("gate task should join")
        .expect_err("pending worker should reach the cleanup deadline");
    assert_eq!(
        gate_error.public_code(),
        kerminal_application::PublicErrorCode::Timeout
    );

    let mut unfinished = queue.take(None);
    assert_eq!(
        unfinished.len(),
        1,
        "timed-out worker must be requeued after receiver cancellation"
    );
    drop(sender);
    let pending = unfinished.pop().expect("requeued worker");
    block_on_without_tokio(pending)
        .expect("worker task should join")
        .expect("worker should finish after release");
    assert!(queue.take(None).is_empty());
}

struct WitnessMigration {
    inspected: Arc<AtomicBool>,
    migrated: Arc<AtomicBool>,
}

impl DataMigrationRepository for WitnessMigration {
    fn inspect(&self) -> AppResult<DataMigrationInspection> {
        self.inspected.store(true, Ordering::SeqCst);
        Err(AppError::infrastructure("测试仓储不应被检查"))
    }

    fn migrate(&self) -> AppResult<DataMigrationReport> {
        self.migrated.store(true, Ordering::SeqCst);
        Err(AppError::infrastructure("测试仓储不应被迁移"))
    }
}

/// Retry 在仓储检查前必须拒绝重复主实例， sentinel 和迁移 witness 都不能被触碰。
///
/// @author kongweiguang
#[test]
fn retry_duplicate_primary_is_rejected_before_repository_mutation() {
    let fixture = tempfile::tempdir().expect("duplicate primary fixture");
    let root = fixture.path().join("root");
    std::fs::create_dir(&root).expect("create isolated root");
    let sentinel = root.join("sentinel.txt");
    let witness = b"do-not-mutate";
    std::fs::write(&sentinel, witness).expect("write sentinel");
    let instance_id = single_instance_id(&root).expect("root identity");
    let runtime = ApplicationRuntime::new().expect("application runtime");
    let competing = match runtime.block_on(async { SingleApplication::<String>::new(&instance_id) })
    {
        SingleApplication::PrimaryInstance(primary) => primary,
        SingleApplication::SecondaryInstance(_) => panic!("test root must be available"),
    };
    let inspected = Arc::new(AtomicBool::new(false));
    let migrated = Arc::new(AtomicBool::new(false));
    let service = DataMigrationService::new(Arc::new(WitnessMigration {
        inspected: inspected.clone(),
        migrated: migrated.clone(),
    }));
    let context = StartupContext::new(
        ConfigRoot::from_path(root.clone()),
        service,
        None,
        Arc::new(HostConfigurationCatalog::default()),
    );
    let failure = perform_recovery_action(
        runtime.handle(),
        context,
        RecoveryAction::Retry,
        Arc::new(Mutex::new(None)),
        true,
        instance_id,
        #[cfg(all(feature = "acceptance-metrics", feature = "right-rail-acceptance"))]
        false,
    );
    runtime
        .block_on(
            competing
                .shutdown_handle()
                .shutdown_until(Instant::now() + Duration::from_secs(2)),
        )
        .expect("release competing listener");
    let failure = match failure {
        Ok(_) => panic!("duplicate primary must reject Retry"),
        Err(failure) => failure,
    };
    assert!(failure.pending_primary_cleanup.is_none());
    assert!(!inspected.load(Ordering::SeqCst));
    assert!(!migrated.load(Ordering::SeqCst));
    assert_eq!(std::fs::read(&sentinel).expect("read sentinel"), witness);
}
