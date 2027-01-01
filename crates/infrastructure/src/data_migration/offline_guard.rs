//! 迁移前对旧版桌面单实例标记进行只读探测。
//!
//! 探测只覆盖调用瞬间可见的旧进程，不能阻止旧版在探测完成后启动；迁移入口仍需要求用户
//! 先退出旧版，并在迁移后不要再使用旧版写入同一数据根。
//!
//! @author kongweiguang

use kerminal_application::{AppError, AppResult};

#[cfg(windows)]
const WINDOWS_MUTEX_NAME: &str = "io.github.kongweiguang.kerminal-sim";
#[cfg(target_os = "linux")]
const LINUX_DBUS_NAME: &str = "io.github.kongweiguang.kerminal.SingleInstance";
#[cfg(target_os = "linux")]
const LINUX_DBUS_PROBE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(3);
#[cfg(target_os = "linux")]
const LINUX_DBUS_THREAD_WAIT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(4);
#[cfg(target_os = "macos")]
const MACOS_SOCKET_PATH: &str = "/tmp/io_github_kongweiguang_kerminal_si.sock";

const LEGACY_INSTANCE_RUNNING: &str = "旧版 Kerminal 仍在运行，请先退出旧版再迁移";
const MACOS_SOCKET_PRESENT: &str =
    "macOS 旧版单实例 socket 仍存在；请确认旧版已退出并检查残留标记后再迁移";
const LEGACY_INSTANCE_STATUS_UNKNOWN: &str = "无法确认旧版 Kerminal 是否运行，请退出旧版后重试迁移";

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ProbeStatus {
    Stopped,
    Running,
    /// 总线、权限、超时或平台探测失败时的不可判定状态，必须 fail closed。
    Unknown,
}

/// 按当前平台探测旧版单实例标记；只检查不抢占锁，也不访问用户配置内容。
///
/// 调用方只能在确认数据为旧格式且即将执行迁移时调用；此检查与旧版后续启动之间仍有
/// TOCTOU 窗口，因此用户关闭旧版是迁移前提，而不是可由本函数代替的系统排他保证。
///
/// @author kongweiguang
pub(super) fn ensure_legacy_instance_stopped() -> AppResult<()> {
    #[cfg(windows)]
    let status = probe_windows_instance()?;

    #[cfg(target_os = "macos")]
    let status = probe_macos_instance()?;

    #[cfg(target_os = "linux")]
    let status = probe_linux_instance()?;

    #[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
    let status = ProbeStatus::Unknown;

    let context = if cfg!(target_os = "macos") {
        MACOS_SOCKET_PRESENT
    } else {
        LEGACY_INSTANCE_RUNNING
    };
    enforce_probe_status(status, context)
}

/// 将探测结果收敛为可供迁移用例处理的稳定错误类别。
///
/// 冲突要求退出或人工检查，未知状态则直接拒绝迁移；不能把权限错误、总线不可用、超时
/// 或平台未支持解释成“旧版已退出”，否则会把探测失败变成可能覆盖用户数据的伪成功。
///
/// @author kongweiguang
fn enforce_probe_status(status: ProbeStatus, conflict_context: &'static str) -> AppResult<()> {
    match status {
        ProbeStatus::Stopped => Ok(()),
        ProbeStatus::Running => Err(AppError::conflict(conflict_context)),
        ProbeStatus::Unknown => Err(AppError::infrastructure(LEGACY_INSTANCE_STATUS_UNKNOWN)),
    }
}

/// 只把旧版 mutex 明确不存在的系统错误视为已停止，其余结果都要求 fail-closed。
///
/// @author kongweiguang
#[cfg(windows)]
fn classify_windows_open_error(error_code: u32) -> ProbeStatus {
    use windows_sys::Win32::Foundation::ERROR_FILE_NOT_FOUND;

    if error_code == ERROR_FILE_NOT_FOUND {
        ProbeStatus::Stopped
    } else {
        ProbeStatus::Unknown
    }
}

/// 查询旧版命名 mutex 是否仍被某个进程持有；只开关同步句柄，不等待或获取 mutex。
///
/// Windows 命名对象在最后一个句柄关闭后即消失，因而 OpenMutex 成功是活跃对象证据；
/// ACL 拒绝等错误不能证明对象不存在。名称对应旧版 Tauri 插件未启用 semver 的默认值。
///
/// @author kongweiguang
#[cfg(windows)]
fn probe_windows_instance() -> AppResult<ProbeStatus> {
    probe_windows_mutex(WINDOWS_MUTEX_NAME)
}

