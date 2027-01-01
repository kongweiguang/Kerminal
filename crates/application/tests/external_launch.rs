//! Regression testing for applications launched from external sources.
//!
//! Use memory ports to verify parsing, classification, and one-time authentication in an end-to-end manner. Do not initiate network connections or write user configurations.
//!
//! @author kongweiguang

use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
};

use async_trait::async_trait;
use kerminal_application::{
    AppResult, PublicErrorCode,
    platform::external_launch::{
        ExternalActivation, ExternalAuthenticationHint, ExternalLaunchIntent,
        ExternalLaunchOutcome, ExternalLaunchService, ExternalTargetClassification,
        ExternalTargetLease, ExternalTargetLeaseOwner, ExternalTemporaryTargetRegistry,
        ExternalTemporaryTargetSpec, SavedExternalTargetLookup,
    },
    preferences::settings::{ExternalLaunchSettings, ExternalLaunchToolSetting},
};
use kerminal_domain::{connections::RemoteProtocol, identity::HostId};
use zeroize::Zeroizing;

#[derive(Clone)]
struct TestSavedLookup {
    matched_host: Option<HostId>,
    gate: Option<(Arc<tokio::sync::Notify>, Arc<tokio::sync::Notify>)>,
}

#[async_trait]
impl SavedExternalTargetLookup for TestSavedLookup {
    /// The test only returns the target identity, without revealing any details about the connection profile or Vault credentials.
    async fn find_exact(
        &self,
        _target: &kerminal_application::platform::external_launch::ExternalTargetIdentity,
    ) -> AppResult<Option<HostId>> {
        if let Some((entered, release)) = &self.gate {
            entered.notify_one();
            release.notified().await;
        }
        Ok(self.matched_host.clone())
    }
}

#[derive(Default)]
struct RegistryState {
    registered: Vec<ExternalTemporaryTargetSpec>,
    passwords: Vec<(HostId, String)>,
    active_scopes: HashMap<HostId, usize>,
    released: Vec<HostId>,
    cleared: Vec<HostId>,
}

#[derive(Clone, Default)]
struct TestTemporaryRegistry {
    state: Arc<Mutex<RegistryState>>,
}

#[async_trait]
impl ExternalTemporaryTargetRegistry for TestTemporaryRegistry {
    /// Temporary registrations live only in test memory and create a reclaimable owner scope for the initial consumer.
    async fn register(
        &self,
        target: ExternalTemporaryTargetSpec,
    ) -> AppResult<ExternalTargetLease> {
        let host_id = HostId::parse("external:test-launch")
            .map_err(|_| kerminal_application::AppError::invalid("测试临时主机标识生成失败"))?;
        {
            let mut state = self.state.lock().expect("test mutex poisoned");
            state.registered.push(target);
            state.active_scopes.insert(host_id.clone(), 1);
        }
        ExternalTargetLease::new_registered(host_id, Arc::new(self.clone()))
    }

    /// Record the user's prompt for input to test the assertion. In production, the credentials adapter will take over and zeroize the value.
    async fn set_password(&self, host_id: &HostId, password: Zeroizing<String>) -> AppResult<()> {
        self.state
            .lock()
            .expect("test mutex poisoned")
            .passwords
            .push((host_id.clone(), password.to_string()));
        Ok(())
    }

    /// When the process exits, the test registry is cleared. Any subsequent drops related to the old lease must also be safely handled, ensuring that they result in no changes being applied.
    async fn clear_all(&self) -> AppResult<()> {
        let mut state = self.state.lock().expect("test mutex poisoned");
        let active = std::mem::take(&mut state.active_scopes);
        state.cleared.extend(active.into_keys());
        Ok(())
    }
}

impl ExternalTargetLeaseOwner for TestTemporaryRegistry {
    /// The test dummy only adds references to targets that are still within the table. This simulates the behavior of objects when they become invalid after exiting the system.
    fn retain_scope(&self, host_id: &HostId) -> AppResult<()> {
        let mut state = self.state.lock().expect("test mutex poisoned");
        let count = state
            .active_scopes
            .get_mut(host_id)
            .ok_or_else(|| kerminal_application::AppError::not_found("临时外部连接已关闭"))?;
        *count += 1;
        Ok(())
    }

    /// Lease Drop only adjusts the number of memory references. It also records the cleanup process when the last “owner” leaves the system.
    fn release_scope(&self, host_id: &HostId) {
        let mut state = self.state.lock().expect("test mutex poisoned");
        let Some(count) = state.active_scopes.get_mut(host_id) else {
            return;
        };
        *count -= 1;
        if *count == 0 {
            state.active_scopes.remove(host_id);
            state.released.push(host_id.clone());
        }
    }
}

/// Construct services that rely solely on memory ports, to avoid unexpected connections or persistence during testing.
fn service(matched_host: Option<HostId>) -> (ExternalLaunchService, TestTemporaryRegistry) {
    service_with_settings(matched_host, ExternalLaunchSettings::default())
}

