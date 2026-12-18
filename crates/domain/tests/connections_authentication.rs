//! 无认证 SSH 领域值及其与原“未配置凭据”语义的区分回归。
//!
//! @author kongweiguang

use kerminal_domain::connections::{HostEndpoint, SshAuthentication, SshJumpHost};

/// 显式无认证在诊断输出中保持独立可读名称，不与密码/私钥脱敏标签混淆。
#[test]
fn no_auth_debug_is_distinct_and_does_not_leak_credentials() {
    assert_eq!(format!("{:?}", SshAuthentication::NoAuth), "NoAuth");
    assert_eq!(format!("{:?}", SshAuthentication::Agent), "Agent");
    let password = SshAuthentication::Password {
        secret: kerminal_domain::connections::CredentialRef::new(
            "credential:kerminal:ssh:host-1:target:password:v1",
        )
        .expect("valid credential reference"),
    };
    assert_eq!(format!("{password:?}"), "Password([redacted])");
}

/// 跳板认证保持显式枚举值，无认证可以作为独立跳板认证配置保存。
#[test]
fn jump_host_holds_explicit_no_auth_authentication() {
    let jump = SshJumpHost {
        endpoint: HostEndpoint {
            host: "jump.example.invalid".to_owned(),
            port: 22,
            username: "bootstrap".to_owned(),
        },
        authentication: SshAuthentication::NoAuth,
    };
    assert_eq!(jump.authentication, SshAuthentication::NoAuth);
    assert_ne!(jump.authentication, SshAuthentication::Agent);
}
