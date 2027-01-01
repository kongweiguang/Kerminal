//! Verify the boundaries for graphical negotiation and frame submission provided by the built-in RDP protocol.
//!
//! @author kongweiguang

#[allow(dead_code)]
#[path = "../src/connections/rdp_embedded/channels.rs"]
mod channels;
#[path = "../src/connections/rdp_embedded/config.rs"]
mod config;
#[allow(dead_code)]
#[path = "../src/connections/rdp_embedded/dvc_channel.rs"]
mod dvc_channel;
#[allow(dead_code)]
#[path = "../src/connections/rdp_embedded/dvc_guard.rs"]
mod dvc_guard;
#[allow(dead_code)]
#[path = "../src/connections/rdp_embedded/egfx.rs"]
mod egfx;
#[allow(dead_code)]
#[path = "../src/connections/rdp_embedded/events.rs"]
mod events;
#[path = "../src/connections/rdp_embedded/framebuffer.rs"]
mod framebuffer;
#[allow(dead_code)]
#[path = "../src/connections/rdp_embedded/presentation.rs"]
mod presentation;

use std::{any::TypeId, sync::Arc, time::Duration};

use ironrdp_core::{decode, encode_vec};
use ironrdp_displaycontrol::pdu::{DisplayControlCapabilities, DisplayControlPdu};
use ironrdp_dvc::{
    DrdynvcClient, DvcProcessor,
    pdu::{
        ClosePdu, CreateRequestPdu, DataFirstCompressedPdu, DataFirstPdu, DataPdu, DrdynvcDataPdu,
        DrdynvcServerPdu,
    },
};
use ironrdp_egfx::{
    decode::{DecodedFrame, DecoderError, DecoderResult, H264Decoder},
    pdu::{
        Avc420BitmapStream, CapabilitiesConfirmPdu, CapabilitiesV8Flags, CapabilitySet, Codec1Type,
        Color, CreateSurfacePdu, EndFramePdu, GfxPdu, MapSurfaceToOutputPdu, PixelFormat,
        QuantQuality, ResetGraphicsPdu, SolidFillPdu, StartFramePdu, Timestamp, WireToSurface1Pdu,
    },
};
use ironrdp_graphics::{image_processing::PixelFormat as ImageFormat, zgfx};
use ironrdp_pdu::{
    geometry::{ExclusiveRectangle, InclusiveRectangle},
    rdp::vc::{ChannelControlFlags, ChannelPduHeader},
};
use ironrdp_session::{ActiveStageBuilder, image::DecodedImage};
use ironrdp_svc::{StaticChannelSet, SvcProcessor};
use kerminal_application::connections::rdp_session::{
    RdpDirtyTile, RdpSessionEvent, RdpSessionTarget,
};
use kerminal_domain::{connections::HostEndpoint, identity::HostId};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

/// Use the local target authentication configuration without credentials. No real server is connected during the process.
fn target() -> RdpSessionTarget {
    RdpSessionTarget {
        host_id: HostId::new(),
        host_name: "test".to_owned(),
        endpoint: HostEndpoint {
            host: "localhost".to_owned(),
            port: 3389,
            username: "user".to_owned(),
        },
        password: None,
        initial_width: 1280,
        initial_height: 720,
        scale_percent: 100,
        shared_folders: Vec::new(),
    }
}

/// Capacity negotiation must allow the server to create dynamic graphical channels; otherwise, only the old bitmap path will be received.
#[test]
fn rdp_egfx_connector_advertises_dynamic_graphics() {
    let config = config::connector_config(target()).expect("connector config");
    assert!(config.support_dyn_vc_gfx_protocol);
}

/// By using the real IronRDP encoding and ZGFX packaging, dynamic channels are created, preventing the use of fake callbacks to replace the actual protocol path.
fn send(channel: &mut egfx::GraphicsChannel, pdus: &[GfxPdu]) -> usize {
    let mut bytes = Vec::new();
    for pdu in pdus {
        bytes.extend(encode_vec(pdu).expect("encode EGFX PDU"));
    }
    channel
        .process(7, &zgfx::wrap_uncompressed(&bytes))
        .expect("process EGFX")
        .len()
}

/// Use the real capabilities from the upstream side, reset the output, and apply surface mapping to override the channel initialization order.
fn setup(channel: &mut egfx::GraphicsChannel, width: u16, height: u16) {
    channel.start(7).expect("advertise capabilities");
    send(
        channel,
        &[
            GfxPdu::CapabilitiesConfirm(CapabilitiesConfirmPdu::from_typed(&CapabilitySet::V8 {
                flags: CapabilitiesV8Flags::SMALL_CACHE,
            })),
            GfxPdu::ResetGraphics(ResetGraphicsPdu {
                width: u32::from(width),
                height: u32::from(height),
                monitors: vec![],
            }),
            GfxPdu::CreateSurface(CreateSurfacePdu {
                surface_id: 1,
                width,
                height,
                pixel_format: PixelFormat::XRgb,
            }),
            GfxPdu::MapSurfaceToOutput(MapSurfaceToOutputPdu {
                surface_id: 1,
                output_origin_x: 0,
                output_origin_y: 0,
            }),
        ],
    );
}