/// 通过指定的命名 mutex 执行只读探测，独立参数也让测试只创建随机合成对象。
///
/// 失败时使用安全的 `io::Error::last_os_error()` 取代 `unsafe { GetLastError() }`，
/// 并在编码前拒绝内嵌 NUL，避免 Win32 API 静默截断对象名导致误判。
///
/// @author kongweiguang
#[cfg(windows)]
fn probe_windows_mutex(mutex_name: &str) -> AppResult<ProbeStatus> {
    use std::{ffi::OsStr, io, os::windows::ffi::OsStrExt};
    use windows_sys::Win32::{
        Foundation::CloseHandle,
        System::Threading::{OpenMutexW, SYNCHRONIZATION_SYNCHRONIZE},
    };

    if mutex_name.is_empty() || mutex_name.contains('\0') {
        return Err(AppError::invalid("旧版单实例标记名称无效"));
    }
    let name = OsStr::new(mutex_name)
        .encode_wide()
        .chain(std::iter::once(0))
        .collect::<Vec<_>>();
    // SAFETY:
    // - `name` 是本函数持有的非空、无内嵌 NUL 且以 NUL 结尾的 UTF-16 缓冲，调用期间保持有效且不可变。
    // - 仅请求 `SYNCHRONIZATION_SYNCHRONIZE` 只读查询权限，且 `bInheritHandle = 0`，不会等待、获取、继承或修改 mutex 状态。
    let handle = unsafe { OpenMutexW(SYNCHRONIZATION_SYNCHRONIZE, 0, name.as_ptr()) };
    if handle.is_null() {
        let last_error = io::Error::last_os_error();
        let error_code = last_error
            .raw_os_error()
            .and_then(|code| u32::try_from(code).ok())
            .unwrap_or(u32::MAX);
        return match classify_windows_open_error(error_code) {
            ProbeStatus::Stopped => Ok(ProbeStatus::Stopped),
            ProbeStatus::Running => Ok(ProbeStatus::Running),
            ProbeStatus::Unknown => Err(AppError::infrastructure_with_source(
                LEGACY_INSTANCE_STATUS_UNKNOWN,
                last_error,
            )),
        };
    }

    // SAFETY:
    // - `handle` 由上方 `OpenMutexW` 在本函数内成功返回且非空。
    // - 句柄未传递给任何其它代码，仅在此处关闭一次，无双重释放或悬垂句柄风险。
    if unsafe { CloseHandle(handle) } == 0 {
        return Err(AppError::infrastructure_with_source(
            LEGACY_INSTANCE_STATUS_UNKNOWN,
            io::Error::last_os_error(),
        ));
    }
    Ok(ProbeStatus::Running)
}

/// 通过有界 UnixStream::connect 探测旧版 socket；已拒绝或不存在视为残留（不阻断），其它错误保守未知。
///
/// 不删除、不修复 socket 文件，也不触发旧版回调；连接成功即关闭探针连接。
///
/// @author kongweiguang
#[cfg(target_os = "macos")]
fn probe_macos_instance() -> AppResult<ProbeStatus> {
    use std::{fs, os::unix::net::UnixStream};

    match fs::symlink_metadata(MACOS_SOCKET_PATH) {
        Ok(_) => match UnixStream::connect(MACOS_SOCKET_PATH) {
            Ok(stream) => {
                drop(stream);
                Ok(ProbeStatus::Running)
            }
            Err(error) => match classify_macos_socket_error(error.kind()) {
                ProbeStatus::Stopped => Ok(ProbeStatus::Stopped),
                ProbeStatus::Running => Ok(ProbeStatus::Running),
                ProbeStatus::Unknown => Err(AppError::infrastructure_with_source(
                    LEGACY_INSTANCE_STATUS_UNKNOWN,
                    error,
                )),
            },
        },
        Err(error) if classify_macos_socket_error(error.kind()) == ProbeStatus::Stopped => {
            Ok(ProbeStatus::Stopped)
        }
        Err(error) => Err(AppError::infrastructure_with_source(
            LEGACY_INSTANCE_STATUS_UNKNOWN,
            error,
        )),
    }
}

