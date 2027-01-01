//! 端到端加密配置同步页面的状态容器、表单校验与异步用例协调。
//!
//! 所有输入实体随窗口生命周期一次性建立，切页或后台刷新不丢失输入焦点与草稿；
//! 同步、探测、冲突裁决与口令修改共享单飞门禁，并支持真实 `CancellationToken` 取消。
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

/// 同步设置页独立拥有的表单与异步运行态，避免将零散字段散落到 `PreferencesPanel` 顶层。
pub(in crate::features::preferences) struct SyncPanelState {
    pub(in crate::features::preferences) selected_kind: SyncBackendKind,
    pub(in crate::features::preferences) editing_config: bool,
    pub(in crate::features::preferences) show_key_section: bool,
    pub(in crate::features::preferences) show_passphrase_change: bool,
    pub(in crate::features::preferences) initialized_from_status: bool,

    // WebDAV 输入
    pub(in crate::features::preferences) webdav_url: Entity<InputState>,
    pub(in crate::features::preferences) webdav_username: Entity<InputState>,
    pub(in crate::features::preferences) webdav_password: Entity<InputState>,
    pub(in crate::features::preferences) webdav_path: Entity<InputState>,

    // S3 输入
    pub(in crate::features::preferences) s3_endpoint: Entity<InputState>,
    pub(in crate::features::preferences) s3_bucket: Entity<InputState>,
    pub(in crate::features::preferences) s3_region: Entity<InputState>,
    pub(in crate::features::preferences) s3_access_key: Entity<InputState>,
    pub(in crate::features::preferences) s3_secret_key: Entity<InputState>,
    pub(in crate::features::preferences) s3_prefix: Entity<InputState>,
    pub(in crate::features::preferences) s3_force_path_style: bool,

    // 同步文件夹输入
    pub(in crate::features::preferences) folder_path: Entity<InputState>,

    // 同步口令与恢复码
    pub(in crate::features::preferences) passphrase: Entity<InputState>,
    pub(in crate::features::preferences) current_passphrase: Entity<InputState>,
    pub(in crate::features::preferences) new_passphrase: Entity<InputState>,
    pub(in crate::features::preferences) confirm_new_passphrase: Entity<InputState>,
    pub(in crate::features::preferences) generated_recovery_code: Option<Zeroizing<String>>,
    pub(in crate::features::preferences) copied_recovery_code: bool,
    pub(in crate::features::preferences) generated_new_recovery_code: Option<Zeroizing<String>>,
    pub(in crate::features::preferences) copied_new_recovery_code: bool,

    // 异步探测、同步与口令轮换态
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
    /// 在设置面板初始化期创建全部受控输入实体，确保键盘焦点与 IME 行为一致。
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

    /// 首次从持久化快照回填表单，不覆盖用户正在编辑中的输入。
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

    /// 采集当前表单中的非敏感后端配置与一次性敏感凭据。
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
    /// 只读刷新本机同步状态快照，绝不触发网络同步。
    ///
    /// @author kongweiguang
    pub(in crate::features::preferences) fn refresh_configuration_sync(
        &mut self,
        cx: &mut Context<Self>,
    ) {
        self.refresh_configuration_sync_inner(true, cx);
    }

