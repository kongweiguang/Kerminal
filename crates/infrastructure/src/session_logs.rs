//! 原始 session 输出的脱敏日志 adapter。
//!
//! @author kongweiguang

use std::{
    collections::{HashMap, VecDeque},
    fs::{self, File, OpenOptions},
    io::{self, BufRead, BufReader, Read, Write},
    path::{Path, PathBuf},
    sync::{
        Arc, Condvar, Mutex, OnceLock,
        atomic::{AtomicU64, Ordering},
        mpsc::{self, Receiver, SyncSender, TrySendError},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use async_trait::async_trait;
use kerminal_application::{
    AppError, AppResult,
    sessions::logging::{
        AsciicastEvent, AsciicastHeader, AsciicastRecording, OutputRecordResult,
        SessionLogExportRequest, SessionLogFailureReason, SessionLogFormat, SessionLogRecord,
        SessionLogRepository, SessionLogStartRequest, SessionLogState, SessionOutputRecorder,
        redact_terminal_text,
    },
};
use kerminal_domain::identity::SessionId;
use tokio::task;
use tokio_util::sync::CancellationToken;
use zeroize::Zeroizing;

use crate::storage::StorageCoordinator;

const DEFAULT_QUEUE_CAPACITY: usize = 128;
const MAX_QUEUE_CAPACITY: usize = 1_024;
const MAX_OUTPUT_CHUNK_BYTES: usize = 64 * 1024;
const MAX_ACTIVE_RECORDINGS: usize = 64;
const MAX_REDACTION_BUFFER_BYTES: usize = 64 * 1024;
const MAX_PENDING_OUTPUT_FRAGMENTS: usize = 4_096;
const COMPLETED_STATE_LIMIT: usize = 128;
const STOP_TIMEOUT: Duration = Duration::from_secs(30);
const LOG_RELATIVE_PATH: &str = "logs/sessions";

/// 单次 PTY read 只复制到有界队列；磁盘写入始终由专属阻塞线程完成。
enum WriterMessage {
    Output {
        sequence: u64,
        elapsed: Duration,
        bytes: Zeroizing<Vec<u8>>,
    },
}

/// 同步 reader 与后台 writer 共享的轻量状态；正文不进入诊断字段。
struct RecordingControl {
    state: SessionLogState,
    next_sequence: Option<u64>,
    sender: Option<SyncSender<WriterMessage>>,
}

/// 每条录制占用一个 bounded queue 和 writer thread，避免磁盘延迟阻塞 PTY reader。
struct Recording {
    recording_id: u64,
    clock: Option<Instant>,
    control: Mutex<RecordingControl>,
    worker: Mutex<Option<JoinHandle<()>>>,
    finished: (Mutex<bool>, Condvar),
}

/// writer 线程退出守卫；即使发生 panic 也能唤醒等待关闭的调用方，替代轮询 sleep。
struct WriterFinishGuard(Arc<Recording>);

impl Drop for WriterFinishGuard {
    /// 退出时原子置位完成标记并广播，确保 `finish_recording` 不因异常退出而超时挂起。
    ///
    /// @author kongweiguang
    fn drop(&mut self) {
        let mut done = self
            .0
            .finished
            .0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *done = true;
        drop(done);
        self.0.finished.1.notify_all();
    }
}

/// 保存一次录制的不可变完成快照，并用内部 generation 阻止旧完成覆盖新录制。
struct CompletedState {
    recording_id: u64,
    state: SessionLogState,
}

/// 按完成顺序有界保留终态；超过容量时淘汰最早完成的 session。
#[derive(Default)]
struct CompletedStates {
    states: HashMap<SessionId, CompletedState>,
    order: VecDeque<(SessionId, u64)>,
}

/// 同一用户数据根下的 session 日志集合与并发边界。
struct SessionLogInner {
    log_root: PathBuf,
    queue_capacity: usize,
    next_recording_id: AtomicU64,
    recordings: Mutex<HashMap<SessionId, Arc<Recording>>>,
    completed_states: Mutex<CompletedStates>,
    operation_lock: Mutex<()>,
}

impl CompletedStates {
    /// 只接受不旧于现有 generation 的完成快照，并按 FIFO 完成顺序限制缓存大小。
    fn remember(&mut self, session_id: SessionId, recording_id: u64, state: SessionLogState) {
        if self
            .states
            .get(&session_id)
            .is_some_and(|existing| existing.recording_id > recording_id)
        {
            return;
        }
        self.order.retain(|(existing, _)| existing != &session_id);
        self.order.push_back((session_id.clone(), recording_id));
        self.states.insert(
            session_id,
            CompletedState {
                recording_id,
                state,
            },
        );
        while self.order.len() > COMPLETED_STATE_LIMIT {
            if let Some((expired, expired_id)) = self.order.pop_front()
                && self
                    .states
                    .get(&expired)
                    .is_some_and(|existing| existing.recording_id == expired_id)
            {
                self.states.remove(&expired);
            }
        }
    }

    /// 按 session 返回最近一次完成快照，不把内部 generation 暴露给应用或 MCP。
    fn get(&self, session_id: &SessionId) -> Option<SessionLogState> {
        self.states
            .get(session_id)
            .map(|completed| completed.state.clone())
    }

    /// 成功发布新录制后移除同 session 的旧终态与 FIFO 索引。
    fn remove(&mut self, session_id: &SessionId) {
        self.states.remove(session_id);
        self.order.retain(|(existing, _)| existing != session_id);
    }

    /// 文件删除后清理指向同一路径的已完成终态缓存，避免 UI 回读到已删路径。
    ///
    /// @author kongweiguang
    fn remove_by_path(&mut self, target_path: &Path) {
        let removed_sessions = self
            .states
            .iter()
            .filter(|(_, completed)| {
                completed
                    .state
                    .path
                    .as_deref()
                    .is_some_and(|path| Path::new(path) == target_path)
            })
            .map(|(session_id, _)| session_id.clone())
            .collect::<Vec<_>>();
        for session_id in removed_sessions {
            self.remove(&session_id);
        }
    }
}

/// 可同时装配为 MCP 日志用例 repository 与 SessionManager 原始输出 recorder。
#[derive(Clone)]
pub struct SessionLogStore {
    inner: Arc<SessionLogInner>,
}

impl SessionLogStore {
    /// 使用统一配置根创建 logs/sessions，并将队列容量限制在有界范围内。
    pub fn open(storage: StorageCoordinator) -> AppResult<Self> {
        Self::with_queue_capacity(storage, DEFAULT_QUEUE_CAPACITY)
    }

    /// 允许测试与桌面装配调整队列上限，但拒绝零容量和无界队列。
    pub fn with_queue_capacity(
        storage: StorageCoordinator,
        queue_capacity: usize,
    ) -> AppResult<Self> {
        let root = storage.root();
        fs::create_dir_all(root).map_err(|source| {
            AppError::infrastructure_with_source("准备终端日志目录失败", source)
        })?;
        let log_root = root.join(LOG_RELATIVE_PATH);
        ensure_directory_tree(root, &log_root).map_err(|source| {
            AppError::infrastructure_with_source("准备终端日志目录失败", source)
        })?;
        Ok(Self {
            inner: Arc::new(SessionLogInner {
                log_root,
                queue_capacity: queue_capacity.clamp(1, MAX_QUEUE_CAPACITY),
                next_recording_id: AtomicU64::new(1),
                recordings: Mutex::new(HashMap::new()),
                completed_states: Mutex::new(CompletedStates::default()),
                operation_lock: Mutex::new(()),
            }),
        })
    }

    /// 先创建并持久化对应格式的头部，再发布 recorder，保证回执始终指向可读的文件。
    fn start_sync(
        &self,
        cancellation: CancellationToken,
        request: SessionLogStartRequest,
    ) -> AppResult<SessionLogState> {
        if cancellation.is_cancelled() {
            return Err(AppError::cancelled("启动终端日志已取消"));
        }
        let _operation = self
            .inner
            .operation_lock
            .lock()
            .map_err(|_| AppError::infrastructure("终端日志状态锁不可用"))?;

        if let Some(existing) = self.recording(&request.session_id)? {
            let state = recording_state(&existing)?;
            if state.active {
                return Ok(state);
            }
            self.remove_and_finish(&request.session_id, Instant::now() + STOP_TIMEOUT)?;
        }
        if cancellation.is_cancelled() {
            return Err(AppError::cancelled("启动终端日志已取消"));
        }
        let active_count = self
            .inner
            .recordings
            .lock()
            .map_err(|_| AppError::infrastructure("终端日志状态锁不可用"))?
            .len();
        if active_count >= MAX_ACTIVE_RECORDINGS {
            return Err(AppError::conflict("同时录制的终端日志数量已达上限"));
        }

        let recording_id = self.reserve_recording_id()?;
        let started_at = unix_timestamp();
        let clock = (request.format == SessionLogFormat::AsciicastV2).then(Instant::now);
        let path =
            create_log_file(&self.inner.log_root, &request, &started_at).map_err(|source| {
                AppError::infrastructure_with_source("创建终端日志文件失败", source)
            })?;
        if cancellation.is_cancelled() {
            let _ = fs::remove_file(&path);
            return Err(AppError::cancelled("启动终端日志已取消"));
        }

        let file = OpenOptions::new()
            .append(true)
            .open(&path)
            .map_err(|source| {
                let _ = fs::remove_file(&path);
                AppError::infrastructure_with_source("打开终端日志文件失败", source)
            })?;
        let (sender, receiver) = mpsc::sync_channel(self.inner.queue_capacity);
        let bytes_written = match fs::metadata(&path) {
            Ok(metadata) => metadata.len(),
            Err(source) => {
                drop(file);
                let _ = fs::remove_file(&path);
                return Err(AppError::infrastructure_with_source(
                    "读取终端日志状态失败",
                    source,
                ));
            }
        };
        let initial_state = SessionLogState {
            active: true,
            path: Some(path.to_string_lossy().into_owned()),
            started_at: Some(started_at),
            bytes_written,
            format: request.format,
            truncated: false,
            first_missing_sequence: None,
            failure_reason: None,
        };
        let recording = Arc::new(Recording {
            recording_id,
            clock,
            control: Mutex::new(RecordingControl {
                state: initial_state.clone(),
                next_sequence: None,
                sender: Some(sender),
            }),
            worker: Mutex::new(None),
            finished: (Mutex::new(false), Condvar::new()),
        });
        let mut recordings = self
            .inner
            .recordings
            .lock()
            .map_err(|_| AppError::infrastructure("终端日志状态锁不可用"))?;
        let mut completed = self
            .inner
            .completed_states
            .lock()
            .map_err(|_| AppError::infrastructure("终端日志状态锁不可用"))?;
        let writer_recording = Arc::clone(&recording);
        let format = request.format;
        let worker = thread::Builder::new()
            .name("kerminal-session-log".to_owned())
            .spawn(move || run_writer(file, receiver, writer_recording, format))
            .map_err(|source| {
                let _ = fs::remove_file(&path);
                AppError::infrastructure_with_source("启动终端日志 writer 失败", source)
            })?;
        *recording
            .worker
            .lock()
            .map_err(|_| AppError::infrastructure("终端日志 writer 状态锁不可用"))? = Some(worker);

        completed.remove(&request.session_id);
        recordings.insert(request.session_id.clone(), recording);
        Ok(initial_state)
    }

    /// 在有界队列内保持输出顺序，并在入队时取单调时间以排除 writer 调度延迟。
    fn record_output(
        &self,
        session_id: &SessionId,
        sequence: u64,
        bytes: &[u8],
    ) -> OutputRecordResult {
        if bytes.is_empty() {
            return OutputRecordResult::Ignored;
        }
        let recording = match self.recording(session_id) {
            Ok(Some(recording)) => recording,
            Ok(None) => return OutputRecordResult::Ignored,
            Err(_) => {
                return OutputRecordResult::Failed {
                    first_missing_sequence: sequence,
                    reason: SessionLogFailureReason::WriterStopped,
                };
            }
        };
        let Ok(mut control) = recording.control.lock() else {
            return OutputRecordResult::Failed {
                first_missing_sequence: sequence,
                reason: SessionLogFailureReason::WriterStopped,
            };
        };
        if !control.state.active {
            return match control.state.failure_reason {
                Some(reason) => OutputRecordResult::Failed {
                    first_missing_sequence: control
                        .state
                        .first_missing_sequence
                        .unwrap_or(sequence),
                    reason,
                },
                None => OutputRecordResult::Ignored,
            };
        }
        if bytes.len() > MAX_OUTPUT_CHUNK_BYTES {
            fail_recording(
                &mut control,
                sequence,
                SessionLogFailureReason::RedactionSafetyLimit,
            );
            return OutputRecordResult::Failed {
                first_missing_sequence: sequence,
                reason: SessionLogFailureReason::RedactionSafetyLimit,
            };
        }
        let expected = *control.next_sequence.get_or_insert(sequence);
        if sequence != expected {
            fail_recording(&mut control, expected, SessionLogFailureReason::SequenceGap);
            return OutputRecordResult::Failed {
                first_missing_sequence: expected,
                reason: SessionLogFailureReason::SequenceGap,
            };
        }
        let Some(next_sequence) = sequence.checked_add(1) else {
            fail_recording(&mut control, sequence, SessionLogFailureReason::SequenceGap);
            return OutputRecordResult::Failed {
                first_missing_sequence: sequence,
                reason: SessionLogFailureReason::SequenceGap,
            };
        };
        let message = WriterMessage::Output {
            sequence,
            elapsed: recording
                .clock
                .map_or(Duration::ZERO, |clock| clock.elapsed()),
            bytes: Zeroizing::new(bytes.to_vec()),
        };
        let Some(sender) = control.sender.as_ref().cloned() else {
            fail_recording(
                &mut control,
                sequence,
                SessionLogFailureReason::WriterStopped,
            );
            return OutputRecordResult::Failed {
                first_missing_sequence: sequence,
                reason: SessionLogFailureReason::WriterStopped,
            };
        };
        match sender.try_send(message) {
            Ok(()) => {
                control.next_sequence = Some(next_sequence);
                OutputRecordResult::Queued
            }
            Err(TrySendError::Full(_)) => {
                fail_recording(&mut control, sequence, SessionLogFailureReason::QueueFull);
                OutputRecordResult::Failed {
                    first_missing_sequence: sequence,
                    reason: SessionLogFailureReason::QueueFull,
                }
            }
            Err(TrySendError::Disconnected(_)) => {
                fail_recording(
                    &mut control,
                    sequence,
                    SessionLogFailureReason::WriterStopped,
                );
                OutputRecordResult::Failed {
                    first_missing_sequence: sequence,
                    reason: SessionLogFailureReason::WriterStopped,
                }
            }
        }
    }

    /// 完成并 join 后才从活动表移除；传播 finish 错误可保留原记录供后续重试收尾。
    /// 发布终态仍放在成功完成之后，避免失败被误记为已收尾。
    ///
    /// @author kongweiguang
    fn remove_and_finish(
        &self,
        session_id: &SessionId,
        deadline: Instant,
    ) -> AppResult<Option<SessionLogState>> {
        let recording = self.recording(session_id)?;
        let Some(recording) = recording else {
            return Ok(None);
        };
        let state = finish_recording(&recording, deadline)?;
        self.publish_completed_state(session_id, &recording, state.clone())?;
        Ok(Some(state))
    }

    /// 只有仍占据当前 session 槽位的同一 generation 才能发布终态并退出活动表。
    fn publish_completed_state(
        &self,
        session_id: &SessionId,
        recording: &Arc<Recording>,
        state: SessionLogState,
    ) -> AppResult<()> {
        let mut recordings = self
            .inner
            .recordings
            .lock()
            .map_err(|_| AppError::infrastructure("终端日志状态锁不可用"))?;
        let is_current = recordings.get(session_id).is_some_and(|current| {
            current.recording_id == recording.recording_id && Arc::ptr_eq(current, recording)
        });
        if !is_current {
            return Ok(());
        }
        let mut completed = self
            .inner
            .completed_states
            .lock()
            .map_err(|_| AppError::infrastructure("终端日志状态锁不可用"))?;
        completed.remember(session_id.clone(), recording.recording_id, state);
        recordings.remove(session_id);
        Ok(())
    }

    /// 为成功构造的录制分配进程内 generation，溢出时 fail closed 而不复用旧 ID。
    fn reserve_recording_id(&self) -> AppResult<u64> {
        self.inner
            .next_recording_id
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |current| {
                current.checked_add(1)
            })
            .map_err(|_| AppError::infrastructure("终端日志录制标识已耗尽"))
    }

    /// 读取 recorder handle；锁只保护 map 查找，不覆盖慢速 writer 生命周期。
    fn recording(&self, session_id: &SessionId) -> AppResult<Option<Arc<Recording>>> {
        self.inner
            .recordings
            .lock()
            .map(|recordings| recordings.get(session_id).cloned())
            .map_err(|_| AppError::infrastructure("终端日志状态锁不可用"))
    }

    /// 查询最近成功或失败的终态；没有历史记录时由调用方返回 legacy inactive。
    fn completed_state(&self, session_id: &SessionId) -> AppResult<Option<SessionLogState>> {
        self.inner
            .completed_states
            .lock()
            .map(|completed| completed.get(session_id))
            .map_err(|_| AppError::infrastructure("终端日志状态锁不可用"))
    }

    /// 关闭指定录制并回传最后状态；MCP stop 会把截断转成明确 IO 错误。
    fn stop_sync(
        &self,
        cancellation: CancellationToken,
        session_id: SessionId,
        deadline: Instant,
        report_truncation: bool,
    ) -> AppResult<SessionLogState> {
        if cancellation.is_cancelled() {
            return Err(AppError::cancelled("停止终端日志已取消"));
        }
        let _operation = self
            .inner
            .operation_lock
            .lock()
            .map_err(|_| AppError::infrastructure("终端日志状态锁不可用"))?;
        let state = match self.remove_and_finish(&session_id, deadline)? {
            Some(state) => state,
            None => self
                .completed_state(&session_id)?
                .unwrap_or_else(SessionLogState::inactive),
        };
        if report_truncation && state.truncated {
            return Err(AppError::infrastructure("终端日志写入失败，日志内容已截断"));
        }
        Ok(state)
    }

    /// 先关闭所有队列入口再逐个 join，单个 writer 超时不能令其它 writer 被跳过。
    fn shutdown_sync(&self, deadline: Instant) -> AppResult<()> {
        let _operation = self
            .inner
            .operation_lock
            .lock()
            .map_err(|_| AppError::infrastructure("终端日志状态锁不可用"))?;
        let recordings = self
            .inner
            .recordings
            .lock()
            .map_err(|_| AppError::infrastructure("终端日志状态锁不可用"))?
            .iter()
            .map(|(session_id, recording)| (session_id.clone(), Arc::clone(recording)))
            .collect::<Vec<_>>();

        let mut first_error = None;
        for (_, recording) in &recordings {
            if let Err(error) = close_recording_sender(recording) {
                first_error.get_or_insert(error);
            }
        }
        for (session_id, _) in recordings {
            if let Err(error) = self.remove_and_finish(&session_id, deadline) {
                first_error.get_or_insert(error);
            }
        }
        if let Some(error) = first_error {
            return Err(error);
        }
        Ok(())
    }
}

#[async_trait]
impl SessionLogRepository for SessionLogStore {
    /// 创建一份只从 start 之后收取的新输出日志；取消发生在发布状态前才中止创建。
    async fn start(
        &self,
        cancellation: CancellationToken,
        request: SessionLogStartRequest,
    ) -> AppResult<SessionLogState> {
        if cancellation.is_cancelled() {
            return Err(AppError::cancelled("启动终端日志已取消"));
        }
        let store = self.clone();
        task::spawn_blocking(move || store.start_sync(cancellation, request))
            .await
            .map_err(|source| {
                AppError::infrastructure_with_source("启动终端日志任务失败", source)
            })?
    }

    /// 排空队列后停止日志；启动关闭阶段后会完成 flush，不因后续取消伪报未提交。
    async fn stop(
        &self,
        cancellation: CancellationToken,
        session_id: SessionId,
    ) -> AppResult<SessionLogState> {
        let store = self.clone();
        task::spawn_blocking(move || {
            store.stop_sync(
                cancellation,
                session_id,
                Instant::now() + STOP_TIMEOUT,
                true,
            )
        })
        .await
        .map_err(|source| AppError::infrastructure_with_source("停止终端日志任务失败", source))?
    }

    /// 返回活动状态或最近一次成功/失败终态；从未录制时保持 legacy inactive 形状。
    async fn state(
        &self,
        cancellation: CancellationToken,
        session_id: SessionId,
    ) -> AppResult<SessionLogState> {
        if cancellation.is_cancelled() {
            return Err(AppError::cancelled("查询终端日志已取消"));
        }
        if let Some(recording) = self.recording(&session_id)? {
            return recording_state(&recording);
        }
        let completed = self.completed_state(&session_id)?;
        // 完成缓存读取期间可能有新 start 发布；二次读取使活动状态优先于旧回执。
        if let Some(recording) = self.recording(&session_id)? {
            return recording_state(&recording);
        }
        Ok(completed.unwrap_or_else(SessionLogState::inactive))
    }

    /// 扫描固定 `logs/sessions` 目录并合并当前活动录制状态，供右侧录制管理列表展示。
    ///
    /// @author kongweiguang
    async fn list_records(
        &self,
        cancellation: CancellationToken,
    ) -> AppResult<Vec<SessionLogRecord>> {
        if cancellation.is_cancelled() {
            return Err(AppError::cancelled("读取终端录制列表已取消"));
        }
        let store = self.clone();
        task::spawn_blocking(move || store.list_records_sync(cancellation))
            .await
            .map_err(|source| {
                AppError::infrastructure_with_source("读取终端录制列表任务失败", source)
            })?
    }

    /// 在操作锁内安全删除单个非活动录制或导出文件，并同步清理过期终态缓存。
    ///
    /// @author kongweiguang
    async fn delete_record(
        &self,
        cancellation: CancellationToken,
        file_name: String,
    ) -> AppResult<()> {
        if cancellation.is_cancelled() {
            return Err(AppError::cancelled("删除终端录制文件已取消"));
        }
        let store = self.clone();
        task::spawn_blocking(move || store.delete_record_sync(cancellation, file_name))
            .await
            .map_err(|source| {
                AppError::infrastructure_with_source("删除终端录制文件任务失败", source)
            })?
    }

    /// 将当前终端输出脱敏后一次性落盘为 `export-*.log`，与实时录制共享目录与权限约束。
    ///
    /// @author kongweiguang
    async fn export_snapshot(
        &self,
        cancellation: CancellationToken,
        request: SessionLogExportRequest,
    ) -> AppResult<SessionLogRecord> {
        if cancellation.is_cancelled() {
            return Err(AppError::cancelled("导出终端输出已取消"));
        }
        let store = self.clone();
        task::spawn_blocking(move || store.export_snapshot_sync(cancellation, request))
            .await
            .map_err(|source| {
                AppError::infrastructure_with_source("导出终端输出任务失败", source)
            })?
    }
}

impl SessionLogStore {
    /// 只读取 `log_root` 下第一层非符号链接常规 `.log`/`.cast` 文件，按活动置顶与时间倒序返回。
    ///
    /// @author kongweiguang
    fn list_records_sync(
        &self,
        cancellation: CancellationToken,
    ) -> AppResult<Vec<SessionLogRecord>> {
        if cancellation.is_cancelled() {
            return Err(AppError::cancelled("读取终端录制列表已取消"));
        }
        let mut active_by_file_name: HashMap<String, (SessionId, u64)> = HashMap::new();
        {
            let recordings = self
                .inner
                .recordings
                .lock()
                .map_err(|_| AppError::infrastructure("终端日志状态锁不可用"))?;
            for (session_id, recording) in recordings.iter() {
                if let Ok(state) = recording_state(recording)
                    && state.active
                    && let Some(path) = state.path.as_deref()
                    && let Some(file_name) = Path::new(path).file_name().and_then(|n| n.to_str())
                {
                    active_by_file_name.insert(
                        file_name.to_owned(),
                        (session_id.clone(), state.bytes_written),
                    );
                }
            }
        }

        let entries = match fs::read_dir(&self.inner.log_root) {
            Ok(entries) => entries,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(source) => {
                return Err(AppError::infrastructure_with_source(
                    "读取终端录制目录失败",
                    source,
                ));
            }
        };

        let mut records = Vec::new();
        for entry in entries {
            if cancellation.is_cancelled() {
                return Err(AppError::cancelled("读取终端录制列表已取消"));
            }
            let Ok(entry) = entry else {
                continue;
            };
            let file_name = entry.file_name();
            let Some(file_name) = file_name.to_str() else {
                continue;
            };
            let Ok(format) = validate_record_file_name(file_name) else {
                continue;
            };
            let path = entry.path();
            let Ok(metadata) = fs::symlink_metadata(&path) else {
                continue;
            };
            if metadata.file_type().is_symlink() || !metadata.is_file() {
                continue;
            }
            let modified_unix_secs = metadata
                .modified()
                .ok()
                .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
                .map_or(0, |duration| duration.as_secs());
            let active_entry = active_by_file_name.get(file_name);
            let bytes = active_entry
                .map(|(_, written)| metadata.len().max(*written))
                .unwrap_or_else(|| metadata.len());
            records.push(SessionLogRecord {
                file_name: file_name.to_owned(),
                title: read_record_title(&path, format),
                path: path.to_string_lossy().into_owned(),
                format,
                exported: file_name.starts_with("export-"),
                active: active_entry.is_some(),
                active_session_id: active_entry.map(|(sid, _)| sid.clone()),
                bytes,
                modified_unix_secs,
            });
        }

        records.sort_by(|left, right| {
            right
                .active
                .cmp(&left.active)
                .then_with(|| right.modified_unix_secs.cmp(&left.modified_unix_secs))
                .then_with(|| right.file_name.cmp(&left.file_name))
        });
        Ok(records)
    }

    /// 拒绝路径穿越与活动录制文件，确保删除只落在 `log_root` 内的常规文件。
    ///
    /// @author kongweiguang
    fn delete_record_sync(
        &self,
        cancellation: CancellationToken,
        file_name: String,
    ) -> AppResult<()> {
        let _guard = self
            .inner
            .operation_lock
            .lock()
            .map_err(|_| AppError::infrastructure("终端日志操作锁不可用"))?;
        if cancellation.is_cancelled() {
            return Err(AppError::cancelled("删除终端录制文件已取消"));
        }
        let _format = validate_record_file_name(&file_name)?;
        {
            let recordings = self
                .inner
                .recordings
                .lock()
                .map_err(|_| AppError::infrastructure("终端日志状态锁不可用"))?;
            for recording in recordings.values() {
                if let Ok(state) = recording_state(recording)
                    && state.active
                    && state
                        .path
                        .as_deref()
                        .and_then(|path| Path::new(path).file_name())
                        .and_then(|name| name.to_str())
                        == Some(file_name.as_str())
                {
                    return Err(AppError::conflict("该文件正在录制中，请先停止录制后再删除"));
                }
            }
        }
        let path = self.inner.log_root.join(&file_name);
        let metadata = fs::symlink_metadata(&path).map_err(|error| {
            if error.kind() == io::ErrorKind::NotFound {
                AppError::not_found("终端录制文件不存在")
            } else {
                AppError::infrastructure_with_source("无法检查终端录制文件", error)
            }
        })?;
        if metadata.file_type().is_symlink() || !metadata.is_file() {
            return Err(AppError::invalid("目标不是有效的终端录制文件"));
        }
        fs::remove_file(&path).map_err(|source| {
            AppError::infrastructure_with_source("删除终端录制文件失败", source)
        })?;
        if let Ok(mut completed) = self.inner.completed_states.lock() {
            completed.remove_by_path(&path);
        }
        Ok(())
    }

    /// 以脱敏纯文本落盘当前终端内容，复用私有文件权限与文件名碰撞重试策略。
    ///
    /// @author kongweiguang
    fn export_snapshot_sync(
        &self,
        cancellation: CancellationToken,
        request: SessionLogExportRequest,
    ) -> AppResult<SessionLogRecord> {
        let _guard = self
            .inner
            .operation_lock
            .lock()
            .map_err(|_| AppError::infrastructure("终端日志操作锁不可用"))?;
        if cancellation.is_cancelled() {
            return Err(AppError::cancelled("导出终端输出已取消"));
        }
        let exported_at = unix_timestamp();
        let suffix = safe_session_suffix(request.session_id.as_str());
        let safe_title = safe_header_value(&request.title);
        let safe_shell = safe_header_value(&request.shell);
        let safe_cwd = safe_header_value(request.cwd.as_deref().unwrap_or("-"));
        let header = format!(
            "Kerminal terminal export\ntitle: {}\nsession_id: {}\nshell: {}\ncwd: {}\nexported_at: {}\n\n",
            safe_title,
            request.session_id.as_str(),
            safe_shell,
            safe_cwd,
            exported_at
        );
        let (redacted_header, _) = redact_terminal_text(&header);
        let (redacted_body, _) = redact_terminal_text(&request.content);
        let mut payload = Zeroizing::new(Vec::with_capacity(
            redacted_header.len() + redacted_body.len() + 1,
        ));
        payload.extend_from_slice(redacted_header.as_bytes());
        payload.extend_from_slice(redacted_body.as_bytes());
        if !redacted_body.is_empty() && !redacted_body.ends_with('\n') {
            payload.push(b'\n');
        }

        let mut created_path = None;
        for collision in 0..100_u32 {
            let timestamp = if collision == 0 {
                exported_at.clone()
            } else {
                format!("{exported_at}-{collision}")
            };
            let file_name = format!("export-{timestamp}-{suffix}.log");
            let path = self.inner.log_root.join(&file_name);
            let mut options = OpenOptions::new();
            options.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                options.mode(0o600);
            }
            let mut file = match options.open(&path) {
                Ok(file) => file,
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(source) => {
                    return Err(AppError::infrastructure_with_source(
                        "创建终端导出文件失败",
                        source,
                    ));
                }
            };
            if let Err(source) = set_private_file_permissions(&path)
                .and_then(|()| file.write_all(&payload))
                .and_then(|()| file.sync_all())
            {
                drop(file);
                let _ = fs::remove_file(&path);
                return Err(AppError::infrastructure_with_source(
                    "写入终端导出文件失败",
                    source,
                ));
            }
            created_path = Some((file_name, path));
            break;
        }
        let Some((file_name, path)) = created_path else {
            return Err(AppError::infrastructure("终端导出文件名碰撞次数超出上限"));
        };
        let metadata = fs::metadata(&path).map_err(|source| {
            AppError::infrastructure_with_source("读取终端导出文件状态失败", source)
        })?;
        let modified_unix_secs = metadata
            .modified()
            .ok()
            .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
            .map_or(0, |duration| duration.as_secs());
        let display_title = (!safe_title.trim().is_empty()).then_some(safe_title);
        Ok(SessionLogRecord {
            file_name,
            title: display_title,
            path: path.to_string_lossy().into_owned(),
            format: SessionLogFormat::PlainText,
            exported: true,
            active: false,
            active_session_id: None,
            bytes: metadata.len(),
            modified_unix_secs,
        })
    }
}

