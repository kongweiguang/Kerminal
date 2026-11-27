//! 转发字节的双向背压和连接级取消回收测试。
//! @author kongweiguang

use super::super::ssh_test_keys;
use super::{AgentForward, bridge};
use russh::{client, server};
use std::{sync::Arc, time::Duration};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    sync::oneshot,
};

/// 测试客户端只把已授权的 Agent channel 交给生产准入和跟踪逻辑。
struct ForwardClient(Arc<AgentForward>);

impl client::Handler for ForwardClient {
    type Error = russh::Error;

    /// 只在隔离 loopback 测试中接受临时服务端密钥。
    async fn check_server_key(
        &mut self,
        _: &russh::keys::ssh_key::PublicKey,
    ) -> Result<bool, Self::Error> {
        Ok(true)
    }

    /// 真实 russh 回调复用生产的 Agent channel 接受和任务登记。
    async fn server_channel_open_agent_forward(
        &mut self,
        channel: russh::Channel<client::Msg>,
        reply: client::ChannelOpenHandle,
        _: &mut client::Session,
    ) -> Result<(), Self::Error> {
        self.0.accept(channel, reply);
        Ok(())
    }
}

/// 服务端认证与消息都局限在当前测试进程。
struct ForwardServer;

impl server::Handler for ForwardServer {
    type Error = russh::Error;

    /// 固定凭据只用于完成隔离连接，不依赖用户凭据。
    async fn auth_password(&mut self, _: &str, _: &str) -> Result<server::Auth, Self::Error> {
        Ok(server::Auth::Accept)
    }
}

/// 通过真实 SSH 入站 channel 与注入的隔离 Agent 验证双向传输及关闭回收。
#[tokio::test]
async fn real_agent_channel_forwards_both_directions_and_closes() {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("loopback listener");
    let address = listener.local_addr().expect("address");
    let key_bytes = ssh_test_keys::test_ed25519_private_key();
    let key = russh::keys::decode_secret_key(
        std::str::from_utf8(&key_bytes).expect("test key UTF-8"),
        None,
    )
    .expect("test server key");
    let mut config = server::Config::default();
    config.keys.push(key);
    let (server_sender, server_receiver) = oneshot::channel();
    let server_task = tokio::spawn(async move {
        let (socket, _) = listener.accept().await.expect("accept");
        let running = server::run_stream(Arc::new(config), socket, ForwardServer)
            .await
            .expect("server start");
        let _ = server_sender.send(running.handle());
        let _ = running.await;
    });
    let owner = AgentForward::new(true);
    let (agent, mut fake_agent) = tokio::io::duplex(64);
    *owner
        .test_agent
        .lock()
        .unwrap_or_else(|poison| poison.into_inner()) = Some(agent);
    let socket = TcpStream::connect(address).await.expect("connect");
    let mut client = client::connect_stream(
        Arc::new(client::Config::default()),
        socket,
        ForwardClient(owner.clone()),
    )
    .await
    .expect("handshake");
    let result = client
        .authenticate_password("test", "test")
        .await
        .expect("authenticate");
    assert!(result.success());
    let server = server_receiver.await.expect("server handle");
    let abandoned = owner.arm().expect("pending grant");
    drop(abandoned);
    let refused = tokio::time::timeout(Duration::from_secs(3), server.channel_open_agent())
        .await
        .expect("refusal reply");
    assert!(
        refused.is_err(),
        "abandoned PTY setup must revoke forwarding"
    );
    let cancelled_parallel = owner.arm().expect("parallel pending grant");
    owner.arm().expect("confirmed grant").commit();
    drop(cancelled_parallel);
    let channel = tokio::time::timeout(Duration::from_secs(3), server.channel_open_agent())
        .await
        .expect("channel reply")
        .expect("channel accepted");
    let mut remote = channel.into_stream();
    remote.write_all(b"request").await.expect("remote write");
    let mut request = [0; 7];
    fake_agent
        .read_exact(&mut request)
        .await
        .expect("agent read");
    assert_eq!(&request, b"request");
    fake_agent
        .write_all(b"response")
        .await
        .expect("agent write");
    let mut response = [0; 8];
    remote.read_exact(&mut response).await.expect("remote read");
    assert_eq!(&response, b"response");
    owner
        .close_until(tokio::time::Instant::now() + Duration::from_secs(3))
        .await
        .expect("forward task drained");
    assert!(owner.tasks.is_empty());
    let mut byte = [0; 1];
    assert_eq!(fake_agent.read(&mut byte).await.expect("agent closed"), 0);
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(3), remote.read(&mut byte))
            .await
            .expect("remote close timeout")
            .expect("remote closed"),
        0
    );
    let _ = client
        .disconnect(russh::Disconnect::ByApplication, "test complete", "")
        .await;
    let _ = tokio::time::timeout(Duration::from_secs(3), client).await;
    tokio::time::timeout(Duration::from_secs(3), server_task)
        .await
        .expect("server joins")
        .expect("server task");
}

/// Windows 使用独立的临时命名管道验证系统连接适配器，绝不占用真实 OpenSSH Agent 名称。
#[cfg(windows)]
#[tokio::test]
async fn windows_agent_named_pipe_is_duplex() {
    use super::connect_named_agent;
    use tokio::net::windows::named_pipe::ServerOptions;

    let path = format!(r"\\.\pipe\kerminal-test-agent-{}", uuid::Uuid::new_v4());
    let mut server = ServerOptions::new()
        .first_pipe_instance(true)
        .create(&path)
        .expect("isolated pipe");
    let mut client = connect_named_agent(&path).await.expect("pipe client");
    server.connect().await.expect("pipe server connection");
    client.write_all(b"request").await.expect("client write");
    let mut request = [0; 7];
    server.read_exact(&mut request).await.expect("server read");
    assert_eq!(&request, b"request");
    server.write_all(b"response").await.expect("server write");
    let mut response = [0; 8];
    client.read_exact(&mut response).await.expect("client read");
    assert_eq!(&response, b"response");
}

/// 使用隔离内存双工流验证两个方向和关闭；不连接机器的真实 SSH Agent。
#[tokio::test]
async fn agent_bridge_is_bidirectional_and_drained_on_close() {
    let owner = AgentForward::new(true);
    owner.arm().expect("confirmed grant").commit();
    let (mut remote, mut remote_peer) = tokio::io::duplex(64);
    let (mut agent, mut agent_peer) = tokio::io::duplex(64);
    let cancel = owner.cancel.clone();
    owner
        .tasks
        .spawn(async move { bridge(&mut remote, &mut agent, &cancel).await });
    remote_peer
        .write_all(b"request")
        .await
        .expect("remote write");
    let mut request = [0; 7];
    agent_peer
        .read_exact(&mut request)
        .await
        .expect("agent read");
    assert_eq!(&request, b"request");
    agent_peer
        .write_all(b"response")
        .await
        .expect("agent write");
    let mut response = [0; 8];
    remote_peer
        .read_exact(&mut response)
        .await
        .expect("remote read");
    assert_eq!(&response, b"response");
    owner
        .close_until(tokio::time::Instant::now() + Duration::from_secs(2))
        .await
        .expect("tracked task drained");
    assert!(owner.tasks.is_empty());
    let mut byte = [0; 1];
    assert_eq!(remote_peer.read(&mut byte).await.expect("remote closed"), 0);
    assert_eq!(agent_peer.read(&mut byte).await.expect("agent closed"), 0);
}
