//! Only trusted keys of known types should be used. Changes to keys must be rejected.
//!
//! @author kongweiguang

use std::sync::Mutex;

use super::{HostKeyIssue, issue_from_error, trusted_unknown};
use crate::features::connections::host_key_dialog::HostKeyDecision;
use crate::features::connections::host_key_dialog::record_and_verify_unknown_host_key as record_and_verify;
use async_trait::async_trait;
use kerminal_application::{
    AppError, AppResult,
    connections::{
        ChangedHostKey, HostKeyIdentity, HostKeyStatus, KnownHostsRepository, UnknownHostKey,
    },
};
use kerminal_domain::connections::HostEndpoint;

/// Record the call and read-back states, so that testing can confirm the actual writing order rather than just checking the interface text.
#[derive(Default)]
struct FakeKnownHosts {
    recorded: Mutex<Vec<HostKeyIdentity>>,
    changed_on_readback: bool,
    unknown_on_write: bool,
}

#[async_trait]
impl KnownHostsRepository for FakeKnownHosts {
    /// If not recorded, “Unknown” will be returned; only completely identical public keys are accepted.
    async fn inspect(
        &self,
        _: &HostEndpoint,
        identity: &HostKeyIdentity,
    ) -> AppResult<HostKeyStatus> {
        if self.changed_on_readback {
            return Ok(HostKeyStatus::Changed {
                previous_fingerprint_sha256: "SHA256:other".into(),
            });
        }
        let recorded = self.recorded.lock().expect("测试仓储锁");
        Ok(if recorded.contains(identity) {
            HostKeyStatus::Known
        } else {
            HostKeyStatus::Unknown
        })
    }
    /// The Automatic Trust Entry must not be called during this test.
    async fn record(&self, _: &HostEndpoint, _: &HostKeyIdentity) -> AppResult<()> {
        Err(AppError::conflict("不应自动覆盖"))
    }
    /// First trust atom record for simulated warehousing systems.
    async fn record_unknown(&self, _: &HostEndpoint, identity: &HostKeyIdentity) -> AppResult<()> {
        self.recorded
            .lock()
            .expect("测试仓储锁")
            .push(identity.clone());
        if self.unknown_on_write {
            Err(AppError::outcome_unknown("测试写入结果未知"))
        } else {
            Ok(())
        }
    }
}

/// The nested error retains the original public key. Unknown keys can be confirmed and read-back. Changed keys cannot be written even after receiving confirmation actions.
///
/// @author kongweiguang
#[tokio::test]
async fn only_unknown_host_key_can_be_recorded_and_verified() {
    let endpoint = HostEndpoint {
        host: "example.test".into(),
        port: 22,
        username: "user".into(),
    };
    let identity = HostKeyIdentity {
        algorithm: "ssh-ed25519".into(),
        fingerprint_sha256: "SHA256:test".into(),
        public_key_openssh: "ssh-ed25519 test".into(),
    };
    let unknown = UnknownHostKey {
        endpoint: endpoint.clone(),
        identity: identity.clone(),
    };
    let error = AppError::infrastructure_with_source(
        "连接失败",
        AppError::infrastructure_with_source("未知指纹", unknown.clone()),
    );
    let issue = issue_from_error(&error).expect("保留未知指纹类型");
    assert!(matches!(&issue, HostKeyIssue::Unknown(found) if found == &unknown));
    let confirmed = trusted_unknown(&issue, HostKeyDecision::TrustAndContinue).expect("显式确认");
    assert!(trusted_unknown(&issue, HostKeyDecision::Cancel).is_none());
    let store = FakeKnownHosts::default();
    record_and_verify(&store, confirmed)
        .await
        .expect("写入和严格回读");
    assert_eq!(store.recorded.lock().expect("测试仓储锁").len(), 1);
    let changed = HostKeyIssue::Changed(ChangedHostKey {
        endpoint,
        identity,
        previous_fingerprint_sha256: "SHA256:old".into(),
    });
    assert!(trusted_unknown(&changed, HostKeyDecision::TrustAndContinue).is_none());
    assert_eq!(store.recorded.lock().expect("测试仓储锁").len(), 1);
    let unknown_commit = FakeKnownHosts {
        unknown_on_write: true,
        ..Default::default()
    };
    record_and_verify(&unknown_commit, confirmed)
        .await
        .expect("未知结果必须回读已提交指纹");
    assert_eq!(unknown_commit.recorded.lock().expect("测试仓储锁").len(), 1);
    let changed_store = FakeKnownHosts {
        changed_on_readback: true,
        ..Default::default()
    };
    assert!(record_and_verify(&changed_store, confirmed).await.is_err());
}