/// 仅读取文件头前 512 字节提取脱敏标题（`.log` 的 `title:`/`shell:` 或 `.cast` 的 JSON `title`），
/// 避免枚举大量历史录制时把大文件正文读进内存。
///
/// @author kongweiguang
fn read_record_title(path: &Path, format: SessionLogFormat) -> Option<String> {
    const MAX_HEADER_PEEK_BYTES: u64 = 512;
    let file = File::open(path).ok()?;
    let mut header = String::new();
    file.take(MAX_HEADER_PEEK_BYTES)
        .read_to_string(&mut header)
        .ok()?;
    match format {
        SessionLogFormat::AsciicastV2 => {
            let first_line = header.lines().next()?;
            let parsed: AsciicastHeader = serde_json::from_str(first_line).ok()?;
            parsed
                .title
                .map(|title| title.trim().to_owned())
                .filter(|title| !title.is_empty())
        }
        SessionLogFormat::PlainText => {
            let mut shell_fallback = None;
            for line in header.lines().take(8) {
                if line.trim().is_empty() {
                    break;
                }
                if let Some(value) = line.strip_prefix("title:") {
                    let trimmed = value.trim();
                    if !trimmed.is_empty() {
                        return Some(trimmed.to_owned());
                    }
                } else if let Some(value) = line.strip_prefix("shell:") {
                    let trimmed = value.trim();
                    if !trimmed.is_empty() {
                        shell_fallback = Some(trimmed.to_owned());
                    }
                }
            }
            shell_fallback
        }
    }
}

