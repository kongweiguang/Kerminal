//! 把 RDPDR 同步文件操作移到受管阻塞任务，避免占用共享异步运行时。
//!
//! @author kongweiguang

use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
        mpsc::{self, Receiver, SyncSender, TryRecvError, TrySendError},
    },
    time::Duration,
};

use ironrdp_core::impl_as_any;
use ironrdp_pdu::{PduResult, pdu_other_err};
use ironrdp_rdpdr::{
    NoopRdpdrBackend, RdpdrBackend,
    pdu::{
        efs::{
            AnyIoCtlCode, DecodedDeviceControlRequest, DeviceControlRequest, NtStatus,
            ServerDeviceAnnounceResponse, ServerDriveIoRequest,
        },
        esc::{ScardCall, ScardIoCtlCode},
    },
};
use ironrdp_svc::SvcMessage;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

const QUEUE_CAPACITY: usize = 64;
const POLL_INTERVAL: Duration = Duration::from_millis(20);

enum Command {
    Reset,
    Restore(u32),
    Remove(u32),
    Announce(ServerDeviceAnnounceResponse),
    Request(ServerDriveIoRequest),
    Control(DecodedDeviceControlRequest<AnyIoCtlCode>),
}

struct Request {
    generation: u64,
    command: Command,
}
struct Completion {
    generation: u64,
    result: PduResult<Vec<SvcMessage>>,
    mounted: Option<(u32, bool)>,
}

/// 静态通道拥有代理，actor 单独持有阻塞任务，关闭时才能等待文件句柄真实释放。
pub(super) struct DriveChannels {
    pub(super) backend: BlockingFolderBackend,
    pub(super) drives: Vec<(u32, String)>,
}

/// 同步回调只排队；文件句柄与阻塞调用由受管线程独占。
pub(super) struct BlockingFolderBackend {
    requests: SyncSender<Request>,
    completions: Receiver<Completion>,
    generation: Arc<AtomicU64>,
    names: BTreeMap<u32, String>,
    accepted: BTreeSet<u32>,
    names_changed: bool,
}

impl std::fmt::Debug for BlockingFolderBackend {
    /// 不输出本地路径或请求内容，避免泄露共享目录资料。
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("BlockingFolderBackend")
            .field("drive_count", &self.names.len())
            .finish()
    }
}

impl BlockingFolderBackend {
    /// 创建有界请求与回复通道，后台任务结束前由会话 owner 持有其 JoinHandle。
    pub(super) fn start(
        backend: Box<dyn RdpdrBackend>,
        drives: &[(u32, String)],
        cancellation: CancellationToken,
    ) -> (Self, JoinHandle<()>) {
        let (requests, request_rx) = mpsc::sync_channel(QUEUE_CAPACITY);
        let (completion_tx, completions) = mpsc::sync_channel(QUEUE_CAPACITY);
        let generation = Arc::new(AtomicU64::new(0));
        let worker_generation = generation.clone();
        let task = tokio::task::spawn_blocking(move || {
            run_backend(
                backend,
                request_rx,
                completion_tx,
                worker_generation,
                cancellation,
            )
        });
        (
            Self {
                requests,
                completions,
                generation,
                names: drives.iter().cloned().collect(),
                accepted: BTreeSet::new(),
                names_changed: false,
            },
            task,
        )
    }

    /// 队列满或已关闭时立即返回协议错误，不让 UI 线程或 actor 阻塞。
    fn enqueue(&self, command: Command) -> PduResult<()> {
        let request = Request {
            generation: self.generation.load(Ordering::Acquire),
            command,
        };
        self.requests
            .try_send(request)
            .map_err(|error| match error {
                TrySendError::Full(_) => pdu_other_err!("RDP 共享目录请求队列已满"),
                TrySendError::Disconnected(_) => pdu_other_err!("RDP 共享目录工作线程已停止"),
            })
    }

    /// 只上报服务器已接受的设备名，拒绝结果不会被误当作已挂载。
    pub(super) fn take_mounted_names(&mut self) -> Option<Vec<String>> {
        if !self.names_changed {
            return None;
        }
        self.names_changed = false;
        Some(
            self.accepted
                .iter()
                .filter_map(|id| self.names.get(id).cloned())
                .collect(),
        )
    }
}

impl_as_any!(BlockingFolderBackend);

