//! The state container of the end-to-end encryption configuration synchronization page, form validation, and asynchronous use case coordination.
//!
//! All input entities are established once during the window's lifecycle. There is no loss of input
//! focus or draft when the page is switched or refreshed in the background. Synchronization,
//! detection, conflict resolution, and password modification all share the same gate system, and
//! support real `CancellationToken` cancellation.
//!
//! @author kongweiguang

use crate::primitives::{RequestGate, RequestTicket};
use gpui_kit::{
    AppContext as _, ClipboardItem, Context, Entity, PathPromptOptions, Window,
    component::input::InputState,
};
use kerminal_application::{
    PublicErrorCode,
    configuration_sync::{
        DEFAULT_S3_PREFIX, DEFAULT_S3_REGION, DEFAULT_WEBDAV_REMOTE_PATH, FolderBackendConfig,
        S3BackendConfig, SyncBackendConfig, SyncBackendCredentials, SyncBackendKind,
        SyncConflictResolution, SyncOutcome, SyncPreferences, SyncProbeRequest, SyncProbeResult,
        SyncRunReport, SyncSetupRequest, SyncStatusSnapshot, WebDavBackendConfig,
    },
};
use zeroize::Zeroizing;

use super::{PreferencesPanel, set_input};

/// The synchronization settings page allows for the creation of forms that operate in an asynchronous manner, thereby preventing scattered fields from being integrated into the `PreferencesPanel` top-level structure.
pub(in crate::features::preferences) struct SyncPanelState {
    pub(in crate::features::preferences) selected_kind: SyncBackendKind,
    pub(in crate::features::preferences) editing_config: bool,
    pub(in crate::features::preferences) show_key_section: bool,
    pub(in crate::features::preferences) show_passphrase_change: bool,
    pub(in crate::features::preferences) initialized_from_status: bool,

    // WebDAV Input
    pub(in crate::features::preferences) webdav_url: Entity<InputState>,
    pub(in crate::features::preferences) webdav_username: Entity<InputState>,
    pub(in crate::features::preferences) webdav_password: Entity<InputState>,
    pub(in crate::features::preferences) webdav_path: Entity<InputState>,

    // S3 Input
    pub(in crate::features::preferences) s3_endpoint: Entity<InputState>,
    pub(in crate::features::preferences) s3_bucket: Entity<InputState>,
    pub(in crate::features::preferences) s3_region: Entity<InputState>,
    pub(in crate::features::preferences) s3_access_key: Entity<InputState>,
    pub(in crate::features::preferences) s3_secret_key: Entity<InputState>,
    pub(in crate::features::preferences) s3_prefix: Entity<InputState>,
    pub(in crate::features::preferences) s3_force_path_style: bool,

    // Synchronize folder contents
    pub(in crate::features::preferences) folder_path: Entity<InputState>,

    // Synchronization password and recovery code
    pub(in crate::features::preferences) passphrase: Entity<InputState>,
    pub(in crate::features::preferences) current_passphrase: Entity<InputState>,
    pub(in crate::features::preferences) new_passphrase: Entity<InputState>,
    pub(in crate::features::preferences) confirm_new_passphrase: Entity<InputState>,
    pub(in crate::features::preferences) generated_recovery_code: Option<Zeroizing<String>>,
    pub(in crate::features::preferences) copied_recovery_code: bool,
    pub(in crate::features::preferences) generated_new_recovery_code: Option<Zeroizing<String>>,
    pub(in crate::features::preferences) copied_new_recovery_code: bool,

    // Asynchronous detection, synchronous operation, and password rotation mode
    pub(in crate::features::preferences) probing: bool,
    pub(in crate::features::preferences) probe_result: Option<SyncProbeResult>,
    pub(in crate::features::preferences) probe_error: Option<String>,
    pub(in crate::features::preferences) request_gate: RequestGate,
    pub(in crate::features::preferences) active_ticket: Option<RequestTicket>,
    pub(in crate::features::preferences) resolving_conflict_id: Option<String>,
    pub(in crate::features::preferences) passphrase_changing: bool,
    pub(in crate::features::preferences) passphrase_message: Option<String>,
    pub(in crate::features::preferences) passphrase_error: Option<String>,
    pub(in crate::features::preferences) preferences_saving: bool,
}