/// The same frame can be distributed across multiple channel messages. The timestamp and frame number use stable, externally independent samples.
fn start(frame_id: u32) -> GfxPdu {
    GfxPdu::StartFrame(StartFramePdu {
        timestamp: Timestamp {
            milliseconds: 0,
            seconds: 0,
            minutes: 0,
            hours: 0,
        },
        frame_id,
    })
}

/// Verify the order of upstream synthesis and target BGRA through asymmetric channel values.
fn fill(rect: ExclusiveRectangle, r: u8, g: u8, b: u8) -> GfxPdu {
    GfxPdu::SolidFill(SolidFillPdu {
        surface_id: 1,
        fill_pixel: Color { b, g, r, xa: 0 },
        rectangles: vec![rect],
    })
}

/// Testing rectangles using the lower-right boundary of EGFX doesn’t make any semantic sense.
fn rect(left: u16, top: u16, right: u16, bottom: u16) -> ExclusiveRectangle {
    ExclusiveRectangle {
        left,
        top,
        right,
        bottom,
    }
}

/// The compacted area doesn’t represent the entire screen of data; during cutting, it’s still necessary to skip those rows according to the original area width.
#[test]
fn rdp_egfx_rgba_region_converts_and_clips_with_original_stride() {
    let mut framebuffer = framebuffer::TileFramebuffer::new(2, 2).expect("framebuffer");
    framebuffer.take_dirty_tiles();
    framebuffer
        .update_rgba_region(
            &[1, 2, 3, 4, 9, 8, 7, 6, 5, 6, 7, 8, 4, 3, 2, 1],
            rect(1, 0, 3, 2),
        )
        .expect("clipped RGBA");
    let tiles = framebuffer.take_dirty_tiles();
    assert_eq!(
        &*tiles[0].bgra_bytes,
        &[0, 0, 0, 0, 3, 2, 1, 4, 0, 0, 0, 0, 7, 6, 5, 8]
    );
    assert!(
        framebuffer
            .update_rgba_region(&[1, 2, 3], rect(0, 0, 1, 1))
            .is_err()
    );
    framebuffer
        .update_rgba_region(&[1, 2, 3, 4], rect(4, 4, 5, 5))
        .expect("outside");
    assert!(framebuffer.take_dirty_tiles().is_empty());
}

/// The actual StartFrame/Draw/EndFrame sequence does not involve any tile events before its end. Only one complete batch of events is published after the sequence has completed.
#[tokio::test]
async fn rdp_egfx_commits_multiple_updates_only_after_end_frame() {
    let mut channel = egfx::GraphicsChannel::new(None);
    let hub = events::EventHub::new();
    let mut stream = hub.subscribe().expect("subscribe");
    stream
        .recv(CancellationToken::new())
        .await
        .expect("initial");
    let mut presentation = presentation::FramePresentation::new(2, 2).expect("presentation");
    setup(&mut channel, 2, 2);
    for event in channel.take_events() {
        presentation.graphics_event(event, &hub).expect("reset");
    }
    send(&mut channel, &[start(1), fill(rect(0, 0, 2, 1), 1, 2, 3)]);
    send(&mut channel, &[fill(rect(0, 1, 2, 2), 4, 5, 6)]);
    assert!(channel.take_events().is_empty());
    assert!(!presentation.is_ready());
    assert_eq!(
        send(
            &mut channel,
            &[GfxPdu::EndFrame(EndFramePdu { frame_id: 1 })]
        ),
        1
    );
    let mut frames = channel.take_events();
    assert_eq!(frames.len(), 1);
    presentation
        .graphics_event(frames.pop_front().expect("frame"), &hub)
        .expect("commit");
    assert!(matches!(
        stream.recv(CancellationToken::new()).await.expect("resize"),
        Some(RdpSessionEvent::FrameResized {
            width: 2,
            height: 2,
            ..
        })
    ));
    let Some(RdpSessionEvent::TilesUpdated { tiles, .. }) =
        stream.recv(CancellationToken::new()).await.expect("tiles")
    else {
        panic!("tiles expected")
    };
    assert_eq!(
        &*tiles[0].bgra_bytes,
        &[3, 2, 1, 255, 3, 2, 1, 255, 6, 5, 4, 255, 6, 5, 4, 255]
    );
    assert!(matches!(
        stream
            .recv(CancellationToken::new())
            .await
            .expect("connected"),
        Some(RdpSessionEvent::PhaseChanged { .. })
    ));
    assert!(
        tokio::time::timeout(Duration::ZERO, stream.recv(CancellationToken::new()))
            .await
            .is_err()
    );
}

