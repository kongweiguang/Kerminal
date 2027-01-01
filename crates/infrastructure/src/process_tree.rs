//! A common sub-process tree reclaiming mechanism between Unix process groups and Windows Job Objects.
//!
//! @author kongweiguang

use std::io;
use std::sync::atomic::{AtomicBool, Ordering};

#[path = "process_tree/spawn.rs"]
pub(crate) mod spawn;

#[cfg(unix)]
const PROCESS_GROUP_GRACE: std::time::Duration = std::time::Duration::from_millis(120);

/// Saves the handle of the operating system process tree and can extend the lifecycle of shell-started resources.
pub(crate) struct ProcessTreeGuard {
    #[cfg(unix)]
    process_group: libc::pid_t,
    #[cfg(windows)]
    job: std::os::windows::io::OwnedHandle,
    terminated: AtomicBool,
    _lifetime_guard: Option<Box<dyn Send + Sync + 'static>>,
}

/// Before Windows ConsolePTY starts, a kill-on-close job is configured. Ordinary programs are added to the list, and application aliases are placed before the main command.
///
/// @author kongweiguang
#[cfg(windows)]
pub(crate) struct PreparedWindowsJob {
    job: std::os::windows::io::OwnedHandle,
}

#[cfg(windows)]
impl PreparedWindowsJob {
    /// Create and configure an empty Job, so that the processes added later by `PROC_THREAD_ATTRIBUTE_JOB_LIST` are protected from being closed by the handle.
    ///
    /// @author kongweiguang
    pub(crate) fn new() -> io::Result<Self> {
        use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
        use windows_sys::Win32::System::JobObjects::{
            CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
            JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
            SetInformationJobObject,
        };

        // SECURITY: The empty security attribute and empty name request are used to create an anonymous Job Object. The ownership of this Object is immediately taken over by OwnedHandle.
        let raw_job = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };
        if raw_job.is_null() {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: The CreateJobObjectW function successfully returns a unique, valid handle to the kernel object that has not yet been taken over by other objects.
        let job = unsafe { OwnedHandle::from_raw_handle(raw_job) };

        let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        // SAFETY: The job handle is valid, the limits have been initialized, and the precise byte size has been provided; if an error occurs, the job will be automatically closed along with the scope.
        let configured = unsafe {
            SetInformationJobObject(
                job.as_raw_handle(),
                JobObjectExtendedLimitInformation,
                (&limits as *const JOBOBJECT_EXTENDED_LIMIT_INFORMATION).cast(),
                std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            )
        };
        if configured == 0 {
            return Err(io::Error::last_os_error());
        }

        Ok(Self { job })
    }

    /// The borrowed Job Handle has a limited lifecycle. It can be used by portable-pty to write properties related to the same process.
    ///
    /// @author kongweiguang
    pub(crate) fn borrowed_handle(&self) -> std::os::windows::io::BorrowedHandle<'_> {
        use std::os::windows::io::AsHandle;
        self.job.as_handle()
    }

    /// Only the managed entry of PTY is called; ordinary processes are added to the job. The
    /// Store-compatible paths are also added before returning the main thread. It is not supported
    /// for backend instances that were created using managed methods to refuse startup. Never
    /// revert to the ordinary spawning method, as it may leave behind unresolved issues.
    ///
    /// @author kongweiguang
    pub(crate) fn spawn_command(
        &self,
        slave: &dyn portable_pty::SlavePty,
        command: portable_pty::CommandBuilder,
    ) -> anyhow::Result<Box<dyn portable_pty::Child + Send + Sync>> {
        slave.spawn_command_in_job(command, self.borrowed_handle())
    }

    /// After the PTY child has been assigned a job before making its first instruction, it is passed on to the existing tree’s “guard” component. This component is responsible for terminating and handling all aspects related to the lifecycle of the process.
    ///
    /// @author kongweiguang
    pub(crate) fn into_guard(
        self,
        lifetime_guard: Option<Box<dyn Send + Sync + 'static>>,
    ) -> ProcessTreeGuard {
        ProcessTreeGuard {
            job: self.job,
            terminated: AtomicBool::new(false),
            _lifetime_guard: lifetime_guard,
        }
    }
}

