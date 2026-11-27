//! 真实 CLIPRDR 协议回归的共享测试夹具。
//!
//! @author kongweiguang

#[macro_export]
macro_rules! rdp_cliprdr_harness {
    () => {
        #[allow(unused_imports)]
        use std::{any::TypeId, borrow::Cow, fs, time::Duration};

        #[allow(unused_imports)]
        use ironrdp_cliprdr::{
            CliprdrClient,
            pdu::{
                Capabilities, ClipboardFileAttributes, ClipboardFormat, ClipboardFormatId,
                ClipboardFormatName, ClipboardGeneralCapabilityFlags, ClipboardPdu,
                ClipboardProtocolVersion, FileContentsFlags, FileContentsRequest,
                FileContentsResponse, FileDescriptor, FormatDataRequest, FormatDataResponse,
                FormatList, FormatListResponse, PackedFileList,
            },
        };
        #[allow(unused_imports)]
        use ironrdp_core::{Decode, ReadCursor, decode, encode_vec};
        #[allow(unused_imports)]
        use ironrdp_graphics::image_processing::PixelFormat;
        #[allow(unused_imports)]
        use ironrdp_pdu::{
            Action,
            input::{
                fast_path::{FastPathInputEvent, KeyboardFlags},
                mouse::PointerFlags,
            },
            mcs::{McsMessage, SendDataIndication},
            rdp::vc::{ChannelControlFlags, ChannelPduHeader},
            x224::X224,
        };
        #[allow(unused_imports)]
        use ironrdp_session::image::DecodedImage;
        #[allow(unused_imports)]
        use ironrdp_session::{ActiveStage, ActiveStageBuilder};
        #[allow(unused_imports)]
        use ironrdp_svc::{StaticChannelSet, SvcProcessor};
        #[allow(unused_imports)]
        use kerminal_application::connections::rdp_session::{
            RdpInputCommand, RdpMouseButton, RdpSessionEvent, RdpSessionMetadata, RdpSessionPhase,
        };
        #[allow(unused_imports)]
        use tokio_util::sync::CancellationToken;
        #[allow(unused_imports)]
        use uuid::Uuid;

        pub use kerminal_infrastructure::connections::rdp_embedded::{
            cliprdr, cliprdr_cache, cliprdr_download, cliprdr_files, cliprdr_image,
            cliprdr_raw_frames,
        };
        #[allow(dead_code)]
        #[path = "../src/connections/rdp_embedded/cliprdr_file_worker.rs"]
        mod cliprdr_file_worker;
        #[allow(dead_code)]
        #[path = "../src/connections/rdp_embedded/events.rs"]
        mod events;
        #[allow(dead_code)]
        #[path = "../src/connections/rdp_embedded/worker_clipboard.rs"]
        mod worker_clipboard;
        #[allow(dead_code)]
        #[path = "../src/connections/rdp_embedded/worker_clipboard_files.rs"]
        mod worker_clipboard_files;
        #[allow(dead_code)]
        #[path = "../src/connections/rdp_embedded/worker_clipboard_io.rs"]
        mod worker_clipboard_io;

        #[allow(unused_imports)]
        use kerminal_infrastructure::connections::rdp_embedded::input::RdpInputTranslator;
        #[allow(unused_imports)]
        use worker_clipboard_files::ClipboardFileManager;

        /// 使用锁定版本的真实通道处理器完成能力协商和初始格式确认。
        #[allow(dead_code)]
        async fn setup(
            root: std::path::PathBuf,
        ) -> (
            ActiveStage,
            ClipboardFileManager,
            std::sync::Arc<events::EventHub>,
            RdpSessionMetadata,
            CancellationToken,
        ) {
            let mut channels = StaticChannelSet::new();
            channels.insert(CliprdrClient::new(Box::new(
                cliprdr::TextClipboardBackend::default(),
            )));
            channels.attach_channel_id(TypeId::of::<CliprdrClient>(), 1005);
            let mut stage = ActiveStageBuilder {
                static_channels: channels,
                user_channel_id: 1001,
                io_channel_id: 1003,
                message_channel_id: None,
                share_id: 1,
                compression_type: None,
                enable_server_pointer: false,
                pointer_software_rendering: false,
            }
            .build();
            let capabilities = Capabilities::new(
                ClipboardProtocolVersion::V2,
                ClipboardGeneralCapabilityFlags::USE_LONG_FORMAT_NAMES
                    | ClipboardGeneralCapabilityFlags::STREAM_FILECLIP_ENABLED
                    | ClipboardGeneralCapabilityFlags::FILECLIP_NO_FILE_PATHS
                    | ClipboardGeneralCapabilityFlags::HUGE_FILE_SUPPORT_ENABLED,
            );
            receive(&mut stage, ClipboardPdu::Capabilities(capabilities));
            receive(&mut stage, ClipboardPdu::MonitorReady);
            let close = CancellationToken::new();
            let mut manager = ClipboardFileManager::new(Uuid::new_v4(), root, close.clone());
            let events = events::EventHub::new();
            let mut metadata = RdpSessionMetadata {
                resolution: (640, 480),
                rtt_ms: None,
                cert_sha256: None,
                cert_subject: None,
                shared_folder_names: Vec::new(),
                clipboard_ready: false,
            };
            let initial = worker_clipboard::drain(
                &mut stage,
                &mut metadata,
                &events,
                RdpSessionPhase::Connected,
                &mut manager,
            )
            .await
            .expect("initial advertisement");
            assert!(!initial.frames.is_empty());
            receive(
                &mut stage,
                ClipboardPdu::FormatListResponse(FormatListResponse::Ok),
            );
            worker_clipboard::drain(
                &mut stage,
                &mut metadata,
                &events,
                RdpSessionPhase::Connected,
                &mut manager,
            )
            .await
            .expect("ready");
            (stage, manager, events, metadata, close)
        }

        /// 将远端 PDU 交给同一个真实 CliprdrClient，保留自动产生的协议响应。
        #[allow(dead_code)]
        fn receive(stage: &mut ActiveStage, pdu: ClipboardPdu<'_>) -> Vec<ironrdp_svc::SvcMessage> {
            stage
                .get_svc_processor_mut::<CliprdrClient>()
                .expect("channel")
                .process(&encode_vec(&pdu).expect("encode PDU"))
                .expect("process PDU")
        }

        /// 有截止时间地等待后台文件线程，避免用固定长睡眠假定 I/O 已完成。
        #[allow(dead_code)]
        async fn next_frame(
            stage: &mut ActiveStage,
            manager: &mut ClipboardFileManager,
            events: &events::EventHub,
        ) -> Vec<u8> {
            tokio::time::timeout(Duration::from_secs(5), async {
                loop {
                    for frame in manager
                        .poll(stage, events, RdpSessionPhase::Connected)
                        .expect("poll")
                    {
                        if !frame.is_empty() {
                            return frame;
                        }
                    }
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            })
            .await
            .expect("file worker deadline")
        }

        /// 解码 worker 产生的 MCS 请求，确保实际线上文件响应而不是伪造的返回值。
        #[allow(dead_code)]
        fn file_response(frame: &[u8]) -> (u32, Vec<u8>, bool) {
            let X224(McsMessage::SendDataRequest(message)) =
                decode::<X224<McsMessage<'_>>>(frame).expect("MCS")
            else {
                panic!("request")
            };
            let mut cursor = ReadCursor::new(&message.user_data);
            ChannelPduHeader::decode(&mut cursor).expect("SVC header");
            let ClipboardPdu::FileContentsResponse(response) =
                ClipboardPdu::decode(&mut cursor).expect("response")
            else {
                panic!("file response")
            };
            (
                response.stream_id(),
                response.data().to_vec(),
                response.is_error(),
            )
        }

        /// 从真实 MCS 输出还原文件请求，核对分块上限和请求索引。
        #[allow(dead_code)]
        fn file_request(frame: &[u8]) -> FileContentsRequest {
            let X224(McsMessage::SendDataRequest(message)) =
                decode::<X224<McsMessage<'_>>>(frame).expect("MCS")
            else {
                panic!("request")
            };
            let mut cursor = ReadCursor::new(&message.user_data);
            ChannelPduHeader::decode(&mut cursor).expect("SVC header");
            let ClipboardPdu::FileContentsRequest(request) =
                ClipboardPdu::decode(&mut cursor).expect("PDU")
            else {
                panic!("file request")
            };
            request
        }

        /// 构造服务器方向的 MCS/SVC 帧，使门禁输出可直接进入真实 ActiveStage。
        #[allow(dead_code)]
        fn incoming_frame(pdu: &[u8]) -> Vec<u8> {
            let header = ChannelPduHeader {
                length: pdu.len() as u32,
                flags: ChannelControlFlags::FLAG_FIRST | ChannelControlFlags::FLAG_LAST,
            };
            let mut data = encode_vec(&header).expect("SVC header");
            data.extend_from_slice(pdu);
            encode_vec(&X224(SendDataIndication {
                initiator_id: 1001,
                channel_id: 1005,
                user_data: Cow::Owned(data),
            }))
            .expect("MCS")
        }
    };
}
