//! Verifying IronRDP shows the channel layout and the client-side capabilities of the gate.
//!
//! @author kongweiguang

use ironrdp_core::{decode, encode_vec};
use ironrdp_displaycontrol::pdu::{DisplayControlCapabilities, DisplayControlPdu};
use ironrdp_dvc::DvcProcessor;
use ironrdp_rdpsnd::client::{NoopRdpsndBackend, Rdpsnd, RdpsndClientHandler};
use ironrdp_svc::SvcProcessor;
use kerminal_infrastructure::connections::rdp_embedded::channels::{
    display_control_client, display_control_layout, drive_redirection_audio,
};

/// RDPDR requires a channel name, but an empty backend cannot claim to play any audio formats.
#[test]
fn rdp_rdpsnd_noop_has_channel_name_and_no_audio_formats() {
    assert_eq!(drive_redirection_audio().channel_name(), Rdpsnd::NAME);
    assert!(NoopRdpsndBackend.get_formats().is_empty());
}

/// The dimensions and scaling are fixed before the construction of the protocol messages. They can be decoded by the upstream real encoder.
#[test]
fn rdp_displaycontrol_layout_aligns_clamps_and_encodes() {
    let layout = display_control_layout(641, 20, 900).expect("layout");
    assert_eq!(layout.desktop_size(), (640, 480));
    assert_eq!(layout.monitors()[0].desktop_scale_factor(), Some(500));
    let pdu = DisplayControlPdu::MonitorLayout(layout);
    let bytes = encode_vec(&pdu).expect("encode display control PDU");
    let decoded: DisplayControlPdu = decode(&bytes).expect("decode display control PDU");
    assert_eq!(decoded, pdu);
    let maximum = display_control_layout(u16::MAX, u16::MAX, 0).expect("maximum layout");
    assert_eq!(maximum.desktop_size(), (8192, 8192));
    assert_eq!(maximum.monitors()[0].desktop_scale_factor(), Some(100));
}

/// No layout can be sent without a server-side notification. After receiving a valid notification, the upstream will control the screen size.
#[test]
fn rdp_displaycontrol_waits_for_server_capabilities() {
    let mut client = display_control_client();
    let layout = display_control_layout(8192, 8192, 100).expect("layout");
    assert!(!client.ready());
    assert!(client.encode_monitor_layout(4, &layout).is_err());
    let caps = DisplayControlPdu::Caps(DisplayControlCapabilities::single_monitor());
    client
        .process(4, &encode_vec(&caps).expect("encode capabilities"))
        .expect("process capabilities");
    assert!(client.ready());
    let adapted = layout
        .fit_to_capabilities(client.capabilities().expect("capabilities"))
        .expect("fit layout");
    let (width, height) = adapted.desktop_size();
    assert!(
        u64::from(width) * u64::from(height)
            <= client.capabilities().expect("caps").max_monitor_area()
    );
    assert!(
        !client
            .encode_monitor_layout(4, &layout)
            .expect("encode layout")
            .is_empty()
    );
}
