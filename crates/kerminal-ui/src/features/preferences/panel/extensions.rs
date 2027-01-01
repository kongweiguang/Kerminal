//! The extended page is stored in the settings dialog box. The service is still injected from the root component. Navigation transitions do not re-create any asynchronous states.
//! @author kongweiguang

use std::sync::Arc;

use gpui_kit::{App, AppContext as _, Context, Entity, Subscription, Window};
#[cfg(feature = "right-rail-acceptance")]
use kerminal_application::AppError;
use kerminal_application::{
    AppResult, ApplicationTaskExecutor, extensions::ExtensionsService,
    preferences::VersionedSettings,
};

use super::{PreferencesEvent, PreferencesPanel, PreferencesSection};
use crate::features::extensions::{ExtensionsEvent, ExtensionsPage};

/// Only the page elements are displayed in the pop-up window. Activation and exit prompts are also included.
///
/// Creating a page requires input from the user via a window. Only those navigation paths that
/// actually lead to the extended categories will be considered for creation. It should be noted
/// that setting the plugin to only activate when needed, or simply browsing other categories, will
/// not trigger the reading of the plugin directory.
///
/// @author kongweiguang
#[derive(Default)]
pub(in crate::features::preferences) struct ExtensionsPreferencesState {
    service: Option<Arc<ExtensionsService>>,
    executor: Option<ApplicationTaskExecutor>,
    host_api: String,
    page: Option<Entity<ExtensionsPage>>,
    // Subscriptions are only used to keep event listening functions active; they do not involve any state reading operations.
    _subscription: Option<Subscription>,
    /// When a write operation is rejected, the reason for not being cleared is retained as visible. This information will be removed after the writing process is completed.
    notice: Option<String>,
    /// Directory addresses that have been submitted but not yet confirmed by authoritative read-back operations; an empty string indicates restoration from the official source.
    ///
    /// Save the snapshot separately on the panel, rather than on the page. Save the customized
    /// draft single-flight queue; the acknowledgment may be delayed until the next save. The page
    /// cannot guess which snapshot represents the final result.
    catalog_source_pending: Option<String>,
    /// Source read-back generation; each new submission or failure advances the process, but outdated read-back results cannot be used to rewrite new requests.
    catalog_source_readback_generation: u64,
}

impl ExtensionsPreferencesState {
    /// The combination root freezes services and blocks compatible APIs during startup. The page is only created when users navigate to the extended category.
    ///
    /// @author kongweiguang
    pub(in crate::features::preferences) fn new(
        service: Option<Arc<ExtensionsService>>,
        executor: ApplicationTaskExecutor,
        host_api: String,
    ) -> Self {
        Self {
            service,
            executor: Some(executor),
            host_api,
            page: None,
            _subscription: None,
            notice: None,
            catalog_source_pending: None,
            catalog_source_readback_generation: 0,
        }
    }

    /// The page host is still held by the setting pop-up window. The restart request is transferred to Root through the panel, and the page does not terminate its process on its own.
    ///
    /// It is only called during explicit navigation; text rendering does not create entities, thereby avoiding the need to initiate background tasks during the rendering process.
    /// @author kongweiguang
    fn ensure_page(
        &mut self,
        window: &mut Window,
        cx: &mut Context<PreferencesPanel>,
    ) -> Option<Entity<ExtensionsPage>> {
        if self.page.is_none() {
            let (Some(service), Some(executor)) = (self.service.clone(), self.executor.clone())
            else {
                return None;
            };
            let host_api = self.host_api.clone();
            let page = cx.new(|cx| ExtensionsPage::new(service, executor, host_api, window, cx));
            // Subscriptions are displayed on the settings panel, rather than within the page itself. Even after categories are disabled, events will still be handled by Root.
            self._subscription = Some(cx.subscribe(
                &page,
                |panel, _page, event: &ExtensionsEvent, cx| match event {
                    ExtensionsEvent::RestartRequested => {
                        cx.emit(PreferencesEvent::ExtensionsRestartRequested)
                    }
                    // When the writing process is completed, the reasons for rejection are cleared, and the parent panel is notified to recalculate the text layout. This prevents any side effects during the render() phase.
                    ExtensionsEvent::WriteFinished => {
                        panel.extensions.clear_notice();
                        cx.notify();
                    }
                    // The CAS used to save the source must reuse the settings for draft and
                    // authoritative read-back. The page only sends intentions, while the panel is
                    // responsible for replacing the URL fields and initiating the save process.
                    ExtensionsEvent::CatalogSourceSaveRequested { url } => {
                        panel.request_catalog_source_save(url.clone(), cx);
                    }
                },
            ));
            self.page = Some(page);
        }
        self.page.clone()
    }

