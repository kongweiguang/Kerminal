//! Test the contract and gate for the application use case where end-to-end encryption configuration is synchronized.
//!
//! @author kongweiguang

use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};

use async_trait::async_trait;
use kerminal_application::{
    AppResult, ConfigurationSyncService,
    configuration_sync::{
        ConfigurationSyncRepository, FolderBackendConfig, S3BackendConfig, SyncBackendConfig,
        SyncBackendCredentials, SyncConflictItem, SyncConflictResolution, SyncEntityCounts,
        SyncEntityKind, SyncOutcome, SyncPreferences, SyncProbeRequest, SyncProbeResult,
        SyncRunReport, SyncScopeSettings, SyncSetupRequest, SyncStatusSnapshot,
        WebDavBackendConfig,
    },
};
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;
use zeroize::Zeroizing;

#[derive(Clone)]
struct FakeSyncRepository {
    status: Arc<Mutex<SyncStatusSnapshot>>,
    sync_calls: Arc<AtomicUsize>,
    resolve_calls: Arc<AtomicUsize>,
    setup_calls: Arc<AtomicUsize>,
}

impl FakeSyncRepository {
    fn new(status: SyncStatusSnapshot) -> Self {
        Self {
            status: Arc::new(Mutex::new(status)),
            sync_calls: Arc::new(AtomicUsize::new(0)),
            resolve_calls: Arc::new(AtomicUsize::new(0)),
            setup_calls: Arc::new(AtomicUsize::new(0)),
        }
    }
}

#[async_trait]
impl ConfigurationSyncRepository for FakeSyncRepository {
    async fn status(&self) -> AppResult<SyncStatusSnapshot> {
        Ok(self.status.lock().await.clone())
    }

    async fn probe(
        &self,
        _request: SyncProbeRequest,
        _cancellation: CancellationToken,
    ) -> AppResult<SyncProbeResult> {
        Ok(SyncProbeResult {
            reachable: true,
            remote_initialized: false,
            remote_revision: None,
            summary: "连接正常，远端尚未初始化。".to_owned(),
        })
    }

    async fn setup_and_enable(
        &self,
        request: SyncSetupRequest,
        _cancellation: CancellationToken,
    ) -> AppResult<SyncRunReport> {
        self.setup_calls.fetch_add(1, Ordering::SeqCst);
        let mut status = self.status.lock().await;
        status.configured = true;
        status.enabled = true;
        status.backend = Some(request.backend);
        status.preferences = request.preferences;
        Ok(SyncRunReport {
            outcome: SyncOutcome::Succeeded,
            summary: "已启用并完成首次同步。".to_owned(),
            uploaded_count: 3,
            downloaded_count: 0,
            deleted_count: 0,
            conflict_count: 0,
            revision: Some(1),
            conflicts: Vec::new(),
        })
    }

    async fn update_preferences(
        &self,
        preferences: SyncPreferences,
    ) -> AppResult<SyncStatusSnapshot> {
        let mut status = self.status.lock().await;
        status.preferences = preferences;
        Ok(status.clone())
    }

    async fn synchronize(&self, _cancellation: CancellationToken) -> AppResult<SyncRunReport> {
        self.sync_calls.fetch_add(1, Ordering::SeqCst);
        Ok(SyncRunReport {
            outcome: SyncOutcome::Succeeded,
            summary: "同步完成。".to_owned(),
            uploaded_count: 1,
            downloaded_count: 2,
            deleted_count: 0,
            conflict_count: 0,
            revision: Some(2),
            conflicts: Vec::new(),
        })
    }

    async fn verify_unknown_outcome(
        &self,
        _cancellation: CancellationToken,
    ) -> AppResult<SyncStatusSnapshot> {
        let mut status = self.status.lock().await;
        status.outcome_unknown = false;
        Ok(status.clone())
    }