/// An empty EndFrame that has no mapped surfaces or updated pixels should not mark a session as connected, even if there is no screen displayed yet.
#[tokio::test]
async fn rdp_egfx_empty_first_frame_stays_waiting() {
    let mut channel = egfx::GraphicsChannel::new(None);
    channel.start(7).expect("advertise");
    let hub = events::EventHub::new();
    let mut presentation = presentation::FramePresentation::new(1, 1).expect("presentation");
    send(
        &mut channel,
        &[
            GfxPdu::CapabilitiesConfirm(CapabilitiesConfirmPdu::from_typed(&CapabilitySet::V8 {
                flags: CapabilitiesV8Flags::SMALL_CACHE,
            })),
            GfxPdu::ResetGraphics(ResetGraphicsPdu {
                width: 1,
                height: 1,
                monitors: vec![],
            }),
            start(1),
            GfxPdu::EndFrame(EndFramePdu { frame_id: 1 }),
        ],
    );
    for event in channel.take_events() {
        presentation.graphics_event(event, &hub).expect("event");
    }
    assert!(!presentation.is_ready());
    let mut stream = hub.subscribe().expect("subscribe");
    stream
        .recv(CancellationToken::new())
        .await
        .expect("initial phase");
    assert!(
        tokio::time::timeout(Duration::ZERO, stream.recv(CancellationToken::new()))
            .await
            .is_err()
    );
}

/// The two EndFrames within a compressed channel message must also be extracted separately, and each should be acknowledged with a corresponding frame.
#[tokio::test]
async fn rdp_egfx_preserves_multiple_frames_in_one_message() {
    let mut channel = egfx::GraphicsChannel::new(None);
    let hub = events::EventHub::new();
    let mut presentation = presentation::FramePresentation::new(1, 1).expect("presentation");
    setup(&mut channel, 1, 1);
    for event in channel.take_events() {
        presentation.graphics_event(event, &hub).expect("reset");
    }
    let responses = send(
        &mut channel,
        &[
            start(1),
            fill(rect(0, 0, 1, 1), 1, 2, 3),
            GfxPdu::EndFrame(EndFramePdu { frame_id: 1 }),
            start(2),
            fill(rect(0, 0, 1, 1), 4, 5, 6),
            GfxPdu::EndFrame(EndFramePdu { frame_id: 2 }),
        ],
    );
    assert_eq!(responses, 2);
    let mut frames = channel.take_events();
    assert_eq!(frames.len(), 2);
    presentation
        .graphics_event(frames.pop_front().expect("first"), &hub)
        .expect("commit");
    let mut first = hub.subscribe().expect("first snapshot");
    first.recv(CancellationToken::new()).await.expect("phase");
    first.recv(CancellationToken::new()).await.expect("size");
    let Some(RdpSessionEvent::TilesUpdated { tiles, .. }) = first
        .recv(CancellationToken::new())
        .await
        .expect("first pixels")
    else {
        panic!("tiles expected")
    };
    assert_eq!(&*tiles[0].bgra_bytes, &[3, 2, 1, 255]);
    presentation
        .graphics_event(frames.pop_front().expect("second"), &hub)
        .expect("commit");
    let Some(RdpSessionEvent::TilesUpdated { tiles, .. }) = first
        .recv(CancellationToken::new())
        .await
        .expect("second pixels")
    else {
        panic!("tiles expected")
    };
    assert_eq!(&*tiles[0].bgra_bytes, &[6, 5, 4, 255]);
}