/// 仅接受单段 `.log`/`.cast` 文件名，拒绝路径分隔符、相对段落与空名称。
///
/// @author kongweiguang
fn validate_record_file_name(file_name: &str) -> AppResult<SessionLogFormat> {
    let mut components = Path::new(file_name).components();
    let is_single_normal = matches!(
        (components.next(), components.next()),
        (Some(std::path::Component::Normal(_)), None)
    );
    if !is_single_normal {
        return Err(AppError::invalid("无效的终端录制文件名"));
    }
    if file_name.ends_with(".log") {
        Ok(SessionLogFormat::PlainText)
    } else if file_name.ends_with(".cast") {
        Ok(SessionLogFormat::AsciicastV2)
    } else {
        Err(AppError::invalid("仅支持 .log 与 .cast 终端录制文件"))
    }
}

#[async_trait]
impl SessionOutputRecorder for SessionLogStore {
    /// reader hook 只执行短时状态锁与 bounded try_send，绝不等待磁盘或队列空间。
    fn try_record_output(
        &self,
        session_id: &SessionId,
        sequence: u64,
        bytes: &[u8],
    ) -> OutputRecordResult {
        self.record_output(session_id, sequence, bytes)
    }

    /// session 关闭等待该日志排空；IO 截断由返回状态显式暴露，避免阻断 PTY 关闭。
    async fn finish_session(
        &self,
        session_id: &SessionId,
        deadline: Instant,
    ) -> AppResult<SessionLogState> {
        let store = self.clone();
        let session_id = session_id.clone();
        task::spawn_blocking(move || {
            store.stop_sync(CancellationToken::new(), session_id, deadline, false)
        })
        .await
        .map_err(|source| AppError::infrastructure_with_source("关闭终端日志任务失败", source))?
    }

