//! Expanding the directory of pages for refresh, pre-checking files, single-write operations, and implementing drop-in observation mechanisms for rereading purposes.
//!
//! Both read-back and write operations are constrained by the generation, cancel tokens, and
//! authoritative state read-back: Any write operation must be reread `overview` and the drop-in
//! observation after completion. If the state is unknown or conflicts, writing must be stopped
//! immediately to expose a safe recovery path.
//!
//! @author kongweiguang

use super::state::{
    ActiveWrite, Confirmation, Operation, RetryOperation, SelectedEntry, WriteStage,
    operation_entry,
};
use super::{ExtensionsEvent, ExtensionsPage};
use gpui_kit::{Context, PathPromptOptions};
use kerminal_application::{
    PublicErrorCode,
    extensions::{ExtensionChange, InstallProgress},
};
use std::{cell::Cell, path::PathBuf, rc::Rc};
use tokio_util::sync::CancellationToken;

impl ExtensionsPage {
    /// The new state reading or writing will overwrite the old observations; this cancels any pending drop-in checks and releases the cancel tokens.
    ///
    /// @author kongweiguang
    pub(super) fn supersede_drop_in_inspection(&mut self) {
        self.drop_in_generation = self.drop_in_generation.wrapping_add(1);
        if let Some(token) = self.drop_in_cancel.take() {
            token.cancel();
        }
    }

    /// The toolbar refresh is an explicit user action. It always rerequests the directory information, while keeping any old cached data visible.
    ///
    /// @author kongweiguang
    pub(super) fn refresh(&mut self, cx: &mut Context<Self>) {
        self.refresh_catalog(false, cx);
    }

    /// When entering the category, only those items with valid cache expiration dates will be refreshed. This helps prevent unnecessary downloads from the market each time the setting page is switched between.
    ///
    /// @author kongweiguang
    pub(super) fn refresh_if_due(&mut self, cx: &mut Context<Self>) {
        self.refresh_catalog(true, cx);
    }

