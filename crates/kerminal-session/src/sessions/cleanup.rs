//! Session creation/reconnect cancel guard and retry state machine for resources to be cleaned up.
//!
//! @author kongweiguang

use super::*;

/// Tracks a creation flow owned by a manager-owned task, so dropping the caller future never loses the resource owner.
pub(super) struct PendingCreationGuard {
    pub(super) manager: SessionManager,
    pub(super) cancellation: CancellationToken,
    pub(super) armed: bool,
}

impl PendingCreationGuard {
    /// After successful writing to the registry, the automatic cancelation is lifted. However, the Drop will still notify that the shutdown process has been completed.
    ///
    /// @author kongweiguang
    pub(super) fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for PendingCreationGuard {
    /// When the Future is discarded midway, the unpublished connections are canceled, and the close_all function wakes up the waiting counter.
    ///
    /// @author kongweiguang
    fn drop(&mut self) {
        if self.armed {
            self.cancellation.cancel();
        }
        self.manager.pending_creates.fetch_sub(1, Ordering::AcqRel);
        self.manager.pending_create_changed.notify_waiters();
    }
}

/// When the caller future is aborted or dropped, only notify the manager-owned restart task of cancellation instead of directly discarding its cleanup future.
///
/// @author kongweiguang
pub(super) struct RestartAbandonGuard {
    pub(super) cancellation: CancellationToken,
}

impl Drop for RestartAbandonGuard {
    /// Convert the end of the caller's lifecycle into an observable cancel signal, allowing the background task to complete the current transport cleanup before returning.
    ///
    /// @author kongweiguang
    fn drop(&mut self) {
        self.cancellation.cancel();
    }
}

/// When the cleanup of a transport that has not been published or is still in the process of reconnecting fails, the only control that can be saved for closing/waiting again is the owner.
pub(super) enum PendingCleanupOwner {
    Transport {
        control: Arc<dyn SessionTransportControl>,
        _slot: Option<OwnedSemaphorePermit>,
        identity: Arc<()>,
        _id_reservation: Option<Arc<SessionIdReservation>>,
    },
    Open {
        owner: Arc<dyn SessionOpenCleanupOwner>,
        _slot: Option<OwnedSemaphorePermit>,
        identity: Arc<()>,
        _id_reservation: Option<Arc<SessionIdReservation>>,
    },
    Session {
        session: Arc<ManagedSession>,
        identity: Arc<()>,
        _id_reservation: Option<Arc<SessionIdReservation>>,
    },
}

/// Short-term cleanup operations that can be cloned when the feature is disabled. The capacity permission remains in the map until the operation is successfully confirmed.
pub(super) struct PendingCleanupAttempt {
    pub(super) identity: Arc<()>,
    pub(super) operation: PendingCleanupOperation,
}

pub(super) enum PendingCleanupOperation {
    Transport(Arc<dyn SessionTransportControl>),
    Open(Arc<dyn SessionOpenCleanupOwner>),
    Session(Arc<ManagedSession>),
}

impl PendingCleanupOwner {
    /// Clones the control reference without moving the permit, so the map retains the resource owner even if the timeout or shutdown future is dropped.
    ///
    /// @author kongweiguang
    pub(super) fn attempt(&self) -> PendingCleanupAttempt {
        match self {
            Self::Transport {
                control, identity, ..
            } => PendingCleanupAttempt {
                identity: Arc::clone(identity),
                operation: PendingCleanupOperation::Transport(Arc::clone(control)),
            },
            Self::Open {
                owner, identity, ..
            } => PendingCleanupAttempt {
                identity: Arc::clone(identity),
                operation: PendingCleanupOperation::Open(Arc::clone(owner)),
            },
            Self::Session {
                session, identity, ..
            } => PendingCleanupAttempt {
                identity: Arc::clone(identity),
                operation: PendingCleanupOperation::Session(Arc::clone(session)),
            },
        }
    }