    async fn resolve_conflict(
        &self,
        entity_id: String,
        _resolution: SyncConflictResolution,
        _cancellation: CancellationToken,
    ) -> AppResult<SyncRunReport> {
        self.resolve_calls.fetch_add(1, Ordering::SeqCst);
        let mut status = self.status.lock().await;
        status.conflicts.retain(|item| item.entity_id != entity_id);
        Ok(SyncRunReport {
            outcome: SyncOutcome::Succeeded,
            summary: "已应用冲突裁决。".to_owned(),
            uploaded_count: 1,
            downloaded_count: 0,
            deleted_count: 0,
            conflict_count: status.conflicts.len(),
            revision: Some(3),
            conflicts: status.conflicts.clone(),
        })
    }

    async fn change_passphrase(
        &self,
        _current_passphrase: Zeroizing<String>,
        _new_passphrase: Zeroizing<String>,
        _cancellation: CancellationToken,
    ) -> AppResult<SyncRunReport> {
        Ok(SyncRunReport {
            outcome: SyncOutcome::Succeeded,
            summary: "同步口令已更新。".to_owned(),
            uploaded_count: 1,
            downloaded_count: 0,
            deleted_count: 0,
            conflict_count: 0,
            revision: Some(4),
            conflicts: Vec::new(),
        })
    }

    async fn disable(&self, _clear_credentials: bool) -> AppResult<SyncStatusSnapshot> {
        let mut status = self.status.lock().await;
        status.enabled = false;
        Ok(status.clone())
    }

    async fn dismiss_legacy_git_notice(&self) -> AppResult<()> {
        self.status.lock().await.legacy_git_notice = false;
        Ok(())
    }

    async fn generate_recovery_code(&self) -> AppResult<Zeroizing<String>> {
        Ok(Zeroizing::new("KRM1-ABCD-EFGH-JKLM-NPQR-STUV".to_owned()))
    }
}

fn base_status(enabled: bool) -> SyncStatusSnapshot {
    SyncStatusSnapshot {
        configured: enabled,
        enabled,
        writable: true,
        backend: enabled.then(|| {
            SyncBackendConfig::Folder(FolderBackendConfig {
                directory_path: "/tmp/kerminal-sync".to_owned(),
            })
        }),
        preferences: SyncPreferences::default(),
        device_id: "dev-1".to_owned(),
        last_sync_at: None,
        last_revision: None,
        entity_counts: SyncEntityCounts::default(),
        conflicts: Vec::new(),
        outcome_unknown: false,
        legacy_git_notice: false,
        encryption_label: "XChaCha20-Poly1305".to_owned(),
        workspace_root: "/tmp/kerminal".to_owned(),
        vault_key_path: "/tmp/kerminal/secrets/vault-key.toml".to_owned(),
    }
}

#[tokio::test]
async fn backend_config_validation_rejects_embedded_credentials_and_traversal() {
    let invalid_webdav = SyncBackendConfig::WebDav(WebDavBackendConfig {
        endpoint_url: "https://user:pass@dav.example.com".to_owned(),
        username: "alice".to_owned(),
        remote_path: "/kerminal".to_owned(),
    });
    assert!(invalid_webdav.validated().is_err());

    let traversal_s3 = SyncBackendConfig::S3(S3BackendConfig {
        endpoint_url: "https://s3.example.com".to_owned(),
        bucket: "sync-bucket".to_owned(),
        region: "".to_owned(),
        access_key_id: "AKIA123".to_owned(),
        prefix: "../escape".to_owned(),
        force_path_style: true,
    });
    assert!(traversal_s3.validated().is_err());

    let valid_s3 = SyncBackendConfig::S3(S3BackendConfig {
        endpoint_url: "https://r2.example.com/".to_owned(),
        bucket: "kerminal".to_owned(),
        region: "".to_owned(),
        access_key_id: "AKIA123".to_owned(),
        prefix: "/team/sync/".to_owned(),
        force_path_style: true,
    })
    .validated()
    .expect("valid s3 config");
    assert_eq!(valid_s3.display_target(), "kerminal/team/sync");
}

