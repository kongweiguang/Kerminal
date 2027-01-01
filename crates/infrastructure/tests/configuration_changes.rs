//! Testing the isolation contract between the file watcher and the dynamic read-only recovery state.
//!
//! @author kongweiguang

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use kerminal_application::configuration_changes::{
    ConfigurationChangeMessage, ConfigurationChangeService, ConfigurationChangeSubscription,
};
use kerminal_application::preferences::ConfigurationRepository;
use kerminal_domain::preferences::{ConfigDocumentPath, ConfigurationMode};
use kerminal_infrastructure::configuration::ConfigurationStore;
use kerminal_infrastructure::configuration_changes::ConfigurationChangeWatcher;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

struct TemporaryConfigRoot(PathBuf);

impl TemporaryConfigRoot {
    /// Each watcher uses a separate temporary directory for regression operations, to avoid reading or modifying the actual `~/.kerminal` data.
    fn new() -> Self {
        let root = std::env::temp_dir().join(format!("kerminal-watch-{}", Uuid::new_v4()));
        fs::create_dir_all(&root).expect("创建隔离配置目录");
        Self(root)
    }
}

impl Drop for TemporaryConfigRoot {
    /// Only the random temporary root created during this test will be deleted.
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// Single platform event waiting window; after the timeout, the caller will rewrite the file to create a new event instead of continuing to wait in vain.
const MODE_WAIT_WINDOW: Duration = Duration::from_secs(5);
/// The total deadline for switching back to the normal state. If the target state is not reached after this deadline, it will be determined that the watcher has failed.
const MODE_WAIT_DEADLINE: Duration = Duration::from_secs(30);

/// Wait within the given window for the specified recovery state. Consider the timeout as `Elapsed` and return it to the caller for decision on whether to retry.
///
/// The non-panic version is removed because macOS FSEvents may miss the subsequent write events
/// during the initial registration of `watch()`; fixed sleep cannot distinguish between platform
/// delivery delays and watcher defects, requiring the caller to implement bounded retries. Every
/// recovery state observed is recorded in `observed`, and timeout diagnostics are used to
/// differentiate between "the event never reached" and "the event was received but the state was
/// not switched".
async fn try_wait_for_mode(
    subscription: &mut ConfigurationChangeSubscription,
    expected: ConfigurationMode,
    window: Duration,
    observed: &mut Vec<ConfigurationMode>,
) -> Result<(), tokio::time::error::Elapsed> {
    let cancellation = CancellationToken::new();
    tokio::time::timeout(window, async {
        loop {
            match subscription.recv(cancellation.clone()).await {
                ConfigurationChangeMessage::Changed(event) => {
                    observed.push(event.recovery_state.mode);
                    if event.recovery_state.mode == expected {
                        return;
                    }
                }
                ConfigurationChangeMessage::RescanRequired => {}
                ConfigurationChangeMessage::Cancelled => panic!("测试取消 token 意外触发"),
                ConfigurationChangeMessage::Closed => panic!("配置变更通道意外关闭"),
            }
        }
    })
    .await
}

/// Wait within the total deadline for the specified recovery state; if the single window timeout occurs, the same content will be rewritten to trigger a new platform event.
///
/// Rewriting only changes the file timestamp, not the content. Therefore, it does not affect the
/// assertion (the target recovery state must still be observed). It also does not distort the
/// semantics of corrupted or repaired configurations. If the total deadline is reached and the
/// operation still fails, a panic will occur. Before the panic, diagnostic information will be
/// output to distinguish between events that have not been delivered, failures in event path
/// normalization, and situations where the state machine has not been switched.
async fn wait_for_mode_retrying(
    subscription: &mut ConfigurationChangeSubscription,
    expected: ConfigurationMode,
    deadline: Instant,
    configuration: &ConfigurationStore,
    settings_path: &Path,
    retrigger: impl Fn(),
) {
    let mut observed = Vec::new();
    let mut rewrites = 0usize;
    loop {
        match try_wait_for_mode(subscription, expected, MODE_WAIT_WINDOW, &mut observed).await {
            Ok(()) => return,
            Err(_) if Instant::now() < deadline => {
                rewrites += 1;
                retrigger();
            }
            Err(error) => {
                let recovery = configuration.recovery_state();
                let settings = fs::metadata(settings_path).ok();
                eprintln!(
                    "配置 watcher 等待超时: expected={expected:?}, current_mode={:?}, \
                     changed_events={}, changed_modes={observed:?}, rewrites={rewrites}, \
                     settings_path={}, settings_exists={}, settings_bytes={:?}, error={error}",
                    recovery.mode,
                    observed.len(),
                    settings_path.display(),
                    settings.is_some(),
                    settings.map(|metadata| metadata.len()),
                );
                panic!("等待配置状态变更超时: {error}");
            }
        }
    }
}

#[tokio::test]
/// When external editors corrupt files, the system switches to read-only mode. After the issue is resolved, writing capabilities are restored again. The application will then proceed with joining the watcher according to the specified deadline.
async fn external_invalid_configuration_enters_and_leaves_recovery_mode() {
    let temp = TemporaryConfigRoot::new();
    let configuration = ConfigurationStore::initialize(&temp.0).expect("初始化隔离配置仓储");
    let service = ConfigurationChangeService::new(Arc::new(configuration.clone()));
    let mut changes = service.subscribe();
    let mut watcher =
        ConfigurationChangeWatcher::start(configuration.clone()).expect("启动隔离配置 watcher");

    let settings_path = temp.0.join("settings.toml");
    let corrupt = "schema_version = [\n";
    fs::write(&settings_path, corrupt).expect("写入损坏设置 fixture");
    // FSEvents may miss the write operation that occurs immediately after the watch registration.
    // Rewriting the same corrupted content creates a new event, but the assertion still must enter
    // a read-only recovery state. The platform startup race condition is not considered a watcher
    // defect.
    wait_for_mode_retrying(
        &mut changes,
        ConfigurationMode::ReadOnlyRecovery,
        Instant::now() + MODE_WAIT_DEADLINE,
        &configuration,
        &settings_path,
        || fs::write(&settings_path, corrupt).expect("重写损坏设置 fixture"),
    )
    .await;
    let blocked = configuration
        .write(
            ConfigDocumentPath::Settings,
            "schema_version = 1\n".to_owned(),
            None,
        )
        .await
        .expect_err("损坏文件存在时阻止应用写入");
    assert_eq!(blocked.public_code().as_str(), "configuration_corrupt");

    let repaired = "schema_version = 1\n";
    fs::write(&settings_path, repaired).expect("修复设置 fixture");
    // Leaving the recovery state also depends on platform event delivery. Wait using the same bounded rewrite strategy, and ensure that the assertion remains unchanged.
    wait_for_mode_retrying(
        &mut changes,
        ConfigurationMode::ReadWrite,
        Instant::now() + MODE_WAIT_DEADLINE,
        &configuration,
        &settings_path,
        || fs::write(&settings_path, repaired).expect("重写修复后的设置 fixture"),
    )
    .await;
    let current = configuration
        .read(ConfigDocumentPath::Settings)
        .await
        .expect("读取修复后的设置")
        .expect("设置文件存在");
    configuration
        .write(
            ConfigDocumentPath::Settings,
            "schema_version = 1\n".to_owned(),
            Some(current.revision),
        )
        .await
        .expect("修复后重新允许配置写入");

    watcher
        .shutdown_until(Instant::now() + Duration::from_secs(2))
        .await
        .expect("按关闭期限停止并 join watcher");
}

/// The Real Linux Watcher ignores any checks during data reading, while still maintaining the ability to perform direct writes and atomic replacements.
///
/// @author kongweiguang
#[cfg(target_os = "linux")]
#[tokio::test]
async fn snippet_read_access_does_not_loop_but_external_write_still_notifies() {
    let temp = TemporaryConfigRoot::new();
    let snippets = temp.0.join("snippets");
    fs::create_dir_all(&snippets).expect("创建隔离片段目录");
    let snippet_path = snippets.join("watcher-loop.toml");
    let original = "schema_version = 1\nid = \"watcher-loop\"\ntitle = \"Watcher loop\"\ncommand = \"echo one\"\nscope = \"any\"\nsort_order = 0\ncreated_at = \"2026-10-18T00:00:00Z\"\nupdated_at = \"2026-10-18T00:00:00Z\"\n";
    fs::write(&snippet_path, original).expect("创建有效片段 fixture");
    let configuration = ConfigurationStore::initialize(&temp.0).expect("初始化隔离配置仓储");
    assert_eq!(
        configuration.recovery_state().mode,
        ConfigurationMode::ReadWrite,
        "片段 fixture 必须先通过启动配置校验"
    );

    let service = ConfigurationChangeService::new(Arc::new(configuration.clone()));
    let mut changes = service.subscribe();
    let mut watcher =
        ConfigurationChangeWatcher::start(configuration).expect("启动隔离配置 watcher");

    let verification: Result<(), String> = async {
        let entries = fs::read_dir(&snippets)
            .map_err(|_| "无法枚举隔离片段目录".to_owned())?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|_| "无法读取隔离片段目录项目".to_owned())?;
        if entries.len() != 1 {
            return Err("隔离片段目录内容与 fixture 不符".to_owned());
        }
        let contents =
            fs::read_to_string(&snippet_path).map_err(|_| "无法读取隔离片段 fixture".to_owned())?;
        if !contents.contains("echo one") {
            return Err("读取的片段内容与 fixture 不符".to_owned());
        }
        assert_configuration_watcher_quiet(&mut changes, Duration::from_millis(500)).await?;

        let updated = original.replace("echo one", "echo two");
        fs::write(&snippet_path, updated.as_bytes())
            .map_err(|_| "无法更新隔离片段 fixture".to_owned())?;
        wait_for_changed_configuration_path(&mut changes, "snippets/watcher-loop.toml").await?;

        // The recovery checks triggered by writes will also read the same segments. However, these reads cannot lead to any further configuration changes.
        assert_configuration_watcher_quiet(&mut changes, Duration::from_millis(500)).await?;

        let atomic_temp_path = snippets.join("watcher-loop.atomic-tmp");
        let replaced = updated.replace("echo two", "echo three");
        fs::write(&atomic_temp_path, replaced)
            .map_err(|_| "无法写入原子替换的临时 fixture".to_owned())?;
        fs::rename(&atomic_temp_path, &snippet_path)
            .map_err(|_| "无法原子替换隔离片段 fixture".to_owned())?;
        wait_for_changed_configuration_path(&mut changes, "snippets/watcher-loop.toml").await?;

        // After the atom replacement, the Watcher will still read the target file. No additional notifications should be generated automatically.
        assert_configuration_watcher_quiet(&mut changes, Duration::from_millis(500)).await?;
        Ok(())
    }
    .await;