/// Provides isolated service configurations that can be customized according to preferences. All protocol and storage-related dependencies remain in the memory proxy for testing purposes.
fn service_with_settings(
    matched_host: Option<HostId>,
    settings: ExternalLaunchSettings,
) -> (ExternalLaunchService, TestTemporaryRegistry) {
    let registry = TestTemporaryRegistry::default();
    let service = ExternalLaunchService::new(
        Arc::new(TestSavedLookup {
            matched_host,
            gate: None,
        }),
        Arc::new(registry.clone()),
        settings,
    );
    (service, registry)
}

/// A unified format for creating activation DTOs is provided, which follow the same parameters as those used in Windows startup processes.
fn activation(arguments: &[&str]) -> ExternalActivation {
    ExternalActivation {
        arguments: arguments
            .iter()
            .map(|argument| (*argument).to_owned())
            .collect(),
        working_directory: Some(r"C:\Users\tester".to_owned()),
    }
}

/// The Kerminal SSH URL ensures that temporary targets remain isolated. By default, the agent target can be reattempted by selecting a password.
///
/// @author kongweiguang
#[tokio::test]
async fn kerminal_ssh_url_routes_as_typed_known_target() {
    let saved_host = HostId::parse("saved:one").expect("valid host id");
    let (service, registry) = service(Some(saved_host.clone()));
    let outcome = service
        .handle_activation(activation(&[
            "kerminal.exe",
            "kerminal://ssh?host=Example.COM.&port=2222&user=alice",
        ]))
        .await
        .expect("valid URL routes");

    let ExternalLaunchOutcome::Ready { target } = outcome else {
        panic!("SSH URL should be ready with explicit username");
    };
    assert_eq!(target.host_id().as_str(), "external:test-launch");
    assert_eq!(target.identity.protocol, RemoteProtocol::Ssh);
    assert_eq!(target.identity.endpoint.host, "example.com");
    assert_eq!(target.identity.endpoint.username, "alice");
    assert!(target.password_retry_available);
    assert_eq!(
        target.classification,
        ExternalTargetClassification::Known {
            saved_host_id: saved_host
        }
    );
    let state = registry.state.lock().expect("test mutex poisoned");
    assert_eq!(state.registered.len(), 1);
    assert_eq!(
        state.registered[0].authentication,
        ExternalAuthenticationHint::Agent
    );
}

/// The actual entry point always uses Kerminal as argv0; the parameter signature still needs to be processed by each client’s own settings.
///
/// @author kongweiguang
#[tokio::test]
async fn actual_kerminal_executable_routes_vendor_examples_and_enforces_each_source() {
    let cases: &[(ExternalLaunchToolSetting, &[&str])] = &[
        (
            ExternalLaunchToolSetting::Putty,
            &["kerminal.exe", "-ssh", "alice@host.example", "-P", "2222"],
        ),
        (
            ExternalLaunchToolSetting::Mobaxterm,
            &["kerminal.exe", "-newtab", "ssh -p 2222 alice@host.example"],
        ),
        (
            ExternalLaunchToolSetting::Xshell,
            &["kerminal.exe", "-url", "ssh://alice@host.example:2222"],
        ),
        (
            ExternalLaunchToolSetting::Securecrt,
            &[
                "kerminal.exe",
                "/SSH2",
                "/L",
                "alice",
                "/P",
                "2222",
                "host.example",
            ],
        ),
        (
            ExternalLaunchToolSetting::Openssh,
            &["kerminal.exe", "-p", "2222", "-l", "alice", "host.example"],
        ),
        (
            ExternalLaunchToolSetting::SftpClient,
            &["kerminal.exe", "sftp://alice@host.example:2222/path/"],
        ),
        (
            ExternalLaunchToolSetting::KerminalNative,
            &[
                "kerminal.exe",
                "--external-ssh",
                "--host",
                "host.example",
                "--port",
                "2222",
                "--user",
                "alice",
            ],
        ),
        (
            ExternalLaunchToolSetting::KerminalNative,
            &[
                "kerminal.exe",
                "--host",
                "host.example",
                "--port",
                "2222",
                "--user",
                "alice",
            ],
        ),
    ];

    for (tool, arguments) in cases {
        let (service, _) = service(None);
        let outcome = service
            .handle_activation(activation(arguments))
            .await
            .expect("documented external arguments should route");
        let target = match outcome {
            ExternalLaunchOutcome::Ready { target }
            | ExternalLaunchOutcome::PasswordRequired { target } => target,
            other => panic!("explicit username must route: {other:?}"),
        };
        assert_eq!(target.identity.endpoint.host, "host.example");
        assert_eq!(target.identity.endpoint.port, 2222);
        assert_eq!(target.identity.endpoint.username, "alice");

        let (disabled, registry) = service_with_settings(
            None,
            ExternalLaunchSettings {
                disabled_tools: vec![*tool],
                ..ExternalLaunchSettings::default()
            },
        );
        let error = disabled
            .handle_activation(activation(arguments))
            .await
            .expect_err("disabled source must reject the corresponding signature");
        assert_eq!(error.public_message(), "此外部客户端已在设置中禁用");
        assert!(
            registry
                .state
                .lock()
                .expect("test mutex poisoned")
                .registered
                .is_empty()
        );
    }
}

