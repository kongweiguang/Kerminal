//! 打开共享目录前的阻塞预检和受管文件线程装配。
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

/// 区分普通预检失败和线程异常，避免清理异常被当作成功回收。
pub(super) struct PreparationFailure {
    pub reason: RdpCloseReason,
    pub error: Option<AppError>,
    pub cleanup_failed: bool,
}

impl PreparationFailure {
    /// 普通拒绝或取消不代表预检线程的回收失败。
    fn expected(reason: RdpCloseReason, error: Option<AppError>) -> Self {
        Self {
            reason,
            error,
            cleanup_failed: false,
        }
    }

    /// 线程 panic 需要保留错误供会话 owner 和 shutdown 观察。
    fn task_failed(context: &'static str, error: tokio::task::JoinError) -> Self {
        Self {
            reason: RdpCloseReason::ProtocolError,
            error: Some(AppError::infrastructure_with_source(context, error)),
            cleanup_failed: true,
        }
    }
}

/// 预检在阻塞池执行；取消可及时反馈调用方，但 actor 仍等待未完成的预检任务。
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

/// 就绪回执只发送一次；调用方已取消时不重放或转移资源。
fn notify(sender: &mut Option<oneshot::Sender<AppResult<()>>>, result: AppResult<()>) {
    if let Some(sender) = sender.take() {
        let _ = sender.send(result);
    }
}