    watcher
        .shutdown_until(Instant::now() + Duration::from_secs(2))
        .await
        .expect("按关闭期限停止并 join watcher");
    verification.unwrap_or_else(|reason| panic!("{reason}"));
}

/// After completing the debounce process, it has been confirmed that there are no notifications of read-only access leaks to the configuration subscriptions.
///
/// @author kongweiguang
#[cfg(target_os = "linux")]
async fn assert_configuration_watcher_quiet(
    subscription: &mut kerminal_application::configuration_changes::ConfigurationChangeSubscription,
    duration: Duration,
) -> Result<(), String> {
    let cancellation = CancellationToken::new();
    match tokio::time::timeout(duration, subscription.recv(cancellation)).await {
        Err(_) => Ok(()),
        Ok(ConfigurationChangeMessage::Changed(_))
        | Ok(ConfigurationChangeMessage::RescanRequired) => {
            Err("只读片段访问错误地产生了配置变化通知".to_owned())
        }
        Ok(ConfigurationChangeMessage::Cancelled) => Err("隔离配置订阅被意外取消".to_owned()),
        Ok(ConfigurationChangeMessage::Closed) => Err("隔离配置订阅意外关闭".to_owned()),
    }
}

/// Wait for the exact relative path of the actual file change. It’s not allowed to use the watcher’s own full directory scan to pretend to write the acknowledgment.
///
/// Similar to waiting in the restored state, only the environmental limits are relaxed. On slow
/// runners, platform event delivery may be significantly delayed by more than 8 seconds. However,
/// the assertion still requires receiving real change events that include the target path.
///
/// @author kongweiguang
#[cfg(target_os = "linux")]
async fn wait_for_changed_configuration_path(
    subscription: &mut kerminal_application::configuration_changes::ConfigurationChangeSubscription,
    expected_path: &str,
) -> Result<(), String> {
    let cancellation = CancellationToken::new();
    tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            match subscription.recv(cancellation.clone()).await {
                ConfigurationChangeMessage::Changed(event)
                    if event
                        .relative_paths
                        .iter()
                        .any(|path| path == expected_path) =>
                {
                    return Ok(());
                }
                ConfigurationChangeMessage::Changed(_)
                | ConfigurationChangeMessage::RescanRequired => {}
                ConfigurationChangeMessage::Cancelled => {
                    return Err("等待隔离配置文件变化时订阅被取消".to_owned());
                }
                ConfigurationChangeMessage::Closed => {
                    return Err("等待隔离配置文件变化时订阅关闭".to_owned());
                }
            }
        }
    })
    .await
    .map_err(|_| "真实片段写入后未收到对应路径的变化通知".to_owned())??;
    Ok(())
}