/// 将 socket 路径/连接错误映射为保守状态：NotFound 与 ConnectionRefused 都是可判定的“未运行”。
///
/// @author kongweiguang
#[cfg(any(test, target_os = "macos"))]
fn classify_macos_socket_error(error_kind: std::io::ErrorKind) -> ProbeStatus {
    match error_kind {
        std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused => {
            ProbeStatus::Stopped
        }
        _ => ProbeStatus::Unknown,
    }
}

/// 通过当前登录 session bus 的 NameHasOwner 查询旧版 well-known name。
///
/// 查询失败或超时都不能解释为旧版退出，必须 fail closed 为 `ProbeStatus::Unknown`；
/// D-Bus 身份与旧插件使用的 application identifier 完全一致。该检查只覆盖当前 session bus。
/// `zbus 6` 移除了 `blocking` 模块，这里通过短生命周期的独立 Tokio `current_thread` 运行时
/// 执行带严格截止时间的一次性查询；若调用方已在 Tokio 上下文中，则切到专用线程并通过有界
/// channel 等待结果，彻底避免嵌套 `block_on` panic 与卡死总线拖死启动流程。
///
/// @author kongweiguang
#[cfg(target_os = "linux")]
fn probe_linux_instance() -> AppResult<ProbeStatus> {
    let run_probe = || -> AppResult<ProbeStatus> {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|error| {
                AppError::infrastructure_with_source(LEGACY_INSTANCE_STATUS_UNKNOWN, error)
            })?;
        runtime.block_on(async {
            let probe = tokio::time::timeout(LINUX_DBUS_PROBE_TIMEOUT, async {
                use zbus::{Connection, fdo::DBusProxy, names::BusName};

                // 无 session bus（headless / SSH / 环境缺少地址）不能证明旧版已退出；
                // 旧版 Tauri 根迁移必须 fail closed，隔离工作区仍可由调用方显式选择。
                let connection = match Connection::session().await {
                    Ok(connection) => connection,
                    Err(_) => return Ok(ProbeStatus::Unknown),
                };
                let proxy = match DBusProxy::new(&connection).await {
                    Ok(proxy) => proxy,
                    Err(_) => return Ok(ProbeStatus::Unknown),
                };
                let name = BusName::try_from(LINUX_DBUS_NAME).map_err(|error| {
                    AppError::infrastructure_with_source(LEGACY_INSTANCE_STATUS_UNKNOWN, error)
                })?;
                let has_owner = match proxy.name_has_owner(name).await {
                    Ok(has_owner) => has_owner,
                    Err(_) => return Ok(ProbeStatus::Unknown),
                };

                Ok(classify_linux_name_owner(has_owner))
            })
            .await;

            match probe {
                Ok(result) => result,
                // D-Bus 会话总线卡死时严格超时并 fail closed，避免阻塞应用启动。
                Err(_elapsed) => Ok(ProbeStatus::Unknown),
            }
        })
    };

    if tokio::runtime::Handle::try_current().is_ok() {
        let (sender, receiver) = std::sync::mpsc::channel();
        std::thread::Builder::new()
            .name("kerminal-legacy-dbus-probe".to_owned())
            .spawn(move || {
                let _ = sender.send(run_probe());
            })
            .map_err(|error| {
                AppError::infrastructure_with_source(LEGACY_INSTANCE_STATUS_UNKNOWN, error)
            })?;
        match receiver.recv_timeout(LINUX_DBUS_THREAD_WAIT_TIMEOUT) {
            Ok(result) => result,
            Err(_) => Ok(ProbeStatus::Unknown),
        }
    } else {
        run_probe()
    }
}

/// 将总线对旧版名称持有状态的布尔回答转为平台无关结果，避免错误路径误报已停止。
///
/// @author kongweiguang
#[cfg(any(test, target_os = "linux"))]
fn classify_linux_name_owner(has_owner: bool) -> ProbeStatus {
    if has_owner {
        ProbeStatus::Running
    } else {
        ProbeStatus::Stopped
    }
}

#[cfg(test)]
#[path = "../../tests/support/data_migration_offline_guard_unit.rs"]
mod unit;
