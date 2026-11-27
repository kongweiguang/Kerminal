//! 只对类型化未知密钥执行信任，变化密钥必须拒绝继续。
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

/// 记录调用和回读状态，使测试覆盖确认后真实写入顺序而不是仅检查界面文字。
#[derive(Default)]
struct FakeKnownHosts {
    recorded: Mutex<Vec<HostKeyIdentity>>,
    changed_on_readback: bool,
    unknown_on_write: bool,
}

#[async_trait]
impl KnownHostsRepository for FakeKnownHosts {
    /// 未记录时返回 Unknown；已记录时只承认完全相同的公钥。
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
    /// 自动信任入口在这个测试中不得被调用。
    async fn record(&self, _: &HostEndpoint, _: &HostKeyIdentity) -> AppResult<()> {
        Err(AppError::conflict("不应自动覆盖"))
    }
    /// 模拟仓储的首次信任原子记录。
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

/// 嵌套错误保留原公钥，未知可确认并回读；变化密钥即使收到确认动作也不可写入。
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