/// The reset only replaces the producer buffer; size events are sent and subscription snapshots are replaced only after a new EndFrame is created.
#[tokio::test]
async fn rdp_egfx_reset_preserves_old_snapshot_until_complete_frame() {
    let mut channel = egfx::GraphicsChannel::new(None);
    let hub = events::EventHub::new();
    let mut presentation = presentation::FramePresentation::new(1, 1).expect("presentation");
    setup(&mut channel, 1, 1);
    send(
        &mut channel,
        &[
            start(1),
            fill(rect(0, 0, 1, 1), 1, 2, 3),
            GfxPdu::EndFrame(EndFramePdu { frame_id: 1 }),
        ],
    );
    for event in channel.take_events() {
        presentation
            .graphics_event(event, &hub)
            .expect("first frame");
    }
    send(
        &mut channel,
        &[GfxPdu::ResetGraphics(ResetGraphicsPdu {
            width: 2,
            height: 1,
            monitors: vec![],
        })],
    );
    for event in channel.take_events() {
        presentation.graphics_event(event, &hub).expect("reset");
    }
    send(
        &mut channel,
        &[start(20), GfxPdu::EndFrame(EndFramePdu { frame_id: 20 })],
    );
    for event in channel.take_events() {
        presentation
            .graphics_event(event, &hub)
            .expect("empty frame");
    }
    let mut snapshot = hub.subscribe().expect("old snapshot");
    snapshot
        .recv(CancellationToken::new())
        .await
        .expect("phase");
    assert!(matches!(
        snapshot
            .recv(CancellationToken::new())
            .await
            .expect("old size"),
        Some(RdpSessionEvent::FrameResized {
            width: 1,
            height: 1,
            ..
        })
    ));
    assert!(matches!(
        snapshot
            .recv(CancellationToken::new())
            .await
            .expect("old pixels"),
        Some(RdpSessionEvent::TilesUpdated { .. })
    ));
    send(
        &mut channel,
        &[
            GfxPdu::CreateSurface(CreateSurfacePdu {
                surface_id: 1,
                width: 2,
                height: 1,
                pixel_format: PixelFormat::XRgb,
            }),
            GfxPdu::MapSurfaceToOutput(MapSurfaceToOutputPdu {
                surface_id: 1,
                output_origin_x: 0,
                output_origin_y: 0,
            }),
            start(2),
            fill(rect(0, 0, 2, 1), 4, 5, 6),
            GfxPdu::EndFrame(EndFramePdu { frame_id: 2 }),
        ],
    );
    for event in channel.take_events() {
        presentation.graphics_event(event, &hub).expect("new frame");
    }
    assert!(matches!(
        snapshot
            .recv(CancellationToken::new())
            .await
            .expect("new size"),
        Some(RdpSessionEvent::FrameResized {
            width: 2,
            height: 1,
            ..
        })
    ));
    assert!(matches!(
        snapshot
            .recv(CancellationToken::new())
            .await
            .expect("new pixels"),
        Some(RdpSessionEvent::TilesUpdated { .. })
    ));
}

/// The continuous old bitmap strips extend the silence period, but the submission will be done no later than the upper limit specified for the first entry.
#[test]
fn rdp_legacy_coalesces_strips_with_bounded_wait() {
    let hub = events::EventHub::new();
    let mut presentation = presentation::FramePresentation::new(1, 2).expect("presentation");
    let image = DecodedImage::new(ImageFormat::BgrA32, 1, 2);
    let start = Instant::now();
    let upper = InclusiveRectangle {
        left: 0,
        top: 0,
        right: 0,
        bottom: 0,
    };
    let lower = InclusiveRectangle {
        left: 0,
        top: 1,
        right: 0,
        bottom: 1,
    };
    presentation
        .legacy_update(&image, upper, start)
        .expect("upper strip");
    assert!(
        !presentation
            .flush_legacy(&hub, start + Duration::from_millis(5))
            .expect("not due")
    );
    presentation
        .legacy_update(&image, lower.clone(), start + Duration::from_millis(5))
        .expect("lower strip");
    assert!(
        !presentation
            .flush_legacy(&hub, start + Duration::from_millis(10))
            .expect("not quiet")
    );
    assert!(
        presentation
            .flush_legacy(&hub, start + Duration::from_millis(11))
            .expect("quiet")
    );
    let next = start + Duration::from_millis(20);
    for offset in (0..=30).step_by(5) {
        presentation
            .legacy_update(&image, lower.clone(), next + Duration::from_millis(offset))
            .expect("continuous strip");
    }
    assert_eq!(
        presentation.legacy_deadline(),
        Some(next + Duration::from_millis(32))
    );
    assert!(
        !presentation
            .flush_legacy(&hub, next + Duration::from_millis(31))
            .expect("before cap")
    );
    assert!(
        !presentation
            .flush_legacy(&hub, next + Duration::from_millis(32))
            .expect("cap commits without changing connected state")
    );
    assert!(presentation.legacy_deadline().is_none());
}

