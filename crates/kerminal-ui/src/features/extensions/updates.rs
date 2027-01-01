//! Expanded batch update capabilities, serial execution of state machines, and generation of final status messages.
//!
//! The batch range comes from all installed devices where there are records of higher versions in
//! the directory. During confirmation, the entire plan and directory identity are frozen. Items are
//! submitted one by one during execution, and the authoritative status is read-back immediately. If
//! any failures, cancellations, or unknown submissions occur, writing will be stopped.
//!
//! @author kongweiguang

use super::state::{
    ActiveWrite, BatchFailure, BatchProgress, BatchUpdatePlan, Confirmation, UpdateCandidate,
    WriteStage, label, selection, unconfirmed_drop_in,
};
use super::{ExtensionsEvent, ExtensionsPage};
use gpui_kit::Context;
use kerminal_application::{
    PublicErrorCode,
    extensions::{CatalogSelection, InstallProgress},
};
use kerminal_domain::plugins::{PluginId, PluginInstallStatus};
use tokio_util::sync::CancellationToken;

impl ExtensionsPage {
    /// Both individual and batch operations use the same updatable criteria, thereby avoiding
    /// situations where internal buttons and batch operations follow different rules. Explicitly
    /// skipping `dev_link` development links and unconfirmed manual modifications is necessary to
    /// prevent the display of unnecessary “update” options or the use of market packages to
    /// overwrite locally stored data.
    ///
    /// @author kongweiguang
    pub(super) fn update_selection(&self, id: &PluginId) -> Option<CatalogSelection> {
        if self.state_error.is_some() {
            return None;
        }
        let overview = self.overview.as_ref()?;
        let installed = overview.installed.get(id)?;
        if overview.pending.contains_key(id)
            || installed.dev_link
            || unconfirmed_drop_in(Some(overview), id).is_some()
        {
            return None;
        }
        if matches!(installed.status, PluginInstallStatus::Unsupported { .. }) {
            return None;
        }
        let installed_version = installed.version.as_ref()?;
        let snapshot = self.catalog.as_ref()?;
        let plugin = snapshot
            .catalog
            .plugins
            .iter()
            .find(|plugin| &plugin.id == id)?;
        let available = selection(plugin, &self.host_api, Some(&snapshot.identity))?;
        (available.version.as_semver() > installed_version.as_semver()).then_some(available)
    }

    /// The batch range includes all currently installed records. It is not affected by any search or sorting filters. However, links developed by `dev_link` are explicitly excluded from this range.
    ///
    /// @author kongweiguang
    pub(super) fn update_candidates(&self) -> Vec<UpdateCandidate> {
        let Some(overview) = self.overview.as_ref() else {
            return Vec::new();
        };
        let Some(snapshot) = self.catalog.as_ref() else {
            return Vec::new();
        };
        overview
            .installed
            .iter()
            .filter_map(|(id, installed)| {
                if installed.dev_link {
                    return None;
                }
                let installed_version = installed.version.as_ref()?;
                let available = self.update_selection(id)?;
                let plugin = snapshot
                    .catalog
                    .plugins
                    .iter()
                    .find(|plugin| &plugin.id == id)?;
                let full_access = plugin
                    .versions
                    .iter()
                    .find(|version| version.version == available.version)
                    .is_some_and(|version| version.requires_full_access());
                Some(UpdateCandidate {
                    id: id.clone(),
                    name: label(&plugin.name, id.as_str()).to_owned(),
                    from: installed_version.to_string(),
                    selection: available,
                    full_access,
                })
            })
            .collect()
    }

    /// Enable batch confirmation: The entire plan will be frozen at once, without any individual pop-ups or the need to re-select versions after confirmation.
    ///
    /// @author kongweiguang
    pub(super) fn open_batch_update(&mut self, cx: &mut Context<Self>) {
        if self.busy || self.offline || self.state_error.is_some() || self.overview.is_none() {
            return;
        }
        let items = self.update_candidates();
        if items.is_empty() {
            self.retry_batch = false;
            self.status_is_warning = true;
            self.status =
                Some(crate::locale::text("没有可更新的扩展", "No updates available").to_string());
            self.feedback_entry = None;
            cx.notify();
            return;
        }
        self.open_confirmation(Confirmation::BatchUpdate(BatchUpdatePlan { items }), cx);
    }

