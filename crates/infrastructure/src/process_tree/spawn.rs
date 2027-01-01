//! Unified startup of managed Tokio child processes, while maintaining the lifecycle of the platform process group or job.
//!
//! This module has been registered by `process_tree.rs`. Both operation commands and RDP connections use the same spawn wrapper.
//! @author kongweiguang

use std::{
    future::Future,
    io,
    pin::Pin,
    process::ExitStatus,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

/// Subprocess platform options; the creation flags for Windows must be merged through the process-wrap wrapper, and cannot be written directly back into the Command.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) struct ProcessSpawnOptions {
    /// When dealing with Tokyo Child Drop, does it require the entire Windows job or Unix process group to be terminated together?
    pub(crate) kill_on_drop: bool,
    /// For Windows platforms, the `PROCESS_CREATION_FLAGS` bit must be set; values specific to other platforms can be ignored.
    pub(crate) windows_creation_flags: u32,
}

/// Has a single reclaim handle that contains the Tokio child and the platform process tree wrapper.
pub(crate) struct ManagedTokioChild {
    inner: Box<dyn process_wrap::tokio::ChildWrapper>,
    kill_on_drop: bool,
    /// Has it been confirmed that the direct child process has been reclaimed? The Drop will only be issued when it has not yet been confirmed.
    ///
    /// The reason for using `Arc` instead of a regular bool is that `wait()` returns a borrowed
    /// future. This means that the flag needs to be set after the future is completed, and this
    /// process must be done from outside the process. If the killpg command is executed again after
    /// confirming the reclaimation, it may hit a pgid that has already been reused, thereby
    /// accidentally killing processes belonging to other process groups.
    reaped: Arc<AtomicBool>,
}

/// The Drop method must ensure that the wrapper terminates the entire process group or job before handing over the responsibility to the field destructor.
///
/// The `KillOnDrop` in process-wrap simply writes `kill_on_drop` into the Tokio Command. When a
/// child process is destroyed, Tokio only signals the direct child processes. On Unix, direct child
/// processes are part of a process group, and grandchild processes remain within the group to
/// continue running, thus avoiding reclaiming and retaining the inherited pipes. On Windows,
/// although closing a Job handle may result in a fallback mechanism, an explicit termination can
/// ensure that the reclaiming opportunity is determined properly. Termination is only issued when
/// reclaiming has not been confirmed yet: after the leader process exits, the pgid may be reused by
/// the system, and attempting to kill the process group again may accidentally kill unrelated
/// process groups. Drop cannot propagate errors; situations where the process group has disappeared
/// (ESRCH) or the Job is empty are considered normal.
impl Drop for ManagedTokioChild {
    fn drop(&mut self) {
        if self.kill_on_drop && !self.reaped.load(Ordering::Acquire) {
            let _ = self.inner.start_kill();
        }
    }
}

impl super::ProcessTreeGuard {
    /// Configured and launched the Tokio child process. Maintain the same semantics for the “kill-on-drop” feature as well as the Windows-based creation mechanism.
    pub(crate) fn spawn_tokio(
        command: tokio::process::Command,
        options: ProcessSpawnOptions,
    ) -> io::Result<ManagedTokioChild> {
        #[cfg(unix)]
        {
            let mut wrapped = process_wrap::tokio::CommandWrap::from(command);
            wrapped.wrap(process_wrap::tokio::ProcessGroup::leader());
            if options.kill_on_drop {
                wrapped.wrap(process_wrap::tokio::KillOnDrop);
            }
            wrapped.spawn().map(|inner| ManagedTokioChild {
                inner,
                kill_on_drop: options.kill_on_drop,
                reaped: Arc::new(AtomicBool::new(false)),
            })
        }
        #[cfg(windows)]
        {
            use windows::Win32::System::Threading::{
                CREATE_BREAKAWAY_FROM_JOB, CREATE_SUSPENDED, PROCESS_CREATION_FLAGS,
            };

            validate_windows_creation_flags(
                options.windows_creation_flags,
                CREATE_BREAKAWAY_FROM_JOB.0 | CREATE_SUSPENDED.0,
            )?;

            let mut wrapped = process_wrap::tokio::CommandWrap::from(command);
            wrapped.wrap(process_wrap::tokio::CreationFlags(PROCESS_CREATION_FLAGS(
                options.windows_creation_flags,
            )));
            wrapped.wrap(process_wrap::tokio::JobObject);
            if options.kill_on_drop {
                wrapped.wrap(process_wrap::tokio::KillOnDrop);
            }
            wrapped.spawn().map(|inner| ManagedTokioChild {
                inner,
                kill_on_drop: options.kill_on_drop,
                reaped: Arc::new(AtomicBool::new(false)),
            })
        }
        #[cfg(not(any(unix, windows)))]
        {
            let _ = (command, options);
            Err(unsupported_platform())
        }
    }
}

