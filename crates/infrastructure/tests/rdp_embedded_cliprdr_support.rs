//! A shared test fixture that represents the return of the true CLIPRDR protocol.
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

        /// Use the real channel processor with locked versions to complete capability negotiation and initial format confirmation.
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

        /// Pass the remote PDUs to the same Real CliprdrClient instance. Keep the automatically generated protocol responses intact.
        #[allow(dead_code)]
        fn receive(stage: &mut ActiveStage, pdu: ClipboardPdu<'_>) -> Vec<ironrdp_svc::SvcMessage> {
            stage
                .get_svc_processor_mut::<CliprdrClient>()
                .expect("channel")
                .process(&encode_vec(&pdu).expect("encode PDU"))
                .expect("process PDU")
        }

        /// Wait for the background file thread until a specified time limit has passed. This prevents the assumption that I/O operations are complete during fixed-length sleep periods.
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

        /// Decodes the MCS requests generated by the decoding worker, ensuring that the actual file responses are used instead of fake values.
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

        /// Request a file restoration from the actual MCS output. Verify the maximum number of blocks allowed and the index number of the request.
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

        /// Construct an MCS/SVC frame for the server direction, so that the output from the gate can directly enter the real ActiveStage.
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
