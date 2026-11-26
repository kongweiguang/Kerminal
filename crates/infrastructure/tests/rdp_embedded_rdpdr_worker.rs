//! RDPDR 阻塞工作线程的截止时间与真实资源回收。
//!
//! @author kongweiguang

#[allow(dead_code)]
#[path = "../src/connections/rdp_embedded/rdpdr_worker.rs"]
mod rdpdr_worker;

use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
    mpsc,
};
use std::time::Duration;

use ironrdp_core::impl_as_any;
use ironrdp_pdu::PduResult;
use ironrdp_rdpdr::{
    NoopRdpdrBackend, RdpdrBackend,
    pdu::{
        efs::{
            CreateDisposition, CreateOptions, DesiredAccess, DeviceControlRequest,
            DeviceCreateRequest, DeviceIoRequest, DeviceReadRequest, FileAttributes, MajorFunction,
            MinorFunction, NtStatus, ServerDeviceAnnounceResponse, ServerDriveIoRequest,
            SharedAccess,
        },
        esc::{ScardCall, ScardIoCtlCode},
    },
};
use ironrdp_svc::SvcMessage;
use kerminal_application::connections::management::RdpSharedFolder;
use kerminal_infrastructure::connections::rdp_embedded::rdpdr::FolderBackend;
use tokio_util::sync::CancellationToken;

struct StalledBackend {
    started: Option<tokio::sync::oneshot::Sender<()>>,
    release: mpsc::Receiver<()>,
    reset_completed: Option<tokio::sync::oneshot::Sender<()>>,
    dropped: Arc<AtomicBool>,
}

impl std::fmt::Debug for StalledBackend {
    /// 测试后端只展示类型，不输出测试请求内容。
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("StalledBackend")
    }
}

impl Drop for StalledBackend {
    /// 只有工作线程实际退出并释放后端才记录句柄已回收。
    fn drop(&mut self) {
        self.dropped.store(true, Ordering::Release);
    }
}

impl_as_any!(StalledBackend);

impl RdpdrBackend for StalledBackend {
    /// 重置完成时通知测试，便于确认旧代次回复已被丢弃。
    fn reset(&mut self) -> PduResult<()> {
        if let Some(sender) = self.reset_completed.take() {
            let _ = sender.send(());
        }
        Ok(())
    }

    /// 测试不依赖服务器通告结果。
    fn handle_server_device_announce_response(
        &mut self,
        _pdu: ServerDeviceAnnounceResponse,
    ) -> PduResult<()> {
        Ok(())
    }

    /// 智能卡请求沿用上游明确失败实现，避免产生未回复的请求。
    fn handle_scard_call(
        &mut self,
        req: DeviceControlRequest<ScardIoCtlCode>,
        call: ScardCall,
    ) -> PduResult<Vec<SvcMessage>> {
        NoopRdpdrBackend.handle_scard_call(req, call)
    }

    /// 模拟不可立即取消的系统文件调用，直到测试显式释放线程。
    fn handle_drive_io_request(
        &mut self,
        _req: ServerDriveIoRequest,
    ) -> PduResult<Vec<SvcMessage>> {
        if let Some(started) = self.started.take() {
            let _ = started.send(());
        }
        self.release
            .recv()
            .map_err(|_| ironrdp_pdu::pdu_other_err!("test release channel closed"))?;
        Ok(vec![SvcMessage::from(vec![1u8, 2, 3])])
    }
}