impl ProcessTreeGuard {
    /// After a separate process group is established in the Unix portable-pty, the reclaim handle is obtained; in Windows, it is necessary to use the Job-list path before spawn.
    ///
    /// @author kongweiguang
    #[cfg(not(windows))]
    pub(crate) fn from_pty(
        master: &dyn portable_pty::MasterPty,
        child: &dyn portable_pty::Child,
        lifetime_guard: Option<Box<dyn Send + Sync + 'static>>,
    ) -> Result<Self, (io::Error, Option<Box<dyn Send + Sync + 'static>>)> {
        #[cfg(unix)]
        {
            let _ = child;
            let process_group = master.process_group_leader().ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::Unsupported,
                    "portable-pty did not expose the child process group",
                )
            });
            match process_group.and_then(|group| Self::from_process_group(group, None)) {
                Ok(mut guard) => {
                    guard._lifetime_guard = lifetime_guard;
                    Ok(guard)
                }
                Err(error) => Err((error, lifetime_guard)),
            }
        }
        #[cfg(not(any(unix, windows)))]
        {
            let _ = (master, child);
            Err((
                io::Error::new(
                    io::ErrorKind::Unsupported,
                    "process tree cleanup is unsupported on this platform",
                ),
                lifetime_guard,
            ))
        }
    }

    /// Created a Unix process group guard mechanism. All processes with non-positive PGIDs are denied access, preventing signals from reaching the calling process.
    ///
    /// @author kongweiguang
    #[cfg(unix)]
    fn from_process_group(
        process_group: libc::pid_t,
        lifetime_guard: Option<Box<dyn Send + Sync + 'static>>,
    ) -> io::Result<Self> {
        if process_group <= 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "process group id must be positive",
            ));
        }
        Ok(Self {
            process_group,
            terminated: AtomicBool::new(false),
            _lifetime_guard: lifetime_guard,
        })
    }

    /// Terminates the specified Unix process group or Windows job. In Unix systems, the process first sends a HUP signal, then grants a grace period, and finally terminates the process.
    ///
    /// The caller should invoke this method within the blocking pool, and must complete the child wait/reap process within its specified deadline.
    ///
    /// @author kongweiguang
    pub(crate) fn terminate(&self) -> io::Result<()> {
        if self.terminated.load(Ordering::Acquire) {
            return Ok(());
        }
        let result = {
            #[cfg(unix)]
            {
                terminate_unix_process_group(self.process_group)
            }
            #[cfg(windows)]
            {
                use windows_sys::Win32::System::JobObjects::TerminateJobObject;
                // SECURITY: The self-job is exclusively held by this guard, and remains valid throughout the entire execution period.
                let result = unsafe {
                    TerminateJobObject(
                        std::os::windows::io::AsRawHandle::as_raw_handle(&self.job) as _,
                        1,
                    )
                };
                if result == 0 {
                    Err(io::Error::last_os_error())
                } else {
                    Ok(())
                }
            }
            #[cfg(not(any(unix, windows)))]
            {
                Err(io::Error::new(
                    io::ErrorKind::Unsupported,
                    "process tree cleanup is unsupported on this platform",
                ))
            }
        };
        if result.is_ok() {
            self.terminated.store(true, Ordering::Release);
        }
        result
    }
}

#[cfg(unix)]
const PROCESS_GROUP_POLL_STEP: std::time::Duration = std::time::Duration::from_millis(10);

/// Close the specified process group. ESRCH that exits naturally will be ignored, preventing false reports of cleanup failures due to normal exit scenarios.
///
/// Only allowed to call on the dedicated blocking OS thread (see `local_pty.rs`). After sending
/// `SIGHUP`, continue checking the existence of the process group with short intervals. If the
/// process group exits prematurely, return immediately to avoid unnecessary waiting during the full
/// timeout period.
///
/// @author kongweiguang
#[cfg(unix)]
fn terminate_unix_process_group(process_group: libc::pid_t) -> io::Result<()> {
    if process_group <= 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "process group id must be positive",
        ));
    }
    // SECURITY: process_group has been verified to be a positive integer. Taking it as a negative value would refer to an independent process group created for that sub-process.
    if unsafe { libc::kill(-process_group, libc::SIGHUP) } != 0 {
        let error = io::Error::last_os_error();
        if error.raw_os_error() == Some(libc::ESRCH) {
            return Ok(());
        }
        return Err(error);
    }
    let deadline = std::time::Instant::now() + PROCESS_GROUP_GRACE;
    loop {
        let remaining = deadline.saturating_duration_since(std::time::Instant::now());
        if remaining.is_zero() {
            break;
        }
        // It extends the period for short-polling polling on dedicated synchronization threads, allowing for early returns through the use of signal 0 detection mechanisms.
        std::thread::sleep(PROCESS_GROUP_POLL_STEP.min(remaining));
        // SECURITY: Signal 0 only checks whether the process group exists, without sending any signals; the target still uses the same independent positive PGID.
        if unsafe { libc::kill(-process_group, 0) } != 0 {
            let error = io::Error::last_os_error();
            if error.raw_os_error() == Some(libc::ESRCH) {
                return Ok(());
            }
        }
    }
    // SECURITY: The same independent process group is the only target for signals; ESRCH indicates that exit occurred within the grace period.
    if unsafe { libc::kill(-process_group, libc::SIGKILL) } != 0 {
        let error = io::Error::last_os_error();
        if error.raw_os_error() == Some(libc::ESRCH) {
            return Ok(());
        }
        return Err(error);
    }
    Ok(())
}