    /// Return the non-falsifiable identity of the entry, to prevent accidental deletion and replacement of the new owner after the cleanup is completed.
    ///
    /// @author kongweiguang
    pub(super) fn identity(&self) -> &Arc<()> {
        match self {
            Self::Transport { identity, .. }
            | Self::Open { identity, .. }
            | Self::Session { identity, .. } => identity,
        }
    }
}

impl PendingCleanupAttempt {
    /// Performs one real close/wait/reader join within the same absolute deadline without consuming the owner reserved by the manager.
    ///
    /// @author kongweiguang
    pub(super) async fn cleanup(self, deadline: Instant) -> AppResult<()> {
        match self.operation {
            PendingCleanupOperation::Transport(control) => {
                close_unpublished_transport(&control, deadline).await
            }
            PendingCleanupOperation::Open(owner) => owner.close_until(deadline).await,
            PendingCleanupOperation::Session(session) => {
                close_managed_session(session, deadline, None, None)
                    .await
                    .map(|_| ())
            }
        }
    }
}

/// Record the main failures of the factory and the failure to reclaim resources, while maintaining stable and secure messaging for external stakeholders.
///
/// @author kongweiguang
#[derive(Debug)]
pub(super) struct OpenCleanupFailure {
    pub(super) primary: AppError,
    pub(super) cleanup: AppError,
}

impl std::fmt::Display for OpenCleanupFailure {
    /// Output a stable error code instead of expanding on the details of the host, path, or provider-related errors.
    ///
    /// @author kongweiguang
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "open={}; cleanup={}",
            self.primary.public_code().as_str(),
            self.cleanup.public_code().as_str()
        )
    }
}

impl std::error::Error for OpenCleanupFailure {
    /// The original failure is still retained as a “factory error”; cleanup failures are also recorded as such, using safe error codes.
    ///
    /// @author kongweiguang
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.primary)
    }
}

/// Concatenate all failed concurrent cleanup operations into a single security error that can be reported to the caller.
///
/// @author kongweiguang
#[derive(Debug)]
pub(super) struct PendingCleanupRetryFailure {
    pub(super) pending_count: usize,
    pub(super) first_failure: AppError,
    pub(super) failures: Vec<AppError>,
}

impl std::fmt::Display for PendingCleanupRetryFailure {
    /// Only report the number of items that need to be cleaned up, along with stable error codes. Do not combine information about dynamic underlying errors in the report.
    ///
    /// @author kongweiguang
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "{} pending cleanup owner(s); first failure={}; additional failures={}",
            self.pending_count,
            self.first_failure.public_code().as_str(),
            self.failures.len()
        )
    }
}

impl std::error::Error for PendingCleanupRetryFailure {
    /// Only the first specific error was retained; all other errors have been safely recorded in the diagnostic logs.
    ///
    /// @author kongweiguang
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.first_failure)
    }
}

/// It is necessary to distinguish between automatic recovery, manual reconnection, and active restart during operation, to avoid relaxing the existing contract regarding reconnect states.
///
/// @author kongweiguang
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum SessionRecoveryMode {
    AutomaticReconnect,
    ExplicitReconnect,
    ExplicitRestart,
}

impl SessionRecoveryMode {
    /// Use stable operation descriptions to distinguish between cancel sources. After the caller cancels, the resource cleanup is still handled by the manager.
    ///
    /// @author kongweiguang
    pub(super) fn cancelled_error(self) -> AppError {
        AppError::cancelled(match self {
            Self::AutomaticReconnect => "自动重连已取消",
            Self::ExplicitReconnect => "终端重连已取消",
            Self::ExplicitRestart => "终端重启已取消",
        })
    }

    /// When the runtime is disabled, creating an alternative transport is refused, and the existing session is retained to clean up the owner.
    ///
    /// @author kongweiguang
    pub(super) fn runtime_closing_error(self) -> AppError {
        AppError::conflict(match self {
            Self::AutomaticReconnect => "终端自动重连期间 runtime 正在关闭",
            Self::ExplicitReconnect => "终端重连期间 runtime 正在关闭",
            Self::ExplicitRestart => "终端重启期间 runtime 正在关闭",
        })
    }

    /// Only explicit restarts can start from the “Running” state; automatic and manual reconnections continue to follow the existing event-based gatekeeping mechanism.
    ///
    /// @author kongweiguang
    pub(super) fn started_event(self) -> SessionLifecycleEvent {
        match self {
            Self::ExplicitRestart => SessionLifecycleEvent::RestartStarted,
            Self::AutomaticReconnect | Self::ExplicitReconnect => {
                SessionLifecycleEvent::ReconnectStarted
            }
        }
    }

    /// The actively restarted close command has confirmed the decommissioning of the resource. The protocol does not provide an available exit code in this case.
    ///
    /// @author kongweiguang
    pub(super) fn accepts_unknown_exit_status(self, previous: SessionLifecycle) -> bool {
        self == Self::ExplicitRestart
            || matches!(
                previous,
                SessionLifecycle::Exited | SessionLifecycle::Failed
            )
    }
}

impl SessionManager {
    /// Clean up the semi-finished products from the creation phase; if there are failures, keep the control handle and capacity slots within the manager for global shutdown retries.
    ///
    /// @author kongweiguang
    pub(super) async fn cleanup_unpublished_transport(
        &self,
        session_id: SessionId,
        control: Arc<dyn SessionTransportControl>,
        slot: Option<OwnedSemaphorePermit>,
        primary: AppError,
    ) -> AppError {
        self.cleanup_unpublished_transport_with_reservation(
            session_id, control, slot, primary, None,
        )
        .await
    }