impl SyncPanelState {
    /// Create all controlled input entities during the initialization phase of the settings panel. Ensure that the keyboard focus behaves in a consistent manner with that of the IME.
    pub(super) fn new(window: &mut Window, cx: &mut Context<PreferencesPanel>) -> Self {
        let new_input = |placeholder: gpui_kit::SharedString,
                         masked: bool,
                         window: &mut Window,
                         cx: &mut Context<PreferencesPanel>| {
            let input = cx.new(|cx| InputState::new(window, cx).placeholder(placeholder));
            if masked {
                input.update(cx, |state, cx| state.set_masked(true, window, cx));
            }
            input
        };

        let webdav_path = new_input(DEFAULT_WEBDAV_REMOTE_PATH.into(), false, window, cx);
        set_input(
            &webdav_path,
            DEFAULT_WEBDAV_REMOTE_PATH.to_owned(),
            window,
            cx,
        );

        let s3_region = new_input(DEFAULT_S3_REGION.into(), false, window, cx);
        set_input(&s3_region, DEFAULT_S3_REGION.to_owned(), window, cx);

        let s3_prefix = new_input(DEFAULT_S3_PREFIX.into(), false, window, cx);
        set_input(&s3_prefix, DEFAULT_S3_PREFIX.to_owned(), window, cx);

        Self {
            selected_kind: SyncBackendKind::WebDav,
            editing_config: false,
            show_key_section: false,
            show_passphrase_change: false,
            initialized_from_status: false,
            webdav_url: new_input("https://dav.jianguoyun.com/dav".into(), false, window, cx),
            webdav_username: new_input("account@example.com".into(), false, window, cx),
            webdav_password: new_input(
                crate::locale::text("应用专用密码", "App-specific password"),
                true,
                window,
                cx,
            ),
            webdav_path,
            s3_endpoint: new_input(
                "https://<account>.r2.cloudflarestorage.com".into(),
                false,
                window,
                cx,
            ),
            s3_bucket: new_input("kerminal-sync".into(), false, window, cx),
            s3_region,
            s3_access_key: new_input("Access Key ID".into(), false, window, cx),
            s3_secret_key: new_input("Secret Access Key".into(), true, window, cx),
            s3_prefix,
            s3_force_path_style: true,
            folder_path: new_input(
                crate::locale::text(
                    "选择 iCloud / OneDrive / Syncthing 目录",
                    "Choose an iCloud / OneDrive / Syncthing folder",
                ),
                false,
                window,
                cx,
            ),
            passphrase: new_input(
                crate::locale::text(
                    "至少 8 位字符，或点击右上角生成恢复码",
                    "At least 8 characters, or generate a recovery code",
                ),
                true,
                window,
                cx,
            ),
            current_passphrase: new_input(
                crate::locale::text("输入当前同步口令", "Enter current passphrase"),
                true,
                window,
                cx,
            ),
            new_passphrase: new_input(
                crate::locale::text("至少 8 位新口令或恢复码", "At least 8 characters"),
                true,
                window,
                cx,
            ),
            confirm_new_passphrase: new_input(
                crate::locale::text("再次输入以确认新口令", "Re-enter new passphrase"),
                true,
                window,
                cx,
            ),
            generated_recovery_code: None,
            copied_recovery_code: false,
            generated_new_recovery_code: None,
            copied_new_recovery_code: false,
            probing: false,
            probe_result: None,
            probe_error: None,
            request_gate: RequestGate::new(),
            active_ticket: None,
            resolving_conflict_id: None,
            passphrase_changing: false,
            passphrase_message: None,
            passphrase_error: None,
            preferences_saving: false,
        }
    }

    /// Register the new solo flight request generation and record the cancelable tokens. Unify the six entry points for detection, synchronization, adjudication, and encryption changes.
    ///
    /// @author kongweiguang
    fn begin_ticket(&mut self) -> RequestTicket {
        let ticket = self.request_gate.begin();
        self.active_ticket = Some(ticket.clone());
        ticket
    }

    /// Only clear active tokens when the generation remains the current request, to prevent expired asynchronous tasks from mistakenly clearing the status of subsequent requests.
    ///
    /// @author kongweiguang
    fn take_if_current(&mut self, generation: u64) -> bool {
        if !self.request_gate.matches(generation) {
            return false;
        }
        self.active_ticket = None;
        true
    }

    /// When refreshing the snapshot for the first time, the inputs that the user is currently editing will not be overwritten.
    fn hydrate_from_status(
        &mut self,
        status: &SyncStatusSnapshot,
        window: &mut Window,
        cx: &mut Context<PreferencesPanel>,
    ) {
        if self.initialized_from_status && self.editing_config {
            return;
        }
        self.initialized_from_status = true;
        if let Some(backend) = status.backend.as_ref() {
            self.selected_kind = backend.kind();
            match backend {
                SyncBackendConfig::WebDav(cfg) => {
                    set_input(&self.webdav_url, cfg.endpoint_url.clone(), window, cx);
                    set_input(&self.webdav_username, cfg.username.clone(), window, cx);
                    set_input(&self.webdav_path, cfg.remote_path.clone(), window, cx);
                }
                SyncBackendConfig::S3(cfg) => {
                    set_input(&self.s3_endpoint, cfg.endpoint_url.clone(), window, cx);
                    set_input(&self.s3_bucket, cfg.bucket.clone(), window, cx);
                    set_input(&self.s3_region, cfg.region.clone(), window, cx);
                    set_input(&self.s3_access_key, cfg.access_key_id.clone(), window, cx);
                    set_input(&self.s3_prefix, cfg.prefix.clone(), window, cx);
                    self.s3_force_path_style = cfg.force_path_style;
                }
                SyncBackendConfig::Folder(cfg) => {
                    set_input(&self.folder_path, cfg.directory_path.clone(), window, cx);
                }
            }
        }
    }

