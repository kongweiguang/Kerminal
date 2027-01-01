//! Native acceptance for the end-to-end encrypted configuration sync flow using an isolated Folder backend.
//!
//! @author kongweiguang

use super::*;

use kerminal_application::configuration_sync::{
    FolderBackendConfig, SyncBackendConfig, SyncBackendCredentials, SyncOutcome, SyncPreferences,
    SyncRunReport, SyncSetupRequest, SyncStatusSnapshot,
};
use zeroize::Zeroizing;

#[derive(Clone)]
pub(super) struct SyncFixture {
    remote_folder: PathBuf,
}

/// Prepare an isolated remote sync folder under this acceptance output directory and enable end-to-end encrypted sync.
///
/// @author kongweiguang
pub(super) async fn prepare(
    services: &kerminal_ui::AppServices,
    output_directory: &Path,
) -> Result<SyncFixture, Box<dyn Error>> {
    let sync_service = services
        .configuration_sync
        .clone()
        .ok_or_else(|| io::Error::other("configuration sync service is unavailable"))?;
    let status = sync_service.status().await?;
    let output_root = output_directory.canonicalize()?;
    let expected_root = output_root.join("config").canonicalize()?;
    let root = PathBuf::from(&status.workspace_root);
    let canonical_root = root.canonicalize()?;
    if canonical_root != expected_root || !canonical_root.starts_with(&output_root) {
        return Err(io::Error::other(
            "configuration sync workspace is outside this acceptance run",
        )
        .into());
    }

    let remote_folder = output_root.join("sync-remote");
    fs::create_dir_all(&remote_folder)?;
    let passphrase = Zeroizing::new("acceptance-sync-passphrase-123".to_owned());
    let report = sync_service
        .setup_and_enable(
            SyncSetupRequest {
                backend: SyncBackendConfig::Folder(FolderBackendConfig {
                    directory_path: remote_folder.to_string_lossy().into_owned(),
                }),
                credentials: SyncBackendCredentials::Folder,
                passphrase: Some(passphrase),
                preferences: SyncPreferences::default(),
            },
            tokio_util::sync::CancellationToken::new(),
        )
        .await?;
    if !matches!(
        report.outcome,
        SyncOutcome::Succeeded | SyncOutcome::NoChanges
    ) {
        return Err(io::Error::other(format!(
            "failed to initialize sync acceptance fixture: {:?}",
            report.outcome
        ))
        .into());
    }
    Ok(SyncFixture { remote_folder })
}

/// Change theme via real settings UI and click the production sync button, verifying the encrypted sync package was committed remotely.
///
/// @author kongweiguang
pub(super) async fn verify(
    cx: &mut AsyncApp,
    root: &Entity<RootView>,
    window: AnyWindowHandle,
    services: &kerminal_ui::AppServices,
    context: &AcceptanceContext,
    screenshots: &mut Vec<CaptureRecord>,
) -> Result<Vec<SettingCheck>, Box<dyn Error>> {
    let fixture = &context.sync_fixture;
    ensure_page(cx, root, window, "appearance", "appearance").await?;
    let current = load_persisted_settings(services).await?.settings.theme_mode;
    let target = if current == ThemeMode::Dark {
        ThemeMode::Light
    } else {
        ThemeMode::Dark
    };
    let target_id = theme_mode_id(target);
    let selector = match target {
        ThemeMode::Dark => "preferences-theme-dark",
        ThemeMode::Light => "preferences-theme-light",
        ThemeMode::System => "preferences-theme-system",
    };
    reveal_settings_selector(cx, root, window, "appearance", selector).await?;
    click_selector(cx, window, selector)?;
    wait_for_state_with_stage(
        cx,
        root,
        window,
        Instant::now() + ACTION_TIMEOUT,
        "waiting for settings save before sync",
        |state| {
            state.draft_ready()
                && !state.draft_dirty()
                && state.draft_theme_mode() == Some(target_id)
        },
    )
    .await?;

    ensure_page(cx, root, window, "sync", "sync").await?;
    let report = click_sync_and_wait(cx, root, window).await?;
    let status = load_sync_status(services).await?;
    let envelope_exists = fixture.remote_folder.join("key-envelope.json").is_file();
    let manifest_exists = fixture.remote_folder.join("manifest.enc").is_file();
    let passed = matches!(
        report.outcome,
        SyncOutcome::Succeeded | SyncOutcome::NoChanges
    ) && status.enabled
        && status.conflicts.is_empty()
        && envelope_exists
        && manifest_exists;
    let capture = save_frame(
        cx,
        window,
        context
            .output_directory
            .join("settings-functional-sync-local-remote-roundtrip.png"),
    )?;
    screenshots.push(capture.clone());

    let check = SettingCheck {
        action: "sync-local-remote-roundtrip",
        passed,
        expected:
            "End-to-end encrypted sync completes with key-envelope.json and manifest.enc written"
                .to_owned(),
        observed: if passed {
            "End-to-end encrypted sync completes with key-envelope.json and manifest.enc written"
                .to_owned()
        } else {
            format!(
                "outcome={:?}; enabled={}; conflicts={}; envelope={}; manifest={}",
                report.outcome,
                status.enabled,
                status.conflicts.len(),
                envelope_exists,
                manifest_exists,
            )
        },
        capture: Some(capture),
    };
    Ok(vec![check])
}

async fn click_sync_and_wait(
    cx: &mut AsyncApp,
    root: &Entity<RootView>,
    window: AnyWindowHandle,
) -> Result<SyncRunReport, Box<dyn Error>> {
    ensure_page(cx, root, window, "sync", "sync").await?;
    reveal_settings_selector(cx, root, window, "sync", "workspace-sync-run").await?;
    let previous = root_state(cx, root, window)?.sync_result().cloned();
    click_selector(cx, window, "workspace-sync-run")?;
    let state = wait_for_state_with_stage(
        cx,
        root,
        window,
        Instant::now() + ACTION_TIMEOUT,
        "waiting for the production synchronization action",
        |state| {
            !state.sync_busy()
                && (state.sync_error().is_some()
                    || state
                        .sync_result()
                        .is_some_and(|result| previous.as_ref() != Some(result)))
        },
    )
    .await?;
    if let Some(error) = state.sync_error() {
        return Err(io::Error::other(format!("sync action failed: {error}")).into());
    }
    state
        .sync_result()
        .cloned()
        .ok_or_else(|| io::Error::other("sync action settled without report").into())
}

async fn load_sync_status(
    services: &kerminal_ui::AppServices,
) -> Result<SyncStatusSnapshot, Box<dyn Error>> {
    let sync = services
        .configuration_sync
        .clone()
        .ok_or_else(|| io::Error::other("configuration sync service is unavailable"))?;
    Ok(services
        .executor
        .run(move |_| async move { sync.status().await })
        .await?)
}
