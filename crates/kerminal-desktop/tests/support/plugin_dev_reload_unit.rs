//! Dev signal and freeze boundary regressions; process recovery is covered by real application lifecycle tests.
//! @author kongweiguang

use std::collections::BTreeMap;

use kerminal_core::model::plugins::{PluginId, PluginVersion};
use kerminal_plugin_protocol::{ManifestPolicy, ValidatedPackage, parse_manifest};

use super::*;

/// Build minimal snapshots parsed by the real protocol; test boundaries do not depend on user install directories.
fn prepared(directory: PathBuf) -> PreparedPlugin {
    let manifest = parse_manifest(
        include_bytes!("../../../../tests/fixtures/plugins/manifests/valid.json"),
        ManifestPolicy::ThirdParty,
    )
    .expect("valid fixture");
    PreparedPlugin {
        id: PluginId::parse(&manifest.id).expect("id"),
        version: PluginVersion::parse(&manifest.version).expect("version"),
        directory,
        package: Arc::new(ValidatedPackage {
            manifest,
            files: BTreeMap::new(),
            views: BTreeMap::new(),
            configuration_schemas: BTreeMap::new(),
        }),
        native_views: BTreeMap::new(),
        localizations: BTreeMap::new(),
        resources: BTreeMap::new(),
    }
}