#[tokio::test]
async fn synchronize_blocks_on_readonly_unknown_and_conflicts() {
    let mut status = base_status(true);
    status.writable = false;
    let repo = FakeSyncRepository::new(status);
    let service = ConfigurationSyncService::new(Arc::new(repo.clone()));

    let report = service
        .synchronize(CancellationToken::new())
        .await
        .expect("readonly blocked report");
    assert_eq!(report.outcome, SyncOutcome::Blocked);
    assert_eq!(repo.sync_calls.load(Ordering::SeqCst), 0);

    {
        let mut guard = repo.status.lock().await;
        guard.writable = true;
        guard.outcome_unknown = true;
    }
    let report = service
        .synchronize(CancellationToken::new())
        .await
        .expect("unknown blocked report");
    assert_eq!(report.outcome, SyncOutcome::Blocked);
    assert_eq!(repo.sync_calls.load(Ordering::SeqCst), 0);

    service
        .verify_unknown_outcome(CancellationToken::new())
        .await
        .expect("verify unknown outcome");
    {
        let mut guard = repo.status.lock().await;
        guard.conflicts.push(SyncConflictItem {
            entity_id: "host:prod".to_owned(),
            kind: SyncEntityKind::Host,
            display_name: "prod".to_owned(),
            local_updated_at: Some("2026-11-30T10:00:00Z".to_owned()),
            remote_updated_at: Some("2026-11-30T10:01:00Z".to_owned()),
            local_deleted: false,
            remote_deleted: false,
        });
    }
    let report = service
        .synchronize(CancellationToken::new())
        .await
        .expect("conflict report");
    assert_eq!(report.outcome, SyncOutcome::Conflict);
    assert_eq!(report.conflict_count, 1);
    assert_eq!(repo.sync_calls.load(Ordering::SeqCst), 0);

    let resolved = service
        .resolve_conflict(
            "host:prod".to_owned(),
            SyncConflictResolution::KeepLocal,
            CancellationToken::new(),
        )
        .await
        .expect("resolve conflict");
    assert_eq!(resolved.outcome, SyncOutcome::Succeeded);
    assert_eq!(repo.resolve_calls.load(Ordering::SeqCst), 1);

    let synced = service
        .synchronize(CancellationToken::new())
        .await
        .expect("sync succeeds after resolution");
    assert_eq!(synced.outcome, SyncOutcome::Succeeded);
    assert_eq!(repo.sync_calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn setup_requires_passphrase_and_at_least_one_scope() {
    let repo = FakeSyncRepository::new(base_status(false));
    let service = ConfigurationSyncService::new(Arc::new(repo.clone()));

    let missing_passphrase = service
        .setup_and_enable(
            SyncSetupRequest {
                backend: SyncBackendConfig::Folder(FolderBackendConfig {
                    directory_path: "/tmp/sync".to_owned(),
                }),
                credentials: SyncBackendCredentials::Folder,
                passphrase: None,
                preferences: SyncPreferences::default(),
            },
            CancellationToken::new(),
        )
        .await;
    assert!(missing_passphrase.is_err());

    let empty_scope = SyncPreferences {
        scope: SyncScopeSettings {
            hosts_and_credentials: false,
            snippets_and_workflows: false,
            settings: false,
            local_profiles_and_hosts: false,
        },
        ..SyncPreferences::default()
    };
    assert!(service.update_preferences(empty_scope).await.is_err());

    let ok = service
        .setup_and_enable(
            SyncSetupRequest {
                backend: SyncBackendConfig::Folder(FolderBackendConfig {
                    directory_path: "/tmp/sync".to_owned(),
                }),
                credentials: SyncBackendCredentials::Folder,
                passphrase: Some(Zeroizing::new("strong-passphrase-123".to_owned())),
                preferences: SyncPreferences::default(),
            },
            CancellationToken::new(),
        )
        .await
        .expect("setup succeeds");
    assert_eq!(ok.outcome, SyncOutcome::Succeeded);
    assert_eq!(repo.setup_calls.load(Ordering::SeqCst), 1);
}