    /// 应用关闭时按给定绝对 deadline flush 并 join 当前所有 writer。
    async fn shutdown_until(&self, deadline: Instant) -> AppResult<()> {
        let store = self.clone();
        task::spawn_blocking(move || store.shutdown_sync(deadline))
            .await
            .map_err(|source| {
                AppError::infrastructure_with_source("关闭终端日志任务失败", source)
            })?
    }
}

/// 根据旧状态 snapshot 克隆轻量 DTO，不暴露 writer 内部锁或输出正文。
fn recording_state(recording: &Recording) -> AppResult<SessionLogState> {
    recording
        .control
        .lock()
        .map(|control| control.state.clone())
        .map_err(|_| AppError::infrastructure("终端日志状态锁不可用"))
}

/// 关闭队列 sender 后借助完成 Condvar 按截止时间排空并 join writer；超时保留 JoinHandle 供重试。
///
/// @author kongweiguang
fn finish_recording(recording: &Recording, deadline: Instant) -> AppResult<SessionLogState> {
    let next_sequence = close_recording_sender(recording)?;
    let mut worker_slot = recording
        .worker
        .lock()
        .map_err(|_| AppError::infrastructure("终端日志 writer 状态锁不可用"))?;
    if worker_slot.is_none() {
        return recording_state(recording);
    }
    let done = recording
        .finished
        .0
        .lock()
        .map_err(|_| AppError::infrastructure("终端日志 writer 完成锁不可用"))?;
    let remaining = deadline.saturating_duration_since(Instant::now());
    let (done, wait_result) = recording
        .finished
        .1
        .wait_timeout_while(done, remaining, |finished| !*finished)
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if !*done && wait_result.timed_out() {
        return Err(AppError::timeout("终端日志写入与关闭"));
    }
    drop(done);
    let Some(worker) = worker_slot.take() else {
        return recording_state(recording);
    };
    drop(worker_slot);
    if worker.join().is_err() {
        mark_writer_failure(recording, next_sequence, SessionLogFailureReason::WriterIo);
        return Err(AppError::infrastructure("终端日志 writer 异常退出"));
    }
    recording_state(recording)
}

