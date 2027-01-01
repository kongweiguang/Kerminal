//! IronRDP has robust handshake capabilities and supports flexible credential configuration.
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

/// The input dimensions have been verified by the factory. Use the same device scaling settings as
/// those used in the upstream display controls, ensuring that the handshaking and dimension
/// adjustments remain consistent. SSPI passes the UPN as is, while names with backslashes are
/// transmitted as NetBIOS domains and accounts. The `.` value must also be retained. IronRDP
/// disables server-side pointers and simply ignores any updates to those pointers. The canvas
/// relies on the locally displayed cursor, so pointer software synthesis is also disabled to
/// prevent overlapping between the local cursor and the remote bitmap. Explicit negotiation for
/// RemoteFX is required, and supported RDP6 lossy color encoding should be allowed, thereby
/// reducing the amount of graphics data transmitted.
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
        support_dyn_vc_gfx_protocol: true,
    })
}
