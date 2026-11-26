//! IronRDP TCP、TLS 与 CredSSP 握手及通道注册。
//!
//! @author kongweiguang

use ironrdp_cliprdr::CliprdrClient;
use ironrdp_connector::{
    BitmapConfig, ClientConnector, Config, ConnectionResult, ConnectorErrorKind, Credentials,
    DesktopSize, ServerName, connection_activation::ConnectionActivationFactory,
    sspi::ErrorKind as SspiErrorKind,
};
use ironrdp_dvc::DrdynvcClient;
use ironrdp_pdu::{
    gcc::{ConnectionType, KeyboardType},
    rdp::{
        capability_sets::{MajorPlatformType, RailSupportLevel, client_codecs_capabilities},
        client_info::{CompressionType, PerformanceFlags, TimezoneInfo},
    },
};
use ironrdp_tokio::{TokioFramed, connect_begin, connect_finalize, mark_as_upgraded};
use kerminal_application::{
    AppError, AppResult,
    connections::rdp_session::{
        RdpSessionEvent, RdpSessionMetadata, RdpSessionPhase, RdpSessionTarget,
    },
};
use tokio::net::TcpStream;
use zeroize::Zeroize;

use super::{
    channels::{display_control_client, drive_redirection_audio},
    cliprdr::TextClipboardBackend,
    events::EventHub,
    network::RdpNetworkClient,
    rdpdr_worker::DriveChannels,
    tls::{RdpTlsConnection, upgrade_rdp_tls},
};

/// 握手完成后把同一连接的通道、像素尺寸和传输流一起转交会话 actor。
pub(super) struct Connected {
    pub framed: TokioFramed<ironrdp_tls::TlsStream<TcpStream>>,
    pub result: ConnectionResult,
    pub metadata: RdpSessionMetadata,
}

/// 逐阶段完成协议握手；外层统一负责取消和截止时间，避免残留半开套接字。
pub(super) async fn connect(
    target: RdpSessionTarget,
    events: &EventHub,
    channels: Option<DriveChannels>,
) -> AppResult<Connected> {
    let mut metadata = RdpSessionMetadata {
        resolution: (target.initial_width, target.initial_height),
        rtt_ms: None,
        cert_sha256: None,
        cert_subject: None,
        shared_folder_names: Vec::new(),
        clipboard_ready: false,
    };
    events.publish(RdpSessionEvent::MetadataUpdated(metadata.clone()))?;
    let hostname = target
        .endpoint
        .host
        .strip_prefix('[')
        .and_then(|value| value.strip_suffix(']'))
        .unwrap_or(&target.endpoint.host)
        .to_owned();
    let tcp = TcpStream::connect((hostname.as_str(), target.endpoint.port))
        .await
        .map_err(|error| AppError::infrastructure_with_source("RDP TCP 连接失败", error))?;
    let local_address = tcp
        .local_addr()
        .map_err(|error| AppError::infrastructure_with_source("读取 RDP 本地地址失败", error))?;
    let config = connector_config(target)?;
    // 上游激活工厂会克隆整份配置；保留不含密码的配置供后续重激活。
    let mut reactivation_config = config.clone();
    if let Credentials::UsernamePassword { password, .. } = &mut reactivation_config.credentials {
        password.zeroize();
    }
    let display = DrdynvcClient::new().with_dynamic_channel(display_control_client());
    let clipboard = CliprdrClient::new(Box::new(TextClipboardBackend::default()));
    let mut connector = ClientConnector::new(config, local_address)
        .with_static_channel(display)
        .with_static_channel(clipboard);
    if let Some(channels) = channels {
        let rdpdr = ironrdp_rdpdr::Rdpdr::new(Box::new(channels.backend), "Kerminal".to_owned())
            .with_drives(Some(channels.drives));
        connector.attach_static_channel(rdpdr);
        connector.attach_static_channel(drive_redirection_audio());
    }
    let mut framed = TokioFramed::<TcpStream>::new(tcp);
    let should_upgrade = connect_begin(&mut framed, &mut connector)
        .await
        .map_err(|error| AppError::infrastructure_with_source("RDP 协议协商失败", error))?;
    events.publish(RdpSessionEvent::PhaseChanged {
        phase: RdpSessionPhase::NegotiatingTls,
        detail: None,
    })?;
    let (tcp, leftover) = framed.into_inner();
    if !leftover.is_empty() {
        return Err(AppError::invalid("RDP TLS 升级前存在意外数据"));
    }
    let RdpTlsConnection {
        stream,
        server_public_key,
        cert_sha256,
        cert_subject,
    } = upgrade_rdp_tls(tcp, &hostname).await?;
    metadata.cert_sha256 = Some(cert_sha256);
    metadata.cert_subject = Some(cert_subject);
    events.publish(RdpSessionEvent::MetadataUpdated(metadata.clone()))?;
    events.publish(RdpSessionEvent::PhaseChanged {
        phase: RdpSessionPhase::Authenticating,
        detail: None,
    })?;
    let upgraded = mark_as_upgraded(should_upgrade, &mut connector);
    let mut framed = TokioFramed::new(stream);
    let mut network = RdpNetworkClient::default();
    let mut result = connect_finalize(
        upgraded,
        connector,
        &mut framed,
        &mut network,
        ServerName::new(hostname),
        server_public_key,
        None,
    )
    .await
    .map_err(|error| {
        let denied = match error.kind() {
            ConnectorErrorKind::AccessDenied => true,
            ConnectorErrorKind::Credssp(source) => matches!(
                source.error_type,
                SspiErrorKind::LogonDenied
                    | SspiErrorKind::UnknownCredentials
                    | SspiErrorKind::NoCredentials
            ),
            _ => false,
        };
        if denied {
            AppError::authentication_failed().with_source(error)
        } else {
            AppError::infrastructure_with_source("RDP 认证或激活失败", error)
        }
    })?
    .into_connected()
    .map_err(|error| AppError::infrastructure_with_source("RDP 服务器重定向未受理", error))?;
    result.activation_factory = ConnectionActivationFactory::new(
        reactivation_config,
        result.io_channel_id,
        result.user_channel_id,
    );
    metadata.resolution = (result.desktop_size.width, result.desktop_size.height);
    events.publish(RdpSessionEvent::PhaseChanged {
        phase: RdpSessionPhase::WaitingFirstFrame,
        detail: None,
    })?;
    events.publish(RdpSessionEvent::MetadataUpdated(metadata.clone()))?;
    Ok(Connected {
        framed,
        result,
        metadata,
    })
}

/// 固定基本能力并显式禁用音频与图形管线，避免宣称未接线的通道。
fn connector_config(target: RdpSessionTarget) -> AppResult<Config> {
    let codecs =
        client_codecs_capabilities(&[]).map_err(|_| AppError::invalid("RDP 图像编码能力无效"))?;
    let password = target
        .password
        .as_ref()
        .map(|password| password.to_string())
        .unwrap_or_default();
    let (domain, username) = match target.endpoint.username.split_once('\\') {
        Some((domain, username)) => (Some(domain.to_owned()), username.to_owned()),
        None => (None, target.endpoint.username),
    };
    Ok(Config {
        desktop_size: DesktopSize {
            width: target.initial_width,
            height: target.initial_height,
        },
        monitor_layout: None,
        desktop_scale_factor: u32::from(target.scale_percent),
        desktop_physical_size: None,
        desktop_orientation: None,
        device_scale_factor: None,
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
            lossy_compression: false,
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
        enable_server_pointer: true,
        pointer_software_rendering: false,
        multitransport_flags: None,
        support_dyn_vc_gfx_protocol: false,
    })
}