impl ManagedTokioChild {
    /// The PID that is held by the wrapper is exposed for diagnostic purposes; the process tree identity remains owned by this object.
    pub(crate) fn id(&self) -> Option<u32> {
        self.inner.id()
    }

    /// Existing Tokio commands can continue to use the existing asynchronous stdin pump mechanism.
    pub(crate) fn stdin(&mut self) -> &mut Option<tokio::process::ChildStdin> {
        self.inner.stdin()
    }

    /// Existing Tokio commands can continue to use the existing asynchronous stdout reader.
    pub(crate) fn stdout(&mut self) -> &mut Option<tokio::process::ChildStdout> {
        self.inner.stdout()
    }

    /// Existing Tokio commands can continue to use the default asynchronous stderr reader.
    pub(crate) fn stderr(&mut self) -> &mut Option<tokio::process::ChildStderr> {
        self.inner.stderr()
    }

    /// Check the exit status of directly subordinate processes. Wrappers that belong to certain job/process groups will not be consumed.
    ///
    /// Once the exit state is observed, record "Reclaimed Confirmed" to prevent subsequent Drop operations from killing pgids that could be reused.
    pub(crate) fn try_wait(&mut self) -> io::Result<Option<ExitStatus>> {
        let status = self.inner.try_wait()?;
        if status.is_some() {
            self.reaped.store(true, Ordering::Release);
        }
        Ok(status)
    }

    /// Return the borrowed state; when the deadline times out, only the future state is lost. The caller still holds the child state, allowing for retrying the cleanup process.
    ///
    /// After successful retrieval, the “reclaimed” flag will be set. The Drop process requires seeing this flag to avoid repeated termination attempts.
    pub(crate) fn wait(
        &mut self,
    ) -> Pin<Box<dyn Future<Output = io::Result<ExitStatus>> + Send + '_>> {
        let reaped = Arc::clone(&self.reaped);
        Box::pin(async move {
            let result = self.inner.wait().await;
            if result.is_ok() {
                reaped.store(true, Ordering::Release);
            }
            result
        })
    }

    /// The path for immediately terminating a Windows job; the caller must still wait/reap within
    /// the original deadline. In Unix, it is necessary to clean up the process group that has
    /// reached its bandwidth limit. Therefore, this method is only applicable when compiled for
    /// Windows.
    #[cfg(windows)]
    pub(crate) fn start_kill_tree(&mut self) -> io::Result<()> {
        start_kill_tokio(&mut *self.inner)
    }

    /// In Unix, the system first sends a HUP signal to the process group, then waits within the specified deadline for the original grace period to expire, and finally terminates the process. On Windows, the job is terminated directly.
    ///
    /// Here, we cannot set `reaped` just because of `Ok(())`: When `terminate_tokio_process_group`
    /// returns ESRCH/EPERM due to SIGHUP, it will return earlier, and SIGKILL has not been sent
    /// yet. In Windows, job termination only indicates that the request has been submitted. Only
    /// when `try_wait` observes Some or `wait` succeeds can it be determined that the direct child
    /// process has indeed been reclaimed. Before confirmation, Drop still needs to perform a
    /// fallback termination according to the platform's requirements; otherwise, the remaining
    /// process group or job may continue to occupy the pipeline.
    pub(crate) async fn terminate_tree_until(
        &mut self,
        deadline: tokio::time::Instant,
    ) -> io::Result<()> {
        #[cfg(unix)]
        let result = terminate_tokio_process_group(&mut *self.inner, deadline).await;
        #[cfg(windows)]
        let result = {
            let _ = deadline;
            self.start_kill_tree()
        };
        #[cfg(not(any(unix, windows)))]
        let result = {
            let _ = deadline;
            Err(unsupported_platform())
        };
        if result.is_ok() {
            // The terminating path may have observed the direct child process exiting after the
            // grace period; synchronize the "reclaimed" flag to prevent Drop from sending signals
            // again to the pgid that could be reused. If confirmation fails, maintain the
            // unreclaimed state and pass it to the wait/reap path.
            let _ = self.try_wait();
        }
        result
    }
}

