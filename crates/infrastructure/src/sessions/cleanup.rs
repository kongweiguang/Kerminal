//! 会话创建/重连取消守卫与待清理资源重试状态机。
//!
//! @author kongweiguang

use super::*;

/// 追踪一个由 manager-owned task 持有的创建流程，调用方 future 被丢弃也不会丢资源 owner。
pub(super) struct PendingCreationGuard {
    pub(super) manager: SessionManager,
    pub(super) cancellation: CancellationToken,
    pub(super) armed: bool,
}

impl PendingCreationGuard {
    /// 成功写入 registry 后解除自动取消，但仍由 Drop 通知 shutdown 创建流程已结束。
    ///
    /// @author kongweiguang
    pub(super) fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for PendingCreationGuard {
    /// Future 中途丢弃时取消未发布连接，并让 close_all 唤醒等待计数器。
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

/// caller future 被 abort 或 drop 时只通知 manager-owned 重启任务取消，不直接丢弃其清理 future。
///
/// @author kongweiguang
pub(super) struct RestartAbandonGuard {
    pub(super) cancellation: CancellationToken,
}

impl Drop for RestartAbandonGuard {
    /// 将调用方生命周期结束转换成可观察取消信号，让后台任务完成当前 transport 收尾后再返回。
    ///
    /// @author kongweiguang
    fn drop(&mut self) {
        self.cancellation.cancel();
    }
}

/// 未发布或重连中的 transport 清理失败时，保存可再次 close/wait 的唯一控制 owner。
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

/// 关闭时可克隆的短期 cleanup 操作；容量 permit 始终留在 map 中直到操作确认成功。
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
    /// 克隆控制引用而不移动 permit，使 timeout 或 shutdown future 被丢弃后 map 仍保留资源 owner。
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

    /// 返回条目的不可伪造身份，防止清理成功后误删并发替换的新 owner。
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
    /// 在同一绝对 deadline 内执行一次真实 close/wait/reader join，不消费 manager 保留的 owner。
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

/// 记录 factory 主失败与资源回收失败，同时保持对外稳定的安全文案。
///
/// @author kongweiguang
#[derive(Debug)]
pub(super) struct OpenCleanupFailure {
    pub(super) primary: AppError,
    pub(super) cleanup: AppError,
}

impl std::fmt::Display for OpenCleanupFailure {
    /// 输出稳定错误码而不展开主机、路径或 provider 错误文本。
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
    /// 保留 factory 原始失败；清理失败也由此类型持有并以安全错误码记录。
    ///
    /// @author kongweiguang
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.primary)
    }
}

/// 将并发清理失败聚合为一个对调用方可见的安全错误。
///
/// @author kongweiguang
#[derive(Debug)]
pub(super) struct PendingCleanupRetryFailure {
    pub(super) pending_count: usize,
    pub(super) first_failure: AppError,
    pub(super) failures: Vec<AppError>,
}

impl std::fmt::Display for PendingCleanupRetryFailure {
    /// 只报告待清理数量与稳定错误码，不拼接动态底层错误文案。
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
    /// 保留首个具体清理错误；其余错误已逐项安全记录到诊断日志。
    ///
    /// @author kongweiguang
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.first_failure)
    }
}

/// 区分自动恢复、手动重连和运行中主动重启，避免放宽既有 reconnect 状态契约。
///
/// @author kongweiguang
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum SessionRecoveryMode {
    AutomaticReconnect,
    ExplicitReconnect,
    ExplicitRestart,
}

impl SessionRecoveryMode {
    /// 用稳定的操作文案区分取消来源，调用方取消后仍由 manager 完成资源收尾。
    ///
    /// @author kongweiguang
    pub(super) fn cancelled_error(self) -> AppError {
        AppError::cancelled(match self {
            Self::AutomaticReconnect => "自动重连已取消",
            Self::ExplicitReconnect => "终端重连已取消",
            Self::ExplicitRestart => "终端重启已取消",
        })
    }

    /// runtime 关闭时拒绝创建替代 transport，并保留现有会话清理 owner。
    ///
    /// @author kongweiguang
    pub(super) fn runtime_closing_error(self) -> AppError {
        AppError::conflict(match self {
            Self::AutomaticReconnect => "终端自动重连期间 runtime 正在关闭",
            Self::ExplicitReconnect => "终端重连期间 runtime 正在关闭",
            Self::ExplicitRestart => "终端重启期间 runtime 正在关闭",
        })
    }

    /// 仅显式 restart 可从 Running 开始；自动与手动 reconnect 继续遵循既有事件门禁。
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

    /// 主动 restart 的 close ACK 已确认资源退役，允许协议没有提供可用退出码。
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
    /// 清理创建阶段的半成品；失败时把控制句柄与容量 slot 留在 manager 内供全局 shutdown 重试。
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

    /// 未发布 transport 清理失败时，把创建 ID guard 转交给 manager cleanup owner。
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

    /// 关闭 factory 未交付的资源；失败时把 owner 与本次 slot 一起登记，等待显式重试或 shutdown。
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

    /// 清理已启动 reader 的未发布 session；失败时保留整个 ManagedSession 与其容量 permit。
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

    /// 清理 owner 登记前先封锁 ID，避免同一 key 在异步 map 写入间隙被重新创建。
    ///
    /// @author kongweiguang
    pub(super) fn mark_pending_cleanup(&self, session_id: &SessionId) {
        self.sessions
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .pending_cleanup
            .insert(session_id.clone());
    }

    /// 仅在 cleanup map 已按 owner identity 移除条目后解除 ID 冲突屏障。
    ///
    /// @author kongweiguang
    pub(super) fn clear_pending_cleanup(&self, session_id: &SessionId) {
        self.sessions
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .pending_cleanup
            .remove(session_id);
    }

    /// 对已有待清理 owner 做一次有界重试；仍失败时保留 owner，不把失败条目从 registry 丢掉。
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

    /// 新建会话前并发重试全部已知 owner 一次；仍未释放的 slot 会阻止新的资源创建。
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