impl RdpdrBackend for BlockingFolderBackend {
    /// 重置推进代次，旧操作的迟到响应不能进入新 RDPDR 通道。
    fn reset(&mut self) -> PduResult<()> {
        self.generation
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |generation| {
                generation.checked_add(1)
            })
            .map_err(|_| pdu_other_err!("RDP 共享目录代次耗尽"))?;
        self.accepted.clear();
        self.names_changed = true;
        self.enqueue(Command::Reset)
    }

    /// 恢复操作和后续 IRP 共用同一 FIFO，确保请求不会越过重置。
    fn restore_drive(&mut self, device_id: u32) -> PduResult<()> {
        self.enqueue(Command::Restore(device_id))
    }

    /// 被拒绝的设备由原生后端释放句柄，其完成通知仍走有界回收队列。
    fn remove_drive(&mut self, device_id: u32) -> PduResult<Vec<SvcMessage>> {
        self.enqueue(Command::Remove(device_id))?;
        Ok(Vec::new())
    }

    /// 按设备 ID 转交确认；只有原生恢复和确认处理完成后才更新挂载元数据。
    fn handle_server_device_announce_response(
        &mut self,
        pdu: ServerDeviceAnnounceResponse,
    ) -> PduResult<()> {
        if !self.names.contains_key(&pdu.device_id) {
            return Err(pdu_other_err!("RDP 共享设备不存在"));
        }
        self.enqueue(Command::Announce(pdu))
    }

    /// 未通告智能卡时直接返回明确的服务不可用响应。
    fn handle_scard_call(
        &mut self,
        req: DeviceControlRequest<ScardIoCtlCode>,
        call: ScardCall,
    ) -> PduResult<Vec<SvcMessage>> {
        NoopRdpdrBackend.handle_scard_call(req, call)
    }

    /// 延迟完成是上游 RDPDR 的正式契约，actor 后续负责轮询并发送每个回复。
    fn handle_drive_io_request(&mut self, req: ServerDriveIoRequest) -> PduResult<Vec<SvcMessage>> {
        self.enqueue(Command::Request(req))?;
        Ok(Vec::new())
    }

    /// 控制请求及其原始输入必须保持完整，再由共享只读门禁决定拒绝或处理。
    fn handle_drive_device_control(
        &mut self,
        req: DecodedDeviceControlRequest<AnyIoCtlCode>,
    ) -> PduResult<Vec<SvcMessage>> {
        self.enqueue(Command::Control(req))?;
        Ok(Vec::new())
    }

    /// 只转交当前代次的回复；陈旧回复不能污染重新宣布后的设备。
    fn poll_deferred_messages(&mut self) -> PduResult<Vec<SvcMessage>> {
        let mut messages = Vec::new();
        loop {
            match self.completions.try_recv() {
                Ok(completion)
                    if completion.generation == self.generation.load(Ordering::Acquire) =>
                {
                    messages.extend(completion.result?);
                    if let Some((id, accepted)) = completion.mounted {
                        if accepted {
                            self.accepted.insert(id);
                        } else {
                            self.accepted.remove(&id);
                        }
                        self.names_changed = true;
                    }
                }
                Ok(_) => {}
                Err(TryRecvError::Empty) => return Ok(messages),
                Err(TryRecvError::Disconnected) => {
                    return Err(pdu_other_err!("RDP 共享目录工作线程已停止"));
                }
            }
        }
    }
}

/// 阻塞线程串行处理 IRP 与原生延迟回复；取消后丢弃队列并在退出时释放句柄。
fn run_backend(
    mut backend: Box<dyn RdpdrBackend>,
    requests: Receiver<Request>,
    completions: SyncSender<Completion>,
    generation: Arc<AtomicU64>,
    cancellation: CancellationToken,
) {
    while !cancellation.is_cancelled() {
        match requests.recv_timeout(POLL_INTERVAL) {
            Ok(request) if request.generation == generation.load(Ordering::Acquire) => {
                let (result, mounted) = match request.command {
                    Command::Reset => (backend.reset().map(|()| Vec::new()), None),
                    Command::Restore(id) => (backend.restore_drive(id).map(|()| Vec::new()), None),
                    Command::Remove(id) => (backend.remove_drive(id), None),
                    Command::Announce(pdu) => {
                        let mounted = Some((pdu.device_id, pdu.result_code == NtStatus::SUCCESS));
                        (
                            backend
                                .handle_server_device_announce_response(pdu)
                                .map(|()| Vec::new()),
                            mounted,
                        )
                    }
                    Command::Request(req) => (backend.handle_drive_io_request(req), None),
                    Command::Control(req) => (backend.handle_drive_device_control(req), None),
                };
                if request.generation != generation.load(Ordering::Acquire) {
                    continue;
                }
                let fatal = result.is_err();
                if (fatal
                    || mounted.is_some()
                    || result.as_ref().is_ok_and(|messages| !messages.is_empty()))
                    && completions
                        .send(Completion {
                            generation: request.generation,
                            result,
                            mounted,
                        })
                        .is_err()
                {
                    break;
                }
                if fatal {
                    break;
                }
            }
            Ok(_) | Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }
        if cancellation.is_cancelled() {
            break;
        }
        let current = generation.load(Ordering::Acquire);
        let result = backend.poll_deferred_messages();
        if current != generation.load(Ordering::Acquire) {
            continue;
        }
        let fatal = result.is_err();
        if (fatal || result.as_ref().is_ok_and(|messages| !messages.is_empty()))
            && completions
                .send(Completion {
                    generation: current,
                    result,
                    mounted: None,
                })
                .is_err()
        {
            break;
        }
        if fatal {
            break;
        }
    }
}
