//! Exact classification contract tests of saved hosts against external targets.
//!
//! @author kongweiguang

use std::{fs, path::PathBuf};

use kerminal_application::{
    connections::management::HostManagementRepository,
    platform::external_launch::{ExternalTargetIdentity, SavedExternalTargetLookup},
    preferences::ConfigurationRepository,
};
use kerminal_domain::{
    connections::{HostEndpoint, RemoteProtocol},
    identity::HostId,
    preferences::ConfigDocumentPath,
};
use kerminal_session::connections::management::HostConfigurationRepository;
use kerminal_storage::configuration::ConfigurationStore;

struct IsolatedConfigRoot(PathBuf);

impl IsolatedConfigRoot {
    /// Each integration test uses its own temporary directory, avoiding reads or writes of the user's home configuration.
    fn new() -> Self {
        let root = std::env::temp_dir().join(format!(
            "kerminal-external-target-test-{}",
            uuid::Uuid::new_v4()
        ));
        fs::create_dir_all(&root).expect("创建隔离配置目录");
        Self(root)
    }
}

impl Drop for IsolatedConfigRoot {
    /// After the test, only the unique temporary directory created by this test is cleaned up.
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// Writes current schema-v3 files into a real configuration repository, verifying lookup and the host directory share the same parsing path.
async fn repository_with_host() -> (IsolatedConfigRoot, HostConfigurationRepository, HostId) {
    let root = IsolatedConfigRoot::new();
    let store = ConfigurationStore::initialize(&root.0).expect("初始化隔离配置目录");
    let host_id = HostId::new();
    let source = format!(
        r#"schema_version = 3
protocol = "ssh"
id = "{}"
name = "jump route"
host = "EXAMPLE.COM."
port = 2222
username = "alice"
auth_type = "agent"
sort_order = 0
created_at = "1"
updated_at = "1"

[[ssh_options.jump_hosts]]
name = "first"
host = "JUMP-A.EXAMPLE."
port = 2201
username = "relay-a"
auth_type = "agent"

[[ssh_options.jump_hosts]]
name = "second"
host = "[2001:DB8::2]"
port = 22
username = "relay-b"
auth_type = "agent"
"#,
        host_id.as_str()
    );
    store
        .write(
            ConfigDocumentPath::Host(host_id.as_str().to_owned()),
            source,
            None,
        )
        .await
        .expect("写入隔离的 schema-v3 主机");
    (root, HostConfigurationRepository::new(store), host_id)
}

/// A minimal schema-v3 host without ssh_options must be equivalent to explicit no-proxy, instead of failing the whole table over an empty default protocol.
#[tokio::test]
async fn host_without_ssh_options_defaults_to_no_proxy() {
    let root = IsolatedConfigRoot::new();
    let store = ConfigurationStore::initialize(&root.0).expect("初始化隔离配置目录");
    let host_id = HostId::new();
    let source = format!(
        r#"schema_version = 3
protocol = "ssh"
id = "{}"
name = "minimal host"
host = "127.0.0.1"
port = 22
username = "tester"
auth_type = "agent"
sort_order = 0
created_at = "1"
updated_at = "1"
"#,
        host_id.as_str()
    );
    store
        .write(
            ConfigDocumentPath::Host(host_id.as_str().to_owned()),
            source,
            None,
        )
        .await
        .expect("写入最小有效 schema-v3 主机");

    let repository = HostConfigurationRepository::new(store);
    let hosts = repository.list_hosts().await.expect("读取最小主机列表");
    assert_eq!(hosts.len(), 1);
    assert_eq!(hosts[0].id, host_id);
    assert!(hosts[0].route.proxy.is_none());
}

/// Hostname casing, trailing DNS dots, and IPv6 brackets are normalized; username, port, and jump host order still match exactly.
#[tokio::test]
async fn matches_normalized_endpoint_and_complete_ordered_jump_chain() {
    let (_root, repository, expected_id) = repository_with_host().await;
    let target = ExternalTargetIdentity {
        protocol: RemoteProtocol::Ssh,
        endpoint: HostEndpoint {
            host: "example.com".to_owned(),
            port: 2222,
            username: " alice ".to_owned(),
        },
        jump_hosts: vec![
            HostEndpoint {
                host: "jump-a.example".to_owned(),
                port: 2201,
                username: "relay-a".to_owned(),
            },
            HostEndpoint {
                host: "2001:db8::2".to_owned(),
                port: 22,
                username: "relay-b".to_owned(),
            },
        ],
    };

    assert_eq!(
        repository.find_exact(&target).await.unwrap(),
        Some(expected_id.clone())
    );

    let mut wrong_username = target.clone();
    wrong_username.endpoint.username = "Alice".to_owned();
    assert_eq!(repository.find_exact(&wrong_username).await.unwrap(), None);

    let mut wrong_order = target.clone();
    wrong_order.jump_hosts.reverse();
    assert_eq!(repository.find_exact(&wrong_order).await.unwrap(), None);

    let mut wrong_port = target.clone();
    wrong_port.endpoint.port += 1;
    assert_eq!(repository.find_exact(&wrong_port).await.unwrap(), None);

    let mut wrong_protocol = target;
    wrong_protocol.protocol = RemoteProtocol::Sftp;
    assert_eq!(repository.find_exact(&wrong_protocol).await.unwrap(), None);
}
