//! 桌面与无头入口共享的终端录制端口装配。
//!
//! 录制目录是可选运行态能力；目录异常只关闭录制，不把核心终端或 MCP 启动一并失败。
//!
//! @author kongweiguang

use std::{future::Future, pin::Pin, sync::Arc, time::Instant};

use kerminal_application::{
    AppError, AppResult,
    sessions::logging::{
        OutputRecordResult, SessionLogExportRequest, SessionLogRecord, SessionLogRepository,
        SessionLogStartRequest, SessionLogState, SessionOutputRecorder,
    },
};
use kerminal_domain::identity::SessionId;
use kerminal_infrastructure::{session_logs::SessionLogStore, storage::StorageCoordinator};
use tokio_util::sync::CancellationToken;

/// 同时持有录制读写端口与原始输出端口，确保二者始终指向同一个后端。
pub(crate) struct SessionLogRuntime {
    recorder: Arc<dyn SessionOutputRecorder>,
    repository: Arc<dyn SessionLogRepository>,
}

impl SessionLogRuntime {
    /// 优先打开真实目录；失败时仅降级录制能力，并用固定事件码保留脱敏诊断。
    ///
    /// @author kongweiguang
    pub(crate) fn open(storage: StorageCoordinator) -> Self {
        match SessionLogStore::open(storage) {
            Ok(store) => {
                let store = Arc::new(store);
                Self {
                    recorder: store.clone(),
                    repository: store,
                }
            }
            Err(error) => {
                tracing::warn!(
                    event = "SESSION_LOG_STORAGE_UNAVAILABLE",
                    code = error.public_code().as_str(),
                );
                let unavailable = Arc::new(UnavailableSessionLogRepository);
                Self {
                    recorder: unavailable.clone(),
                    repository: unavailable,
                }
            }
        }
    }

    /// 返回给 SessionManager 的原始输出端口；克隆不会创建新的 writer 或目录。
    ///
    /// @author kongweiguang
    pub(crate) fn recorder(&self) -> Arc<dyn SessionOutputRecorder> {
        self.recorder.clone()
    }

    /// 返回给桌面录制用例的读写端口；无头入口不需要该端口。
    ///
    /// @author kongweiguang
    #[allow(dead_code)] // 无头二进制只消费 recorder，桌面二进制消费 repository。
    pub(crate) fn repository(&self) -> Arc<dyn SessionLogRepository> {
        self.repository.clone()
    }

    /// 按原端口回收 writer；不可用后端没有资源，安全无操作不冒充写入成功。
    ///
    /// @author kongweiguang
    pub(crate) async fn shutdown_until(&self, deadline: Instant) -> AppResult<()> {
        self.recorder.shutdown_until(deadline).await
    }
}

/// 录制目录不可用时的轻量端口实现；业务读写明确失败，原始输出生命周期按无资源契约降级。
#[derive(Debug, Default)]
pub(crate) struct UnavailableSessionLogRepository;

/// 构造不含路径、系统错误正文或用户数据的稳定不可用错误。
///
/// @author kongweiguang
fn unavailable<T>() -> AppResult<T> {
    Err(AppError::unsupported(
        "终端录制目录不可用，录制功能暂时不可用",
    ))
}

impl SessionLogRepository for UnavailableSessionLogRepository {
    /// 没有可用目录时拒绝启动录制，绝不返回看似已创建的日志状态。
    fn start<'life0, 'async_trait>(
        &'life0 self,
        _cancellation: CancellationToken,
        _request: SessionLogStartRequest,
    ) -> Pin<Box<dyn Future<Output = AppResult<SessionLogState>> + Send + 'async_trait>>
    where
        'life0: 'async_trait,
        Self: 'async_trait,
    {
        Box::pin(async { unavailable() })
    }

    /// 没有活动 writer 时停止请求也明确报告能力不可用。
    fn stop<'life0, 'async_trait>(
        &'life0 self,
        _cancellation: CancellationToken,
        _session_id: SessionId,
    ) -> Pin<Box<dyn Future<Output = AppResult<SessionLogState>> + Send + 'async_trait>>
    where
        'life0: 'async_trait,
        Self: 'async_trait,
    {
        Box::pin(async { unavailable() })
    }

    /// 状态查询不伪造“未录制”空状态，让调用方识别目录故障。
    fn state<'life0, 'async_trait>(
        &'life0 self,
        _cancellation: CancellationToken,
        _session_id: SessionId,
    ) -> Pin<Box<dyn Future<Output = AppResult<SessionLogState>> + Send + 'async_trait>>
    where
        'life0: 'async_trait,
        Self: 'async_trait,
    {
        Box::pin(async { unavailable() })
    }

    /// 历史列表不可用时返回类型化错误，不伪装成空目录。
    fn list_records<'life0, 'async_trait>(
        &'life0 self,
        _cancellation: CancellationToken,
    ) -> Pin<Box<dyn Future<Output = AppResult<Vec<SessionLogRecord>>> + Send + 'async_trait>>
    where
        'life0: 'async_trait,
        Self: 'async_trait,
    {
        Box::pin(async { unavailable() })
    }

    /// 删除请求不会在不可用后端上报告成功。
    fn delete_record<'life0, 'async_trait>(
        &'life0 self,
        _cancellation: CancellationToken,
        _file_name: String,
    ) -> Pin<Box<dyn Future<Output = AppResult<()>> + Send + 'async_trait>>
    where
        'life0: 'async_trait,
        Self: 'async_trait,
    {
        Box::pin(async { unavailable() })
    }

    /// 导出请求不会创建替代文件或返回虚假记录。
    fn export_snapshot<'life0, 'async_trait>(
        &'life0 self,
        _cancellation: CancellationToken,
        _request: SessionLogExportRequest,
    ) -> Pin<Box<dyn Future<Output = AppResult<SessionLogRecord>> + Send + 'async_trait>>
    where
        'life0: 'async_trait,
        Self: 'async_trait,
    {
        Box::pin(async { unavailable() })
    }
}

impl SessionOutputRecorder for UnavailableSessionLogRepository {
    /// 没有活动录制时按端口契约忽略输出，不阻塞 PTY 读取，也不声称已入队。
    fn try_record_output(
        &self,
        _session_id: &SessionId,
        _sequence: u64,
        _bytes: &[u8],
    ) -> OutputRecordResult {
        OutputRecordResult::Ignored
    }

    /// 后端从未创建 writer，会话关闭只需返回真实的 inactive 状态。
    fn finish_session<'life0, 'life1, 'async_trait>(
        &'life0 self,
        _session_id: &'life1 SessionId,
        _deadline: Instant,
    ) -> Pin<Box<dyn Future<Output = AppResult<SessionLogState>> + Send + 'async_trait>>
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
        Self: 'async_trait,
    {
        Box::pin(async { Ok(SessionLogState::inactive()) })
    }

    /// 不可用后端没有后台任务或文件句柄，关闭时无需等待且不会伪造写入回执。
    fn shutdown_until<'life0, 'async_trait>(
        &'life0 self,
        _deadline: Instant,
    ) -> Pin<Box<dyn Future<Output = AppResult<()>> + Send + 'async_trait>>
    where
        'life0: 'async_trait,
        Self: 'async_trait,
    {
        Box::pin(async { Ok(()) })
    }
}