/// The OpenSSH non-option target still requires protection under the source policy. It cannot be ignored as if it were an ordinary application.
///
/// @author kongweiguang
#[tokio::test]
async fn bare_openssh_destination_uses_the_openssh_source_policy() {
    let (launch, _) = service(None);
    let outcome = launch
        .handle_activation(activation(&["kerminal.exe", "alice@host.example"]))
        .await
        .expect("bare OpenSSH destination routes");
    assert!(matches!(outcome, ExternalLaunchOutcome::Ready { .. }));
    let (disabled, registry) = service_with_settings(
        None,
        ExternalLaunchSettings {
            disabled_tools: vec![ExternalLaunchToolSetting::Openssh],
            ..ExternalLaunchSettings::default()
        },
    );
    assert!(
        disabled
            .handle_activation(activation(&["kerminal.exe", "alice@host.example"]))
            .await
            .is_err()
    );
    assert!(
        registry
            .state
            .lock()
            .expect("test mutex poisoned")
            .registered
            .is_empty()
    );
}

/// The native flags and JSON data must contain all required parameters. Additionally, JSON data must not include any sensitive fields that have not been explicitly declared.
///
/// @author kongweiguang
#[tokio::test]
async fn native_flags_and_restricted_json_preserve_validated_identity() {
    for arguments in [
        vec![
            "kerminal.exe",
            "--external-ssh",
            "--host",
            "host.example",
            "--port",
            "2222",
            "--user",
            "alice",
        ],
        vec![
            "kerminal.exe",
            "--external-ssh-json",
            r#"{"host":"host.example","port":2222,"username":"alice"}"#,
        ],
        vec![
            "kerminal.exe",
            r#"--external-ssh-json={"host":"host.example","port":2222,"user":"alice"}"#,
        ],
    ] {
        let (service, _) = service(None);
        let outcome = service
            .handle_activation(activation(&arguments))
            .await
            .expect("safe native arguments route");
        let ExternalLaunchOutcome::Ready { target } = outcome else {
            panic!("explicit native username should route");
        };
        assert_eq!(target.identity.endpoint.host, "host.example");
        assert_eq!(target.identity.endpoint.port, 2222);
        assert_eq!(target.identity.endpoint.username, "alice");
        assert!(matches!(
            target.intent,
            ExternalLaunchIntent::SshTerminal { .. }
        ));
    }

    for json in [
        r#"{"host":"host.example","username":"alice","password":"secret-value"}"#,
        r#"{"host":"host.example","username":"alice","passphrase":"secret-value"}"#,
        r#"{"host":"host.example","username":"alice","privateKey":"secret-value"}"#,
        r#"{"host":"host.example","username":"alice","future":true}"#,
        r#"{"host":"host.example","user":"alice","username":"bob"}"#,
        r#"{"host":"host.example","port":0,"user":"alice"}"#,
    ] {
        let (service, registry) = service(None);
        let error = service
            .handle_activation(activation(&["kerminal.exe", "--external-ssh-json", json]))
            .await
            .expect_err("invalid or secret-bearing JSON must fail closed");
        assert!(!format!("{error:?}").contains("secret-value"));
        assert!(
            registry
                .state
                .lock()
                .expect("test mutex poisoned")
                .registered
                .is_empty()
        );
    }
}

/// The removed `--host-key`/`--hostkey` values are ignored solely to ensure compatibility with
/// older scripts. When the pin is present, the target remains registered; the pin value is not used
/// for connection purposes. Missing values are only reported as alerts, without causing any
/// interruption in the startup process.
/// @author kongweiguang
#[tokio::test]
async fn kerminal_cli_ignores_host_key_pin_and_still_registers_target() {
    for pin_arguments in [
        vec!["--host-key", "SHA256:fixture"],
        vec!["--hostkey", "SHA256:fixture"],
        vec!["--host-key"],
    ] {
        let (service, registry) = service(None);
        let mut arguments = vec![
            "kerminal.exe",
            "--external-ssh",
            "--host",
            "host.example",
            "--user",
            "alice",
        ];
        arguments.extend(pin_arguments);
        let outcome = service
            .handle_activation(activation(&arguments))
            .await
            .expect("removed host key pin is ignored");
        let target = match outcome {
            ExternalLaunchOutcome::Ready { target }
            | ExternalLaunchOutcome::PasswordRequired { target } => target,
            other => panic!("explicit username must route despite removed pin: {other:?}"),
        };
        assert_eq!(target.identity.endpoint.host, "host.example");
        assert_eq!(target.identity.endpoint.username, "alice");
        let state = registry.state.lock().expect("test mutex poisoned");
        assert_eq!(state.registered.len(), 1);
        assert_eq!(state.registered[0].identity.endpoint.username, "alice");
    }

    let (service, registry) = service(None);
    let error = service
        .handle_activation(activation(&[
            "kerminal.exe",
            "--external-ssh",
            "--host",
            "host.example",
            "--host-key-unknown",
            "fixture",
        ]))
        .await
        .expect_err("unknown options are still rejected");
    assert_eq!(error.public_code(), PublicErrorCode::Invalid);
    assert!(
        registry
            .state
            .lock()
            .expect("test mutex poisoned")
            .registered
            .is_empty()
    );
}