/// The compressed historical data continues across DVC messages. The confirmed packets still need to carry the actual frameId.
#[test]
fn rdp_egfx_compressed_history_and_acknowledgements_survive_frame_splitting() {
    let mut channel = egfx::GraphicsChannel::new(None);
    let mut compressor = zgfx::Compressor::new();
    channel.start(7).expect("advertise");
    let setup = [
        GfxPdu::CapabilitiesConfirm(CapabilitiesConfirmPdu::from_typed(&CapabilitySet::V8 {
            flags: CapabilitiesV8Flags::SMALL_CACHE,
        })),
        GfxPdu::ResetGraphics(ResetGraphicsPdu {
            width: 1,
            height: 1,
            monitors: vec![],
        }),
        GfxPdu::CreateSurface(CreateSurfacePdu {
            surface_id: 1,
            width: 1,
            height: 1,
            pixel_format: PixelFormat::XRgb,
        }),
        GfxPdu::MapSurfaceToOutput(MapSurfaceToOutputPdu {
            surface_id: 1,
            output_origin_x: 0,
            output_origin_y: 0,
        }),
    ];
    let first = [
        start(11),
        fill(rect(0, 0, 1, 1), 1, 2, 3),
        GfxPdu::EndFrame(EndFramePdu { frame_id: 11 }),
    ];
    let second = [
        start(12),
        fill(rect(0, 0, 1, 1), 4, 5, 6),
        GfxPdu::EndFrame(EndFramePdu { frame_id: 12 }),
    ];
    for (pdus, expected) in [
        (&setup[..], None),
        (&first[..], Some(11)),
        (&second[..], Some(12)),
    ] {
        let mut raw = Vec::new();
        for pdu in pdus {
            raw.extend(encode_vec(pdu).expect("PDU"));
        }
        let compressed =
            zgfx::compress_and_wrap_egfx(&raw, &mut compressor, zgfx::CompressionMode::Always)
                .expect("compress");
        let responses = channel.process(7, &compressed).expect("compressed message");
        match expected {
            Some(frame_id) => {
                assert_eq!(responses.len(), 1);
                let encoded = encode_vec(responses[0].as_ref()).expect("encode ack");
                assert!(
                    matches!(decode::<GfxPdu>(&encoded).expect("decode ack"), GfxPdu::FrameAcknowledge(ack) if ack.frame_id == frame_id)
                );
            }
            None => assert!(responses.is_empty()),
        }
    }
    assert_eq!(channel.take_events().len(), 3);
}

/// Upstream activation only re-creates the Fast-Path; the graphics channel remains active. After it is turned off, the factory allows it to be reopened again.
#[test]
fn rdp_egfx_channel_survives_reactivation_and_reopens() {
    let mut dynamic = DrdynvcClient::new()
        .with_dynamic_channel_factory(ironrdp_egfx::CHANNEL_NAME, || {
            egfx::GraphicsChannel::new(None)
        });
    let open = |client: &mut DrdynvcClient, id| {
        let create = DrdynvcServerPdu::Create(CreateRequestPdu::new(
            id,
            ironrdp_egfx::CHANNEL_NAME.to_owned(),
        ));
        client
            .process(&encode_vec(&create).expect("create PDU"))
            .expect("open DVC");
    };
    open(&mut dynamic, 7);
    assert_eq!(
        dynamic
            .get_dvc::<egfx::GraphicsChannel>()
            .expect("first channel")
            .channel_id(),
        7
    );
    let mut channels = StaticChannelSet::new();
    channels.insert(dvc_channel::DvcChannel::new(dynamic));
    channels.attach_channel_id(TypeId::of::<dvc_channel::DvcChannel>(), 1004);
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
    assert!(stage.reactivate(1003, 1001, 2, false, false, 1600));
    assert_eq!(
        stage
            .get_svc_processor::<dvc_channel::DvcChannel>()
            .expect("drdynvc")
            .client
            .get_dvc::<egfx::GraphicsChannel>()
            .expect("preserved channel")
            .channel_id(),
        7
    );
    let dynamic = &mut stage
        .get_svc_processor_mut::<dvc_channel::DvcChannel>()
        .expect("drdynvc")
        .client;
    let close = DrdynvcServerPdu::Close(ClosePdu::new(7));
    dynamic
        .process(&encode_vec(&close).expect("close PDU"))
        .expect("close DVC");
    assert!(dynamic.get_dvc::<egfx::GraphicsChannel>().is_none());
    open(dynamic, 8);
    assert_eq!(
        dynamic
            .get_dvc::<egfx::GraphicsChannel>()
            .expect("reopened channel")
            .channel_id(),
        8
    );
}

/// When the system lacks Media Foundation components, it’s still necessary to provide notifications regarding such limitations. When Media Foundation is available, ensure that the true YUV format is supported by the system.
#[cfg(windows)]
#[tokio::test]
async fn rdp_egfx_windows_decoder_initialization_and_fallback() {
    let mut init = egfx::DecoderInitialization::default();
    init.start();
    let decoder = init.finish().await;
    println!("Media Foundation H.264 available: {}", decoder.is_some());
    let mut channel = egfx::GraphicsChannel::new(decoder);
    assert!(
        !channel
            .start(7)
            .expect("capability advertisement")
            .is_empty()
    );
}

/// Construct complete or split static virtual channel messages using real channel headers.
fn svc_fragment(payload: &[u8], length: u32, flags: ChannelControlFlags) -> Vec<u8> {
    let mut bytes = encode_vec(&ChannelPduHeader { length, flags }).expect("SVC header");
    bytes.extend_from_slice(payload);
    bytes
}