    /// Each time you enter a category, the authoritative status is read again. The page’s own busy state will prevent concurrent and duplicate requests.
    ///
    /// @author kongweiguang
    pub(in crate::features::preferences) fn activate(
        &mut self,
        window: &mut Window,
        cx: &mut Context<PreferencesPanel>,
    ) {
        if let Some(page) = self.ensure_page(window, cx) {
            page.update(cx, |page, cx| page.activate(cx));
        }
    }

    /// The extended classification will become invalid immediately upon leaving it; delayed pre-checks for files will be canceled, and opened files will be closed later through the page.
    ///
    /// @author kongweiguang
    pub(in crate::features::preferences) fn deactivate(
        &mut self,
        cx: &mut Context<PreferencesPanel>,
    ) {
        if let Some(page) = self.page.clone() {
            page.update(cx, |page, cx| page.deactivate(cx));
        }
    }

    /// When switching languages, update the placeholder and send it to the created page. If no page has been created yet in the extended category, ignore it directly.
    ///
    /// @author kongweiguang
    pub(in crate::features::preferences) fn refresh_locale(
        &mut self,
        window: &mut Window,
        cx: &mut Context<PreferencesPanel>,
    ) {
        if let Some(page) = self.page.clone() {
            page.update(cx, |page, cx| page.refresh_locale(window, cx));
        }
    }

    /// Read-only access is granted for pages that have been created; when the extended categories are not selected, the value remains “None”.
    fn page(&self) -> Option<Entity<ExtensionsPage>> {
        self.page.clone()
    }

    /// Record the normalized address submitted for this source, and advance the read-back generation.
    ///
    /// An empty string indicates the official source; advancing a generation invalidates the
    /// read-back that has not been returned yet, preventing old disk snapshots from overwriting the
    /// new addresses just submitted by the user.
    ///
    /// @author kongweiguang
    pub(in crate::features::preferences) fn begin_catalog_source_save(&mut self, url: String) {
        self.catalog_source_pending = Some(url);
        self.catalog_source_readback_generation =
            self.catalog_source_readback_generation.wrapping_add(1);
    }

    /// Read the source address that needs to be confirmed. Returns None if there are no ongoing source records.
    ///
    /// @author kongweiguang
    pub(in crate::features::preferences) fn catalog_source_pending(&self) -> Option<&str> {
        self.catalog_source_pending.as_deref()
    }

    /// When the save operation is successful and there are no further saves to be made, the address and generation that require real-time read-back will be returned.
    ///
    /// Saving the receipt only confirms the submission of values, but does not represent the
    /// content of the disk. Only when the address read-back by `load_settings` matches the
    /// submitted value can the running state be switched.
    ///
    /// @author kongweiguang
    pub(in crate::features::preferences) fn catalog_source_readback_token(
        &self,
    ) -> Option<(String, u64)> {
        self.catalog_source_pending
            .clone()
            .map(|url| (url, self.catalog_source_readback_generation))
    }