/// The SFTP client interface also supports ignoring `/hostkey` and `--host-key`. The target will
/// still be registered. If the pin value is missing, only an alert will be issued, and the URL will
/// continue to be parsed.
/// @author kongweiguang
#[tokio::test]
async fn sftp_client_ignores_host_key_pin_and_still_registers_target() {
    for pin_arguments in [
        vec!["/hostkey", "SHA256:fixture"],
        vec!["--host-key", "SHA256:fixture"],
        vec!["/hostkey"],
    ] {
        let (service, registry) = service(None);
        let mut arguments = vec!["sftp.exe", "sftp://alice@host.example/"];
        arguments.extend(pin_arguments);
        let outcome = service
            .handle_activation(activation(&arguments))
            .await
            .expect("removed SFTP host key pin is ignored");
        let target = match outcome {
            ExternalLaunchOutcome::Ready { target }
            | ExternalLaunchOutcome::PasswordRequired { target } => target,
            other => panic!("explicit SFTP username must route: {other:?}"),
        };
        assert_eq!(target.identity.endpoint.host, "host.example");
        let state = registry.state.lock().expect("test mutex poisoned");
        assert_eq!(state.registered.len(), 1);
    }
}

/// The PIN of the SFTP client can only accept integer values. URLs, empty strings, and `-`/`/`
/// options cannot be used as PINs. Empty values are treated as missing values, but URLs still can
/// be properly parsed and used to register targets.
///
/// @author kongweiguang
#[tokio::test]
async fn sftp_client_host_key_pin_does_not_swallow_following_url_or_empty_value() {
    for arguments in [
        vec!["sftp.exe", "/hostkey", "sftp://alice@host.example/"],
        vec!["sftp.exe", "/hostkey", "", "sftp://alice@host.example/"],
        vec!["sftp.exe", "/hostkey=", "sftp://alice@host.example/"],
        vec![
            "sftp.exe",
            "--hostkey=SHA256:fixture",
            "sftp://alice@host.example/",
        ],
    ] {
        let (service, registry) = service(None);
        let outcome = service
            .handle_activation(activation(&arguments))
            .await
            .expect("pin must not consume the following SFTP URL");
        let target = match outcome {
            ExternalLaunchOutcome::Ready { target }
            | ExternalLaunchOutcome::PasswordRequired { target } => target,
            other => panic!("explicit SFTP username must route: {other:?}"),
        };
        assert_eq!(target.identity.endpoint.host, "host.example");
        let state = registry.state.lock().expect("test mutex poisoned");
        assert_eq!(state.registered.len(), 1);
    }
}

/// When the Kerminal CLI’s parameters lack certain values, the subsequent options cannot be processed. Unknown parameters will still be rejected.
///
/// @author kongweiguang
#[tokio::test]
async fn kerminal_cli_host_key_pin_does_not_swallow_following_option() {
    let (service, registry) = service(None);
    let outcome = service
        .handle_activation(activation(&[
            "kerminal.exe",
            "--external-ssh",
            "--host",
            "host.example",
            "--host-key",
            "--user",
            "alice",
        ]))
        .await
        .expect("missing pin value must not consume the following option");
    let target = match outcome {
        ExternalLaunchOutcome::Ready { target }
        | ExternalLaunchOutcome::PasswordRequired { target } => target,
        other => panic!("explicit username must still route: {other:?}"),
    };
    assert_eq!(target.identity.endpoint.username, "alice");
    assert_eq!(
        registry
            .state
            .lock()
            .expect("test mutex poisoned")
            .registered
            .len(),
        1
    );
}

/// The SFTP intention associated with the URL is retained across usernames. SSH remains the primary connection method.
///
/// @author kongweiguang
#[tokio::test]
async fn explicit_open_sftp_preserves_ssh_intent_after_username_prompt() {
    let (service, _) = service(None);
    let outcome = service
        .handle_activation(activation(&[
            "kerminal.exe",
            "kerminal://ssh?host=host.example&openSftp=true",
        ]))
        .await
        .expect("missing username is handled interactively");
    let ExternalLaunchOutcome::UsernameRequired { request } = outcome else {
        panic!("username must be requested before creating a target");
    };
    let outcome = service
        .supply_username(request, "alice".to_owned())
        .await
        .expect("username resumes the original request");
    let ExternalLaunchOutcome::Ready { target } = outcome else {
        panic!("explicit username should route");
    };
    assert_eq!(target.identity.protocol, RemoteProtocol::Ssh);
    assert!(matches!(
        target.intent,
        ExternalLaunchIntent::SshTerminal { .. }
    ));
    assert!(target.open_sftp_after_connect);
}