/// Static channels do not announce the inability to receive external compression. The EGFX’s own ZGFX is not affected by this setting.
#[test]
fn rdp_egfx_drdynvc_does_not_advertise_static_compression() {
    let wrapped = dvc_channel::DvcChannel::new(DrdynvcClient::new());
    assert_eq!(
        wrapped.compression_condition(),
        ironrdp_svc::CompressionCondition::Never
    );
    assert!(wrapped.channel_options().is_empty());
}

/// After being packaged as a static channel, the request to adjust the encoding link is still announced through the real display control capabilities.
#[test]
fn rdp_egfx_drdynvc_wrapper_keeps_display_control_usable() {
    let mut dynamic = DrdynvcClient::new().with_dynamic_channel(channels::display_control_client());
    let create = DrdynvcServerPdu::Create(CreateRequestPdu::new(
        9,
        ironrdp_displaycontrol::CHANNEL_NAME.to_owned(),
    ));
    dynamic
        .process(&encode_vec(&create).expect("create"))
        .expect("open");
    let caps = DisplayControlPdu::Caps(DisplayControlCapabilities::single_monitor());
    let caps = DrdynvcServerPdu::Data(DrdynvcDataPdu::Data(DataPdu::new(
        9,
        encode_vec(&caps).expect("caps"),
    )));
    dynamic
        .process(&encode_vec(&caps).expect("DVC caps"))
        .expect("receive caps");
    let mut static_channels = StaticChannelSet::new();
    static_channels.insert(dvc_channel::DvcChannel::new(dynamic));
    static_channels.attach_channel_id(TypeId::of::<dvc_channel::DvcChannel>(), 1004);
    let mut stage = ActiveStageBuilder {
        static_channels,
        user_channel_id: 1001,
        io_channel_id: 1003,
        message_channel_id: None,
        share_id: 1,
        compression_type: None,
        enable_server_pointer: false,
        pointer_software_rendering: false,
    }
    .build();
    assert_eq!(channels::display_control_ready(&mut stage), Some(true));
    assert!(
        !channels::encode_display_control_resize(&mut stage, 1280, 720, 100)
            .expect("resize")
            .is_empty()
    );
}

/// Ultra-long declarations will be rejected before entering the upstream in any DVC shard. The split static channel headers cannot bypass these checks either.
#[test]
fn rdp_egfx_dvc_guard_rejects_oversized_dynamic_messages_before_reassembly() {
    let mut gate = dvc_guard::DvcGate::default();
    for data in [
        DrdynvcDataPdu::DataFirst(DataFirstPdu::new(7, 256 * 1024 * 1024 + 1, vec![1])),
        DrdynvcDataPdu::DataFirstCompressed(DataFirstCompressedPdu::new(
            7,
            256 * 1024 * 1024 + 1,
            vec![1],
        )),
    ] {
        let payload = encode_vec(&DrdynvcServerPdu::Data(data)).expect("DVC");
        let split = 1;
        let length = u32::try_from(payload.len()).expect("length");
        let first = svc_fragment(&payload[..split], length, ChannelControlFlags::FLAG_FIRST);
        let last = svc_fragment(&payload[split..], length, ChannelControlFlags::FLAG_LAST);
        assert!(matches!(
            gate.inspect(&first, b"first").expect("pending"),
            dvc_guard::DvcDecision::Pending
        ));
        assert!(gate.inspect(&last, b"last").is_err());
        gate = dvc_guard::DvcGate::default();
    }
    let payload = encode_vec(&DrdynvcServerPdu::Data(DrdynvcDataPdu::DataFirst(
        DataFirstPdu::new(7, 5000, vec![1]),
    )))
    .expect("DVC");
    let length = u32::try_from(payload.len()).expect("length");
    let first = svc_fragment(&payload[..1], length, ChannelControlFlags::FLAG_FIRST);
    let last = svc_fragment(&payload[1..], length, ChannelControlFlags::FLAG_LAST);
    assert!(matches!(
        gate.inspect(&first, b"first").expect("pending"),
        dvc_guard::DvcDecision::Pending
    ));
    let dvc_guard::DvcDecision::Buffered(frames) =
        gate.inspect(&last, b"last").expect("valid fragments")
    else {
        panic!("buffered frames expected")
    };
    assert_eq!(frames, vec![b"first".to_vec(), b"last".to_vec()]);
}