    /// Collect non-sensitive backend configurations and one-time sensitive credentials from the current form.
    fn build_backend_and_credentials(
        &self,
        cx: &Context<PreferencesPanel>,
    ) -> (SyncBackendConfig, SyncBackendCredentials) {
        match self.selected_kind {
            SyncBackendKind::WebDav => {
                let password_raw = self.webdav_password.read(cx).value().to_string();
                let password =
                    (!password_raw.trim().is_empty()).then(|| Zeroizing::new(password_raw));
                (
                    SyncBackendConfig::WebDav(WebDavBackendConfig {
                        endpoint_url: self.webdav_url.read(cx).value().to_string(),
                        username: self.webdav_username.read(cx).value().to_string(),
                        remote_path: self.webdav_path.read(cx).value().to_string(),
                    }),
                    SyncBackendCredentials::WebDav { password },
                )
            }
            SyncBackendKind::S3 => {
                let secret_raw = self.s3_secret_key.read(cx).value().to_string();
                let secret_access_key =
                    (!secret_raw.trim().is_empty()).then(|| Zeroizing::new(secret_raw));
                (
                    SyncBackendConfig::S3(S3BackendConfig {
                        endpoint_url: self.s3_endpoint.read(cx).value().to_string(),
                        bucket: self.s3_bucket.read(cx).value().to_string(),
                        region: self.s3_region.read(cx).value().to_string(),
                        access_key_id: self.s3_access_key.read(cx).value().to_string(),
                        prefix: self.s3_prefix.read(cx).value().to_string(),
                        force_path_style: self.s3_force_path_style,
                    }),
                    SyncBackendCredentials::S3 { secret_access_key },
                )
            }
            SyncBackendKind::Folder => (
                SyncBackendConfig::Folder(FolderBackendConfig {
                    directory_path: self.folder_path.read(cx).value().to_string(),
                }),
                SyncBackendCredentials::Folder,
            ),
        }
    }
}

impl PreferencesPanel {
    /// Read-only refresh of the local synchronization status snapshot; no network synchronization is triggered.
    ///
    /// @author kongweiguang
    pub(in crate::features::preferences) fn refresh_configuration_sync(
        &mut self,
        cx: &mut Context<Self>,
    ) {
        self.refresh_configuration_sync_inner(true, cx);
    }