/// It is not allowed to mix the SSH address with the SFTP hostname. This prevents the creation of targets that cannot be routed at all.
///
/// @author kongweiguang
#[tokio::test]
async fn native_ssh_rejects_sftp_path_and_mixed_url_arguments() {
    for arguments in [
        vec![
            "kerminal.exe",
            "--external-ssh",
            "--host",
            "host.example",
            "--user",
            "alice",
            "--remote-path",
            "/home",
        ],
        vec![
            "kerminal.exe",
            "kerminal://ssh?host=host.example&user=alice",
            "--other",
        ],
    ] {
        let (service, registry) = service(None);
        assert!(
            service
                .handle_activation(activation(&arguments))
                .await
                .is_err()
        );
        assert!(
            registry
                .state
                .lock()
                .expect("test mutex poisoned")
                .registered
                .is_empty()
        );
    }
}

/// The URI query allowlist includes rejected passwords or unknown fields. Additionally, the connection target is not registered in the rejection results.
#[tokio::test]
async fn kerminal_url_rejects_credentials_and_unknown_parameters() {
    for raw_url in [
        "kerminal://ssh?host=example.com&user=alice&password=secret",
        "kerminal://ssh?host=example.com&user=alice&futureOption=true",
    ] {
        let (service, registry) = service(None);
        assert!(
            service
                .handle_activation(activation(&["kerminal.exe", raw_url]))
                .await
                .is_err()
        );
        assert!(
            registry
                .state
                .lock()
                .expect("test mutex poisoned")
                .registered
                .is_empty()
        );
    }
}

/// OpenSSH retains commands and relay boundaries; failures in multi-relay authentication cannot be misinterpreted as a failure to reach the final destination. Password retries are allowed.
///
/// @author kongweiguang
#[tokio::test]
async fn openssh_preserves_remote_command_arguments_and_jump_chain() {
    let (service, _) = service(None);
    let outcome = service
        .handle_activation(activation(&[
            "ssh.exe",
            "-p",
            "2200",
            "-J",
            "gate@relay.example:2222",
            "alice@db.example",
            "uptime",
            "&&",
            "id",
        ]))
        .await
        .expect("supported OpenSSH args route");

    let ExternalLaunchOutcome::Ready { target } = outcome else {
        panic!("explicit username should avoid prompt");
    };
    assert_eq!(target.identity.endpoint.port, 2200);
    assert_eq!(target.identity.jump_hosts.len(), 1);
    assert!(!target.password_retry_available);
    assert_eq!(target.identity.jump_hosts[0].host, "relay.example");
    assert_eq!(target.identity.jump_hosts[0].port, 2222);
    assert_eq!(target.identity.jump_hosts[0].username, "gate");
    assert_eq!(
        target.intent,
        ExternalLaunchIntent::SshTerminal {
            remote_command: vec!["uptime".into(), "&&".into(), "id".into()]
        }
    );
}

/// The OpenSSH destination after `--` is still resolved based on the host name. This prevents the option terminator from being misinterpreted as indicating the target host.
#[tokio::test]
async fn openssh_double_dash_keeps_destination_and_command_boundaries() {
    let (service, _) = service(None);
    let outcome = service
        .handle_activation(activation(&["ssh", "--", "alice@db.example", "uptime"]))
        .await
        .expect("supported OpenSSH args route");
    let ExternalLaunchOutcome::Ready { target } = outcome else {
        panic!("explicit username should avoid prompt");
    };
    assert_eq!(target.identity.endpoint.host, "db.example");
    assert_eq!(
        target.intent,
        ExternalLaunchIntent::SshTerminal {
            remote_command: vec!["uptime".into()]
        }
    );
}

/// The SFTP URL path is decoded using percent signs, resulting in a remote absolute path. Users are required to provide authentication credentials explicitly.
#[tokio::test]
async fn sftp_url_requests_password_without_identity_file() {
    let saved_host = HostId::parse("saved:sftp").expect("valid host id");
    let (service, registry) = service(Some(saved_host.clone()));
    let outcome = service
        .handle_activation(activation(&[
            "WinSCP.exe",
            "sftp://alice@files.example/home/alice/My%20Files",
        ]))
        .await
        .expect("valid SFTP URL routes");

    let ExternalLaunchOutcome::PasswordRequired { target } = outcome else {
        panic!("SFTP requires one-time authentication when it has no key");
    };
    assert_eq!(target.identity.protocol, RemoteProtocol::Sftp);
    assert!(target.authentication_required);
    assert_eq!(
        target.intent,
        ExternalLaunchIntent::SftpTransfer {
            remote_path: "/home/alice/My Files".into(),
        }
    );
    assert_eq!(
        target.classification,
        ExternalTargetClassification::Known {
            saved_host_id: saved_host
        }
    );
    service
        .provide_password(&target.lease, "one-time-secret".to_owned())
        .await
        .expect("the UI-supplied secret belongs to the runtime target");
    assert_eq!(
        registry
            .state
            .lock()
            .expect("test mutex poisoned")
            .passwords[0]
            .1,
        "one-time-secret"
    );
}

