//! Terminal recording port assembly shared by desktop and headless entries.
//!
//! The recording directory is an optional runtime capability; directory anomalies only disable recording without failing core terminal or MCP startup.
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
use kerminal_session::session_logs::SessionLogStore;
use kerminal_storage::storage::StorageCoordinator;
use tokio_util::sync::CancellationToken;

/// Hold both the recording read/write port and the raw output port so both always point to the same backend.
pub(crate) struct SessionLogRuntime {
    recorder: Arc<dyn SessionOutputRecorder>,
    repository: Arc<dyn SessionLogRepository>,
}

impl SessionLogRuntime {
    /// Prefer opening the real directory; on failure only degrade recording capability and keep sanitized diagnostics via fixed event codes.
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

    /// Raw output port returned to SessionManager; cloning creates no new writer or directory.
    ///
    /// @author kongweiguang
    pub(crate) fn recorder(&self) -> Arc<dyn SessionOutputRecorder> {
        self.recorder.clone()
    }

    /// Read/write port returned to desktop recording use cases; headless entries do not need it.
    ///
    /// @author kongweiguang
    pub(crate) fn repository(&self) -> Arc<dyn SessionLogRepository> {
        self.repository.clone()
    }

    /// Reclaim the writer through the original port; an unavailable backend has no resources and safely no-ops without faking write success.
    ///
    /// @author kongweiguang
    pub(crate) async fn shutdown_until(&self, deadline: Instant) -> AppResult<()> {
        self.recorder.shutdown_until(deadline).await
    }
}

/// Lightweight port implementation when the recording directory is unavailable; business read/write explicitly fails, and raw output lifecycle degrades per the no-resource contract.
#[derive(Debug, Default)]
pub(crate) struct UnavailableSessionLogRepository;

/// Build stable unavailable errors containing no paths, system error text, or user data.
///
/// @author kongweiguang
fn unavailable<T>() -> AppResult<T> {
    Err(AppError::unsupported(
        "终端录制目录不可用，录制功能暂时不可用",
    ))
}

impl SessionLogRepository for UnavailableSessionLogRepository {
    /// Refuse to start recording without a usable directory; never return a log state that looks created.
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

    /// With no active writer, stop requests also explicitly report capability unavailable.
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

    /// Status queries do not fake an empty "not recording" state so callers can detect directory failures.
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

    /// Return typed errors when the history list is unavailable instead of disguising an empty directory.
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

    /// Delete requests never report success on an unavailable backend.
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

    /// Export requests create no substitute file and return no fake record.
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
    /// With no active recording, ignore output per the port contract without blocking PTY reads or claiming it was enqueued.
    fn try_record_output(
        &self,
        _session_id: &SessionId,
        _sequence: u64,
        _bytes: &[u8],
    ) -> OutputRecordResult {
        OutputRecordResult::Ignored
    }

    /// The backend never created a writer, so session close only returns the true inactive state.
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

    /// An unavailable backend has no background tasks or file handles; close needs no waiting and never fakes write receipts.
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