/// 真实原生后端经阻塞队列返回读写和只读设备各自的 completion。
#[tokio::test]
async fn rdp_rdpdr_worker_routes_real_device_requests() {
    let temp = tempfile::tempdir().expect("isolated roots");
    let writable = temp.path().join("writable");
    let readonly = temp.path().join("readonly");
    std::fs::create_dir_all(&writable).expect("writable");
    std::fs::create_dir_all(&readonly).expect("readonly");
    let folders = vec![
        RdpSharedFolder {
            name: "write".to_owned(),
            path: writable.clone(),
            read_only: false,
        },
        RdpSharedFolder {
            name: "read".to_owned(),
            path: readonly.clone(),
            read_only: true,
        },
    ];
    let (backend, drives) = FolderBackend::new(&folders).expect("prepare drives");
    let cancellation = CancellationToken::new();
    let (mut proxy, task) = rdpdr_worker::BlockingFolderBackend::start(
        Box::new(backend),
        &drives,
        cancellation.clone(),
    );
    proxy.reset().expect("reset");
    proxy.restore_drive(1).expect("restore writable");
    proxy.restore_drive(2).expect("restore readonly");
    for device_id in [1, 2] {
        let request = DeviceCreateRequest {
            device_io_request: DeviceIoRequest {
                device_id,
                file_id: 0,
                completion_id: device_id,
                major_function: MajorFunction::Create,
                minor_function: MinorFunction::from(0),
            },
            desired_access: DesiredAccess::from_bits_retain(0x0010_0083),
            allocation_size: 0,
            file_attributes: FileAttributes::FILE_ATTRIBUTE_NORMAL,
            shared_access: SharedAccess::from_bits_retain(7),
            create_disposition: CreateDisposition::FILE_CREATE,
            create_options: CreateOptions::empty(),
            path: "\\created.txt".to_owned(),
        };
        assert!(
            proxy
                .handle_drive_io_request(ServerDriveIoRequest::ServerCreateDriveRequest(request))
                .expect("enqueue")
                .is_empty()
        );
    }
    let replies = tokio::time::timeout(Duration::from_secs(3), async {
        let mut replies = Vec::new();
        while replies.len() < 2 {
            replies.extend(proxy.poll_deferred_messages().expect("poll replies"));
            if replies.len() < 2 {
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
        }
        replies
    })
    .await
    .expect("reply deadline");
    let statuses: Vec<_> = replies
        .iter()
        .map(|message| {
            let bytes = message.encode_unframed_pdu().expect("encode completion");
            (
                u32::from_le_bytes(bytes[4..8].try_into().expect("device")),
                NtStatus::from(u32::from_le_bytes(
                    bytes[12..16].try_into().expect("status"),
                )),
            )
        })
        .collect();
    assert_eq!(
        statuses,
        vec![(1, NtStatus::SUCCESS), (2, NtStatus::ACCESS_DENIED)]
    );
    assert!(writable.join("created.txt").exists());
    assert!(!readonly.join("created.txt").exists());
    cancellation.cancel();
    drop(proxy);
    tokio::time::timeout(Duration::from_secs(3), task)
        .await
        .expect("cleanup deadline")
        .expect("worker task");
}

/// 等待原生线程处理完成，再读取真实设备确认结果。
async fn mounted_names(proxy: &mut rdpdr_worker::BlockingFolderBackend) -> Vec<String> {
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            proxy
                .poll_deferred_messages()
                .expect("poll acknowledgements");
            if let Some(names) = proxy.take_mounted_names() {
                return names;
            }
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    })
    .await
    .expect("mounted names deadline")
}

/// 只有服务器接受的共享名进入元数据，重置或拒绝会移除旧结果。
#[tokio::test]
async fn rdp_rdpdr_worker_tracks_server_accepted_drives() {
    let (started_tx, _started_rx) = tokio::sync::oneshot::channel();
    let (_release_tx, release_rx) = mpsc::channel();
    let cancellation = CancellationToken::new();
    let backend = StalledBackend {
        started: Some(started_tx),
        release: release_rx,
        reset_completed: None,
        dropped: Arc::new(AtomicBool::new(false)),
    };
    let drives = [(1, "one".to_owned()), (2, "two".to_owned())];
    let (mut proxy, task) = rdpdr_worker::BlockingFolderBackend::start(
        Box::new(backend),
        &drives,
        cancellation.clone(),
    );
    proxy
        .handle_server_device_announce_response(ServerDeviceAnnounceResponse {
            device_id: 1,
            result_code: NtStatus::SUCCESS,
        })
        .expect("accepted");
    assert!(proxy.take_mounted_names().is_none());
    assert_eq!(mounted_names(&mut proxy).await, vec!["one".to_owned()]);
    proxy
        .handle_server_device_announce_response(ServerDeviceAnnounceResponse {
            device_id: 2,
            result_code: NtStatus::SUCCESS,
        })
        .expect("accepted second");
    assert_eq!(
        mounted_names(&mut proxy).await,
        vec!["one".to_owned(), "two".to_owned()]
    );
    proxy
        .handle_server_device_announce_response(ServerDeviceAnnounceResponse {
            device_id: 2,
            result_code: NtStatus::ACCESS_DENIED,
        })
        .expect("rejected");
    assert_eq!(mounted_names(&mut proxy).await, vec!["one".to_owned()]);
    proxy.reset().expect("reset");
    assert_eq!(proxy.take_mounted_names(), Some(Vec::new()));
    cancellation.cancel();
    drop(proxy);
    tokio::time::timeout(Duration::from_secs(3), task)
        .await
        .expect("join deadline")
        .expect("worker task");
}

