//! Cross-platform direct parent process exit monitoring; designed for child processes without windows (such as `kerminal-mcp`) to exit gracefully in time after the host crashes or is forcibly terminated, preventing them from becoming orphan processes and occupying resources indefinitely.
//!
//! @author kongweiguang

use tokio_util::sync::CancellationToken;

/// Holds the exit monitoring lifecycle of the parent process. When leaving the scope, it immediately wakes up and reclaims the background threads or tasks that are waiting for execution.
///
/// @author kongweiguang
pub struct ParentExitWatcher {
    #[cfg(windows)]
    _inner: Option<windows_impl::WindowsParentWatcher>,
    #[cfg(unix)]
    task: Option<tokio::task::JoinHandle<()>>,
}

impl ParentExitWatcher {
    /// Capture the direct parent process at the start time and monitor its exit in the background. If it is confirmed that the original parent process has exited, immediately cancel the token.
    ///
    /// When permissions are limited or the parent process cannot be identified, it is safer to downgrade the behavior to a non-interactive state. In this case, the system will continue to rely on standard input for termination signals, thereby avoiding the potential risk of accidentally killing processes.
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
    /// Cancel the polling task immediately before exiting, so that the Tokio runtime does not have to wait any longer.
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

    /// Verify that the Win32 kernel handle is not empty and is not equal to `INVALID_HANDLE_VALUE`.
    /// Then, hand it over to the standard library's `OwnedHandle` for management. This eliminates
    /// the unnecessary `unsafe` blocks associated with manually written `Send`/`Sync` and
    /// `CloseHandle` functions.
    ///
    /// @author kongweiguang
    fn wrap_handle(raw: HANDLE) -> Option<OwnedHandle> {
        if raw.is_null() || raw == INVALID_HANDLE_VALUE {
            None
        } else {
            // SECURITY: The raw value has been filtered out those with the null or INVALID_HANDLE_VALUE status. It is exclusively acquired at the point of invocation and is transferred only once.
            Some(unsafe { OwnedHandle::from_raw_handle(raw) })
        }
    }

    pub(super) struct WindowsParentWatcher {
        cancel_event: Arc<OwnedHandle>,
        thread: Option<JoinHandle<()>>,
    }

    impl Drop for WindowsParentWatcher {
        /// Manually resetting the event will trigger `WaitForMultipleObjects` and resume monitoring of the thread, preventing any delays in exiting the process.
        ///
        /// @author kongweiguang
        fn drop(&mut self) {
            // SECURITY: The `cancel_event` function remains active during the Drop period, and the `SetEvent` function wakes up the waiting thread.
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

    /// Cancel the zero-polling monitoring of the parent process’s kernel objects. If the parent process exits or its PID is reused at the time of startup, the token will be immediately canceled.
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

        // SAFETY: Create an anonymous manual reset event. Initially, there is no signal. This event is used only to cancel the blocking wait when dropping.
        let cancel_event =
            wrap_handle(unsafe { CreateEventW(ptr::null(), 1, 0, ptr::null()) }).map(Arc::new)?;
        let thread_cancel = Arc::clone(&cancel_event);
        let thread = thread::Builder::new()
            .name("kerminal-parent-watch".to_owned())
            .spawn(move || {
                let handles = [parent_handle.as_raw_handle(), thread_cancel.as_raw_handle()];
                // SAFETY: The two kernel handles in the handle are kept valid by the current thread or Arc throughout the entire waiting period.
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

    /// Read the `th32ParentProcessID` registered when the current process starts by using the process snapshot.
    fn query_parent_pid() -> Option<u32> {
        let current_pid = std::process::id();
        // SAFETY: TH32CS_SNAPPROCESS does not rely on an external buffer. It returns the snapshot handle for release by the OwnedHandle.
        let snapshot = wrap_handle(unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) })?;
        let mut entry = PROCESSENTRY32W {
            dwSize: size_of::<PROCESSENTRY32W>() as u32,
            ..Default::default()
        };
        // SECURITY: The size of entry.dwSize has been precisely set to the byte size of PROCESSENTRY32W structure.
        if unsafe { Process32FirstW(snapshot.as_raw_handle(), &mut entry) } == 0 {
            return None;
        }
        loop {
            if entry.th32ProcessID == current_pid {
                return (entry.th32ParentProcessID != 0).then_some(entry.th32ParentProcessID);
            }
            // SECURITY: The snapshot is valid, and the entry.dwSize has been initialized.
            if unsafe { Process32NextW(snapshot.as_raw_handle(), &mut entry) } == 0 {
                return None;
            }
        }
    }

    /// Open the parent process handle and verify the creation time to avoid errors caused by the parent process exiting within a very short period of time, resulting in the PID being reused by a new process.
    fn open_verified_parent(parent_pid: u32) -> ParentLookup {
        // SECURITY: Only request permissions for synchronization and limited queries. Do not request write or termination permissions.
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
            // SECURITY: When permissions are limited, only the “SYNCHRONIZE” function is allowed. If this still fails to open the file, then a conservative approach will be taken to avoid accidental destruction of data.
            let fallback = wrap_handle(unsafe { OpenProcess(PROCESS_SYNCHRONIZE, 0, parent_pid) });
            return match fallback {
                Some(handle) => ParentLookup::Alive(handle),
                None => ParentLookup::Unavailable,
            };
        };

        if let (Some(parent_created), Some(self_created)) = (
            process_creation_time(handle.as_raw_handle()),
            // SAFETY: GetCurrentProcess returns the handle of the current process, eliminating the need to call CloseHandle.
            process_creation_time(unsafe { GetCurrentProcess() }),
        ) && super::parent_pid_was_reused(parent_created, self_created)
        {
            return ParentLookup::AlreadyExited;
        }

        ParentLookup::Alive(handle)
    }

    /// Read the creation time of the process and convert it into a monotonic count of 100 nanoseconds. If the read operation fails, return `None` and skip further comparisons.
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
        // SECURITY: All pointers point to the current stack element whose value is a valid, writable FILETIME format.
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

    /// Record the initial value of `ppid` and check for orphaned processes during runtime in Tokio. In case of `ppid <= 1`, skip this step as a matter of conservatism.
    ///
    /// @author kongweiguang
    pub(super) fn spawn(shutdown: CancellationToken) -> Option<tokio::task::JoinHandle<()>> {
        // SECURITY: getppid has no conditions. It simply returns the PID of the current parent process.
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
                        // SECURITY: getppid has no prerequisites. After the parent process exits, the kernel will reattach the child process to either init or subreaper.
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

/// The high and low 32 bits of the Windows `FILETIME` identifier are combined to form a unsigned 64-bit timestamp.
///
/// @author kongweiguang
#[cfg(any(windows, test))]
pub(crate) const fn filetime_parts_to_u64(low: u32, high: u32) -> u64 {
    ((high as u64) << 32) | (low as u64)
}

/// The creation time of the parent process is later than that of the current process. This indicates that the original parent process has terminated, and its PID has been reused by subsequent processes.
///
/// @author kongweiguang
#[cfg(any(windows, test))]
pub(crate) const fn parent_pid_was_reused(parent_created: u64, self_created: u64) -> bool {
    parent_created > self_created
}

#[cfg(test)]
#[path = "../../tests/support/parent_exit_unit.rs"]
mod tests;