/// 关闭新输出入口并返回 reader 的下一序号；重复调用可安全重试收尾。
fn close_recording_sender(recording: &Recording) -> AppResult<u64> {
    let (sender, next_sequence) = {
        let mut control = recording
            .control
            .lock()
            .map_err(|_| AppError::infrastructure("终端日志状态锁不可用"))?;
        control.state.active = false;
        (control.sender.take(), control.next_sequence.unwrap_or(1))
    };
    drop(sender);
    Ok(next_sequence)
}

/// 将队列溢出、序号断档或 writer 退出转成可查询的失败状态并关闭发送端。
fn fail_recording(
    control: &mut RecordingControl,
    first_missing_sequence: u64,
    reason: SessionLogFailureReason,
) {
    control.state.active = false;
    control.state.truncated = true;
    control
        .state
        .first_missing_sequence
        .get_or_insert(first_missing_sequence);
    control.state.failure_reason = Some(reason);
    control.sender.take();
}

/// 每个未落盘输出片段保留原始序号、剩余字节和入队时间，供失败定位与录制回放共用。
#[derive(Clone, Copy)]
struct PendingOutputFragment {
    sequence: u64,
    remaining: usize,
    elapsed: Duration,
}

/// writer 在安全边界执行整段脱敏；未改写的录制内容按原始片段时间输出。
///
/// @author kongweiguang
fn run_writer(
    file: File,
    receiver: Receiver<WriterMessage>,
    recording: Arc<Recording>,
    format: SessionLogFormat,
) {
    let _finish_guard = WriterFinishGuard(Arc::clone(&recording));
    let mut pending = Zeroizing::new(Vec::new());
    let mut pending_sequences = VecDeque::<PendingOutputFragment>::new();
    let mut write_failed = false;
    let mut last_elapsed = Duration::ZERO;
    while let Ok(WriterMessage::Output {
        sequence,
        elapsed,
        bytes,
    }) = receiver.recv()
    {
        if !bytes.is_empty() {
            last_elapsed = elapsed;
            pending_sequences.push_back(PendingOutputFragment {
                sequence,
                remaining: bytes.len(),
                elapsed,
            });
            pending.extend_from_slice(bytes.as_slice());
        }
        while let Some(flush_end) = redactable_prefix_end(&pending) {
            if let Err(failure_sequence) = write_redacted_prefix(
                &file,
                &recording,
                &mut pending,
                &mut pending_sequences,
                flush_end,
                format,
                elapsed,
            ) {
                mark_writer_failure(
                    &recording,
                    failure_sequence,
                    SessionLogFailureReason::WriterIo,
                );
                write_failed = true;
                break;
            }
        }
        if write_failed {
            break;
        }
        if pending.len() > MAX_REDACTION_BUFFER_BYTES
            || pending_sequences.len() > MAX_PENDING_OUTPUT_FRAGMENTS
        {
            let first_missing = pending_sequences
                .front()
                .map(|fragment| fragment.sequence)
                .unwrap_or(sequence);
            mark_writer_failure(
                &recording,
                first_missing,
                SessionLogFailureReason::RedactionSafetyLimit,
            );
            write_failed = true;
            break;
        }
    }

    if !write_failed && !pending.is_empty() {
        let failure_sequence = pending_sequences
            .front()
            .map(|fragment| fragment.sequence)
            .unwrap_or(1);
        let length = pending.len();
        if write_redacted_prefix(
            &file,
            &recording,
            &mut pending,
            &mut pending_sequences,
            length,
            format,
            last_elapsed,
        )
        .is_err()
        {
            mark_writer_failure(
                &recording,
                failure_sequence,
                SessionLogFailureReason::WriterIo,
            );
            write_failed = true;
        }
    }
    if !write_failed {
        if file.sync_data().is_err() {
            let next_sequence = recording
                .control
                .lock()
                .ok()
                .and_then(|control| control.next_sequence)
                .unwrap_or(1);
            mark_writer_failure(&recording, next_sequence, SessionLogFailureReason::WriterIo);
        } else if let Ok(mut control) = recording.control.lock() {
            control.state.active = false;
        }
    }
}