/// On Unix, signals are only delivered to the child process groups created by the ProcessGroup wrapper. There is a grace period during which waiting times cannot exceed the shared deadline.
///
/// After the grace period, it is necessary to confirm whether the direct child process has
/// terminated: `ProcessGroupChild::try_wait` is only given when the entire process group is
/// reclaimed (`waitpid` returns ECHILD). In this case, pgid may have been reused by the system, and
/// issuing another SIGKILL will mistakenly affect unrelated process groups. If `try_wait` fails,
/// the process will not be blocked; instead, it will attempt to terminate the process group along
/// its original path. Any errors related to ESRCH/EPERM will be handled through a fallback
/// mechanism.
#[cfg(unix)]
async fn terminate_tokio_process_group(
    child: &mut dyn process_wrap::tokio::ChildWrapper,
    deadline: tokio::time::Instant,
) -> io::Result<()> {
    match child.signal(libc::SIGHUP) {
        Ok(()) => {}
        Err(error) if process_group_is_gone(&error) => return Ok(()),
        Err(error) => return Err(error),
    }

    let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
    let grace = remaining.min(super::PROCESS_GROUP_GRACE);
    if !grace.is_zero() {
        tokio::time::sleep(grace).await;
    }
    if matches!(child.try_wait(), Ok(Some(_))) {
        return Ok(());
    }
    start_kill_tokio(child)
}

/// Determining whether a process group signal failure indicates that the “group has disappeared or no longer belongs to us” is not sufficient.
///
/// The process group is created and owned by this module. Therefore, the EPERM error should never
/// occur. If it does occur, it indicates that the group leader has exited, and the pgid has been
/// reclaimed by the system or the group has been disconnected from its original context. Continuing
/// to send signals would only cause unnecessary damage to unrelated processes. Other errors are
/// still returned as they were, without any attempts to ignore them.
#[cfg(unix)]
fn process_group_is_gone(error: &io::Error) -> bool {
    matches!(error.raw_os_error(), Some(libc::ESRCH) | Some(libc::EPERM))
}

/// The process tree for the “process-wrap” function in Tokio child is terminated. If the process group no longer exists or no longer belongs to us, then the operation is considered successful.
fn start_kill_tokio(child: &mut dyn process_wrap::tokio::ChildWrapper) -> io::Result<()> {
    match child.start_kill() {
        Ok(()) => Ok(()),
        #[cfg(unix)]
        Err(error) if process_group_is_gone(&error) => Ok(()),
        Err(error) => Err(error),
    }
}

/// Platforms that do not support this feature will be prevented from creating bare-processes. This helps prevent callers from assuming they have ownership of the process tree.
#[cfg(not(any(unix, windows)))]
fn unsupported_platform() -> io::Error {
    io::Error::new(
        io::ErrorKind::Unsupported,
        "managed process-tree spawning is unsupported on this platform",
    )
}

/// It is not allowed for the caller to bypass the job membership mechanism, or to keep the child process in a suspended state after the wrapper has completed its allocation process.
#[cfg(windows)]
fn validate_windows_creation_flags(flags: u32, forbidden: u32) -> io::Result<()> {
    if flags & forbidden != 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Windows process flags cannot request breakaway or explicit suspension",
        ));
    }
    Ok(())
}