    /// 内部状态刷新入口：`clear_error == false` 用于写操作回执后的状态回读，
    /// 避免紧随其后的只读刷新抹掉刚展示给用户的失败原因，也防止二次读失败覆盖主错误。
    ///
    /// @author kongweiguang
    fn refresh_configuration_sync_inner(&mut self, clear_error: bool, cx: &mut Context<Self>) {
        if self.sync_loading || self.connectivity.sync_running || self.connectivity.key_saving {
            return;
        }
        let Some(service) = self.configuration_sync.clone() else {
            if clear_error || self.sync_error.is_none() {
                self.sync_error = Some(
                    crate::locale::text(
                        "数据同步服务未由应用装配。",
                        "The data sync service is unavailable.",
                    )
                    .to_string(),
                );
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

    /// 统一清除后端配置或目录变更后已过期的探测与提交反馈，避免不同入口遗漏残留状态。
    ///
    /// @author kongweiguang
    fn clear_sync_setup_feedback(&mut self) {
        self.sync_panel.probe_result = None;
        self.sync_panel.probe_error = None;
        self.sync_error = None;
        self.connectivity.sync_run_result = None;
    }

    /// 切换同步提供方（WebDAV / S3 / 同步文件夹）并清除上一个后端残留的探测与提交反馈。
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

    /// 切换 S3 兼容后端的路径风格开关（MinIO / R2 开启；阿里云 OSS / AWS S3 关闭），
    /// 同时清除基于旧访问风格产生的探测与提交反馈。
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

    /// 在 GPUI 主线程调用系统原生目录选择器填充“同步文件夹”路径。
    /// 不经后台 Tokio worker 调用阻塞 `rfd::FileDialog`，避免 macOS AppKit 因非主线程创建 `NSOpenPanel` 崩溃。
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

    /// 测试当前表单填写的连接是否可达，并探测远端是否已有加密同步空间。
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
        let ticket = self.sync_panel.request_gate.begin();
        let cancel = ticket.clone_token();
        self.sync_panel.active_ticket = Some(ticket.clone());
        self.sync_panel.probing = true;
        self.sync_panel.probe_result = None;
        self.sync_panel.probe_error = None;
        self.sync_error = None;
        // 清空旧同步报告，防止内联反馈槽按优先级 5 > 6 遮蔽本次最新的探测成功提示。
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
                if !panel.sync_panel.request_gate.matches(ticket.generation()) {
                    return;
                }
                panel.sync_panel.probing = false;
                panel.sync_panel.active_ticket = None;
                match result {
                    Ok(probe) => {
                        panel.sync_panel.probe_result = Some(probe);
                        panel.sync_panel.probe_error = None;
                        // 尚未启用同步时，探测成功已重新确认远端可达状态，解除旧的启用超时保护态。
                        if panel
                            .sync_status
                            .as_ref()
                            .is_none_or(|status| !status.configured || !status.enabled)
                        {
                            panel.sync_outcome_unknown = false;
                        }
                    }
                    Err(error) if error.public_code() == PublicErrorCode::Cancelled => {
                        // 用户主动取消探测属于正常中止，不挂红色错误横幅。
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

    /// 共享恢复码生成与剪贴板写入流程：区分首次配置与修改口令两处表单，避免重复异步任务样板。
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

    /// 生成一条高熵 24 位分组恢复码，自动填入并临时明文展示以便核对与复制。
    pub(in crate::features::preferences) fn generate_sync_recovery_code(
        &mut self,
        cx: &mut Context<Self>,
    ) {
        self.spawn_recovery_code(false, cx);
    }

    /// 复制刚生成的恢复码到系统剪贴板。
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

    /// 在“修改同步口令”表单中生成高熵恢复码并同时填入新口令与确认框。
    pub(in crate::features::preferences) fn generate_new_passphrase_recovery_code(
        &mut self,
        cx: &mut Context<Self>,
    ) {
        self.spawn_recovery_code(true, cx);
    }

    /// 复制修改口令时生成的新恢复码到系统剪贴板。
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

    /// 提交连接表单与口令，启用同步并立即执行首次端到端对齐。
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

        let ticket = self.sync_panel.request_gate.begin();
        let cancel = ticket.clone_token();
        self.sync_panel.active_ticket = Some(ticket.clone());
        self.connectivity.sync_running = true;
        self.connectivity.sync_run_result = None;
        // 提交时保留 `probe_result` 以维持 `remote_initialized` 口令提示语义，仅清掉过期错误。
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
                if !panel.sync_panel.request_gate.matches(ticket.generation()) {
                    return;
                }
                panel.connectivity.sync_running = false;
                panel.sync_panel.active_ticket = None;
                match result {
                    Ok(report) => {
                        panel.sync_outcome_unknown = report.outcome == SyncOutcome::OutcomeUnknown;
                        if matches!(
                            report.outcome,
                            SyncOutcome::Succeeded | SyncOutcome::NoChanges | SyncOutcome::Conflict
                        ) {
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
                        panel.connectivity.sync_run_result = Some(report);
                    }
                    Err(error) => {
                        if error.public_code() == PublicErrorCode::OutcomeUnknown {
                            panel.sync_outcome_unknown = true;
                        }
                        panel.sync_error = Some(super::localized_error(&error));
                    }
                }
                cx.notify();
                // 失败后保留刚写入的 `sync_error`；结果未知时不回读覆盖内存保护态。
                if !panel.sync_outcome_unknown {
                    panel.refresh_configuration_sync_inner(false, cx);
                }
            });
        })
        .detach();
    }

    /// 统一收敛同步写操作回执：同步 `OutcomeUnknown` 保护态、回填报告或错误，并在安全时触发只读回读。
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

    /// 执行一次显式同步；若当前处于结果未知状态则先执行只读核对。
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
            self.sync_error = Some(
                crate::locale::text(
                    "数据同步服务未由应用装配。",
                    "The data sync service is unavailable.",
                )
                .to_string(),
            );
            cx.notify();
            return;
        };

