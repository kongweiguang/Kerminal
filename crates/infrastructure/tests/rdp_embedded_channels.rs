//! 验证 IronRDP 显示通道布局与服务端能力门禁。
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

/// RDPDR 需要音频通道名，但空后端不得宣称可播放任何音频格式。
#[test]
fn rdp_rdpsnd_noop_has_channel_name_and_no_audio_formats() {
    assert_eq!(drive_redirection_audio().channel_name(), Rdpsnd::NAME);
    assert!(NoopRdpsndBackend.get_formats().is_empty());
}

/// 尺寸与缩放在构造协议消息前夹紧，并可由上游真实编码器往返解码。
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

/// 没有服务端能力通告时不能发送布局；收到合法通告后由上游限制画面面积。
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