/// Prevent the other party from creating countless graphical channels at the same time; after closing the original channel, it is allowed to be recreated with a new ID.
#[test]
fn rdp_egfx_dvc_guard_limits_concurrent_graphics_channels() {
    let mut gate = dvc_guard::DvcGate::default();
    let packet = |pdu| {
        let payload = encode_vec(&pdu).expect("DVC");
        svc_fragment(
            &payload,
            u32::try_from(payload.len()).expect("length"),
            ChannelControlFlags::FLAG_FIRST | ChannelControlFlags::FLAG_LAST,
        )
    };
    let open = packet(DrdynvcServerPdu::Create(CreateRequestPdu::new(
        7,
        ironrdp_egfx::CHANNEL_NAME.to_owned(),
    )));
    let duplicate = packet(DrdynvcServerPdu::Create(CreateRequestPdu::new(
        8,
        ironrdp_egfx::CHANNEL_NAME.to_owned(),
    )));
    let close = packet(DrdynvcServerPdu::Close(ClosePdu::new(7)));
    assert!(matches!(
        gate.inspect(&open, b"open").expect("first channel"),
        dvc_guard::DvcDecision::Direct
    ));
    assert!(gate.inspect(&duplicate, b"duplicate").is_err());
    assert!(matches!(
        gate.inspect(&close, b"close").expect("close"),
        dvc_guard::DvcDecision::Direct
    ));
    assert!(matches!(
        gate.inspect(&duplicate, b"reopen").expect("reopen"),
        dvc_guard::DvcDecision::Direct
    ));
}

/// When subscribers are behind in their updates, they can skip complete old frames. However, the latest batch of updates received must include both the previous and next frames.
#[tokio::test]
async fn rdp_egfx_slow_subscriber_gets_complete_latest_frame() {
    let mut channel = egfx::GraphicsChannel::new(None);
    let hub = events::EventHub::new();
    let mut stream = hub.subscribe().expect("subscribe");
    stream.recv(CancellationToken::new()).await.expect("phase");
    let mut presentation = presentation::FramePresentation::new(1, 2).expect("presentation");
    setup(&mut channel, 1, 2);
    send(
        &mut channel,
        &[
            start(1),
            fill(rect(0, 0, 1, 2), 1, 2, 3),
            GfxPdu::EndFrame(EndFramePdu { frame_id: 1 }),
            start(2),
            fill(rect(0, 0, 1, 1), 4, 5, 6),
            fill(rect(0, 1, 1, 2), 7, 8, 9),
            GfxPdu::EndFrame(EndFramePdu { frame_id: 2 }),
        ],
    );
    for event in channel.take_events() {
        presentation.graphics_event(event, &hub).expect("commit");
    }
    assert!(matches!(
        stream.recv(CancellationToken::new()).await.expect("size"),
        Some(RdpSessionEvent::FrameResized { .. })
    ));
    assert!(matches!(
        stream
            .recv(CancellationToken::new())
            .await
            .expect("connected"),
        Some(RdpSessionEvent::PhaseChanged { .. })
    ));
    let Some(RdpSessionEvent::TilesUpdated { generation, tiles }) = stream
        .recv(CancellationToken::new())
        .await
        .expect("latest frame")
    else {
        panic!("tiles expected")
    };
    assert_eq!(generation, 2);
    assert_eq!(&*tiles[0].bgra_bytes, &[6, 5, 4, 255, 9, 8, 7, 255]);
}

/// Delayed frames can be skipped, but new images that are scheduled to be delivered after the clipboard events cannot be preempted using old notifications.
#[tokio::test]
async fn rdp_egfx_coalesced_frames_preserve_intervening_event_order() {
    let hub = events::EventHub::new();
    let tile = |value| RdpDirtyTile {
        col: 0,
        row: 0,
        width: 1,
        height: 1,
        bgra_bytes: Arc::from([value, 0, 0, 255]),
    };
    hub.publish_frame(Some((1, 1, 256)), 1, vec![tile(1)])
        .expect("initial frame");
    let mut stream = hub.subscribe().expect("subscribe");
    for _ in 0..3 {
        stream
            .recv(CancellationToken::new())
            .await
            .expect("initial state");
    }
    hub.publish_frame(None, 2, vec![tile(2)])
        .expect("frame before clipboard");
    hub.publish(RdpSessionEvent::ClipboardTextReceived("value".to_owned()))
        .expect("clipboard");
    hub.publish_frame(None, 3, vec![tile(3)])
        .expect("frame after clipboard");
    assert!(matches!(
        stream
            .recv(CancellationToken::new())
            .await
            .expect("clipboard first"),
        Some(RdpSessionEvent::ClipboardTextReceived(_))
    ));
    let Some(RdpSessionEvent::TilesUpdated { generation, tiles }) = stream
        .recv(CancellationToken::new())
        .await
        .expect("latest frame")
    else {
        panic!("tiles expected")
    };
    assert_eq!(generation, 3);
    assert_eq!(&*tiles[0].bgra_bytes, &[3, 0, 0, 255]);
}

