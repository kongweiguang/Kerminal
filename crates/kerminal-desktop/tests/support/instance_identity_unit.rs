//! Single-instance identity must correspond one-to-one with the isolated config root.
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

/// Host tests construct only events with close deadlines; encountering other events should fail at assertions.
///
/// @author kongweiguang
fn host_command_from_root_event(event: &RootViewEvent) -> (HostCommand, Instant) {
    try_host_command_from_root_event(event).expect("test fixture must be a host event")
}

static NEXT_TEST_INSTANCE: AtomicU64 = AtomicU64::new(1);

struct ThreadUnparker(std::thread::Thread);

impl Wake for ThreadUnparker {
    /// Tokio oneshot notifies the external test thread to resume polling without requiring the calling thread to enter the Tokio runtime.
    fn wake(self: Arc<Self>) {
        self.0.unpark();
    }

    /// Reference wakeups keep the same test thread handle, avoiding extra runtime or executor dependencies.
    fn wake_by_ref(self: &Arc<Self>) {
        self.0.unpark();
    }
}

/// Wait on a pure std future executor, regressing the boundary where GPUI-like calling threads lack Tokio context.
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

/// Generate an independent test socket identity that never connects to or probes a formal product instance.
fn unique_test_instance_id() -> String {
    let sequence = NEXT_TEST_INSTANCE.fetch_add(1, Ordering::Relaxed);
    format!(
        "{APPLICATION_ID}.runtime-context-test-{}-{sequence}",
        std::process::id()
    )
}

/// Hold only the current test's exclusive directory, avoiding Windows real directory resolution touching formal config or shared static fixtures.
struct InstanceConfigRoot {
    absolute: PathBuf,
    #[cfg(windows)]
    relative: PathBuf,
}

impl InstanceConfigRoot {
    /// Generate an exclusive relative root under the current test working directory while keeping an absolute form for real alias verification.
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
    /// Clean only this test's uniquely generated root; avoid double panic when the failure regression already panicked.
    ///
    /// @author kongweiguang
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.absolute);
    }
}

/// Both build modes must isolate by directory, not exchanging activation messages with legacy fixed product identity or another test root.
/// First identity computation resolves paths read-only; missing roots are still created by the later migration barrier.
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

/// Keep instance identity stable after removing dot segments, avoiding the same config root accidentally starting a second primary instance.
#[test]
fn path_normalization_collapses_parent_components() {
    assert_eq!(
        normalize_path(Path::new("target/acceptance/first/../shared")),
        normalize_path(Path::new("target/acceptance/shared")),
    );
}

/// Windows same-directory aliases must deliver to the same real named-pipe owner, not just comparing two computed values.
/// Tests first verify missing-root read-only identity, then explicitly create fixtures; case aliases are still decided by the real filesystem.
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

/// Isolated root switch must switch identity together: the new root rejects duplicate primaries, and the old root releases only after commit.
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

/// Canonical path prefix conversion preserves old hash representation for ordinary disks and UNC, avoiding needless migration of all isolated instance names.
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

/// File roots are not rejected or rewritten in the single-instance phase; after identity computes successfully native migration handles the recovery window.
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

/// Call the real secondary send path from an ordinary test thread, ensuring Tokio timeout is created inside the block_on runtime.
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

/// Prove a GPUI-style external future executor can await shared Tokio executor oneshot receipts.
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

/// Verify Tokio deadlines are driven inside the shared runtime when a UI-style executor awaits a window flush receipt.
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

/// Check via the steps actually used by the desktop driver that after A confirms, the main window exits directly without accessing B's native handle.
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

/// Exit, extension restart, and install retry all reuse Root's deadline, never bypassing the same resource cleanup budget.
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

/// Missing leaves must not split a case alias into two single-instance identities before and after first creation.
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

/// Identity folding must match the real filesystem: true aliases merge, while complete case-mapping candidates are not wrongly merged.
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

/// Same windowless junction creation as config root tests, operating only on the current test's temp directory.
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

/// Parent directory junctions must resolve to the same target identity even before the leaf exists, not converging only after first creation.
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

/// Explicit case-sensitive parent directories must not be wrongly merged by global lowercase normalization; requires privileges, so not in regular tests by default.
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

/// Cleanup waits must be startable from a GPUI thread without Tokio context and must not panic on first poll.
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

/// When a GPUI receipt is cancelled, gate and timeout workers must still have an owner and not be silently lost after detaching.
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

/// Retry must reject duplicate primaries before repository checks; sentinels and migration witnesses must remain untouched.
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
