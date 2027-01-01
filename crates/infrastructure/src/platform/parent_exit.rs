//! 跨平台直接父进程退出监控；供无窗口子进程（如 `kerminal-mcp`）在宿主崩溃或强杀后及时优雅退出，避免沦为孤儿进程长期占锁。
//!
//! @author kongweiguang

use tokio_util::sync::CancellationToken;

/// 持有父进程退出监控生命周期；离开作用域时立即唤醒并回收后台等待线程或任务。
///
/// @author kongweiguang
pub struct ParentExitWatcher {
    #[cfg(windows)]
    _inner: Option<windows_impl::WindowsParentWatcher>,
    #[cfg(unix)]
    task: Option<tokio::task::JoinHandle<()>>,
}

impl ParentExitWatcher {
    /// 捕获启动时刻的直接父进程并在后台监听其退出；若已确认原父进程退出则立即取消令牌。
    ///
    /// 权限受限或无法识别父进程时保守降级为不干预，继续依赖 stdin EOF 与终止信号，避免误杀进程。
    ///
    /// @author kongweiguang
    pub fn spawn(shutdown: CancellationToken) -> Self {
        #[cfg(windows)]
        {
            Self {
                _inner: windows_impl::spawn(shutdown),
            }
        }
        #[cfg(unix)]
        {
            Self {
                task: unix_impl::spawn(shutdown),
            }
        }
        #[cfg(not(any(windows, unix)))]
        {
            let _ = shutdown;
            Self {}
        }
    }
}

#[cfg(unix)]
impl Drop for ParentExitWatcher {
    /// 退出前立即取消轮询任务，不拖延 Tokio runtime 关闭。
    ///
    /// @author kongweiguang
    fn drop(&mut self) {
        if let Some(task) = self.task.take() {
            task.abort();
        }
    }
}