    /// Both forced and on-demand refreshes share the same cancel, generation, and error projection mechanisms, ensuring that both paths do not have different state machines.
    ///
    /// @author kongweiguang
    pub(super) fn refresh_catalog(&mut self, due_only: bool, cx: &mut Context<Self>) {
        if self.busy || self.refreshing {
            return;
        }
        self.refreshing = true;
        self.initial_catalog_loading = false;
        self.catalog_generation = self.catalog_generation.wrapping_add(1);
        let generation = self.catalog_generation;
        let cancel = CancellationToken::new();
        self.catalog_cancel = Some(cancel.clone());
        let service = self.service.clone();
        let executor = self.executor.clone();
        cx.spawn(async move |this, cx| {
            let result = executor
                .run_cancellable(cancel, move |token| async move {
                    if due_only {
                        service.refresh_if_due(token).await
                    } else {
                        service.refresh_catalog(token).await
                    }
                })
                .await;
            let _ = this.update(cx, |page, cx| {
                if page.catalog_generation != generation {
                    return;
                }
                page.refreshing = false;
                page.catalog_cancel = None;
                match result {
                    Ok(catalog) if catalog.stale => {
                        page.offline = true;
                        let message = if page.catalog.is_none() {
                            page.catalog = Some(catalog);
                            crate::locale::text(
                                "市场来源未能更新，显示上次缓存的内容",
                                "The marketplace source could not be updated; showing the cached catalog",
                            )
                        } else {
                            crate::locale::text(
                                "市场来源未能更新，仍显示上次加载的内容",
                                "The marketplace source could not be updated; showing the previously loaded catalog",
                            )
                        };
                        page.catalog_error = Some(message.to_string());
                    }
                    Ok(catalog) => {
                        page.offline = false;
                        page.catalog = Some(catalog);
                        page.catalog_error = None;
                        if !due_only {
                            page.retry_operation = None;
                        }
                        page.prune_selection(cx);
                        page.reconcile_catalog_change(cx);
                        if !due_only {
                            page.reload_drop_in_state(cx);
                        }
                    }
                    Err(error) => {
                        if error.public_code() != PublicErrorCode::Cancelled {
                            page.offline = page.catalog.is_some();
                            page.catalog_error = Some(error.public_message().to_owned());
                        }
                    }
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    /// The files selected by the user are first confirmed through the interface. The path is only
    /// transmitted to the application service for verification. During the pop-up window, if the
    /// extended page is removed or the generation is changed, the late results will be discarded to
    /// avoid reverting the state on inactive pages.
    ///
    /// @author kongweiguang
    pub(super) fn choose_file(&mut self, cx: &mut Context<Self>) {
        if self.busy || self.overview.is_none() || self.state_error.is_some() {
            return;
        }
        self.retry_operation = None;
        let generation = self.generation;
        let selected = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: Some(crate::locale::text(
                "选择插件安装包",
                "Choose an extension package",
            )),
        });
        cx.spawn(async move |this, cx| {
            let result = selected.await;
            let _ = this.update(cx, |page, cx| {
                if !page.active || page.generation != generation {
                    return;
                }
                match result {
                    Ok(Ok(Some(mut paths))) => {
                        if let Some(path) = paths.pop() {
                            page.inspect_file(path, cx);
                        }
                    }
                    Ok(Ok(None)) => {}
                    _ => {
                        page.retry_operation = None;
                        page.feedback_entry = None;
                        page.status = Some(
                            crate::locale::text(
                                "无法读取所选路径",
                                "Unable to read the selected path",
                            )
                            .to_string(),
                        );
                        page.status_is_warning = false;
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// The confirmation page displays the actual list of files and their summaries. The selected files will still be reviewed by the service during installation, based on the pre-reviewed summaries.
    ///
    /// @author kongweiguang
    pub(super) fn inspect_file(&mut self, path: PathBuf, cx: &mut Context<Self>) {
        if self.busy || self.overview.is_none() || self.state_error.is_some() {
            return;
        }
        self.supersede_drop_in_inspection();
        self.busy = true;
        self.inspecting = true;
        self.retry_operation = None;
        if !self.status_is_warning {
            self.status = None;
        }
        self.confirmation = None;
        self.dialog_open = false;
        self.generation = self.generation.wrapping_add(1);
        let generation = self.generation;
        let cancellation = CancellationToken::new();
        self.cancel = Some(cancellation.clone());
        let service = self.service.clone();
        let executor = self.executor.clone();
        cx.spawn(async move |this, cx| {
            let result = executor
                .run_cancellable(cancellation, move |token| async move {
                    service
                        .inspect_file(path.clone(), token)
                        .await
                        .map(|inspection| (path, inspection))
                })
                .await;
            let _ = this.update(cx, |page, cx| {
                if page.generation != generation {
                    return;
                }
                page.busy = false;
                page.inspecting = false;
                page.cancel = None;
                match result {
                    Ok((path, inspection)) => {
                        page.open_confirmation(Confirmation::File(path, inspection), cx)
                    }
                    Err(error) if error.public_code() == PublicErrorCode::Cancelled => {}
                    Err(error) => {
                        page.retry_operation = None;
                        page.feedback_entry = None;
                        page.status = Some(error.public_message().to_owned());
                        page.status_is_warning = false;
                    }
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    /// After all write operations are completed, the authoritative state is read-back. Any failures will retain the specific errors, and automatic replay is prohibited.
    ///
    /// @author kongweiguang
    pub(super) fn run_operation(&mut self, operation: Operation, cx: &mut Context<Self>) {
        self.run_operation_with_feedback(operation, None, cx);
    }

    /// Write-in entry with feedback source: Indicates the object to which this operation belongs, allowing for accurate troubleshooting when failures occur.
    ///
    /// @author kongweiguang
    pub(super) fn run_operation_with_feedback(
        &mut self,
        operation: Operation,
        feedback: Option<SelectedEntry>,
        cx: &mut Context<Self>,
    ) {
        if self.busy || self.state_error.is_some() || self.overview.is_none() {
            return;
        }
        if let Operation::BatchUpdate(plan) = &operation {
            let plan = plan.clone();
            self.run_batch_update(plan, cx);
            return;
        }
        self.retry_batch = false;
        self.supersede_drop_in_inspection();
        self.busy = true;
        self.inspecting = false;
        self.writing = true;
        if !self.status_is_warning {
            self.status = None;
        }
        self.retry_operation = None;
        self.dialog_open = false;
        self.active_install = match &operation {
            Operation::Install(selection) => Some(selection.id.clone()),
            Operation::File(_, inspection) => Some(inspection.id.clone()),
            _ => None,
        };
        self.active_write = match &operation {
            Operation::Install(selection) => Some(ActiveWrite {
                id: selection.id.clone(),
                stage: WriteStage::InstallingCatalog,
            }),
            Operation::File(_, inspection) => Some(ActiveWrite {
                id: inspection.id.clone(),
                stage: WriteStage::InstallingFile,
            }),
            Operation::Change(ExtensionChange::Enable(id)) => Some(ActiveWrite {
                id: id.clone(),
                stage: WriteStage::Enabling,
            }),
            Operation::Change(ExtensionChange::Disable(id)) => Some(ActiveWrite {
                id: id.clone(),
                stage: WriteStage::Disabling,
            }),
            Operation::Change(
                ExtensionChange::Uninstall(id) | ExtensionChange::RemoveMissingRecord(id),
            ) => Some(ActiveWrite {
                id: id.clone(),
                stage: WriteStage::Uninstalling,
            }),
            Operation::ConfirmDropIn { id, .. } => Some(ActiveWrite {
                id: id.clone(),
                stage: WriteStage::ConfirmingDropIn,
            }),
            Operation::Delete(id) => Some(ActiveWrite {
                id: id.clone(),
                stage: WriteStage::DeletingData,
            }),
            Operation::BatchUpdate(_) => None,
        };
        let feedback_entry = feedback.or_else(|| operation_entry(&operation));
        self.feedback_entry = feedback_entry.clone();
        self.confirmation = None;
        self.generation = self.generation.wrapping_add(1);
        let generation = self.generation;
        let cancel = CancellationToken::new();
        self.cancel = matches!(&operation, Operation::Install(_) | Operation::File(_, _))
            .then(|| cancel.clone());
        let service = self.service.clone();
        let executor = self.executor.clone();
        let retry_candidate = operation.clone();
        let retry_feedback = feedback_entry.clone();
        let (progress_tx, mut progress_rx) =
            kerminal_application::extensions::install_progress_channel();
        if matches!(&operation, Operation::Install(_) | Operation::File(_, _)) {
            self.progress = Some(InstallProgress::Preparing);
            cx.spawn(async move |this, cx| {
                while progress_rx.changed().await.is_ok() {
                    let progress = progress_rx.borrow_and_update().clone();
                    if this
                        .update(cx, |page, cx| {
                            if page.generation == generation && page.busy {
                                page.progress = Some(progress);
                                cx.notify();
                            }
                        })
                        .is_err()
                    {
                        break;
                    }
                }
            })
            .detach();
        }
        cx.spawn(async move |this, cx| {
            let result = executor
                .run_cancellable(cancel, move |token| async move {
                    let write = match operation {
                        Operation::Install(selection) => service
                            .install(selection, progress_tx, token)
                            .await
                            .map(|receipt| (receipt.restart_required, receipt.cleanup_warning)),
                        Operation::File(path, inspected) => service
                            .install_file(path, inspected, true, progress_tx, token)
                            .await
                            .map(|receipt| (receipt.restart_required, receipt.cleanup_warning)),
                        Operation::Change(change) => service
                            .change(change)
                            .await
                            .map(|receipt| (receipt.restart_required, receipt.cleanup_warning)),
                        Operation::ConfirmDropIn { id, fingerprint } => service
                            .confirm_drop_in(id, fingerprint)
                            .await
                            .map(|receipt| (receipt.restart_required, receipt.cleanup_warning)),
                        Operation::Delete(id) => service
                            .delete_data(id, true)
                            .await
                            .map(|()| (false, None)),
                        Operation::BatchUpdate(_) => Err(kerminal_application::AppError::invalid(
                            "批量更新必须通过批量入口执行",
                        )),
                    };
                    Ok(match write {
                        Err(error) => Err((error, false, false, None)),
                        Ok((restart_required, warning)) => service
                            .overview()
                            .await
                            .map(|overview| (overview, restart_required, warning.clone()))
                            .map_err(|error| (error, true, restart_required, warning)),
                    })
                })
                .await;
            let _ = this.update(cx, |page, cx| {
                if page.generation != generation {
                    return;
                }
                page.busy = false;
                page.writing = false;
                page.active_write = None;
                page.cancel = None;
                page.progress = None;
                page.active_install = None;
                let confirm_drop_in = matches!(&retry_candidate, Operation::ConfirmDropIn { .. });
                match result {
                    Ok(Ok((overview, restart_required, warning))) => {
                        page.overview = Some(overview);
                        page.restart_required |= restart_required;
                        page.state_error = None;
                        page.status_is_warning = warning.is_some();
                        page.status = warning.map(|error| error.public_message().to_owned());
                        if page.status.is_none() {
                            page.feedback_entry = None;
                        }
                        page.reload_drop_in_state(cx);
                    }
                    Ok(Err((error, committed, restart_required, warning))) => {
                        page.restart_required |= restart_required;
                        if error.public_code() != PublicErrorCode::Cancelled {
                            let stale_drop_in = confirm_drop_in
                                && !committed
                                && error.public_code() == PublicErrorCode::Conflict;
                            if stale_drop_in {
                                page.retry_operation = None;
                                page.status_is_warning = true;
                                page.status = Some(
                                    crate::locale::text(
                                        "状态已更改，请刷新",
                                        "The state has changed; refresh to continue.",
                                    )
                                    .to_string(),
                                );
                                page.reload_drop_in_state(cx);
                            } else if committed {
                                page.retry_operation = None;
                                page.state_error = Some(error.public_message().to_owned());
                                page.status_is_warning = false;
                                page.status = Some(format!(
                                    "{}{}",
                                    crate::locale::text(
                                        "操作已提交，但读取状态失败；请刷新状态。",
                                        "The operation was committed, but its state could not be read. Refresh the state."
                                    ),
                                    warning
                                        .map(|value| format!(" {}", value.public_message()))
                                        .unwrap_or_default()
                                ));
                                page.reload_drop_in_state(cx);
                            } else if error.public_code() == PublicErrorCode::OutcomeUnknown {
                                page.retry_operation = None;
                                page.state_error = Some(error.public_message().to_owned());
                                page.status_is_warning = false;
                                page.status = Some(error.public_message().to_owned());
                                page.reload_drop_in_state(cx);
                            } else if error.public_code() == PublicErrorCode::Conflict {
                                page.retry_operation = None;
                                page.status_is_warning = true;
                                let detail = error.public_message().trim();
                                page.status = Some(if detail.is_empty() {
                                    crate::locale::text(
                                        "状态已更改，请刷新后重新确认",
                                        "The state has changed; refresh and confirm again.",
                                    )
                                    .to_string()
                                } else {
                                    detail.to_owned()
                                });
                                if matches!(retry_candidate, Operation::Install(_)) {
                                    page.refresh_catalog(false, cx);
                                } else {
                                    page.reload_drop_in_state(cx);
                                }
                            } else {
                                if !matches!(
                                    retry_candidate,
                                    Operation::Delete(_)
                                        | Operation::File(_, _)
                                        | Operation::ConfirmDropIn { .. }
                                ) {
                                    page.retry_operation = Some(RetryOperation {
                                        operation: retry_candidate,
                                        feedback: retry_feedback,
                                    });
                                }
                                page.status_is_warning = false;
                                page.status = Some(error.public_message().to_owned());
                            }
                        }
                    }
                    Err(error) => {
                        if error.public_code() != PublicErrorCode::Cancelled {
                            page.retry_operation = None;
                            page.status = Some(error.public_message().to_owned());
                            page.status_is_warning = false;
                            page.state_error = Some(error.public_message().to_owned());
                            page.reload_drop_in_state(cx);
                        }
                    }
                }
                cx.emit(ExtensionsEvent::WriteFinished);
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    /// Users can manually close the pop-up message indicating completion, warnings, or inability to retry, thereby preventing messages from remaining permanently displayed.
    ///
    /// @author kongweiguang
    pub(super) fn clear_status(&mut self, cx: &mut Context<Self>) {
        self.status = None;
        self.status_is_warning = false;
        self.feedback_entry = None;
        self.retry_operation = None;
        self.retry_batch = false;
        cx.notify();
    }

    /// After confirming that the conflict has been resolved or the write operation is successful, read the authoritative state and the drop-in observations again.
    ///
    /// @author kongweiguang
    pub(super) fn reload_drop_in_state(&mut self, cx: &mut Context<Self>) {
        if self.busy || !self.active {
            return;
        }
        self.busy = true;
        self.reloading_drop_ins = true;
        self.inspecting = false;
        self.supersede_drop_in_inspection();
        self.state_generation = self.state_generation.wrapping_add(1);
        let state_generation = self.state_generation;
        let drop_in_generation = self.drop_in_generation;
        let token = CancellationToken::new();
        self.drop_in_cancel = Some(token.clone());
        let state_service = self.service.clone();
        let state_executor = self.executor.clone();
        let inspect_service = self.service.clone();
        let inspect_executor = self.executor.clone();
        let pending = Rc::new(Cell::new(2u8));
        let state_pending = pending.clone();
        cx.spawn(async move |this, cx| {
            let state_result = state_executor
                .run(move |_| async move { state_service.overview().await })
                .await;
            let _ = this.update(cx, |page, cx| {
                if page.state_generation != state_generation {
                    return;
                }
                match state_result {
                    Ok(overview) => {
                        page.overview = Some(overview);
                        page.state_error = None;
                    }
                    Err(error) if error.public_code() == PublicErrorCode::Cancelled => {}
                    Err(error) => {
                        page.state_error = Some(error.public_message().to_owned());
                    }
                }
                page.prune_selection(cx);
                finish_drop_in_reload(page, &state_pending, cx);
                cx.notify();
            });
        })
        .detach();
        let inspect_pending = pending.clone();
        cx.spawn(async move |this, cx| {
            let inspections_result = inspect_executor
                .run_cancellable(token, move |cancel| async move {
                    inspect_service.inspect_drop_ins(cancel).await
                })
                .await;
            let _ = this.update(cx, |page, cx| {
                if page.drop_in_generation != drop_in_generation {
                    return;
                }
                page.drop_in_cancel = None;
                match inspections_result {
                    Ok(inspections) => {
                        page.drop_ins = inspections;
                        page.drop_in_error = None;
                    }
                    Err(error) if error.public_code() == PublicErrorCode::Cancelled => {}
                    Err(error) => {
                        page.drop_in_error = Some(error.public_message().to_owned());
                    }
                }
                page.prune_selection(cx);
                finish_drop_in_reload(page, &inspect_pending, cx);
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }
}

/// The page will be released only when the initial read shared count reaches zero. It remains busy until such a time, and triggers network refresh operations whenever necessary, provided there are no directory errors.
///
/// @author kongweiguang
pub(super) fn finish_initial_load(
    page: &mut ExtensionsPage,
    pending: &Cell<u8>,
    cx: &mut Context<ExtensionsPage>,
) {
    let remaining = pending.get().saturating_sub(1);
    pending.set(remaining);
    if remaining == 0 {
        if !page.writing {
            page.busy = false;
        }
        if page.catalog_error.is_none() {
            page.refresh_if_due(cx);
        }
        cx.notify();
    }
}

/// When the shared count is reset after writing, the disk becomes available for reading again. This process occurs independently of each other; no state needs to wait on the other state.
///
/// @author kongweiguang
pub(super) fn finish_drop_in_reload(
    page: &mut ExtensionsPage,
    pending: &Cell<u8>,
    cx: &mut Context<ExtensionsPage>,
) {
    let remaining = pending.get().saturating_sub(1);
    pending.set(remaining);
    if remaining == 0 {
        if !page.writing {
            page.busy = false;
        }
        page.reloading_drop_ins = false;
        cx.notify();
    }
}