/// Construct the actual AVC420 line format; the decoder only needs a non-empty placeholder code stream to trigger the call.
fn avc_update() -> GfxPdu {
    let region = rect(0, 0, 1, 1);
    let stream = Avc420BitmapStream {
        rectangles: vec![region.clone()],
        quant_qual_vals: vec![QuantQuality {
            quantization_parameter: 22,
            progressive: false,
            quality: 100,
        }],
        data: &[0],
    };
    GfxPdu::WireToSurface1(WireToSurface1Pdu {
        surface_id: 1,
        codec_id: Codec1Type::Avc420,
        pixel_format: PixelFormat::XRgb,
        destination_rectangle: region,
        bitmap_data: encode_vec(&stream).expect("AVC stream"),
    })
}

/// When no decoder is available, it will refuse to process AVC packets that violate the negotiated parameters. This prevents the upstream side from simply skipping these packets and instead delivering empty frames instead.
#[test]
fn rdp_egfx_rejects_avc_when_no_decoder_is_available() {
    let mut channel = egfx::GraphicsChannel::new(None);
    setup(&mut channel, 1, 1);
    channel.take_events();
    let mut bytes = encode_vec(&start(1)).expect("start");
    bytes.extend(encode_vec(&avc_update()).expect("AVC"));
    bytes.extend(encode_vec(&GfxPdu::EndFrame(EndFramePdu { frame_id: 1 })).expect("end"));
    assert!(
        channel
            .process(7, &zgfx::wrap_uncompressed(&bytes))
            .is_err()
    );
    assert!(channel.take_events().is_empty());
}

/// If the decoding of the subsequent frame of the same message fails, we will first retain the already decoded frames and their corresponding acknowledgments. Then, we will clearly report the failure.
#[test]
fn rdp_egfx_preserves_completed_frame_before_later_decode_failure() {
    let mut channel = egfx::GraphicsChannel::new(None);
    setup(&mut channel, 1, 1);
    channel.take_events();
    let pdus = [
        start(1),
        fill(rect(0, 0, 1, 1), 1, 2, 3),
        GfxPdu::EndFrame(EndFramePdu { frame_id: 1 }),
        start(2),
        avc_update(),
        GfxPdu::EndFrame(EndFramePdu { frame_id: 2 }),
    ];
    let mut bytes = Vec::new();
    for pdu in pdus {
        bytes.extend(encode_vec(&pdu).expect("PDU"));
    }
    let responses = channel
        .process(7, &zgfx::wrap_uncompressed(&bytes))
        .expect("deliver completed frame");
    assert_eq!(responses.len(), 1);
    let encoded = encode_vec(responses[0].as_ref()).expect("ack");
    assert!(
        matches!(decode::<GfxPdu>(&encoded).expect("decode ack"), GfxPdu::FrameAcknowledge(ack) if ack.frame_id == 1)
    );
    assert_eq!(channel.take_events().len(), 1);
    assert!(channel.take_error().is_some());
}

/// The analog system decoder clearly failed. It was verified that no residual frames were released, and the AVC declaration was revoked during channel reconstruction.
struct FailingDecoder;

impl H264Decoder for FailingDecoder {
    /// Handling unrecoverable decoding errors to the real upstream server, avoiding reliance on local H.264 media samples.
    fn decode(&mut self, _data: &[u8]) -> DecoderResult<DecodedFrame> {
        Err(DecoderError::msg("decoder failed"))
    }
}

/// If the decoding fails, a pseudo-successful first frame should not be generated. When the same decoder fails again, only a notification indicating no AVC capability should be sent.
#[test]
fn rdp_egfx_decoder_failure_does_not_publish_frame_or_readvertise_avc() {
    let shared = egfx::share_decoder(Box::new(FailingDecoder));
    let mut channel = egfx::GraphicsChannel::new(Some(shared.clone()));
    setup(&mut channel, 1, 1);
    channel.take_events();
    let pdus = [
        start(1),
        avc_update(),
        GfxPdu::EndFrame(EndFramePdu { frame_id: 1 }),
    ];
    let mut bytes = Vec::new();
    for pdu in pdus {
        bytes.extend(encode_vec(&pdu).expect("PDU"));
    }
    assert!(
        channel
            .process(7, &zgfx::wrap_uncompressed(&bytes))
            .is_err()
    );
    assert!(channel.take_events().is_empty());
    let mut reopened = egfx::GraphicsChannel::new(Some(shared));
    let advertised = reopened.start(8).expect("advertise fallback");
    let encoded = encode_vec(advertised[0].as_ref()).expect("encode capabilities");
    let GfxPdu::CapabilitiesAdvertise(caps) = decode(&encoded).expect("decode capabilities") else {
        panic!("capabilities expected")
    };
    assert!(caps.0.iter().all(|cap| matches!(
        cap.parsed().expect("capability"),
        Some(CapabilitySet::V8 { .. })
    )));
}