    /// Internal state refresh entry: `clear_error == false` is used for reading back the state
    /// after write operations. This prevents subsequent read-only refreshes from overwriting the
    /// failure reasons that have just been displayed to users, and also prevents secondary reads
    /// from covering up the main error.
    ///
    /// @author kongweiguang
    fn refresh_configuration_sync_inner(&mut self, clear_error: bool, cx: &mut Context<Self>) {
        if self.sync_loading || self.connectivity.sync_running || self.connectivity.key_saving {
            return;
        }
        let Some(service) = self.configuration_sync.clone() else {
            if clear_error || self.sync_error.is_none() {
                self.sync_error =
                    Some(super::super::render_sync::sync_service_unavailable_text().to_string());
                cx.notify();
            }
            return;
        };

        self.sync_loading = true;
        if clear_error {
            self.sync_error = None;
        }
        let executor = self.executor.clone();
        cx.notify();
        cx.spawn(async move |this, cx| {
            let result = executor
                .run(|_| async move { service.status().await })
                .await;
            let _ = this.update_in(cx, |panel, window, cx| {
                panel.sync_loading = false;
                match result {
                    Ok(status) => {
                        panel.sync_outcome_unknown = status.outcome_unknown;
                        panel.sync_panel.hydrate_from_status(&status, window, cx);
                        panel.sync_status = Some(status);
                        if clear_error {
                            panel.sync_error = None;
                        }
                    }
                    Err(error) => {
                        if clear_error || panel.sync_error.is_none() {
                            panel.sync_error = Some(super::localized_error(&error));
                        }
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// We have unified the process of clearing outdated detection records and feedback messages that were generated after changes were made to backend configurations or directories. This helps ensure that no residual states remain unnoticed across different entry points.
    ///
    /// @author kongweiguang
    fn clear_sync_setup_feedback(&mut self) {
        self.sync_panel.probe_result = None;
        self.sync_panel.probe_error = None;
        self.sync_error = None;
        self.connectivity.sync_run_result = None;
    }

    /// Switch the synchronization provider (WebDAV / S3 / sync folder) and clear any remaining detection or submission feedback from the previous backend.
    ///
    /// @author kongweiguang
    pub(in crate::features::preferences) fn select_sync_backend_kind(
        &mut self,
        kind: SyncBackendKind,
        cx: &mut Context<Self>,
    ) {
        if self.sync_panel.selected_kind == kind {
            return;
        }
        self.sync_panel.selected_kind = kind;
        self.clear_sync_setup_feedback();
        cx.notify();
    }

    /// Switch the path style settings for S3-compatible backends. For MinIO/R2, enable the
    /// corresponding settings; for Alibaba Cloud OSS/AWS S3, disable them. Also, clear any
    /// detection and submission notifications related to the old access style.
    ///
    /// @author kongweiguang
    pub(in crate::features::preferences) fn set_s3_force_path_style(
        &mut self,
        enabled: bool,
        cx: &mut Context<Self>,
    ) {
        if self.sync_panel.s3_force_path_style == enabled {
            return;
        }
        self.sync_panel.s3_force_path_style = enabled;
        self.clear_sync_setup_feedback();
        cx.notify();
    }

    /// In the GPUI main thread, the system’s native directory selector is called to populate the
    /// “Synchronous Folders” path. This avoids calling `rfd::FileDialog` from behind the scenes,
    /// thereby preventing crashes in macOS AppKit due to operations performed by non-main
    /// threads.`NSOpenPanel`
    ///
    /// @author kongweiguang
    pub(in crate::features::preferences) fn pick_sync_folder(&mut self, cx: &mut Context<Self>) {
        if self.configuration_sync.is_none() {
            return;
        }
        let selected_paths = cx.prompt_for_paths(PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some(crate::locale::text(
                "选择同步文件夹",
                "Choose a sync folder",
            )),
        });
        cx.spawn(async move |this, cx| {
            let selection = selected_paths.await;
            let _ = this.update_in(cx, |panel, window, cx| match selection {
                Ok(Ok(Some(paths))) => {
                    let Some(path) = paths.into_iter().next() else {
                        return;
                    };
                    let Some(path) = path.to_str().map(str::to_owned) else {
                        panel.sync_error = None;
                        panel.connectivity.sync_run_result = None;
                        panel.sync_panel.probe_error = Some(
                            crate::locale::text(
                                "所选目录路径无法保存为当前配置支持的文本路径。",
                                "The selected folder path cannot be represented by this configuration format.",
                            )
                            .to_string(),
                        );
                        cx.notify();
                        return;
                    };
                    set_input(&panel.sync_panel.folder_path, path, window, cx);
                    panel.clear_sync_setup_feedback();
                    cx.notify();
                }
                Ok(Ok(None)) => {}
                Ok(Err(_)) => {
                    panel.sync_error = None;
                    panel.connectivity.sync_run_result = None;
                    panel.sync_panel.probe_error = Some(
                        crate::locale::text(
                            "系统目录选择器暂不可用，请检查桌面文件选择服务。",
                            "The system folder picker is unavailable. Check the desktop file picker service.",
                        )
                        .to_string(),
                    );
                    cx.notify();
                }
                Err(_) => {
                    panel.sync_error = None;
                    panel.connectivity.sync_run_result = None;
                    panel.sync_panel.probe_error = Some(
                        crate::locale::text(
                            "目录选择器未返回结果，请重试。",
                            "The folder picker returned no result. Try again.",
                        )
                        .to_string(),
                    );
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// Test whether the connected URLs in the current form are accessible, and determine whether there is an encrypted synchronization space available on the remote side.
    ///
    /// @author kongweiguang
    pub(in crate::features::preferences) fn probe_sync_connection(
        &mut self,
        cx: &mut Context<Self>,
    ) {
        if self.sync_panel.probing || self.connectivity.sync_running {
            return;
        }
        let Some(service) = self.configuration_sync.clone() else {
            return;
        };
        let (backend, credentials) = self.sync_panel.build_backend_and_credentials(cx);
        let ticket = self.sync_panel.begin_ticket();
        let cancel = ticket.clone_token();
        self.sync_panel.probing = true;
        self.sync_panel.probe_result = None;
        self.sync_panel.probe_error = None;
        self.sync_error = None;
        // Clear the old synchronization reports. This prevents the inline feedback mechanism from prioritizing the latest successful detection notifications above those with higher priority levels (5 vs. 6).
        self.connectivity.sync_run_result = None;
        let executor = self.executor.clone();
        cx.notify();
        cx.spawn(async move |this, cx| {
            let result = executor
                .run_cancellable(cancel, move |cancellation| async move {
                    service
                        .probe(
                            SyncProbeRequest {
                                backend,
                                credentials,
                            },
                            cancellation,
                        )
                        .await
                })
                .await;
            let _ = this.update(cx, |panel, cx| {
                if !panel.sync_panel.take_if_current(ticket.generation()) {
                    return;
                }
                panel.sync_panel.probing = false;
                match result {
                    Ok(probe) => {
                        panel.sync_panel.probe_result = Some(probe);
                        panel.sync_panel.probe_error = None;
                        // When synchronization has not been enabled yet, the successful detection has reconfirmed the remote connectivity status. The old timeout protection mechanism is thus lifted.
                        if panel
                            .sync_status
                            .as_ref()
                            .is_none_or(|status| !status.configured || !status.enabled)
                        {
                            panel.sync_outcome_unknown = false;
                        }
                    }
                    Err(error) if error.public_code() == PublicErrorCode::Cancelled => {
                        // If the user actively cancels the detection, it will be considered a normal termination, and no red error banner will be displayed.
                        panel.sync_panel.probe_error = None;
                    }
                    Err(error) => {
                        panel.sync_panel.probe_error = Some(super::localized_error(&error));
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Process for generating shared recovery codes and saving them to the clipboard: Separate forms for initial password configuration and subsequent password modifications, to avoid duplicate asynchronous tasks.
    ///
    /// @author kongweiguang
    fn spawn_recovery_code(&mut self, for_passphrase_change: bool, cx: &mut Context<Self>) {
        let Some(service) = self.configuration_sync.clone() else {
            return;
        };
        let executor = self.executor.clone();
        cx.spawn(async move |this, cx| {
            let result = executor
                .run(|_| async move { service.generate_recovery_code().await })
                .await;
            let _ = this.update_in(cx, |panel, window, cx| {
                match result {
                    Ok(code) => {
                        let text = code.as_str().to_owned();
                        if for_passphrase_change {
                            set_input(&panel.sync_panel.new_passphrase, text.clone(), window, cx);
                            set_input(&panel.sync_panel.confirm_new_passphrase, text, window, cx);
                            panel
                                .sync_panel
                                .new_passphrase
                                .update(cx, |state, cx| state.set_masked(false, window, cx));
                            panel
                                .sync_panel
                                .confirm_new_passphrase
                                .update(cx, |state, cx| state.set_masked(false, window, cx));
                            panel.sync_panel.generated_new_recovery_code = Some(code);
                            panel.sync_panel.copied_new_recovery_code = false;
                            panel.sync_panel.passphrase_error = None;
                        } else {
                            set_input(&panel.sync_panel.passphrase, text, window, cx);
                            panel
                                .sync_panel
                                .passphrase
                                .update(cx, |state, cx| state.set_masked(false, window, cx));
                            panel.sync_panel.generated_recovery_code = Some(code);
                            panel.sync_panel.copied_recovery_code = false;
                            panel.sync_error = None;
                        }
                    }
                    Err(error) => {
                        let message = Some(super::localized_error(&error));
                        if for_passphrase_change {
                            panel.sync_panel.passphrase_error = message;
                        } else {
                            panel.sync_error = message;
                        }
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// A high-entropy 24-bit block recovery code has been generated. It will be automatically filled in, and displayed as a temporary version for verification and copying purposes.
    pub(in crate::features::preferences) fn generate_sync_recovery_code(
        &mut self,
        cx: &mut Context<Self>,
    ) {
        self.spawn_recovery_code(false, cx);
    }

    /// Copy the newly generated recovery code to the system clipboard.
    pub(in crate::features::preferences) fn copy_generated_recovery_code(
        &mut self,
        cx: &mut Context<Self>,
    ) {
        let Some(code) = self.sync_panel.generated_recovery_code.as_ref() else {
            return;
        };
        cx.write_to_clipboard(ClipboardItem::new_string(code.as_str().to_owned()));
        self.sync_panel.copied_recovery_code = true;
        cx.notify();
    }

    /// In the “Modify Sync Password” form, generate a high-entropy recovery code. Also, enter the new password and the confirmation code in the corresponding fields.
    pub(in crate::features::preferences) fn generate_new_passphrase_recovery_code(
        &mut self,
        cx: &mut Context<Self>,
    ) {
        self.spawn_recovery_code(true, cx);
    }

    /// The new recovery code generated during the process of copying and modifying passwords will be copied to the system clipboard.
    pub(in crate::features::preferences) fn copy_generated_new_recovery_code(
        &mut self,
        cx: &mut Context<Self>,
    ) {
        let Some(code) = self.sync_panel.generated_new_recovery_code.as_ref() else {
            return;
        };
        cx.write_to_clipboard(ClipboardItem::new_string(code.as_str().to_owned()));
        self.sync_panel.copied_new_recovery_code = true;
        cx.notify();
    }

    /// Submit the connection form and password. Enable synchronization, and carry out the initial end-to-end alignment immediately.
    ///
    /// @author kongweiguang
    pub(in crate::features::preferences) fn submit_sync_setup(&mut self, cx: &mut Context<Self>) {
        if self.connectivity.sync_running
            || self.sync_loading
            || self.connectivity.key_saving
            || self.sync_panel.probing
        {
            return;
        }
        let Some(service) = self.configuration_sync.clone() else {
            return;
        };
        let (backend, credentials) = self.sync_panel.build_backend_and_credentials(cx);
        let passphrase_raw = self.sync_panel.passphrase.read(cx).value().to_string();
        let passphrase =
            (!passphrase_raw.trim().is_empty()).then(|| Zeroizing::new(passphrase_raw));
        let preferences = self
            .sync_status
            .as_ref()
            .map(|s| s.preferences.clone())
            .unwrap_or_default();

        let ticket = self.sync_panel.begin_ticket();
        let cancel = ticket.clone_token();
        self.connectivity.sync_running = true;
        self.connectivity.sync_run_result = None;
        // When submitting, keep `probe_result` intact to maintain the semantic context of `remote_initialized` password prompts. Only the expired entries will be removed.
        self.sync_panel.probe_error = None;
        self.sync_error = None;
        let executor = self.executor.clone();
        cx.notify();
        cx.spawn(async move |this, cx| {
            let result = executor
                .run_cancellable(cancel, move |cancellation| async move {
                    service
                        .setup_and_enable(
                            SyncSetupRequest {
                                backend,
                                credentials,
                                passphrase,
                                preferences,
                            },
                            cancellation,
                        )
                        .await
                })
                .await;
            let _ = this.update_in(cx, |panel, window, cx| {
                if !panel.sync_panel.take_if_current(ticket.generation()) {
                    return;
                }
                let mut clear_form = false;
                panel.apply_sync_report_result(
                    result,
                    |panel, msg| panel.sync_error = Some(msg),
                    |_, report| {
                        clear_form = matches!(
                            report.outcome,
                            SyncOutcome::Succeeded | SyncOutcome::NoChanges | SyncOutcome::Conflict
                        );
                    },
                );
                if clear_form {
                    panel.sync_panel.editing_config = false;
                    panel.sync_panel.probe_result = None;
                    panel.sync_panel.probe_error = None;
                    panel.sync_panel.generated_recovery_code = None;
                    panel.sync_panel.copied_recovery_code = false;
                    set_input(&panel.sync_panel.passphrase, String::new(), window, cx);
                    panel
                        .sync_panel
                        .passphrase
                        .update(cx, |state, cx| state.set_masked(true, window, cx));
                    set_input(&panel.sync_panel.webdav_password, String::new(), window, cx);
                    set_input(&panel.sync_panel.s3_secret_key, String::new(), window, cx);
                }
                cx.notify();
                // After failure, the just-written `sync_error` is retained. When the result is unknown, the memory protection state is not read-back.
                if !panel.sync_outcome_unknown {
                    panel.refresh_configuration_sync_inner(false, cx);
                }
            });
        })
        .detach();
    }

    /// Unified convergent synchronous write operation acknowledgment: Synchronizes `OutcomeUnknown` protection state, backs up reports or errors, and triggers read-back operations when it is safe.
    ///
    /// @author kongweiguang
    fn apply_sync_report_result(
        &mut self,
        result: Result<SyncRunReport, kerminal_application::AppError>,
        on_error: fn(&mut Self, String),
        on_success: impl FnOnce(&mut Self, &SyncRunReport),
    ) {
        self.connectivity.sync_running = false;
        self.sync_panel.active_ticket = None;
        match result {
            Ok(report) => {
                self.sync_outcome_unknown = report.outcome == SyncOutcome::OutcomeUnknown;
                on_success(self, &report);
                self.connectivity.sync_run_result = Some(report);
            }
            Err(error) => {
                if error.public_code() == PublicErrorCode::OutcomeUnknown {
                    self.sync_outcome_unknown = true;
                }
                on_error(self, super::localized_error(&error));
            }
        }
    }

    /// Perform an explicit synchronization operation. If the current state is unknown, perform a read-only verification first.
    ///
    /// @author kongweiguang
    pub(in crate::features::preferences) fn run_workspace_sync(&mut self, cx: &mut Context<Self>) {
        if self.connectivity.sync_running
            || self.sync_loading
            || self.connectivity.key_loading
            || self.connectivity.key_saving
        {
            return;
        }
        if self.sync_outcome_unknown {
            self.verify_workspace_sync(cx);
            return;
        }
        let Some(service) = self.configuration_sync.clone() else {
            self.sync_error =
                Some(super::super::render_sync::sync_service_unavailable_text().to_string());
            cx.notify();
            return;
        };

        let ticket = self.sync_panel.begin_ticket();
        let cancel = ticket.clone_token();
        self.connectivity.sync_running = true;
        self.connectivity.sync_run_result = None;
        self.sync_error = None;
        let executor = self.executor.clone();
        cx.notify();
        cx.spawn(async move |this, cx| {
            let result = executor
                .run_cancellable(cancel, move |cancellation| async move {
                    service.synchronize(cancellation).await
                })
                .await;
            let _ = this.update(cx, |panel, cx| {
                if !panel.sync_panel.take_if_current(ticket.generation()) {
                    return;
                }
                panel.apply_sync_report_result(
                    result,
                    |panel, msg| panel.sync_error = Some(msg),
                    |_, _| {},
                );
                cx.notify();
                let workspace_outcome_unknown = panel.sync_outcome_unknown;
                panel.connectivity.resume_pending_documents(
                    panel.vault_keys.clone(),
                    panel.configuration_sync.clone(),
                    workspace_outcome_unknown,
                    cx,
                );
                if !panel.sync_outcome_unknown {
                    panel.refresh_configuration_sync_inner(false, cx);
                }
            });
        })
        .detach();
    }

    /// Cancel the ongoing network synchronization operation.
    pub(in crate::features::preferences) fn cancel_workspace_sync(
        &mut self,
        cx: &mut Context<Self>,
    ) {
        if let Some(ticket) = self.sync_panel.active_ticket.as_ref() {
            ticket.cancellation().cancel();
            cx.notify();
        }
    }

    /// A read-back operation is performed in an unknown state to verify consistency. Once the status is confirmed to be consistent, the write operation to the gate can be canceled.
    fn verify_workspace_sync(&mut self, cx: &mut Context<Self>) {
        let Some(service) = self.configuration_sync.clone() else {
            return;
        };
        let ticket = self.sync_panel.begin_ticket();
        let cancel = ticket.clone_token();
        self.connectivity.sync_running = true;
        self.sync_error = None;
        let executor = self.executor.clone();
        cx.notify();
        cx.spawn(async move |this, cx| {
            let result = executor
                .run_cancellable(cancel, move |cancellation| async move {
                    service.verify_unknown_outcome(cancellation).await
                })
                .await;
            let _ = this.update(cx, |panel, cx| {
                if !panel.sync_panel.take_if_current(ticket.generation()) {
                    return;
                }
                panel.connectivity.sync_running = false;
                match result {
                    Ok(status) => {
                        panel.sync_outcome_unknown = status.outcome_unknown;
                        panel.sync_status = Some(status);
                        panel.connectivity.sync_run_result = Some(SyncRunReport {
                            outcome: SyncOutcome::NoChanges,
                            summary: crate::locale::text(
                                "已核实远端与本地状态一致，可继续正常同步。",
                                "Verified remote and local sync state. Ready to sync.",
                            )
                            .to_string(),
                            uploaded_count: 0,
                            downloaded_count: 0,
                            deleted_count: 0,
                            conflict_count: 0,
                            revision: panel.sync_status.as_ref().and_then(|s| s.last_revision),
                            conflicts: Vec::new(),
                        });
                    }
                    Err(error) => panel.sync_error = Some(super::localized_error(&error)),
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Applies the selected ruling to individual concurrent conflicts (retain on local machine, handle remotely, or retain a copy).
    ///
    /// @author kongweiguang
    pub(in crate::features::preferences) fn resolve_sync_conflict(
        &mut self,
        entity_id: String,
        resolution: SyncConflictResolution,
        cx: &mut Context<Self>,
    ) {
        if self.connectivity.sync_running || self.sync_panel.resolving_conflict_id.is_some() {
            return;
        }
        let Some(service) = self.configuration_sync.clone() else {
            return;
        };
        let ticket = self.sync_panel.begin_ticket();
        let cancel = ticket.clone_token();
        self.sync_panel.resolving_conflict_id = Some(entity_id.clone());
        self.connectivity.sync_running = true;
        self.sync_error = None;
        let executor = self.executor.clone();
        cx.notify();
        cx.spawn(async move |this, cx| {
            let result = executor
                .run_cancellable(cancel, move |cancellation| async move {
                    service
                        .resolve_conflict(entity_id, resolution, cancellation)
                        .await
                })
                .await;
            let _ = this.update(cx, |panel, cx| {
                if !panel.sync_panel.take_if_current(ticket.generation()) {
                    return;
                }
                panel.sync_panel.resolving_conflict_id = None;
                panel.apply_sync_report_result(
                    result,
                    |panel, msg| panel.sync_error = Some(msg),
                    |_, _| {},
                );
                cx.notify();
                if !panel.sync_outcome_unknown {
                    panel.refresh_configuration_sync_inner(false, cx);
                }
            });
        })
        .detach();
    }

    /// Instant persistence, automatic synchronization functionality, adjustment of synchronization intervals and the scope of synchronized data.
    ///
    /// @author kongweiguang
    pub(in crate::features::preferences) fn update_sync_preferences(
        &mut self,
        next: SyncPreferences,
        cx: &mut Context<Self>,
    ) {
        if self.sync_panel.preferences_saving || self.connectivity.sync_running {
            return;
        }
        let Some(service) = self.configuration_sync.clone() else {
            return;
        };
        self.sync_panel.preferences_saving = true;
        self.sync_error = None;
        let executor = self.executor.clone();
        cx.notify();
        cx.spawn(async move |this, cx| {
            let result = executor
                .run(move |_| async move { service.update_preferences(next).await })
                .await;
            let _ = this.update(cx, |panel, cx| {
                panel.sync_panel.preferences_saving = false;
                match result {
                    Ok(status) => {
                        panel.sync_status = Some(status);
                        panel.sync_error = None;
                    }
                    Err(error) => panel.sync_error = Some(super::localized_error(&error)),
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Submit the request for modifying the synchronization password, and perform an atomic update on the remote key envelope.
    pub(in crate::features::preferences) fn submit_passphrase_change(
        &mut self,
        cx: &mut Context<Self>,
    ) {
        if self.sync_panel.passphrase_changing || self.connectivity.sync_running {
            return;
        }
        let Some(service) = self.configuration_sync.clone() else {
            return;
        };
        let current = Zeroizing::new(
            self.sync_panel
                .current_passphrase
                .read(cx)
                .value()
                .to_string(),
        );
        let next = Zeroizing::new(self.sync_panel.new_passphrase.read(cx).value().to_string());
        let confirm = Zeroizing::new(
            self.sync_panel
                .confirm_new_passphrase
                .read(cx)
                .value()
                .to_string(),
        );
        if next.trim() != confirm.trim() {
            self.sync_panel.passphrase_error = Some(
                crate::locale::text(
                    "两次输入的新同步口令不一致，请检查后重试。",
                    "The new passphrase confirmation does not match.",
                )
                .to_string(),
            );
            self.sync_panel.passphrase_message = None;
            cx.notify();
            return;
        }
        let ticket = self.sync_panel.begin_ticket();
        let cancel = ticket.clone_token();
        self.sync_panel.passphrase_changing = true;
        self.sync_panel.passphrase_error = None;
        self.sync_panel.passphrase_message = None;
        self.connectivity.sync_running = true;
        let executor = self.executor.clone();
        cx.notify();
        cx.spawn(async move |this, cx| {
            let result = executor
                .run_cancellable(cancel, move |cancellation| async move {
                    service.change_passphrase(current, next, cancellation).await
                })
                .await;
            let _ = this.update_in(cx, |panel, window, cx| {
                if !panel.sync_panel.take_if_current(ticket.generation()) {
                    return;
                }
                panel.sync_panel.passphrase_changing = false;
                let mut succeeded = false;
                panel.apply_sync_report_result(
                    result,
                    |panel, msg| panel.sync_panel.passphrase_error = Some(msg),
                    |panel, report| {
                        if report.outcome == SyncOutcome::Succeeded {
                            panel.sync_panel.passphrase_message = Some(report.summary.clone());
                            panel.sync_panel.show_passphrase_change = false;
                            panel.sync_panel.generated_new_recovery_code = None;
                            panel.sync_panel.copied_new_recovery_code = false;
                            succeeded = true;
                        } else {
                            panel.sync_panel.passphrase_error = Some(report.summary.clone());
                        }
                    },
                );
                if succeeded {
                    set_input(
                        &panel.sync_panel.current_passphrase,
                        String::new(),
                        window,
                        cx,
                    );
                    set_input(&panel.sync_panel.new_passphrase, String::new(), window, cx);
                    set_input(
                        &panel.sync_panel.confirm_new_passphrase,
                        String::new(),
                        window,
                        cx,
                    );
                    panel
                        .sync_panel
                        .new_passphrase
                        .update(cx, |state, cx| state.set_masked(true, window, cx));
                    panel
                        .sync_panel
                        .confirm_new_passphrase
                        .update(cx, |state, cx| state.set_masked(true, window, cx));
                }
                cx.notify();
                // After failure, the newly written `passphrase_error` / `sync_error` values are retained. If the result is unknown, the memory protection state is not read-back.
                if !panel.sync_outcome_unknown {
                    panel.refresh_configuration_sync_inner(false, cx);
                }
            });
        })
        .detach();
    }

    /// Disable local synchronization. You can also choose to clean up any saved local synchronization credentials.
    pub(in crate::features::preferences) fn disable_workspace_sync(
        &mut self,
        clear_credentials: bool,
        cx: &mut Context<Self>,
    ) {
        if self.connectivity.sync_running {
            return;
        }
        let Some(service) = self.configuration_sync.clone() else {
            return;
        };
        let executor = self.executor.clone();
        cx.spawn(async move |this, cx| {
            let result = executor
                .run(move |_| async move { service.disable(clear_credentials).await })
                .await;
            let _ = this.update(cx, |panel, cx| {
                match result {
                    Ok(status) => {
                        panel.sync_status = Some(status);
                        panel.sync_panel.editing_config = false;
                        panel.connectivity.sync_run_result = None;
                        panel.sync_error = None;
                    }
                    Err(error) => panel.sync_error = Some(super::localized_error(&error)),
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Disable the one-time transition notification that appears when syncing data from older versions of Git.
    pub(in crate::features::preferences) fn dismiss_legacy_git_notice(
        &mut self,
        cx: &mut Context<Self>,
    ) {
        let Some(service) = self.configuration_sync.clone() else {
            return;
        };
        let executor = self.executor.clone();
        cx.spawn(async move |this, cx| {
            let _ = executor
                .run(|_| async move { service.dismiss_legacy_git_notice().await })
                .await;
            let _ = this.update(cx, |panel, cx| {
                if let Some(status) = panel.sync_status.as_mut() {
                    status.legacy_git_notice = false;
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// When creating a workspace for the first time, read the configuration settings, as well as the status of external protocols and keys. Only blank workpaces need to initialize the Vault key according to existing use cases.
    ///
    /// @author kongweiguang
    pub(super) fn load_integrations(&mut self, cx: &mut Context<Self>) {
        self.refresh_configuration_sync(cx);
        self.refresh_external_protocol(cx);
        let loading_documents = self.connectivity.load_documents(
            self.vault_keys.clone(),
            self.configuration_sync.clone(),
            false,
            false,
            cx,
        );
        if !loading_documents {
            self.refresh_vault_availability(cx);
        }
        self.refresh_mcp_runtime(cx);
    }

    /// The monitoring may not resume until the first frame is displayed. Refreshing the current snapshot and network card is sufficient, without the need to reopen the already displayed settings.
    ///
    /// @author kongweiguang
    pub(crate) fn refresh_mcp_runtime(&mut self, cx: &mut Context<Self>) {
        self.connectivity.refresh_mcp(cx);
        self.refresh_mcp_addresses(cx);
    }

    /// Every time the settings are reopened, both the running state and the workspace snapshot are refreshed. In-transit or unknown writes will not overwrite the key draft.
    ///
    /// @author kongweiguang
    pub(in crate::features::preferences) fn refresh_integrations_on_modal_open(
        &mut self,
        cx: &mut Context<Self>,
    ) {
        self.refresh_external_protocol(cx);
        if !self.connectivity.sync_running && !self.sync_outcome_unknown {
            self.refresh_configuration_sync(cx);
        }
        self.connectivity.refresh_mcp(cx);
        self.refresh_mcp_addresses(cx);
        let workspace_outcome_unknown = self.sync_outcome_unknown;
        let loading_documents = self.connectivity.load_documents(
            self.vault_keys.clone(),
            self.configuration_sync.clone(),
            true,
            workspace_outcome_unknown,
            cx,
        );
        if !loading_documents {
            self.refresh_vault_availability(cx);
        }
    }
}