    /// Batch update of serial reuse real installation use cases: Once each item is completed, it will be submitted as pending. If there are failures or unknown situations, the process will stop at the safety boundary.
    ///
    /// @author kongweiguang
    pub(super) fn run_batch_update(&mut self, plan: BatchUpdatePlan, cx: &mut Context<Self>) {
        if plan.items.is_empty() {
            return;
        }
        self.supersede_drop_in_inspection();
        self.busy = true;
        self.inspecting = false;
        self.writing = true;
        if !self.status_is_warning {
            self.status = None;
        }
        self.retry_operation = None;
        self.retry_batch = false;
        self.dialog_open = false;
        self.confirmation = None;
        self.feedback_entry = None;
        self.generation = self.generation.wrapping_add(1);
        let generation = self.generation;
        let cancel = CancellationToken::new();
        self.cancel = Some(cancel.clone());
        let total = plan.items.len();
        self.progress = Some(InstallProgress::Preparing);
        self.batch = Some(BatchProgress {
            index: 0,
            total,
            id: plan.items[0].id.clone(),
        });
        self.active_install = Some(plan.items[0].id.clone());
        self.active_write = Some(ActiveWrite {
            id: plan.items[0].id.clone(),
            stage: WriteStage::BatchUpdating,
        });
        let service = self.service.clone();
        let executor = self.executor.clone();
        let (progress_tx, mut progress_rx) =
            kerminal_application::extensions::install_progress_channel();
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
        cx.spawn(async move |this, cx| {
            let mut committed: Vec<PluginId> = Vec::new();
            let mut warnings: Vec<String> = Vec::new();
            let mut failure: Option<BatchFailure> = None;
            let mut cancelled = false;
            let mut batch_restart_required = false;
            for (index, item) in plan.items.iter().enumerate() {
                if cancel.is_cancelled() {
                    cancelled = true;
                    break;
                }
                let current = this
                    .update(cx, |page, cx| {
                        if page.generation != generation || !page.busy || page.cancel.is_none() {
                            return false;
                        }
                        page.batch = Some(BatchProgress {
                            index,
                            total,
                            id: item.id.clone(),
                        });
                        page.active_install = Some(item.id.clone());
                        page.active_write = Some(ActiveWrite {
                            id: item.id.clone(),
                            stage: WriteStage::BatchUpdating,
                        });
                        page.progress = Some(InstallProgress::Preparing);
                        cx.notify();
                        true
                    })
                    .unwrap_or(false);
                if !current {
                    break;
                }
                let selection = item.selection.clone();
                let task_service = service.clone();
                let task_progress = progress_tx.clone();
                let outcome = executor
                    .run_cancellable(cancel.clone(), move |token| async move {
                        task_service.install(selection, task_progress, token).await
                    })
                    .await;
                match outcome {
                    Ok(receipt) => {
                        batch_restart_required |= receipt.restart_required;
                        if let Some(warning) = receipt.cleanup_warning {
                            warnings.push(format!("{}: {}", item.name, warning.public_message()));
                        }
                        committed.push(item.id.clone());
                        let read_service = service.clone();
                        let state_result = executor
                            .run(move |_| async move { read_service.overview().await })
                            .await;
                        match state_result {
                            Ok(overview) => {
                                let applied = this
                                    .update(cx, |page, cx| {
                                        if page.generation != generation || !page.busy {
                                            return false;
                                        }
                                        page.overview = Some(overview);
                                        page.state_error = None;
                                        cx.notify();
                                        true
                                    })
                                    .unwrap_or(false);
                                if !applied {
                                    break;
                                }
                            }
                            Err(error) => {
                                if error.public_code() == PublicErrorCode::Cancelled {
                                    cancelled = true;
                                } else {
                                    failure = Some(BatchFailure {
                                        id: item.id.clone(),
                                        name: item.name.clone(),
                                        reason: error.public_message().to_owned(),
                                        unknown: true,
                                        committed: true,
                                    });
                                }
                                break;
                            }
                        }
                    }
                    Err(error) => {
                        if error.public_code() == PublicErrorCode::Cancelled {
                            cancelled = true;
                        } else {
                            failure = Some(BatchFailure {
                                id: item.id.clone(),
                                name: item.name.clone(),
                                reason: error.public_message().to_owned(),
                                unknown: error.public_code() == PublicErrorCode::OutcomeUnknown,
                                committed: false,
                            });
                        }
                        break;
                    }
                }
            }
            let state_service = service.clone();
            let state_result = executor
                .run(move |_| async move { state_service.overview().await })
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
                page.batch = None;
                page.active_install = None;
                page.restart_required |= batch_restart_required;
                let state_ok = match state_result {
                    Ok(overview) => {
                        page.overview = Some(overview);
                        page.state_error = None;
                        true
                    }
                    Err(error) => {
                        if error.public_code() != PublicErrorCode::Cancelled {
                            page.state_error = Some(error.public_message().to_owned());
                        }
                        false
                    }
                };
                let has_candidates = !page.update_candidates().is_empty();
                let (status, is_warning, retry_batch) = format_batch_outcome_status(
                    failure,
                    cancelled,
                    state_ok,
                    has_candidates,
                    committed.len(),
                    total,
                    &warnings,
                );
                page.retry_batch = retry_batch;
                page.status_is_warning = is_warning;
                page.status = Some(status);
                page.reload_drop_in_state(cx);
                cx.emit(ExtensionsEvent::WriteFinished);
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }
}

/// The term "cleanup" refers to disk materials that have been submitted but not yet reclaimed. Any final documentation must include this information.
///
/// @author kongweiguang
fn append_cleanup_warnings(status: String, warnings: &[String]) -> String {
    if warnings.is_empty() {
        return status;
    }
    format!(
        "{} {}",
        status,
        crate::locale::text(
            format!(
                "另有 {} 项已提交但残留未清理：{}。",
                warnings.len(),
                warnings.join("；")
            ),
            format!(
                "{} committed item(s) left unremoved staging material: {}.",
                warnings.len(),
                warnings.join("; ")
            ),
        )
    )
}

/// Unify the generation of batch update cleanup messages, warning indicators, and whether retries are allowed, to prevent the cleanup logic from becoming too complex in asynchronous callbacks.
///
/// @author kongweiguang
fn format_batch_outcome_status(
    failure: Option<BatchFailure>,
    cancelled: bool,
    state_ok: bool,
    has_candidates: bool,
    committed_count: usize,
    total: usize,
    warnings: &[String],
) -> (String, bool, bool) {
    let (status, is_warning, retry_batch) = if let Some(failure) = failure {
        let unprocessed = if failure.committed {
            total.saturating_sub(committed_count)
        } else {
            total.saturating_sub(committed_count + 1)
        };
        let allow_retry = state_ok && has_candidates;
        let message = if failure.committed {
            let recovery = if state_ok {
                crate::locale::text("已重新读取状态。", "The state was re-read.")
            } else {
                crate::locale::text("请刷新状态。", "Refresh the state.")
            };
            crate::locale::text(
                format!(
                    "更新「{}」（{}）已提交，但读取状态失败：{}。{recovery} 已更新 {committed_count} 个，{unprocessed} 个未处理。",
                    failure.name,
                    failure.id.as_str(),
                    failure.reason
                ),
                format!(
                    "“{}” ({}) was committed, but its state could not be read: {}. {recovery} {committed_count} updated, {unprocessed} unprocessed.",
                    failure.name,
                    failure.id.as_str(),
                    failure.reason
                ),
            )
            .to_string()
        } else if failure.unknown {
            if state_ok {
                crate::locale::text(
                    format!(
                        "更新「{}」（{}）结果未知，已停止并重新读取状态。已更新 {committed_count} 个，{unprocessed} 个未处理。",
                        failure.name,
                        failure.id.as_str()
                    ),
                    format!(
                        "The outcome of “{}” ({}) is unknown; stopped and re-read the state. {committed_count} updated, {unprocessed} unprocessed.",
                        failure.name,
                        failure.id.as_str()
                    ),
                )
                .to_string()
            } else {
                crate::locale::text(
                    format!(
                        "更新「{}」（{}）结果未知，且状态回读失败；请刷新状态。已更新 {committed_count} 个，{unprocessed} 个未处理。",
                        failure.name,
                        failure.id.as_str()
                    ),
                    format!(
                        "The outcome of “{}” ({}) is unknown and the state could not be re-read. Refresh the state. {committed_count} updated, {unprocessed} unprocessed.",
                        failure.name,
                        failure.id.as_str()
                    ),
                )
                .to_string()
            }
        } else {
            crate::locale::text(
                format!(
                    "批量更新已停止：「{}」（{}）失败：{}。已更新 {committed_count} 个，{unprocessed} 个未处理。",
                    failure.name,
                    failure.id.as_str(),
                    failure.reason
                ),
                format!(
                    "The batch update stopped: “{}” ({}) failed: {}. {committed_count} updated, {unprocessed} unprocessed.",
                    failure.name,
                    failure.id.as_str(),
                    failure.reason
                ),
            )
            .to_string()
        };
        (message, false, allow_retry)
    } else if cancelled {
        let unprocessed = total.saturating_sub(committed_count);
        let message = crate::locale::text(
            format!(
                "已取消批量更新：已更新 {committed_count} 个，{unprocessed} 个未处理。已提交的变更重启后生效。"
            ),
            format!(
                "Batch update cancelled: {committed_count} updated, {unprocessed} unprocessed. Committed changes take effect after restart."
            ),
        )
        .to_string();
        (message, true, state_ok && has_candidates)
    } else if state_ok {
        let message = crate::locale::text(
            format!("已更新 {committed_count} 个扩展 · 重启后生效"),
            format!("Updated {committed_count} extensions · Restart required"),
        )
        .to_string();
        (message, true, false)
    } else {
        let message = crate::locale::text(
            format!("已更新 {committed_count} 个扩展，但状态回读失败；请刷新状态。"),
            format!(
                "Updated {committed_count} extensions, but the state could not be re-read. Refresh the state."
            ),
        )
        .to_string();
        (message, false, false)
    };
    (
        append_cleanup_warnings(status, warnings),
        is_warning,
        retry_batch,
    )
}