/// The URL userinfo password must be rejected and cannot be mistakenly used as a username or stored in the temporary authentication cache.
#[tokio::test]
async fn sftp_url_rejects_password_userinfo() {
    let (service, registry) = service(None);
    assert!(
        service
            .handle_activation(activation(&[
                "filezilla.exe",
                "sftp://alice:secret@files.example/home",
            ]))
            .await
            .is_err()
    );
    assert!(
        registry
            .state
            .lock()
            .expect("test mutex poisoned")
            .registered
            .is_empty()
    );
}

/// The explicit private key target of PuTTY cannot be replaced by password retries. The secret parameter must not be passed across process boundaries.
///
/// @author kongweiguang
#[tokio::test]
async fn putty_accepts_key_path_and_rejects_inline_password() {
    let (launch_service, registry) = service(None);
    let outcome = launch_service
        .handle_activation(activation(&[
            r"C:\Program Files\PuTTY\putty.exe",
            "-ssh",
            "-P",
            "2222",
            "-l",
            "alice",
            "-i",
            r"C:\keys\id_ed25519",
            "host.example",
        ]))
        .await
        .expect("safe PuTTY args route");
    let ExternalLaunchOutcome::Ready { target } = outcome else {
        panic!("explicit username should avoid prompt");
    };
    assert_eq!(target.identity.endpoint.port, 2222);
    assert!(!target.password_retry_available);
    assert_eq!(
        registry
            .state
            .lock()
            .expect("test mutex poisoned")
            .registered[0]
            .authentication,
        ExternalAuthenticationHint::PrivateKey {
            path: r"C:\keys\id_ed25519".into()
        }
    );

    let (launch_service, registry) = service(None);
    assert!(
        launch_service
            .handle_activation(activation(&[
                "putty.exe",
                "-ssh",
                "-pwsecret",
                "host.example"
            ]))
            .await
            .is_err()
    );
    assert!(
        registry
            .state
            .lock()
            .expect("test mutex poisoned")
            .registered
            .is_empty()
    );
}

/// When the global switch is turned off, requests will be rejected before they reach the parser. Even if a connection is established, no targets will be queried or registered.
#[tokio::test]
async fn disabled_external_launch_is_rejected_before_parsing_or_registration() {
    let (service, registry) = service_with_settings(
        None,
        ExternalLaunchSettings {
            enabled: false,
            ..ExternalLaunchSettings::default()
        },
    );
    let error = service
        .handle_activation(activation(&[
            "kerminal.exe",
            "kerminal://ssh?host=example.com&user=alice",
        ]))
        .await
        .expect_err("disabled launch policy must reject requests");

    assert_eq!(error.public_message(), "外部启动已在设置中禁用");
    assert!(
        registry
            .state
            .lock()
            .expect("test mutex poisoned")
            .registered
            .is_empty()
    );
}

/// Even when third-party parameters are disabled, native Kerminal connections are still allowed. If a single client’s settings are disabled, then that specific source will be completely blocked from being used.
#[tokio::test]
async fn vendor_argument_and_per_tool_policies_are_applied() {
    let (service, registry) = service_with_settings(
        None,
        ExternalLaunchSettings {
            accept_vendor_args: false,
            ..ExternalLaunchSettings::default()
        },
    );
    let error = service
        .handle_activation(activation(&["ssh.exe", "alice@host.example"]))
        .await
        .expect_err("vendor arguments should be denied");
    assert_eq!(error.public_message(), "第三方客户端参数接收已在设置中禁用");
    let native = service
        .handle_activation(activation(&[
            "kerminal.exe",
            "kerminal://ssh?host=host.example&user=alice",
        ]))
        .await
        .expect("native links remain available");
    assert!(matches!(native, ExternalLaunchOutcome::Ready { .. }));
    assert_eq!(
        registry
            .state
            .lock()
            .expect("test mutex poisoned")
            .registered
            .len(),
        1
    );

    let (disabled_tool_service, disabled_tool_registry) = service_with_settings(
        None,
        ExternalLaunchSettings {
            disabled_tools: vec![ExternalLaunchToolSetting::Openssh],
            ..ExternalLaunchSettings::default()
        },
    );
    let error = disabled_tool_service
        .handle_activation(activation(&["ssh.exe", "--password", "secret"]))
        .await
        .expect_err("the source policy must run before vendor argument parsing");
    assert_eq!(error.public_message(), "此外部客户端已在设置中禁用");
    assert!(
        disabled_tool_registry
            .state
            .lock()
            .expect("test mutex poisoned")
            .registered
            .is_empty()
    );
}