/// 重置期间迟到的旧 IRP 结果不能投到新设备代次。
#[tokio::test]
async fn rdp_rdpdr_worker_discards_stale_results_after_reset() {
    let (started_tx, started_rx) = tokio::sync::oneshot::channel();
    let (reset_tx, reset_rx) = tokio::sync::oneshot::channel();
    let (release_tx, release_rx) = mpsc::channel();
    let cancellation = CancellationToken::new();
    let backend = StalledBackend {
        started: Some(started_tx),
        release: release_rx,
        reset_completed: Some(reset_tx),
        dropped: Arc::new(AtomicBool::new(false)),
    };
    let (mut proxy, task) = rdpdr_worker::BlockingFolderBackend::start(
        Box::new(backend),
        &[(1, "test".to_owned())],
        cancellation.clone(),
    );
    proxy
        .handle_drive_io_request(ServerDriveIoRequest::DeviceReadRequest(DeviceReadRequest {
            device_io_request: DeviceIoRequest {
                device_id: 1,
                file_id: 1,
                completion_id: 1,
                major_function: MajorFunction::Read,
                minor_function: MinorFunction::from(0),
            },
            length: 1,
            offset: 0,
        }))
        .expect("enqueue request");
    started_rx.await.expect("old request started");
    proxy.reset().expect("new generation");
    release_tx.send(()).expect("release old request");
    tokio::time::timeout(Duration::from_secs(3), reset_rx)
        .await
        .expect("reset deadline")
        .expect("reset completed");
    assert!(
        proxy
            .poll_deferred_messages()
            .expect("new generation responses")
            .is_empty()
    );
    cancellation.cancel();
    drop(proxy);
    tokio::time::timeout(Duration::from_secs(3), task)
        .await
        .expect("join deadline")
        .expect("worker task");
}

/// 超时时原阻塞任务仍存活；释放后必须实际 join 并观察后端析构。
#[tokio::test]
async fn rdp_rdpdr_worker_timeout_retains_blocking_owner() {
    let (started_tx, started_rx) = tokio::sync::oneshot::channel();
    let (release_tx, release_rx) = mpsc::channel();
    let dropped = Arc::new(AtomicBool::new(false));
    let cancellation = CancellationToken::new();
    let backend = StalledBackend {
        started: Some(started_tx),
        release: release_rx,
        reset_completed: None,
        dropped: dropped.clone(),
    };
    let (mut proxy, mut task) = rdpdr_worker::BlockingFolderBackend::start(
        Box::new(backend),
        &[(1, "test".to_owned())],
        cancellation.clone(),
    );
    proxy
        .handle_drive_io_request(ServerDriveIoRequest::DeviceReadRequest(DeviceReadRequest {
            device_io_request: DeviceIoRequest {
                device_id: 1,
                file_id: 1,
                completion_id: 1,
                major_function: MajorFunction::Read,
                minor_function: MinorFunction::from(0),
            },
            length: 1,
            offset: 0,
        }))
        .expect("enqueue request");
    started_rx.await.expect("worker entered blocking call");
    cancellation.cancel();
    drop(proxy);
    assert!(
        tokio::time::timeout(Duration::from_millis(20), &mut task)
            .await
            .is_err()
    );
    assert!(!dropped.load(Ordering::Acquire));
    release_tx.send(()).expect("release worker");
    tokio::time::timeout(Duration::from_secs(3), task)
        .await
        .expect("join deadline")
        .expect("worker task");
    assert!(dropped.load(Ordering::Acquire));
}
