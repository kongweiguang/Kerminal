//! IronRDP TCP、TLS 与 CredSSP 握手及通道注册。
//!
//! @author kongweiguang

use ironrdp_cliprdr::CliprdrClient;
use ironrdp_connector::{
    ClientConnector, ConnectionResult, Credentials, ServerName,
    connection_activation::ConnectionActivationFactory,
};
use ironrdp_dvc::DrdynvcClient;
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
    config::connector_config,
    diagnostics::map_connector_error,
    dvc_channel::DvcChannel,
    egfx::{DecoderInitialization, GraphicsChannel},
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

/// 逐阶段完成协议握手并禁用 Nagle；外层统一负责取消和截止时间，避免残留半开套接字。
pub(super) async fn connect(
    target: RdpSessionTarget,
    events: &EventHub,
    channels: Option<DriveChannels>,
    decoder_init: &mut DecoderInitialization,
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
    // 交互输入经 TLS 发送小包，禁用 Nagle 可避免等待后续数据才发出按键或鼠标事件。
    tcp.set_nodelay(true).map_err(|error| {
        AppError::infrastructure_with_source("设置 RDP TCP_NODELAY 失败", error)
    })?;
    let local_address = tcp
        .local_addr()
        .map_err(|error| AppError::infrastructure_with_source("读取 RDP 本地地址失败", error))?;
    let config = connector_config(target)?;
    // 上游激活工厂会克隆整份配置；保留不含密码的配置供后续重激活。
    let mut reactivation_config = config.clone();
    if let Credentials::UsernamePassword { password, .. } = &mut reactivation_config.credentials {
        password.zeroize();
    }
    decoder_init.start();
    let decoder = decoder_init.finish().await;
    let display = DrdynvcClient::new()
        .with_dynamic_channel(display_control_client())
        .with_dynamic_channel_factory(ironrdp_egfx::CHANNEL_NAME, move || {
            GraphicsChannel::new(decoder.clone())
        });
    let clipboard = CliprdrClient::new(Box::new(TextClipboardBackend::default()));
    let mut connector = ClientConnector::new(config, local_address)
        .with_static_channel(DvcChannel::new(display))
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
        .map_err(|error| map_connector_error(error, "RDP 协议协商失败"))?;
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
    .map_err(|error| map_connector_error(error, "RDP 认证或激活失败"))?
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
