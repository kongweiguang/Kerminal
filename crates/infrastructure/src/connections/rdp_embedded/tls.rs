//! IronRDP TLS 升级与公开证书元数据提取。
//!
//! @author kongweiguang

use std::sync::Arc;

use ironrdp_tls::{CertificateValidation, TlsStream};
use kerminal_application::{AppError, AppResult};
use sha2::{Digest, Sha256};
use tokio::{io::AsyncWriteExt, net::TcpStream};
use tokio_rustls::{
    TlsConnector,
    rustls::{NoKeyLog, pki_types::ServerName},
};
use x509_cert::der::Decode;

/// 将 TLS 流与 CredSSP 所需的服务端公钥绑定到同一次握手。
pub struct RdpTlsConnection {
    pub stream: TlsStream<TcpStream>,
    pub server_public_key: Vec<u8>,
    pub cert_sha256: String,
    pub cert_subject: String,
}

/// 格式固定为大写冒号分隔，方便用户与服务端证书指纹直接核对。
pub fn certificate_sha256(der: &[u8]) -> String {
    Sha256::digest(der)
        .iter()
        .map(|byte| format!("{byte:02X}"))
        .collect::<Vec<_>>()
        .join(":")
}

/// 上游默认读取 SSLKEYLOGFILE；在任何握手前禁用密钥记录，避免泄露认证流量。
pub fn rdp_tls_client_config(server_name: &str) -> AppResult<tokio_rustls::rustls::ClientConfig> {
    let mut config = ironrdp_tls::rustls_client_config(
        CertificateValidation::DangerouslyAcceptInvalidCertificate,
        server_name,
        None,
    )
    .map_err(|error| AppError::infrastructure_with_source("创建 RDP TLS 配置失败", error))?;
    config.key_log = Arc::new(NoKeyLog);
    Ok(config)
}

/// 按产品已确认策略接受 RDP 自签名证书；该策略不验证服务器身份。
/// 调用方必须在握手完成后展示指纹，并在外层施加取消和绝对超时。
pub async fn upgrade_rdp_tls(stream: TcpStream, server_name: &str) -> AppResult<RdpTlsConnection> {
    let config = rdp_tls_client_config(server_name)?;
    let name = ServerName::try_from(server_name.to_owned())
        .map_err(|_| AppError::invalid("RDP TLS 服务端名称无效"))?;
    let mut stream = TlsConnector::from(Arc::new(config))
        .connect(name, stream)
        .await
        .map_err(|error| AppError::infrastructure_with_source("RDP TLS 握手失败", error))?;
    stream
        .flush()
        .await
        .map_err(|error| AppError::infrastructure_with_source("刷新 RDP TLS 握手失败", error))?;
    let der = stream
        .get_ref()
        .1
        .peer_certificates()
        .and_then(|certificates| certificates.first())
        .ok_or_else(|| AppError::infrastructure("RDP 服务端未提供证书"))?;
    let cert = x509_cert::Certificate::from_der(der.as_ref())
        .map_err(|error| AppError::infrastructure_with_source("解析 RDP 服务端证书失败", error))?;
    let server_public_key = ironrdp_tls::extract_tls_server_public_key(&cert)
        .ok_or_else(|| AppError::invalid("RDP 服务端证书公钥无效"))?
        .to_vec();
    Ok(RdpTlsConnection {
        cert_sha256: certificate_sha256(der.as_ref()),
        cert_subject: cert.tbs_certificate().subject().to_string(),
        server_public_key,
        stream,
    })
}