    /// Read-back completed: Only switches to the running source when the addresses match. If they do not match or the read fails, the old source is retained and an explicit error message is displayed.
    ///
    /// When the save operation is successful, it cannot be described as a save failure if the
    /// read-back fails. Otherwise, users will have to write again. Here, it is explained separately
    /// that "saved but not switched over", and retrying will still result in another save or
    /// read-back operation.
    ///
    /// @author kongweiguang
    pub(in crate::features::preferences) fn finish_catalog_source_readback(
        &mut self,
        url: &str,
        generation: u64,
        result: AppResult<VersionedSettings>,
        cx: &mut Context<PreferencesPanel>,
    ) {
        if self.catalog_source_readback_generation != generation
            || self.catalog_source_pending.as_deref() != Some(url)
        {
            return;
        }
        match result {
            Ok(loaded) if loaded.settings.plugin_catalog_url == url => {
                // The read-back has been confirmed. The pending state will be terminated first. Otherwise, subsequent successful saves will trigger the read-back again.
                self.catalog_source_pending = None;
                self.catalog_source_readback_generation =
                    self.catalog_source_readback_generation.wrapping_add(1);
                if let Some(page) = self.page.clone() {
                    page.update(cx, |page, cx| page.apply_catalog_source(url, cx));
                }
            }
            Ok(_) => {
                self.fail_catalog_source_save(
                    crate::locale::text(
                        "来源已保存，但回读到的地址与提交不一致；当前仍使用旧来源，请核对后重试。",
                        "The source was saved, but the read-back address differs from what was submitted. The previous source is still in use; review and retry.",
                    )
                    .to_string(),
                    cx,
                );
            }
            Err(error) => {
                let message = format!(
                    "{} {}",
                    crate::locale::text(
                        "来源已保存，但回读配置失败；当前仍使用旧来源，请重试。",
                        "The source was saved, but reading the settings back failed. The previous source is still in use; retry.",
                    ),
                    super::localized_error(&error),
                );
                self.fail_catalog_source_save(message, cx);
            }
        }
    }

    /// When saving fails or the confirmation cannot be completed, the pending status will be cleared, and the reason will remain in the source popover.
    ///
    /// The page retains the input and the currently effective source. After the user makes
    /// corrections, they can retry directly without having to reopen the popover. This prevents the
    /// popover from being closed again after the read-back generation has been completed, thus
    /// avoiding failures.
    ///
    /// @author kongweiguang
    pub(in crate::features::preferences) fn fail_catalog_source_save(
        &mut self,
        message: String,
        cx: &mut Context<PreferencesPanel>,
    ) {
        self.catalog_source_pending = None;
        self.catalog_source_readback_generation =
            self.catalog_source_readback_generation.wrapping_add(1);
        if let Some(page) = self.page.clone() {
            page.update(cx, |page, cx| page.fail_catalog_source_save(message, cx));
        }
    }

    /// Only write operations will modify the plugin directory and the list of items to be restarted. For exit operations, simply wait for this stage to complete.
    ///
    /// @author kongweiguang
    pub(in crate::features::preferences) fn is_writing(&self, cx: &App) -> bool {
        self.page
            .as_ref()
            .is_some_and(|page| page.read(cx).is_writing())
    }

    /// The pop-up window is closed, but the page remains intact. Therefore, normal closures won’t be blocked here. This status is only used for providing exit prompts.
    ///
    /// @author kongweiguang
    pub(in crate::features::preferences) fn set_notice(&mut self, notice: Option<String>) {
        self.notice = notice;
    }

    /// The text will be displayed or hidden depending on the writing status. The reason for retaining the text is determined by the render layer.
    ///
    /// @author kongweiguang
    pub(in crate::features::preferences) fn notice(&self) -> Option<&str> {
        self.notice.as_deref()
    }

    /// After the writing operation is completed, the reason for the previous refusal to exit will be cleared. This prevents any old prompts from being displayed during subsequent writes.
    pub(in crate::features::preferences) fn clear_notice(&mut self) {
        self.notice = None;
    }

