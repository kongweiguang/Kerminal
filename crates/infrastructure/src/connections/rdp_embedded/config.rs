//! IronRDP 握手能力与凭据配置。
//!
//! @author kongweiguang

use ironrdp_connector::{BitmapConfig, Config, Credentials, DesktopSize};
use ironrdp_displaycontrol::pdu::DeviceScaleFactor;
use ironrdp_pdu::{
    gcc::{ConnectionType, KeyboardType},
    rdp::{
        capability_sets::{MajorPlatformType, RailSupportLevel, client_codecs_capabilities},
        client_info::{CompressionType, PerformanceFlags, TimezoneInfo},
    },
};
use kerminal_application::{AppError, AppResult, connections::rdp_session::RdpSessionTarget};

/// 输入尺寸已由工厂验证；使用上游显示控制相同的设备缩放档位，保持握手与调整尺寸一致。
/// SSPI 将 UPN 原样作为用户名，带反斜线的名称则按 NetBIOS 域和账户传递，`.` 也不能丢失。
/// IronRDP 禁用服务端指针仅忽略其更新，并不让服务器绘制指针；画布依赖可见的本机光标，
/// 因此同时禁用指针软件合成，避免本机光标和远端位图叠加。
/// 显式协商 RemoteFX，并允许已支持的 RDP6 有损色度编码，以降低图形传输量。
pub(super) fn connector_config(target: RdpSessionTarget) -> AppResult<Config> {
    let codecs = client_codecs_capabilities(&["remotefx:on"])
        .map_err(|_| AppError::invalid("RDP 图像编码能力无效"))?;
    let password = target
        .password
        .as_ref()
        .map(|password| password.to_string())
        .unwrap_or_default();
    let (domain, username) = match target.endpoint.username.split_once('\\') {
        Some((domain, username)) => (Some(domain.to_owned()), username.to_owned()),
        None => (None, target.endpoint.username),
    };
    let desktop_scale_factor = u32::from(target.scale_percent);
    let device_scale_factor =
        DeviceScaleFactor::from_desktop_scale_factor(desktop_scale_factor).value();
    Ok(Config {
        desktop_size: DesktopSize {
            width: target.initial_width,
            height: target.initial_height,
        },
        monitor_layout: None,
        desktop_scale_factor,
        desktop_physical_size: None,
        desktop_orientation: None,
        device_scale_factor: Some(device_scale_factor),
        monitor_extended_layout: None,
        relative_mouse_input: false,
        enable_tls: true,
        enable_credssp: true,
        enable_standard_rdp_security: false,
        credentials: Credentials::UsernamePassword { username, password },
        domain,
        client_build: 0,
        client_name: "Kerminal".to_owned(),
        keyboard_type: KeyboardType::IBM_ENHANCED,
        keyboard_subtype: 0,
        keyboard_functional_keys_count: 12,
        keyboard_layout: 0,
        connection_type: ConnectionType::Autodetect,
        ime_file_name: String::new(),
        bitmap: Some(BitmapConfig {
            lossy_compression: true,
            color_depth: 32,
            codecs,
        }),
        dig_product_id: String::new(),
        client_dir: String::new(),
        alternate_shell: String::new(),
        work_dir: String::new(),
        remote_application_mode: false,
        rail_support_level: RailSupportLevel::empty(),
        platform: MajorPlatformType::UNSPECIFIED,
        hardware_id: None,
        request_data: None,
        autologon: true,
        enable_audio_playback: false,
        enable_audio_capture: false,
        performance_flags: PerformanceFlags::empty(),
        license_cache: None,
        timezone_info: TimezoneInfo::default(),
        compression_type: Some(CompressionType::Rdp6),
        enable_server_pointer: false,
        pointer_software_rendering: false,
        multitransport_flags: None,
        support_dyn_vc_gfx_protocol: false,
    })
}