/// 先对完整安全片段统一脱敏；原文未变时保留 UTF-8 安全边界和每个 PTY 片段的时间。
///
/// @author kongweiguang
fn write_redacted_prefix(
    file: &File,
    recording: &Recording,
    pending: &mut Zeroizing<Vec<u8>>,
    pending_sequences: &mut VecDeque<PendingOutputFragment>,
    flush_end: usize,
    format: SessionLogFormat,
    elapsed: Duration,
) -> Result<(), u64> {
    let failure_sequence = pending_sequences
        .front()
        .map(|fragment| fragment.sequence)
        .unwrap_or(1);
    let tail = Zeroizing::new(pending.split_off(flush_end));
    let raw = std::mem::replace(pending, tail);
    let data = Zeroizing::new(String::from_utf8_lossy(&raw).into_owned());
    let (redacted, changed) = redact_terminal_text(&data);
    match format {
        SessionLogFormat::PlainText => write_recorded_bytes(file, recording, redacted.as_bytes())
            .map_err(|_| failure_sequence)?,
        SessionLogFormat::AsciicastV2 if changed || std::str::from_utf8(&raw).is_err() => {
            write_asciicast_frame(file, recording, elapsed, &redacted)
                .map_err(|_| failure_sequence)?;
        }
        SessionLogFormat::AsciicastV2 => {
            let mut consumed = 0usize;
            let mut emitted = 0usize;
            for fragment in pending_sequences.iter() {
                let end = consumed.saturating_add(fragment.remaining).min(flush_end);
                let mut boundary = end;
                while !data.is_char_boundary(boundary) {
                    boundary -= 1;
                }
                if boundary > emitted {
                    write_asciicast_frame(
                        file,
                        recording,
                        fragment.elapsed,
                        &data[emitted..boundary],
                    )
                    .map_err(|_| failure_sequence)?;
                    emitted = boundary;
                }
                consumed = end;
                if consumed == flush_end {
                    break;
                }
            }
        }
    }
    consume_source_prefix(pending_sequences, flush_end);
    Ok(())
}