/// The PuTTY password parameter adheres to the specified policy before rejecting requests. It cannot be mistaken for an OpenSSH request due to the lowercase prefix used in the parameter name.
///
/// @author kongweiguang
#[tokio::test]
async fn putty_secret_arguments_still_use_putty_source_policy() {
    for arguments in [
        vec!["kerminal.exe", "-pw", "secret-value", "host.example"],
        vec!["kerminal.exe", "-pwfile", "secret-path", "host.example"],
        vec!["kerminal.exe", "-pwsecret-value", "host.example"],
    ] {
        let (disabled, registry) = service_with_settings(
            None,
            ExternalLaunchSettings {
                disabled_tools: vec![ExternalLaunchToolSetting::Putty],
                ..ExternalLaunchSettings::default()
            },
        );
        let error = disabled
            .handle_activation(activation(&arguments))
            .await
            .expect_err("disabled PuTTY source must be checked first");
        assert_eq!(error.public_message(), "此外部客户端已在设置中禁用");
        assert!(
            registry
                .state
                .lock()
                .expect("test mutex poisoned")
                .registered
                .is_empty()
        );

        let (enabled, registry) = service(None);
        let error = enabled
            .handle_activation(activation(&arguments))
            .await
            .expect_err("password arguments must be rejected");
        assert!(!format!("{error:?}").contains("secret-value"));
        assert!(
            registry
                .state
                .lock()
                .expect("test mutex poisoned")
                .registered
                .is_empty()
        );
    }
}

/// When disabling preferences is requested during the process of ensuring the accuracy of target queries, it is necessary to re-check the situation after restoration, and prevent the creation of temporary targets.
#[tokio::test]
async fn policy_update_during_saved_lookup_prevents_target_registration() {
    let entered = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let registry = TestTemporaryRegistry::default();
    let service = ExternalLaunchService::new(
        Arc::new(TestSavedLookup {
            matched_host: None,
            gate: Some((entered.clone(), release.clone())),
        }),
        Arc::new(registry.clone()),
        ExternalLaunchSettings::default(),
    );
    let activation = activation(&[
        "kerminal.exe",
        "kerminal://ssh?host=host.example&user=alice",
    ]);
    let pending_service = service.clone();
    let request = tokio::spawn(async move { pending_service.handle_activation(activation).await });
    entered.notified().await;

    service
        .update_settings(ExternalLaunchSettings {
            disabled_tools: vec![ExternalLaunchToolSetting::KerminalNative],
            ..ExternalLaunchSettings::default()
        })
        .expect("apply disabled source preference while lookup waits");
    release.notify_one();
    let result = request.await.expect("join external launch request");

    assert!(result.is_err());
    assert!(
        registry
            .state
            .lock()
            .expect("test mutex poisoned")
            .registered
            .is_empty()
    );
}

/// MobaXterm commands preserve Windows path backslashes, and only generate OpenSSH connection instructions.
#[tokio::test]
async fn mobaxterm_command_keeps_windows_key_path() {
    let (service, registry) = service(None);
    let outcome = service
        .handle_activation(activation(&[
            "MobaXterm.exe",
            "-newtab",
            r"ssh -i C:\keys\id_ed25519 alice@host.example",
        ]))
        .await
        .expect("supported direct MobaXterm command routes");
    assert!(matches!(outcome, ExternalLaunchOutcome::Ready { .. }));
    assert_eq!(
        registry
            .state
            .lock()
            .expect("test mutex poisoned")
            .registered[0]
            .authentication,
        ExternalAuthenticationHint::PrivateKey {
            path: r"C:\keys\id_ed25519".into()
        }
    );
}

/// For ordinary startup parameters, no actions are taken to prevent misunderstandings regarding their purpose. This helps ensure that desktop application startup parameters aren’t misinterpreted as indications of connection requests.
#[tokio::test]
async fn unrelated_activation_is_ignored_without_registering_target() {
    let (service, registry) = service(None);
    assert_eq!(
        service
            .handle_activation(activation(&["another-app.exe", "--version"]))
            .await
            .expect("unrelated app args are ignored"),
        ExternalLaunchOutcome::Ignored
    );
    assert!(
        registry
            .state
            .lock()
            .expect("test mutex poisoned")
            .registered
            .is_empty()
    );
}

/// When the username is missing, the original request is returned first. Only after the user completes the entry process will an external target be created.
#[tokio::test]
async fn missing_username_waits_for_explicit_user_input() {
    let (service, registry) = service(None);
    let outcome = service
        .handle_activation(activation(&[
            "kerminal.exe",
            "kerminal://ssh?host=host.example",
        ]))
        .await
        .expect("username-free URL remains a typed request");
    let ExternalLaunchOutcome::UsernameRequired { request } = outcome else {
        panic!("missing username must be prompted before target creation");
    };
    assert!(
        registry
            .state
            .lock()
            .expect("test mutex poisoned")
            .registered
            .is_empty()
    );

    let outcome = service
        .supply_username(request, "alice".into())
        .await
        .expect("explicit username resumes the same parsed request");
    let ExternalLaunchOutcome::Ready { target } = outcome else {
        panic!("SSH agent auth can proceed after username is supplied");
    };
    assert_eq!(target.identity.endpoint.username, "alice");
}