    /// The acceptance process involves directly injecting the content into the isolated package. Subsequent steps such as pre-verification, confirmation, and installation will still follow the same processes used in the production environment.
    ///
    /// @author kongweiguang
    #[cfg(feature = "right-rail-acceptance")]
    fn acceptance_inspect_file(
        &mut self,
        path: std::path::PathBuf,
        cx: &mut Context<PreferencesPanel>,
    ) -> AppResult<()> {
        let page = self
            .page
            .clone()
            .ok_or_else(|| AppError::not_found("扩展页面不可用"))?;
        page.update(cx, |page, cx| page.acceptance_inspect_file(path, cx))
    }

    /// When the page has not been created yet, return None. This prevents indicating pages that haven’t been loaded as empty directories.
    ///
    /// @author kongweiguang
    #[cfg(feature = "right-rail-acceptance")]
    fn acceptance_snapshot(
        &self,
        cx: &App,
    ) -> Option<crate::features::extensions::ExtensionsAcceptanceSnapshot> {
        self.page
            .as_ref()
            .map(|page| page.read(cx).acceptance_snapshot())
    }
}

impl PreferencesPanel {
    /// injected with shared extension services; required fields remain empty. No need to populate new dependencies during testing.
    ///
    /// @author kongweiguang
    pub(crate) fn with_extensions(
        mut self,
        service: Option<Arc<ExtensionsService>>,
        host_api: String,
    ) -> Self {
        self.extensions = ExtensionsPreferencesState::new(service, self.executor.clone(), host_api);
        self
    }

    /// The command panel and the acceptance section share the same entry point. Simply open Settings, hide the External Plugins section, and then locate the relevant extension categories.
    ///
    /// @author kongweiguang
    pub(crate) fn open_extensions_section(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.hide_external_plugin(cx);
        if self.section != PreferencesSection::Extensions {
            self.cancel_shortcut_capture(cx);
            self.reset_page_disclosures();
        }
        self.section = PreferencesSection::Extensions;
        self.selected_navigation_target = None;
        self.extensions.activate(window, cx);
        cx.notify();
    }

    /// The text only reads the pages that have been created; when the service is missing or not yet available, it falls back to an empty state.
    ///
    /// @author kongweiguang
    pub(in crate::features::preferences) fn extensions_page(
        &self,
    ) -> Option<Entity<ExtensionsPage>> {
        self.extensions.page()
    }

    /// When the acceptance process is initiated, use it to confirm that the page has indeed been created. When services are unavailable, do not wait for empty directory snapshots.
    #[cfg(feature = "right-rail-acceptance")]
    pub(crate) fn extensions_page_exists(&self) -> bool {
        self.extensions.page().is_some()
    }

    /// Exiting the process only waits for the writing process to complete. The read-only mode of the directory/Hub allows the process to be terminated when the window closes.
    ///
    /// @author kongweiguang
    pub(in crate::features::preferences) fn extensions_is_writing(&self, cx: &App) -> bool {
        self.extensions.is_writing(cx)
    }

    /// When the exit is rejected, the reason for the refusal is displayed. After the writing process is completed, it will be hidden and cleared by the render layer.
    ///
    /// @author kongweiguang
    pub(in crate::features::preferences) fn set_extensions_notice(&mut self, notice: String) {
        self.extensions.set_notice(Some(notice));
    }

    /// After opening the settings pop-up window for acceptance, locate the same production page. Do not create a separate central content host.
    ///
    /// @author kongweiguang
    #[cfg(feature = "right-rail-acceptance")]
    pub(crate) fn extensions_acceptance_inspect_file(
        &mut self,
        path: std::path::PathBuf,
        cx: &mut Context<Self>,
    ) -> AppResult<()> {
        self.extensions.acceptance_inspect_file(path, cx)
    }

    /// The acceptance snapshot only reads the created pages. When it does not enter the extended category, it retains the semantic value of "None".
    ///
    /// @author kongweiguang
    #[cfg(feature = "right-rail-acceptance")]
    pub(crate) fn extensions_acceptance_snapshot(
        &self,
        cx: &App,
    ) -> Option<crate::features::extensions::ExtensionsAcceptanceSnapshot> {
        self.extensions.acceptance_snapshot(cx)
    }
}