/// 每次成功写入后更新字节计数，避免多帧录制中后续失败掩盖已落盘的前缀。
///
/// @author kongweiguang
fn write_recorded_bytes(file: &File, recording: &Recording, bytes: &[u8]) -> io::Result<()> {
    let mut writer = file;
    writer.write_all(bytes)?;
    if let Ok(mut control) = recording.control.lock() {
        control.state.bytes_written = control
            .state
            .bytes_written
            .saturating_add(bytes.len() as u64);
    }
    Ok(())
}

/// 以原始片段的到达时间生成 v2 输出帧，编码缓存退出后清零。
///
/// @author kongweiguang
fn write_asciicast_frame(
    file: &File,
    recording: &Recording,
    elapsed: Duration,
    text: &str,
) -> io::Result<()> {
    let mut frame = Zeroizing::new(
        serde_json::to_vec(&(elapsed.as_secs_f64(), "o", text)).map_err(io::Error::other)?,
    );
    frame.push(b'\n');
    write_recorded_bytes(file, recording, &frame)
}

/// 只在成功写入后消费相应源字节，确保失败记录仍指向最早未确认的 PTY 序号。
///
/// @author kongweiguang
fn consume_source_prefix(
    pending_sequences: &mut VecDeque<PendingOutputFragment>,
    mut consumed: usize,
) {
    while consumed > 0 {
        let Some(fragment) = pending_sequences.front_mut() else {
            break;
        };
        if fragment.remaining <= consumed {
            consumed -= fragment.remaining;
            pending_sequences.pop_front();
        } else {
            fragment.remaining -= consumed;
            consumed = 0;
        }
    }
}

/// 将 writer 线程中的失败保存为稳定状态；source 错误不进入公开状态或日志。
fn mark_writer_failure(
    recording: &Recording,
    first_missing_sequence: u64,
    reason: SessionLogFailureReason,
) {
    if let Ok(mut control) = recording.control.lock() {
        fail_recording(&mut control, first_missing_sequence, reason);
    }
}

/// 复用私有目录和原有命名碰撞处理，头部必须在文件发布前按所选格式完整落盘。
fn create_log_file(
    log_root: &Path,
    request: &SessionLogStartRequest,
    started_at: &str,
) -> io::Result<PathBuf> {
    let suffix = safe_session_suffix(request.session_id.as_str());
    let sanitized_title = request
        .title
        .as_deref()
        .map(safe_header_value)
        .filter(|value| !value.trim().is_empty())
        .map(|value| redact_terminal_text(&value).0.to_string());
    let (extension, header) = match request.format {
        SessionLogFormat::PlainText => {
            let safe_shell = safe_header_value(&request.shell);
            let safe_cwd = safe_header_value(request.cwd.as_deref().unwrap_or("-"));
            let title_line = sanitized_title
                .as_deref()
                .map(|title| format!("title: {title}\n"))
                .unwrap_or_default();
            let header = format!(
                "Kerminal session log\n{title_line}session_id: {}\nshell: {}\ncwd: {}\nstarted_at: {}\n\n",
                request.session_id.as_str(),
                safe_shell,
                safe_cwd,
                started_at
            );
            let (header, _) = redact_terminal_text(&header);
            ("log", Zeroizing::new(header.as_bytes().to_vec()))
        }
        SessionLogFormat::AsciicastV2 => {
            let size = request.initial_size.unwrap_or_default();
            let header = AsciicastHeader {
                version: 2,
                width: size.columns(),
                height: size.rows(),
                timestamp: Some(started_at.parse::<i64>().map_err(io::Error::other)?),
                title: sanitized_title,
            };
            let mut header = serde_json::to_vec(&header).map_err(io::Error::other)?;
            header.push(b'\n');
            ("cast", Zeroizing::new(header))
        }
    };
    for collision in 0..100_u32 {
        let timestamp = if collision == 0 {
            started_at.to_owned()
        } else {
            format!("{started_at}-{collision}")
        };
        let path = log_root.join(format!("session-{timestamp}-{suffix}.{extension}"));
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = match options.open(&path) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error),
        };
        if let Err(error) = set_private_file_permissions(&path) {
            let _ = fs::remove_file(&path);
            return Err(error);
        }
        if let Err(error) = file.write_all(&header).and_then(|()| file.sync_all()) {
            drop(file);
            let _ = fs::remove_file(&path);
            return Err(error);
        }
        return Ok(path);
    }
    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        "session log filename collisions exceeded the bounded retry count",
    ))
}