/// The debug output should hide the original argv values, to prevent paths, commands, and sensitive text from being included in the log files.
#[test]
fn activation_debug_redacts_arguments_and_paths() {
    let activation = activation(&[
        "kerminal.exe",
        "kerminal://ssh?host=internal.example&user=alice",
        "secret-like-argument",
    ]);
    let rendered = format!("{activation:?}");
    assert!(!rendered.contains("internal.example"));
    assert!(!rendered.contains("alice"));
    assert!(!rendered.contains("secret-like-argument"));
    assert!(!rendered.contains("C:\\Users\\tester"));
}

/// The regular Clone shares a scope. Retain adds a scope for independent consumers. The profile is only reclaimed when the process ends.
#[tokio::test]
async fn temporary_target_lease_releases_after_last_consumer_closes() {
    let (service, registry) = service(None);
    let outcome = service
        .handle_activation(activation(&[
            "kerminal.exe",
            "kerminal://ssh?host=host.example&user=alice",
        ]))
        .await
        .expect("valid SSH URL routes");
    let ExternalLaunchOutcome::Ready { target } = outcome else {
        panic!("explicit username should route");
    };
    let shared_clone = target.clone();
    let retained = target.lease.retain().expect("consumer scope is retained");
    let host_id = target.host_id().clone();

    drop(target);
    {
        let state = registry.state.lock().expect("test mutex poisoned");
        assert_eq!(state.active_scopes[&host_id], 2);
        assert!(
            state.released.is_empty(),
            "shared clone still owns the initial scope"
        );
    }
    drop(shared_clone);
    assert_eq!(
        registry
            .state
            .lock()
            .expect("test mutex poisoned")
            .active_scopes[&host_id],
        1,
        "retained file/terminal consumer keeps the in-memory profile alive"
    );

    drop(retained);
    let state = registry.state.lock().expect("test mutex poisoned");
    assert!(!state.active_scopes.contains_key(&host_id));
    assert_eq!(state.released, vec![host_id]);
}

/// Exiting this process will immediately terminate the profile. Any subsequent releases or retention of the old lease will not bring the target back to life.
#[tokio::test]
async fn shutdown_clear_invalidates_outstanding_leases() {
    let (service, registry) = service(None);
    let outcome = service
        .handle_activation(activation(&[
            "kerminal.exe",
            "kerminal://ssh?host=host.example&user=alice",
        ]))
        .await
        .expect("valid SSH URL routes");
    let ExternalLaunchOutcome::Ready { target } = outcome else {
        panic!("explicit username should route");
    };
    let host_id = target.host_id().clone();
    let consumer = target.lease.retain().expect("consumer scope is retained");

    service
        .clear_temporary_targets_on_shutdown()
        .await
        .expect("shutdown clears transient profiles and credentials");
    assert!(target.lease.retain().is_err());
    assert!(consumer.retain().is_err());
    assert_eq!(
        registry.state.lock().expect("test mutex poisoned").cleared,
        vec![host_id]
    );

    drop(target);
    drop(consumer);
    assert!(
        registry
            .state
            .lock()
            .expect("test mutex poisoned")
            .released
            .is_empty()
    );
}

/// Dynamic preferences are only applied as additional SFTP actions after SSH success. They never replace the explicit SFTP intentions.
/// @author kongweiguang
#[tokio::test]
async fn auto_open_sftp_is_applied_only_to_ssh_terminal_routes() {
    let (service, _) = service(None);
    let default_outcome = service
        .handle_activation(activation(&[
            "kerminal.exe",
            "kerminal://ssh?host=host.example&user=alice",
        ]))
        .await
        .expect("SSH route uses the current default setting");
    let ExternalLaunchOutcome::Ready { target } = default_outcome else {
        panic!("explicit username should route");
    };
    assert!(!target.open_sftp_after_connect);

    let settings = ExternalLaunchSettings {
        auto_open_sftp: true,
        ..ExternalLaunchSettings::default()
    };
    service
        .update_settings(settings)
        .expect("saved preference becomes active for the next request");

    let ssh_outcome = service
        .handle_activation(activation(&[
            "kerminal.exe",
            "kerminal://ssh?host=host.example&user=alice",
        ]))
        .await
        .expect("SSH route keeps its terminal intent");
    let ExternalLaunchOutcome::Ready { target: ssh_target } = ssh_outcome else {
        panic!("explicit username should route");
    };
    assert!(matches!(
        ssh_target.intent,
        ExternalLaunchIntent::SshTerminal { .. }
    ));
    assert!(ssh_target.open_sftp_after_connect);

    let sftp_outcome = service
        .handle_activation(activation(&[
            "WinSCP.exe",
            "sftp://alice@files.example/home/alice",
        ]))
        .await
        .expect("explicit SFTP route remains a file-transfer intent");
    let ExternalLaunchOutcome::PasswordRequired {
        target: sftp_target,
    } = sftp_outcome
    else {
        panic!("SFTP without a key requires an authentication prompt");
    };
    assert!(matches!(
        sftp_target.intent,
        ExternalLaunchIntent::SftpTransfer { .. }
    ));
    assert!(!sftp_target.open_sftp_after_connect);
}