#[cfg(windows)]
mod windows_impl {
    use std::{
        io,
        mem::size_of,
        os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle},
        ptr,
        sync::Arc,
        thread::{self, JoinHandle},
    };

    use tokio_util::sync::CancellationToken;
    use windows_sys::Win32::{
        Foundation::{
            ERROR_INVALID_PARAMETER, FILETIME, HANDLE, INVALID_HANDLE_VALUE, WAIT_FAILED,
            WAIT_OBJECT_0,
        },
        System::{
            Diagnostics::ToolHelp::{
                CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW,
                TH32CS_SNAPPROCESS,
            },
            Threading::{
                CreateEventW, GetCurrentProcess, GetProcessTimes, INFINITE, OpenProcess,
                PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE, SetEvent,
                WaitForMultipleObjects,
            },
        },
    };

    /// 校验 Win32 内核句柄非空且非 `INVALID_HANDLE_VALUE` 后交由标准库 `OwnedHandle` 托管，
    /// 消除手写 `Send`/`Sync` 与 `CloseHandle` 的多余 `unsafe` 块。
    ///
    /// @author kongweiguang
    fn wrap_handle(raw: HANDLE) -> Option<OwnedHandle> {
        if raw.is_null() || raw == INVALID_HANDLE_VALUE {
            None
        } else {
            // SAFETY: raw 已排除 null 与 INVALID_HANDLE_VALUE，且由调用点独占获得、仅移交一次。
            Some(unsafe { OwnedHandle::from_raw_handle(raw) })
        }
    }

    pub(super) struct WindowsParentWatcher {
        cancel_event: Arc<OwnedHandle>,
        thread: Option<JoinHandle<()>>,
    }

    impl Drop for WindowsParentWatcher {
        /// 通过手工重置事件即时唤醒 `WaitForMultipleObjects` 并收回监控线程，避免拖慢退出。
        ///
        /// @author kongweiguang
        fn drop(&mut self) {
            // SAFETY: cancel_event 在 Drop 期间仍由 Arc 持有有效，SetEvent 唤醒等待线程。
            if unsafe { SetEvent(self.cancel_event.as_raw_handle()) } == 0 {
                tracing::warn!(
                    event = "PARENT_WATCHER_CANCEL_EVENT_FAILED",
                    error = %io::Error::last_os_error(),
                    "唤醒父进程退出监控线程的取消事件失败",
                );
            }
            if let Some(thread) = self.thread.take() {
                let _ = thread.join();
            }
        }
    }

    #[derive(Debug)]
    enum ParentLookup {
        Alive(OwnedHandle),
        AlreadyExited,
        Unavailable,
    }

    /// 零轮询监听父进程内核对象；若启动瞬间父进程已退出或 PID 已复用则立即取消令牌。
    ///
    /// @author kongweiguang
    pub(super) fn spawn(shutdown: CancellationToken) -> Option<WindowsParentWatcher> {
        let parent_pid = query_parent_pid()?;
        let parent_handle = match open_verified_parent(parent_pid) {
            ParentLookup::Alive(handle) => handle,
            ParentLookup::AlreadyExited => {
                tracing::info!(
                    event = "PARENT_PROCESS_ALREADY_EXITED",
                    parent_pid,
                    "直接父进程已退出，立即触发优雅收尾",
                );
                shutdown.cancel();
                return None;
            }
            ParentLookup::Unavailable => return None,
        };

        // SAFETY: 创建匿名手工重置事件，初始无信号，仅用于 Drop 时取消阻塞等待。
        let cancel_event =
            wrap_handle(unsafe { CreateEventW(ptr::null(), 1, 0, ptr::null()) }).map(Arc::new)?;
        let thread_cancel = Arc::clone(&cancel_event);
        let thread = thread::Builder::new()
            .name("kerminal-parent-watch".to_owned())
            .spawn(move || {
                let handles = [parent_handle.as_raw_handle(), thread_cancel.as_raw_handle()];
                // SAFETY: handles 中两个内核句柄在整个等待期间均由当前线程或 Arc 持有有效。
                let wait_result =
                    unsafe { WaitForMultipleObjects(2, handles.as_ptr(), 0, INFINITE) };
                if wait_result == WAIT_OBJECT_0 {
                    tracing::info!(
                        event = "PARENT_PROCESS_EXITED",
                        parent_pid,
                        "检测到直接父进程已退出，触发无窗口服务优雅收尾",
                    );
                    shutdown.cancel();
                } else if wait_result == WAIT_FAILED {
                    tracing::warn!(
                        event = "PARENT_PROCESS_WAIT_FAILED",
                        parent_pid,
                        error = %io::Error::last_os_error(),
                        "等待父进程退出事件失败",
                    );
                }
            })
            .ok()?;

        Some(WindowsParentWatcher {
            cancel_event,
            thread: Some(thread),
        })
    }

    /// 通过进程快照读取当前进程启动时登记的 `th32ParentProcessID`。
    fn query_parent_pid() -> Option<u32> {
        let current_pid = std::process::id();
        // SAFETY: TH32CS_SNAPPROCESS 不依赖外部缓冲区，返回快照句柄交由 OwnedHandle 释放。
        let snapshot = wrap_handle(unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) })?;
        let mut entry = PROCESSENTRY32W {
            dwSize: size_of::<PROCESSENTRY32W>() as u32,
            ..Default::default()
        };
        // SAFETY: entry.dwSize 已精确初始化为 PROCESSENTRY32W 结构体字节大小。
        if unsafe { Process32FirstW(snapshot.as_raw_handle(), &mut entry) } == 0 {
            return None;
        }
        loop {
            if entry.th32ProcessID == current_pid {
                return (entry.th32ParentProcessID != 0).then_some(entry.th32ParentProcessID);
            }
            // SAFETY: snapshot 有效且 entry.dwSize 已初始化。
            if unsafe { Process32NextW(snapshot.as_raw_handle(), &mut entry) } == 0 {
                return None;
            }
        }
    }

    /// 打开父进程句柄并校验创建时间，避免极短窗口内父进程退出且 PID 被新进程复用造成误等。
    fn open_verified_parent(parent_pid: u32) -> ParentLookup {
        // SAFETY: 只申请等待同步与受限查询权限，不请求写入或终止权限。
        let handle = wrap_handle(unsafe {
            OpenProcess(
                PROCESS_SYNCHRONIZE | PROCESS_QUERY_LIMITED_INFORMATION,
                0,
                parent_pid,
            )
        });
        let Some(handle) = handle else {
            if io::Error::last_os_error().raw_os_error() == Some(ERROR_INVALID_PARAMETER as i32) {
                return ParentLookup::AlreadyExited;
            }
            // SAFETY: 权限受限时退回只申请 SYNCHRONIZE，仍无法打开则保守降级不误杀。
            let fallback = wrap_handle(unsafe { OpenProcess(PROCESS_SYNCHRONIZE, 0, parent_pid) });
            return match fallback {
                Some(handle) => ParentLookup::Alive(handle),
                None => ParentLookup::Unavailable,
            };
        };

        if let (Some(parent_created), Some(self_created)) = (
            process_creation_time(handle.as_raw_handle()),
            // SAFETY: GetCurrentProcess 返回当前进程伪句柄，无需 CloseHandle。
            process_creation_time(unsafe { GetCurrentProcess() }),
        ) && super::parent_pid_was_reused(parent_created, self_created)
        {
            return ParentLookup::AlreadyExited;
        }

        ParentLookup::Alive(handle)
    }

    /// 读取进程创建时间并转成单调 100ns 计数；读取失败时返回 `None` 跳过复用比较。
    fn process_creation_time(handle: HANDLE) -> Option<u64> {
        let mut created = FILETIME {
            dwLowDateTime: 0,
            dwHighDateTime: 0,
        };
        let mut exited = FILETIME {
            dwLowDateTime: 0,
            dwHighDateTime: 0,
        };
        let mut kernel = FILETIME {
            dwLowDateTime: 0,
            dwHighDateTime: 0,
        };
        let mut user = FILETIME {
            dwLowDateTime: 0,
            dwHighDateTime: 0,
        };
        // SAFETY: 所有指针均指向当前栈上有效可写 FILETIME。
        let ok =
            unsafe { GetProcessTimes(handle, &mut created, &mut exited, &mut kernel, &mut user) };
        (ok != 0)
            .then(|| super::filetime_parts_to_u64(created.dwLowDateTime, created.dwHighDateTime))
    }
}