/// 拒绝 logs 路径中的符号链接，并逐层创建本模块持有的目录。
fn ensure_directory_tree(root: &Path, destination: &Path) -> io::Result<()> {
    let relative = destination.strip_prefix(root).map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "session log directory escaped root",
        )
    })?;
    let mut current = root.to_path_buf();
    for component in relative.components() {
        current.push(component.as_os_str());
        match fs::symlink_metadata(&current) {
            Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_dir() => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "session log path contains a non-directory component",
                ));
            }
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => fs::create_dir(&current)?,
            Err(error) => return Err(error),
        }
        set_private_directory_permissions(&current)?;
    }
    Ok(())
}

/// 以调用方给定的总字节和输出帧上限读取 v2，绝不把半截 JSON 当作完整帧。
///
/// 头部本身无法放入字节预算时返回参数错误，因为此时无法构造合法的回放结果。
/// 读取器按文件原样返回输出；只有本 store 的写入路径保证使用共享凭据脱敏规则。
pub fn read_asciicast(
    path: &Path,
    max_bytes: usize,
    max_events: usize,
) -> AppResult<AsciicastRecording> {
    let file = File::open(path)
        .map_err(|source| AppError::infrastructure_with_source("打开终端录制文件失败", source))?;
    let byte_limit = u64::try_from(max_bytes).unwrap_or(u64::MAX);
    let mut reader = BufReader::new(file.take(byte_limit));
    let mut line = Vec::new();
    let mut consumed = reader
        .read_until(b'\n', &mut line)
        .map_err(|source| AppError::infrastructure_with_source("读取终端录制文件失败", source))?;
    if consumed == 0
        || (line.last() != Some(&b'\n')
            && consumed == max_bytes
            && recording_has_more_bytes(&reader, consumed)?)
    {
        return Err(AppError::invalid("终端录制头部缺失或超过读取上限"));
    }
    let header: AsciicastHeader =
        serde_json::from_slice(&line).map_err(|_| AppError::invalid("终端录制头部 JSON 无效"))?;
    if header.version != 2 || header.width == 0 || header.height == 0 {
        return Err(AppError::invalid("终端录制版本或尺寸无效"));
    }

    let mut events = Vec::new();
    let mut last_elapsed = 0.0_f64;
    let mut truncated = false;
    loop {
        if consumed == max_bytes {
            truncated = recording_has_more_bytes(&reader, consumed)?;
            break;
        }
        line.clear();
        let count = reader.read_until(b'\n', &mut line).map_err(|source| {
            AppError::infrastructure_with_source("读取终端录制文件失败", source)
        })?;
        if count == 0 {
            break;
        }
        consumed += count;
        if line.last() != Some(&b'\n')
            && consumed == max_bytes
            && recording_has_more_bytes(&reader, consumed)?
        {
            truncated = true;
            break;
        }
        let (elapsed, kind, text): (f64, String, String) = serde_json::from_slice(&line)
            .map_err(|_| AppError::invalid("终端录制事件 JSON 无效"))?;
        if !elapsed.is_finite() || elapsed < last_elapsed {
            return Err(AppError::invalid("终端录制事件时间无效"));
        }
        last_elapsed = elapsed;
        if kind == "o" {
            if events.len() == max_events {
                truncated = true;
                break;
            }
            events.push(AsciicastEvent {
                elapsed_seconds: elapsed,
                text,
            });
        }
    }
    Ok(AsciicastRecording {
        header,
        events,
        truncated,
    })
}

/// 只查询已打开文件的长度，判断字节预算是否真的截断了内容而不额外读取正文。
fn recording_has_more_bytes(
    reader: &BufReader<io::Take<File>>,
    consumed: usize,
) -> AppResult<bool> {
    reader
        .get_ref()
        .get_ref()
        .metadata()
        .map(|metadata| metadata.len() > u64::try_from(consumed).unwrap_or(u64::MAX))
        .map_err(|source| AppError::infrastructure_with_source("读取终端录制文件状态失败", source))
}

/// Unix 日志目录只允许当前用户访问；Windows 继续沿用应用数据根的当前用户 ACL。
fn set_private_directory_permissions(path: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
    }
    #[cfg(not(unix))]
    {
        let _ = path;
    }
    Ok(())
}

/// 保证独立创建的日志文件以 owner-only 权限保存，避免继承宽松 umask。
fn set_private_file_permissions(path: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
    }
    #[cfg(not(unix))]
    {
        let _ = path;
    }
    Ok(())
}

/// 将 shell/cwd 的控制字符折叠为空格，避免元数据伪造额外头部行。
fn safe_header_value(value: &str) -> String {
    let normalized = value
        .chars()
        .map(|character| {
            if character.is_control() {
                ' '
            } else {
                character
            }
        })
        .take(4_096)
        .collect::<String>();
    if value.chars().count() > 4_096 {
        format!("{normalized}...")
    } else {
        normalized
    }
}

/// 沿用旧版文件名仅含 12 位 ASCII 字母数字的 session 后缀规则。
fn safe_session_suffix(session_id: &str) -> String {
    session_id
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .take(12)
        .collect()
}

/// 普通回车进度可作为安全边界；包含凭据前缀时仍等完整换行，避免跨回车泄露。
/// 关键词须与 application 的赋值、Bearer 脱敏规则同步；sk- 规则自身不能跨回车。
///
/// @author kongweiguang
fn redactable_prefix_end(input: &[u8]) -> Option<usize> {
    if !input
        .iter()
        .take(MAX_REDACTION_BUFFER_BYTES)
        .any(|byte| matches!(*byte, b'\r' | b'\n'))
    {
        return None;
    }
    // 与共享脱敏使用相同的 Unicode 大小写折叠，否则例如 paſſword 会在回车处漏过前缀检测。
    static SENSITIVE_MARKER: OnceLock<regex::bytes::Regex> = OnceLock::new();
    let sensitive_start = SENSITIVE_MARKER
        .get_or_init(|| {
            regex::bytes::Regex::new(r"(?i)(password|passwd|token|secret|api[_-]?key|bearer)")
                .expect("terminal credential marker pattern is valid")
        })
        .find(input)
        .map(|matched| matched.start())
        .unwrap_or(usize::MAX);
    // 只选预算内的边界；同一批完整行可共同脱敏，保留旧正则对跨行空白的覆盖。
    let mut safe_boundary = None;
    let mut last_newline = None;
    for (index, byte) in input.iter().take(MAX_REDACTION_BUFFER_BYTES).enumerate() {
        match byte {
            b'\r' if index < sensitive_start => safe_boundary = Some(index + 1),
            b'\n' => {
                last_newline = Some(index + 1);
                if index < sensitive_start {
                    safe_boundary = Some(index + 1);
                }
            }
            _ => {}
        }
    }
    safe_boundary.or(last_newline)
}

/// 返回与旧 MCP 文件名一致的秒级 UTC Unix 时间戳文本。
fn unix_timestamp() -> String {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
        .to_string()
}

#[cfg(test)]
#[path = "../tests/support/session_logs_unit.rs"]
mod tests;