    /// When unpublished transport cleanup fails, transfers the creation ID guard to the manager cleanup owner.
    ///
    /// @author kongweiguang
    pub(super) async fn cleanup_unpublished_transport_with_reservation(
        &self,
        session_id: SessionId,
        control: Arc<dyn SessionTransportControl>,
        slot: Option<OwnedSemaphorePermit>,
        primary: AppError,
        reservation: Option<Arc<SessionIdReservation>>,
    ) -> AppError {
        let deadline = Instant::now() + self.config.close_wait;
        match close_unpublished_transport(&control, deadline).await {
            Ok(()) => primary,
            Err(cleanup) => {
                tracing::error!(session_id = %session_id, error = %cleanup, "unpublished terminal transport cleanup remains pending");
                self.mark_pending_cleanup(&session_id);
                self.pending_cleanup.lock().await.insert(
                    session_id,
                    PendingCleanupOwner::Transport {
                        control,
                        _slot: slot,
                        identity: Arc::new(()),
                        _id_reservation: reservation,
                    },
                );
                AppError::infrastructure_with_source(
                    "终端操作失败，资源仍由 runtime 回收",
                    SessionCleanupPending {
                        primary_code: primary.public_code(),
                        cleanup_code: cleanup.public_code(),
                    },
                )
            }
        }
    }

    /// Closes resources the factory never delivered; on failure the owner is registered together with this slot, awaiting explicit retry or shutdown.
    ///
    /// @author kongweiguang
    pub(super) async fn cleanup_failed_open(
        &self,
        session_id: SessionId,
        open_error: SessionTransportOpenError,
        slot: Option<OwnedSemaphorePermit>,
        cancellation_error: Option<AppError>,
        reservation: Option<Arc<SessionIdReservation>>,
    ) -> AppError {
        let (provider_error, cleanup_owner) = open_error.into_parts();
        let primary = cancellation_error
            .map(|error| error.with_source(provider_error.clone()))
            .unwrap_or(provider_error);
        let Some(owner) = cleanup_owner else {
            return primary;
        };

        let deadline = Instant::now() + self.config.close_wait;
        let cleanup_result = tokio::time::timeout_at(deadline, owner.close_until(deadline)).await;
        let cleanup_error = match cleanup_result {
            Ok(Ok(())) => return primary,
            Ok(Err(error)) => error,
            Err(_) => AppError::timeout("回收终端 provider 未交付资源"),
        };
        tracing::error!(session_id = %session_id, error = %cleanup_error, "failed-open resource cleanup remains pending");
        self.mark_pending_cleanup(&session_id);
        self.pending_cleanup.lock().await.insert(
            session_id,
            PendingCleanupOwner::Open {
                owner,
                _slot: slot,
                identity: Arc::new(()),
                _id_reservation: reservation,
            },
        );
        AppError::infrastructure_with_source(
            "终端会话创建失败，资源仍由 runtime 回收",
            OpenCleanupFailure {
                primary,
                cleanup: cleanup_error,
            },
        )
    }

    /// Cleans up the unpublished session whose reader has started; on failure the whole ManagedSession and its capacity permit are retained.
    ///
    /// @author kongweiguang
    pub(super) async fn cleanup_unpublished_session(
        &self,
        session: Arc<ManagedSession>,
        primary: AppError,
        reservation: Option<Arc<SessionIdReservation>>,
    ) -> AppError {
        let session_id = session.session_id.clone();
        let deadline = Instant::now() + self.config.close_wait;
        match close_managed_session(Arc::clone(&session), deadline, None, None).await {
            Ok(_) => primary,
            Err(cleanup) => {
                tracing::error!(session_id = %session_id, error = %cleanup, "unpublished terminal session cleanup remains pending");
                self.mark_pending_cleanup(&session_id);
                self.pending_cleanup.lock().await.insert(
                    session_id,
                    PendingCleanupOwner::Session {
                        session,
                        identity: Arc::new(()),
                        _id_reservation: reservation,
                    },
                );
                AppError::infrastructure_with_source(
                    "终端操作失败，资源仍由 runtime 回收",
                    SessionCleanupPending {
                        primary_code: primary.public_code(),
                        cleanup_code: cleanup.public_code(),
                    },
                )
            }
        }
    }

    /// Before clearing the owner's records, it is necessary to lock the ID temporarily, to prevent the same key from being recreated during asynchronous map writes.
    ///
    /// @author kongweiguang
    pub(super) fn mark_pending_cleanup(&self, session_id: &SessionId) {
        self.sessions
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .pending_cleanup
            .insert(session_id.clone());
    }

