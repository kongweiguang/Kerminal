//! Pre-checking for any blockages in the shared directory, and assembling managed file threads before opening it.
//!
//! @author kongweiguang

use kerminal_application::{
    AppError, AppResult,
    connections::{management::RdpSharedFolder, rdp_session::RdpCloseReason},
};
use tokio::{sync::oneshot, task::JoinHandle};
use tokio_util::sync::CancellationToken;

use super::super::{
    rdpdr::FolderBackend,
    rdpdr_worker::{BlockingFolderBackend, DriveChannels},
};

/// Differentiate between ordinary pre-check failures and thread exceptions, to avoid misinterpreting abnormal cleanup as successful reclamation.
pub(super) struct PreparationFailure {
    pub reason: RdpCloseReason,
    pub error: Option<AppError>,
    pub cleanup_failed: bool,
}

impl PreparationFailure {
    /// A simple rejection or cancellation does not mean that the reclaim of the pre-check thread has failed.
    fn expected(reason: RdpCloseReason, error: Option<AppError>) -> Self {
        Self {
            reason,
            error,
            cleanup_failed: false,
        }
    }

    /// Thread panics require error logs to be retained for review by the session owner and the shutdown process.
    fn task_failed(context: &'static str, error: tokio::task::JoinError) -> Self {
        Self {
            reason: RdpCloseReason::ProtocolError,
            error: Some(AppError::infrastructure_with_source(context, error)),
            cleanup_failed: true,
        }
    }
}

/// Pre-checking is executed in the blocking pool; canceling can provide timely feedback to the caller, but the actor still has to wait for the unfinished pre-checking tasks.
pub(super) async fn prepare(
    folders: Vec<RdpSharedFolder>,
    open_cancel: &CancellationToken,
    close: &CancellationToken,
    mut ready: Option<oneshot::Sender<AppResult<()>>>,
) -> Result<Option<(DriveChannels, JoinHandle<()>)>, PreparationFailure> {
    if folders.is_empty() {
        return Ok(None);
    }
    let mut task = tokio::task::spawn_blocking(move || FolderBackend::new(&folders));
    let result = tokio::select! {
        biased;
        _ = close.cancelled() => {
            notify(&mut ready, Err(AppError::cancelled("RDP 共享目录打开已取消")));
            let preflight = task.await.map_err(|error| PreparationFailure::task_failed("RDP 共享目录预检任务异常终止", error))?;
            drop(preflight);
            return Err(PreparationFailure::expected(RdpCloseReason::UserRequested, None));
        }
        _ = open_cancel.cancelled() => {
            notify(&mut ready, Err(AppError::cancelled("RDP 共享目录打开已取消")));
            let preflight = task.await.map_err(|error| PreparationFailure::task_failed("RDP 共享目录预检任务异常终止", error))?;
            drop(preflight);
            return Err(PreparationFailure::expected(RdpCloseReason::Cancelled, None));
        }
        result = &mut task => result,
    };
    let prepared = match result {
        Ok(Ok(prepared)) => prepared,
        Ok(Err(error)) => {
            notify(&mut ready, Err(error.clone()));
            return Err(PreparationFailure::expected(
                RdpCloseReason::ProtocolError,
                Some(error),
            ));
        }
        Err(error) => {
            let failure = PreparationFailure::task_failed("RDP 共享目录预检任务异常终止", error);
            if let Some(error) = &failure.error {
                notify(&mut ready, Err(error.clone()));
            }
            return Err(failure);
        }
    };
    let (backend, drives) = prepared;
    let (backend, worker) = BlockingFolderBackend::start(Box::new(backend), &drives, close.clone());
    if let Some(sender) = ready.take()
        && sender.send(Ok(())).is_err()
    {
        close.cancel();
        drop(backend);
        worker.await.map_err(|error| {
            PreparationFailure::task_failed("RDP 共享目录工作线程异常终止", error)
        })?;
        return Err(PreparationFailure::expected(
            RdpCloseReason::Cancelled,
            None,
        ));
    }
    Ok(Some((DriveChannels { backend, drives }, worker)))
}

/// The ready receipt is sent only once; if the caller cancels it, resources are not replayed or transferred.
fn notify(sender: &mut Option<oneshot::Sender<AppResult<()>>>, result: AppResult<()>) {
    if let Some(sender) = sender.take() {
        let _ = sender.send(result);
    }
}