        let ticket = self.sync_panel.request_gate.begin();
        let cancel = ticket.clone_token();
        self.sync_panel.active_ticket = Some(ticket.clone());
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
                if !panel.sync_panel.request_gate.matches(ticket.generation()) {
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

    /// 显式取消正在进行中的网络同步操作。
    pub(in crate::features::preferences) fn cancel_workspace_sync(
        &mut self,
        cx: &mut Context<Self>,
    ) {
        if let Some(ticket) = self.sync_panel.active_ticket.as_ref() {
            ticket.cancellation().cancel();
            cx.notify();
        }
    }

    /// 结果未知状态下的只读回读核对，确认状态一致后再解除写入门禁。
    fn verify_workspace_sync(&mut self, cx: &mut Context<Self>) {
        let Some(service) = self.configuration_sync.clone() else {
            return;
        };
        let ticket = self.sync_panel.request_gate.begin();
        let cancel = ticket.clone_token();
        self.sync_panel.active_ticket = Some(ticket.clone());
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
                if !panel.sync_panel.request_gate.matches(ticket.generation()) {
                    return;
                }
                panel.connectivity.sync_running = false;
                panel.sync_panel.active_ticket = None;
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

    /// 对单条并发冲突应用用户选择的裁决（保留本机 / 采用远端 / 保留副本）。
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
        let ticket = self.sync_panel.request_gate.begin();
        let cancel = ticket.clone_token();
        self.sync_panel.active_ticket = Some(ticket.clone());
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
                if !panel.sync_panel.request_gate.matches(ticket.generation()) {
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

    /// 即时持久化自动同步开关、同步周期与同步内容范围变更。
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

    /// 提交同步口令修改请求并原子更新远端密钥信封。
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
        let ticket = self.sync_panel.request_gate.begin();
        let cancel = ticket.clone_token();
        self.sync_panel.active_ticket = Some(ticket.clone());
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
                if !panel.sync_panel.request_gate.matches(ticket.generation()) {
                    return;
                }
                panel.sync_panel.passphrase_changing = false;
                panel.connectivity.sync_running = false;
                panel.sync_panel.active_ticket = None;
                match result {
                    Ok(report) => {
                        panel.sync_outcome_unknown = report.outcome == SyncOutcome::OutcomeUnknown;
                        if report.outcome == SyncOutcome::Succeeded {
                            panel.sync_panel.passphrase_message = Some(report.summary.clone());
                            panel.sync_panel.show_passphrase_change = false;
                            panel.sync_panel.generated_new_recovery_code = None;
                            panel.sync_panel.copied_new_recovery_code = false;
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
                        } else {
                            panel.sync_panel.passphrase_error = Some(report.summary.clone());
                        }
                        panel.connectivity.sync_run_result = Some(report);
                    }
                    Err(error) => {
                        if error.public_code() == PublicErrorCode::OutcomeUnknown {
                            panel.sync_outcome_unknown = true;
                        }
                        panel.sync_panel.passphrase_error = Some(super::localized_error(&error));
                    }
                }
                cx.notify();
                // 失败后保留刚写入的 `passphrase_error` / `sync_error`；结果未知时不回读覆盖内存保护态。
                if !panel.sync_outcome_unknown {
                    panel.refresh_configuration_sync_inner(false, cx);
                }
            });
        })
        .detach();
    }

    /// 停用本机同步并可选清理已保存的本机同步凭据。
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

    /// 关闭从旧版 Git 同步迁移而来的一次性过渡提示条。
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

    /// 首次建立面板时读取配置同步、外部协议与密钥状态；仅空白工作区按既有用例初始化 Vault key。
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

    /// 监听可能在首帧之后才恢复；刷新当前快照和网卡，无需重新打开已经显示的设置。
    ///
    /// @author kongweiguang
    pub(crate) fn refresh_mcp_runtime(&mut self, cx: &mut Context<Self>) {
        self.connectivity.refresh_mcp(cx);
        self.refresh_mcp_addresses(cx);
    }

    /// 每次重新打开设置时刷新运行态与工作区快照；在途或未知写入不会覆盖密钥草稿。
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