#[cfg(unix)]
mod unix_impl {
    use std::time::Duration;

    use tokio::time::{MissedTickBehavior, interval};
    use tokio_util::sync::CancellationToken;

    const PARENT_POLL_INTERVAL: Duration = Duration::from_millis(500);

    /// 记录初始 `ppid` 并在 Tokio 运行时内周期检查孤儿重挂；`ppid <= 1` 时保守跳过。
    ///
    /// @author kongweiguang
    pub(super) fn spawn(shutdown: CancellationToken) -> Option<tokio::task::JoinHandle<()>> {
        // SAFETY: getppid 无前置条件，返回当前父进程 PID。
        let initial_ppid = unsafe { libc::getppid() };
        if initial_ppid <= 1 {
            return None;
        }
        Some(tokio::spawn(async move {
            let mut ticker = interval(PARENT_POLL_INTERVAL);
            ticker.set_missed_tick_behavior(MissedTickBehavior::Skip);
            loop {
                tokio::select! {
                    biased;
                    _ = shutdown.cancelled() => return,
                    _ = ticker.tick() => {
                        // SAFETY: getppid 无前置条件，父进程退出后内核会将子进程重挂到 init 或 subreaper。
                        let current_ppid = unsafe { libc::getppid() };
                        if current_ppid != initial_ppid {
                            tracing::info!(
                                event = "PARENT_PROCESS_EXITED",
                                initial_ppid,
                                current_ppid,
                                "检测到直接父进程已退出，触发无窗口服务优雅收尾",
                            );
                            shutdown.cancel();
                            return;
                        }
                    }
                }
            }
        }))
    }
}

/// 将 Windows `FILETIME` 的高低 32 位组合为无符号 64 位时间戳。
///
/// @author kongweiguang
#[cfg(any(windows, test))]
pub(crate) const fn filetime_parts_to_u64(low: u32, high: u32) -> u64 {
    ((high as u64) << 32) | (low as u64)
}

/// 父进程创建时间晚于当前进程说明原父进程已退出且 PID 已被后续进程复用。
///
/// @author kongweiguang
#[cfg(any(windows, test))]
pub(crate) const fn parent_pid_was_reused(parent_created: u64, self_created: u64) -> bool {
    parent_created > self_created
}

#[cfg(test)]
#[path = "../../tests/support/parent_exit_unit.rs"]
mod tests;
