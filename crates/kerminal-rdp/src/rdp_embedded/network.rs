//! The bounded KDC network request adapter required by CredSSP.
//!
//! @author kongweiguang

use ironrdp_connector::{
    ConnectorResult, custom_err, general_err,
    sspi::{generator::NetworkRequest, network_client::NetworkProtocol},
};
use ironrdp_tokio::NetworkClient;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpStream, UdpSocket, lookup_host},
};
use url::Url;

const MAX_KDC_RESPONSE: usize = 8 * 1024 * 1024;

/// Use the currently available Tokio Runtime. Limiting the number of responses prevents the authentication server from having unlimited control over resource allocation.
#[derive(Default)]
pub(super) struct RdpNetworkClient {
    http: Option<reqwest::Client>,
}

impl NetworkClient for RdpNetworkClient {
    /// According to the SSPI request protocol, the timeout and cancel operations for the entire handshake are managed by the session actor.
    async fn send(&mut self, request: &NetworkRequest) -> ConnectorResult<Vec<u8>> {
        match request.protocol {
            NetworkProtocol::Tcp => tcp_request(&request.url, &request.data).await,
            NetworkProtocol::Udp => udp_request(&request.url, &request.data).await,
            NetworkProtocol::Http | NetworkProtocol::Https => {
                self.http_request(&request.url, &request.data).await
            }
        }
    }
}

impl RdpNetworkClient {
    /// The HTTP responses from the KDC proxy are read in blocks. Therefore, the Content-Length header of the server should not be trusted.
    async fn http_request(&mut self, url: &Url, data: &[u8]) -> ConnectorResult<Vec<u8>> {
        kerminal_storage::ensure_rustls_ring_provider();
        let client = self.http.get_or_insert_with(reqwest::Client::new);
        let mut response = client
            .post(url.clone())
            .body(data.to_vec())
            .send()
            .await
            .map_err(|error| custom_err!("KDC HTTP 请求失败", error))?
            .error_for_status()
            .map_err(|error| custom_err!("KDC HTTP 响应失败", error))?;
        let mut output = Vec::new();
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|error| custom_err!("读取 KDC HTTP 响应失败", error))?
        {
            if output.len().saturating_add(chunk.len()) > MAX_KDC_RESPONSE {
                return Err(general_err!("KDC 响应超过大小限制"));
            }
            output.extend_from_slice(&chunk);
        }
        Ok(output)
    }
}

/// The TCP KDC response has a length of four bytes, with the actual data being allocated after verifying the correct length.
async fn tcp_request(url: &Url, data: &[u8]) -> ConnectorResult<Vec<u8>> {
    let host = url
        .host_str()
        .ok_or_else(|| general_err!("KDC 地址缺少主机"))?;
    let mut stream = TcpStream::connect((host, url.port().unwrap_or(88)))
        .await
        .map_err(|error| custom_err!("连接 KDC 失败", error))?;
    stream
        .write_all(data)
        .await
        .map_err(|error| custom_err!("发送 KDC 请求失败", error))?;
    let length = stream
        .read_u32()
        .await
        .map_err(|error| custom_err!("读取 KDC 长度失败", error))?;
    let size = usize::try_from(length).map_err(|error| custom_err!("KDC 长度无效", error))?;
    if size > MAX_KDC_RESPONSE {
        return Err(general_err!("KDC 响应超过大小限制"));
    }
    let mut output = vec![0; size + 4];
    output[..4].copy_from_slice(&length.to_be_bytes());
    stream
        .read_exact(&mut output[4..])
        .await
        .map_err(|error| custom_err!("读取 KDC 响应失败", error))?;
    Ok(output)
}

/// The UDP connection specifies the target address after parsing, thereby preventing the reception of data packets from unrelated sources.
async fn udp_request(url: &Url, data: &[u8]) -> ConnectorResult<Vec<u8>> {
    let host = url
        .host_str()
        .ok_or_else(|| general_err!("KDC 地址缺少主机"))?;
    let address = lookup_host((host, url.port().unwrap_or(88)))
        .await
        .map_err(|error| custom_err!("解析 KDC 地址失败", error))?
        .next()
        .ok_or_else(|| general_err!("KDC 地址没有解析结果"))?;
    let bind = if address.is_ipv4() {
        "0.0.0.0:0"
    } else {
        "[::]:0"
    };
    let socket = UdpSocket::bind(bind)
        .await
        .map_err(|error| custom_err!("创建 KDC UDP 套接字失败", error))?;
    socket
        .connect(address)
        .await
        .map_err(|error| custom_err!("连接 KDC UDP 失败", error))?;
    socket
        .send(data)
        .await
        .map_err(|error| custom_err!("发送 KDC UDP 请求失败", error))?;
    let mut data = vec![0; 65_535];
    let length = socket
        .recv(&mut data)
        .await
        .map_err(|error| custom_err!("读取 KDC UDP 响应失败", error))?;
    let length_u32 =
        u32::try_from(length).map_err(|error| custom_err!("KDC UDP 长度无效", error))?;
    let mut output = Vec::with_capacity(length + 4);
    output.extend_from_slice(&length_u32.to_be_bytes());
    output.extend_from_slice(&data[..length]);
    Ok(output)
}