/// The signal file is a coordination protocol; old and duplicate generations must not cause extra process restarts.
#[test]
fn signal_requires_a_new_positive_generation_and_absolute_directory() {
    let directory = std::env::temp_dir();
    let payload = |generation| {
        serde_json::to_vec(&json!({"generation": generation, "plugin_dir": directory}))
            .expect("signal")
    };
    assert!(decode_signal(&payload(0), 0).is_err());
    assert!(decode_signal(&payload(2), 1).expect("new").is_some());
    assert!(decode_signal(&payload(2), 2).expect("same").is_none());
    assert!(decode_signal(&payload(1), 2).expect("old").is_none());
    assert!(decode_signal(br#"{"generation":1,"plugin_dir":"relative"}"#, 0).is_err());
    assert!(decode_signal(br#"{"generation":1,"plugin_dir":"relative","other":1}"#, 0).is_err());
}

/// Ordinary views and script contents may change, while the manifest held by the registry keeps the same contract.
#[test]
fn frozen_contract_allows_view_and_resource_body_changes() {
    let frozen = prepared(std::env::temp_dir());
    let mut changed = frozen.clone();
    changed.native_views.insert(
        "note".into(),
        Arc::new(json!({"root":{"kind":"text","text":"new"}})),
    );
    changed
        .resources
        .insert("dist/index.js".into(), Arc::from(&b"new script"[..]));
    assert!(validate_frozen_contract(&frozen, &changed).is_ok());
}

/// Permission and contribution changes require explicit restart; hot reload cannot bypass the startup-frozen registry.
#[test]
fn frozen_contract_rejects_manifest_or_translation_changes() {
    let frozen = prepared(std::env::temp_dir());
    let mut changed = frozen.clone();
    Arc::make_mut(&mut changed.package).manifest.publisher = "other".into();
    assert!(validate_frozen_contract(&frozen, &changed).is_err());
    let mut changed = frozen.clone();
    changed.localizations.insert(
        "en".into(),
        BTreeMap::from([("title".into(), "Other".into())]),
    );
    assert!(validate_frozen_contract(&frozen, &changed).is_err());
}

/// Signal limits and missing files are verified on the real file API, avoiding infinite waits or unbounded reads.
#[tokio::test]
async fn signal_reader_bounds_input_and_accepts_missing_marker() {
    let directory = tempfile::tempdir().expect("temp root");
    let signal = directory.path().join("dev-reload.json");
    assert!(read_signal(&signal).await.expect("missing").is_none());
    tokio::fs::write(&signal, vec![b'x'; MAX_SIGNAL_BYTES as usize + 1])
        .await
        .expect("write");
    assert!(read_signal(&signal).await.is_err());
}

/// External writers can only request the directory selected at startup; another valid plugin directory cannot substitute.
#[tokio::test]
async fn reload_validation_rejects_a_different_directory_before_reading_package() {
    let original = tempfile::tempdir().expect("original");
    let other = tempfile::tempdir().expect("other");
    let result = validate_reload(
        Arc::new(prepared(original.path().to_owned())),
        ReloadSignal {
            generation: 1,
            plugin_dir: other.path().to_owned(),
        },
        CancellationToken::new(),
    )
    .await;
    assert!(matches!(result, Err(AppError::Conflict { .. })));
}

/// A cancelled reload starts no package verification, and shutdown need not wait for unrequested disk scans.
#[tokio::test]
async fn cancelled_reload_does_not_inspect_a_missing_directory() {
    let cancellation = CancellationToken::new();
    cancellation.cancel();
    let directory = std::env::temp_dir().join("kerminal-dev-reload-missing");
    let result = validate_reload(
        Arc::new(prepared(directory.clone())),
        ReloadSignal {
            generation: 1,
            plugin_dir: directory,
        },
        cancellation,
    )
    .await;
    assert!(matches!(result, Err(AppError::Cancelled { .. })));
}

/// Receipts must express completed or rejected; safe copy carries no directory or error source.
#[tokio::test]
async fn receipt_distinguishes_completed_and_rejected_generations() {
    let directory = tempfile::tempdir().expect("root");
    let receipt = directory.path().join("dev-reload-result.json");
    write_receipt(&receipt, Some(4), Ok(()))
        .await
        .expect("success");
    let value: Value =
        serde_json::from_slice(&tokio::fs::read(&receipt).await.expect("read")).expect("json");
    assert_eq!(value, json!({"generation":4,"status":"reloaded"}));
    write_receipt(&receipt, Some(5), Err(&AppError::conflict("需要重启")))
        .await
        .expect("failure");
    let value: Value =
        serde_json::from_slice(&tokio::fs::read(&receipt).await.expect("read")).expect("json");
    assert_eq!(
        value,
        json!({"generation":5,"status":"rejected","message":"需要重启"})
    );
}

/// When the task returned a business error, discard the consumed handle; a second close must not poll it again.
#[tokio::test]
async fn shutdown_clears_completed_error_before_retry() {
    let mut reloader = DevPluginReloader {
        cancellation: CancellationToken::new(),
        task: Some(tokio::spawn(async {
            Err(AppError::conflict("监听失败"))
        })),
    };
    assert!(
        reloader
            .shutdown_until(Instant::now() + Duration::from_secs(2))
            .await
            .is_err()
    );
    assert!(reloader.task.is_none());
    assert!(
        reloader
            .shutdown_until(Instant::now() + Duration::from_secs(2))
            .await
            .is_ok()
    );
}

/// After a task panic, JoinError already consumed the handle; retry should still end safely.
#[tokio::test]
async fn shutdown_clears_panicked_task_before_retry() {
    let mut reloader = DevPluginReloader {
        cancellation: CancellationToken::new(),
        task: Some(tokio::spawn(async { panic!("simulated watcher failure") })),
    };
    assert!(
        reloader
            .shutdown_until(Instant::now() + Duration::from_secs(2))
            .await
            .is_err()
    );
    assert!(reloader.task.is_none());
    assert!(
        reloader
            .shutdown_until(Instant::now() + Duration::from_secs(2))
            .await
            .is_ok()
    );
}

/// When the deadline expires and the task has not finished, keep the original handle for later explicit release.
#[tokio::test]
async fn shutdown_timeout_keeps_task_for_retry() {
    let (release, waiting) = tokio::sync::oneshot::channel::<()>();
    let mut reloader = DevPluginReloader {
        cancellation: CancellationToken::new(),
        task: Some(tokio::spawn(async move {
            let _ = waiting.await;
            Ok(())
        })),
    };
    assert!(
        reloader
            .shutdown_until(Instant::now() + Duration::from_millis(20))
            .await
            .is_err()
    );
    assert!(reloader.task.is_some());
    release.send(()).expect("release task");
    assert!(
        reloader
            .shutdown_until(Instant::now() + Duration::from_secs(2))
            .await
            .is_ok()
    );
    assert!(reloader.task.is_none());
}
