//! Moves synchronous RDPDR file operations onto managed blocking tasks to avoid blocking the shared async runtime.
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

/// Static channels have a proxy, and the actor holds the blocking tasks separately. The file handle is not actually released until the channel is closed.
pub(super) struct DriveChannels {
    pub(super) backend: BlockingFolderBackend,
    pub(super) drives: Vec<(u32, String)>,
}

/// Synchronous callbacks only queue up; file handles and blocking calls are exclusively handled by the managed thread.
pub(super) struct BlockingFolderBackend {
    requests: SyncSender<Request>,
    completions: Receiver<Completion>,
    generation: Arc<AtomicU64>,
    names: BTreeMap<u32, String>,
    accepted: BTreeSet<u32>,
    names_changed: bool,
}

impl std::fmt::Debug for BlockingFolderBackend {
    /// Do not output the local path or request content, to prevent revealing information about shared directories.
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("BlockingFolderBackend")
            .field("drive_count", &self.names.len())
            .finish()
    }
}

impl BlockingFolderBackend {
    /// Create a bounded request and response channel. The JoinHandle of the session owner will be held until the background task is completed.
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

    /// When the queue is full or closed, a protocol error will be returned immediately, preventing any UI threads or actors from being blocked.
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

    /// Only the device names that have been accepted by the server are reported. Rejection results will not be mistakenly considered as mounted.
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
    /// Reset the generation. The late responses from the old operations cannot be transferred to the new RDPDR channel.
    fn reset(&mut self) -> PduResult<()> {
        self.generation
            .try_update(Ordering::AcqRel, Ordering::Acquire, |generation| {
                generation.checked_add(1)
            })
            .map_err(|_| pdu_other_err!("RDP 共享目录代次耗尽"))?;
        self.accepted.clear();
        self.names_changed = true;
        self.enqueue(Command::Reset)
    }

    /// The recovery operation and any subsequent IRPs share the same FIFO, ensuring that no requests are lost due to resets.
    fn restore_drive(&mut self, device_id: u32) -> PduResult<()> {
        self.enqueue(Command::Restore(device_id))
    }

    /// The device that is rejected will have its handle released by the native backend, and its completion notification will still be processed through the bounded reclaim queue.
    fn remove_drive(&mut self, device_id: u32) -> PduResult<Vec<SvcMessage>> {
        self.enqueue(Command::Remove(device_id))?;
        Ok(Vec::new())
    }

    /// Confirm by device ID; the mount metadata will only be updated after the native recovery and confirmation processes are completed.
    fn handle_server_device_announce_response(
        &mut self,
        pdu: ServerDeviceAnnounceResponse,
    ) -> PduResult<()> {
        if !self.names.contains_key(&pdu.device_id) {
            return Err(pdu_other_err!("RDP 共享设备不存在"));
        }
        self.enqueue(Command::Announce(pdu))
    }

    /// If the smart card is not recognized, a clear response indicating that the service is unavailable will be returned.
    fn handle_scard_call(
        &mut self,
        req: DeviceControlRequest<ScardIoCtlCode>,
        call: ScardCall,
    ) -> PduResult<Vec<SvcMessage>> {
        NoopRdpdrBackend.handle_scard_call(req, call)
    }

    /// Delayed completion is an official requirement of the upstream RDPDR contract. The actor is responsible for polling and sending each response subsequently.
    fn handle_drive_io_request(&mut self, req: ServerDriveIoRequest) -> PduResult<Vec<SvcMessage>> {
        self.enqueue(Command::Request(req))?;
        Ok(Vec::new())
    }

    /// The control request and its original input must be kept intact, and then the shared read-only gate will decide whether to reject or process it.
    fn handle_drive_device_control(
        &mut self,
        req: DecodedDeviceControlRequest<AnyIoCtlCode>,
    ) -> PduResult<Vec<SvcMessage>> {
        self.enqueue(Command::Control(req))?;
        Ok(Vec::new())
    }

    /// Only replies from the current generation are transferred; outdated replies cannot contaminate the devices after they are reannounced.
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

/// The blocking thread processes IRPs serially, along with native delayed responses. After cancellation, the queue is discarded and the handle is released upon exit.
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