    /// The ID conflict barrier is only removed after the entries on the cleanup map have been deleted using the owner’s identity.
    ///
    /// @author kongweiguang
    pub(super) fn clear_pending_cleanup(&self, session_id: &SessionId) {
        self.sessions
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .pending_cleanup
            .remove(session_id);
    }

    /// Perform a limited number of retries on those owners whose entries need to be cleaned up. If the attempts still fail, the failed entries will be retained in the registry, rather than being removed altogether.
    ///
    /// @author kongweiguang
    pub(super) async fn retry_pending_cleanup(
        &self,
        session_id: &SessionId,
        deadline: Instant,
    ) -> AppResult<()> {
        let _gate = tokio::time::timeout_at(deadline, self.pending_cleanup_gate.lock())
            .await
            .map_err(|_| AppError::timeout("等待终端待清理资源锁"))?;
        let attempt = self
            .pending_cleanup
            .lock()
            .await
            .get(session_id)
            .map(PendingCleanupOwner::attempt);
        let Some(attempt) = attempt else {
            return Ok(());
        };
        let identity = Arc::clone(&attempt.identity);
        match attempt.cleanup(deadline).await {
            Ok(()) => {
                let mut pending = self.pending_cleanup.lock().await;
                let removed = if pending
                    .get(session_id)
                    .is_some_and(|owner| Arc::ptr_eq(owner.identity(), &identity))
                {
                    pending.remove(session_id);
                    true
                } else {
                    false
                };
                drop(pending);
                if removed {
                    self.clear_pending_cleanup(session_id);
                }
                Ok(())
            }
            Err(error) => Err(AppError::infrastructure_with_source(
                "终端资源仍在回收，请在 shutdown 重试",
                SessionCleanupPending {
                    primary_code: AppError::infrastructure("终端操作等待清理").public_code(),
                    cleanup_code: error.public_code(),
                },
            )),
        }
    }

    /// Before creating a new session, all known owners are retried once. Slots that have not been released will prevent the creation of new resources.
    ///
    /// @author kongweiguang
    pub(super) async fn retry_all_pending_cleanup(&self, deadline: Instant) -> AppResult<()> {
        let _gate = tokio::time::timeout_at(deadline, self.pending_cleanup_gate.lock())
            .await
            .map_err(|_| AppError::timeout("等待终端待清理资源锁"))?;
        let attempts = self
            .pending_cleanup
            .lock()
            .await
            .iter()
            .map(|(session_id, owner)| (session_id.clone(), owner.attempt()))
            .collect::<Vec<_>>();
        if attempts.is_empty() {
            return Ok(());
        }

        let mut cleanups = tokio::task::JoinSet::new();
        for (session_id, attempt) in attempts {
            cleanups.spawn(async move {
                let identity = Arc::clone(&attempt.identity);
                (session_id, identity, attempt.cleanup(deadline).await)
            });
        }

        let mut failures = Vec::new();
        while !cleanups.is_empty() {
            let joined = tokio::time::timeout_at(deadline, cleanups.join_next()).await;
            match joined {
                Ok(Some(Ok((session_id, identity, Ok(()))))) => {
                    let mut pending = self.pending_cleanup.lock().await;
                    let removed = if pending
                        .get(&session_id)
                        .is_some_and(|owner| Arc::ptr_eq(owner.identity(), &identity))
                    {
                        pending.remove(&session_id);
                        true
                    } else {
                        false
                    };
                    drop(pending);
                    if removed {
                        self.clear_pending_cleanup(&session_id);
                    }
                }
                Ok(Some(Ok((session_id, _identity, Err(error))))) => {
                    tracing::error!(session_id = %session_id, error = %error, "pending terminal cleanup retry failed before create");
                    failures.push(error);
                }
                Ok(Some(Err(error))) => {
                    tracing::error!(error = %error, "pending terminal cleanup retry task failed before create");
                    failures.push(AppError::infrastructure_with_source(
                        "终端待清理任务失败",
                        error,
                    ));
                }
                Ok(None) => break,
                Err(_) => {
                    cleanups.abort_all();
                    while cleanups.join_next().await.is_some() {}
                    failures.push(AppError::timeout("创建前回收待清理终端资源"));
                    break;
                }
            }
        }

        if failures.is_empty() {
            return Ok(());
        }
        let pending_count = self.pending_cleanup.lock().await.len();
        tracing::error!(
            pending_count,
            "terminal create blocked by pending cleanup owners"
        );
        let first_failure = failures.remove(0);
        Err(AppError::infrastructure_with_source(
            "终端仍有资源待回收，本次创建未开始",
            PendingCleanupRetryFailure {
                pending_count,
                failures,
                first_failure,
            },
        ))
    }
}
