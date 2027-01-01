//! The host resumes assembly with the directory entity; the window is only responsible for the view, while I/O operations are still handled by the shared executor.
//!
//! @author kongweiguang

use std::{
    collections::BTreeMap,
    sync::{
        Mutex, OnceLock,
        atomic::{AtomicU64, Ordering},
    },
};

use super::*;
use kerminal_application::{connections::management::ManagedHost, workspace::WorkspaceTargetRef};
use kerminal_domain::connections::RemoteProtocol;

/// Interface text for the unconfirmed agreement.
///
/// The public context of `AppError` only accepts static strings. Therefore, error objects retain
/// fixed Chinese text for logging and fallback purposes. The failure/status messages that are
/// actually displayed to users are presented in both English and Chinese, depending on the selected
/// language.
fn unconfirmed_protocol_message() -> SharedString {
    crate::locale::text(
        "主机目录尚未同步，无法确认协议；已保留材料，请刷新后重试",
        "The host directory has not synced yet, so the protocol could not be confirmed. The data was kept; refresh and try again.",
    )
}

/// Bilingual description when container capabilities are disabled.
///
/// The gate refuses to reuse the mappings from `ContainersDisabled` to `AppError`. The public
/// context of `AppError` only accepts static strings. Therefore, the error objects still retain
/// fixed Chinese service logs and fallback options. The display layer must re-select according to
/// the current language during rendering; otherwise, the English interface will show Chinese
/// status. Only the container capabilities are covered in this update. Other error messages, such
/// as those related to protocol disables, remain unchanged.
///
/// @author kongweiguang
pub(super) fn container_capability_disabled_message(
    language: crate::locale::UiLanguage,
) -> &'static str {
    match language {
        crate::locale::UiLanguage::ZhCn => "工作区容器能力已禁用，原标签和状态仍保留",
        crate::locale::UiLanguage::EnUs => {
            "Container capability for the workspace is disabled; the original tab and state were kept."
        }
    }
}

/// Please convert the text “gate” into the current language for display.
///
/// Both “Container capability disabled” and “Protocol not confirmed” require the use of static
/// strings for representation. Only static strings are accepted. If these values are reused
/// directly in the display, Chinese text will appear on the English interface. These two scenarios
/// utilize the existing dual-language functions in this file, ensuring consistency with the prompts
/// related to recovery paths. For stable prompts related to protocol disables, the `AppError`
/// context is still used.
///
/// @author kongweiguang
pub(super) fn file_workspace_gate_display_message(
    gate: FileWorkspaceTargetGate,
    error: &AppError,
) -> SharedString {
    match gate {
        FileWorkspaceTargetGate::ContainersDisabled => {
            container_capability_disabled_message(crate::locale::current_language()).into()
        }
        // Share the same text with `finish_unconfirmed_host_workspace` to avoid discrepancies in
        // Chinese and English due to the same failure reasons occurring on different cleanup paths.
        FileWorkspaceTargetGate::ProtocolUnconfirmed => unconfirmed_protocol_message(),
        _ => error.public_message().into(),
    }
}

impl RootView {
    /// Internal buffering requires registration of the actual identity first. Backend restoration cannot be used to project active documents into the new top-level navigation structure.
    ///
    /// The file workspace is accessed from the remote directory via SFTP; the SSH endpoint also
    /// utilizes the SSH connection unit. Navigating the snapshot allows for the confirmation of
    /// synchronization completion during protocol validation; when snapshots are missing and SSH is
    /// disabled, unknown protocols cannot be simply dismissed as failures, nor can they be allowed
    /// to proceed through SFTP alone. Instead, they must be transferred to the host configuration
    /// for authoritative verification. During this confirmation period, Pending and raw materials
    /// are retained, and no new remote entities are created.
    ///
    /// @author kongweiguang
    pub(in crate::root) fn ensure_host_file_workspace(
        &mut self,
        id: &TabId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(runtime) = self.workspace_files.tabs.get(id) else {
            return;
        };
        let WorkspaceSessionTab::FileWorkspace { target, .. } = runtime.tab.clone() else {
            return;
        };
        match self.file_workspace_gate(&target, cx) {
            FileWorkspaceTargetGate::Allowed => {}
            FileWorkspaceTargetGate::ProtocolUnconfirmed => {
                self.start_host_protocol_confirmation(
                    id,
                    target,
                    ProtocolConfirmationPurpose::Restore,
                    window,
                    cx,
                );
                return;
            }
            gate => {
                if let Some((failure, error)) = gate.rejection() {
                    self.finish_workspace_file_restore(
                        id,
                        Err(failure),
                        file_workspace_gate_display_message(gate, &error),
                        cx,
                    );
                }
                return;
            }
        }
        self.restore_host_file_workspace(id, None, window, cx);
    }

    /// After the cleanup is completed, the assembly documents are updated and the cleanup process is finalized. The authoritative confirmation receipts are also sent through the same entry point.
    ///
    /// `confirmed` only represents the authoritative protocol conclusions obtained during this
    /// process. It is not written into any long-term state. It is transferred along with the
    /// activation and directory assembly, to avoid re-reading the host configuration immediately
    /// when the navigation snapshot is still missing within the same process. Any failures will
    /// still retain the original descriptor, preventing incomplete remote reads from being
    /// misrepresented as successful operations.
    ///
    /// @author kongweiguang
    fn restore_host_file_workspace(
        &mut self,
        id: &TabId,
        confirmed: Option<HostProtocolLookup>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(runtime) = self.workspace_files.tabs.get(id) else {
            return;
        };
        let WorkspaceSessionTab::FileWorkspace {
            target,
            state,
            machine_id,
            ..
        } = runtime.tab.clone()
        else {
            return;
        };
        let Some(anchor) = self.workspace_files.host_workspace_anchor(id) else {
            self.finish_workspace_file_restore(
                id,
                Err(WorkspaceRestoreFailure::ResourceFailure),
                "文件工作区目标无法恢复；原数据已保留。".into(),
                cx,
            );
            return;
        };
        let Some(editor) = self.file_editor_workspace.clone() else {
            self.finish_workspace_file_restore(
                id,
                Err(WorkspaceRestoreFailure::ResourceFailure),
                "文件编辑服务尚未配置。".into(),
                cx,
            );
            return;
        };
        let lease = runtime.external_target_lease.clone();
        let transient = runtime.transient;
        let active = self
            .workspace_controller
            .as_ref()
            .is_some_and(|controller| controller.snapshot().active_tab_id.as_ref() == Some(id));
        for item in &state.items {
            let FileWorkspaceItem::Document {
                id: item_id,
                title,
                path,
                root_path,
                access,
                source,
            } = item
            else {
                continue;
            };
            let endpoint = match self
                .workspace_files
                .host_document_endpoint(id, item_id)
                .ok_or_else(|| AppError::invalid("文档来源或路径与文件工作区目标不匹配"))
            {
                Ok(endpoint) => endpoint,
                Err(error) => {
                    self.finish_workspace_file_restore(
                        id,
                        Err(WorkspaceRestoreFailure::ResourceFailure),
                        error.public_message().into(),
                        cx,
                    );
                    return;
                }
            };
            let readonly = self
                .workspace_files
                .workspace_file_requires_readonly(&endpoint)
                || *access == WorkspaceFileAccess::Readonly;
            let result = editor.update(cx, |workspace, cx| {
                workspace.open_workspace_file(
                    endpoint.clone(),
                    title.clone(),
                    readonly,
                    active && state.active_item_id.as_ref() == Some(item_id),
                    cx,
                )
            });
            if let Err(error) = result {
                self.finish_workspace_file_restore(
                    id,
                    Err(WorkspaceRestoreFailure::ResourceFailure),
                    error.public_message().into(),
                    cx,
                );
                return;
            }
            self.workspace_files.documents.insert(
                (id.clone(), item_id.clone()),
                WorkspaceFileTabRuntime {
                    tab: WorkspaceSessionTab::WorkspaceFile {
                        id: item_id.clone(),
                        tab_group_id: None,
                        title: title.clone(),
                        machine_id: machine_id.clone(),
                        target: target.clone(),
                        path: path.clone(),
                        root_path: root_path.clone(),
                        access: *access,
                        source: *source,
                    },
                    status: WorkspaceFileRestoreState::Ready,
                    endpoint: Some(endpoint),
                    files_pane: None,
                    files_subscriptions: None,
                    external_target_lease: lease.clone(),
                    transient,
                    pending_transfer_endpoints: None,
                },
            );
        }
        self.finish_workspace_file_restore(id, Ok(Some(anchor)), SharedString::default(), cx);
        if active {
            self.activate_host_file_workspace_with_protocol(id, confirmed, window, cx);
        }
    }

    /// When the snapshot cannot confirm the protocol, the host configuration is used for authoritative determination; the UI thread does not wait for disk reading.
    ///
    /// Only handling of duplicate entries during transmission, without caching any results.
    /// Conclusion: Concurrent activations of the same Root/Tab/destination/usage can reuse existing
    /// requests. Entries will be removed upon any changes in feedback mechanisms, closures, or
    /// destination settings. If the directory is needed again later, it must be re-confirmed to
    /// avoid carrying over outdated configurations from one configuration change to another. Failed
    /// reads should not be downgraded to a “non-persistent host” status, otherwise configuration
    /// errors might be misdiagnosed as allowing targets to operate, thereby triggering remote I/O
    /// operations.
    ///
    /// @author kongweiguang
    fn start_host_protocol_confirmation(
        &mut self,
        id: &TabId,
        target: WorkspaceTargetRef,
        purpose: ProtocolConfirmationPurpose,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let WorkspaceTargetRef::Ssh { host_id } = &target else {
            // In pure determination, only the SSH target will enter the unconfirmed branch; other cases will be handled according to the existing failure semantics.
            self.finish_unconfirmed_host_workspace(id, &purpose, cx);
            return;
        };
        let Some(hosts) = self.services.hosts.clone() else {
            // When the host management functions are not enabled, it is not possible to forge any protocol conclusions. It is recommended to keep the existing materials and continue using the unverified documents as they are.
            self.finish_unconfirmed_host_workspace(id, &purpose, cx);
            return;
        };
        // Windows are distinguished by the Root entity ID. The same persistent TabId cannot cause interference when restored in another window.
        let owner = cx.entity_id().as_u64();
        let Some(token) = begin_protocol_confirmation(owner, id, &target, &purpose) else {
            return;
        };
        let receipt = ProtocolConfirmationReceipt {
            owner,
            token,
            purpose,
        };
        let host_id = host_id.clone();
        let id = id.clone();
        let executor = self.services.executor.clone();
        cx.spawn_in(window, async move |this, cx| {
            let result = executor
                .run(move |_| async move { hosts.load_host(&host_id).await })
                .await;
            let applied = this.update_in(cx, |root, window, cx| {
                root.apply_host_protocol_confirmation(&id, &target, &receipt, result, window, cx);
            });
            if applied.is_err() {
                // When a window or root entity is released, the UI callback will not be executed.
                // Items that are still in transit must be removed by the originator; otherwise,
                // registry entries that remain will never be consumed.
                take_protocol_confirmation(receipt.owner, &id, receipt.token, &target);
            }
        })
        .detach();
    }

    /// Unable to perform the cleanup when authoritative reading is not possible: The recovery fails, and the materials are retained. The directory remains marked as "Ready".
    ///
    /// @author kongweiguang
    fn finish_unconfirmed_host_workspace(
        &mut self,
        id: &TabId,
        purpose: &ProtocolConfirmationPurpose,
        cx: &mut Context<Self>,
    ) {
        let Some((failure, _)) = FileWorkspaceTargetGate::ProtocolUnconfirmed.rejection() else {
            return;
        };
        match purpose {
            ProtocolConfirmationPurpose::Restore => {
                self.finish_workspace_file_restore(
                    id,
                    Err(failure),
                    unconfirmed_protocol_message(),
                    cx,
                );
            }
            ProtocolConfirmationPurpose::Directory { .. } => {
                // “Ready” indicates that the recovery process is successful and has completed. All that’s left is to handle the directory entities properly; the page cannot be marked as failed yet.
                self.status = Some(unconfirmed_protocol_message());
                cx.notify();
            }
        }
    }

    /// The receipt is first verified during the transmission process. Then, the ongoing token and the status of the target and tab are rechecked. Finally, it is applied according to its intended use.
    ///
    /// Closing, replacing, changing the target, or exiting will only clean up items that are still
    /// in transit. No new panes will be created. If the read operation fails, the recoverable
    /// materials will be retained, and an error message will be displayed. An explicit retry will
    /// re-initiate the process, rather than using the same failed conclusions. The receipt for
    /// directories is only effective when the user is still in the directory where the confirmation
    /// was initiated. This prevents old receipts from being cleared from the central page.
    ///
    /// @author kongweiguang
    fn apply_host_protocol_confirmation(
        &mut self,
        id: &TabId,
        target: &WorkspaceTargetRef,
        receipt: &ProtocolConfirmationReceipt,
        result: AppResult<Option<ManagedHost>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // The receipt must be sent back to the same root from which the confirmation was initiated. Otherwise, it will be impossible to consume items that are still in transit in other windows.
        if receipt.owner != cx.entity_id().as_u64() {
            return;
        }
        // Regardless of the outcome, it’s necessary to consume any tokens that are still in transit first. If the token matches the target but there are no updates available, then those tokens can be discarded directly.
        if !take_protocol_confirmation(receipt.owner, id, receipt.token, target) {
            return;
        }
        let lookup = match &result {
            Ok(Some(host)) => HostProtocolLookup::Persisted(host.protocol),
            Ok(None) => HostProtocolLookup::Unpersisted,
            Err(_) => HostProtocolLookup::Failed,
        };
        // When the host enters the exit process, no new recovery actions will be initiated to avoid borrowing entities that are currently being released.
        if self.host_shutdown_requested {
            return;
        }
        let tab_still_current = self.workspace_files.tabs.get(id).is_some_and(|runtime| {
            matches!(
                &runtime.tab,
                WorkspaceSessionTab::FileWorkspace { target: current, .. } if current == target
            )
        });
        if !tab_still_current {
            return;
        }
        match &receipt.purpose {
            ProtocolConfirmationPurpose::Restore => {
                if self.workspace_files.restore_state(id)
                    != Some(&WorkspaceFileRestoreState::Pending)
                {
                    return;
                }
                if lookup == HostProtocolLookup::Failed {
                    self.finish_workspace_file_restore(
                        id,
                        Err(WorkspaceRestoreFailure::ResourceFailure),
                        crate::locale::text(
                            "主机配置读取失败，文件工作区暂未恢复；原标签和材料已保留，可稍后重试。",
                            "Reading the host configuration failed, so the file workspace was not restored. The tab and its data were kept; try again later.",
                        ),
                        cx,
                    );
                    return;
                }
                let Some(gate) = self.file_workspace_confirmed_gate(target, lookup) else {
                    return;
                };
                if let Some((failure, error)) = gate.rejection() {
                    // The protocol is disabled as per the current configuration. If caching is not
                    // enabled, it can be reused and allowed to function normally. Upon re-enabling
                    // the protocol, a explicit retry will be performed, and the status will be
                    // reconfirmed accordingly.
                    self.finish_workspace_file_restore(
                        id,
                        Err(failure),
                        file_workspace_gate_display_message(gate, &error),
                        cx,
                    );
                    return;
                }
                self.restore_host_file_workspace(id, Some(lookup), window, cx);
            }
            ProtocolConfirmationPurpose::Directory { item } => {
                // The directory receipt only applies to the file workspace that is still in the
                // foreground. When the user switches to the terminal or another tab, forced
                // activation will clear the current document in the shared editor, create a new
                // pane for the inactive tab, and occupy the central page. This information will be
                // discarded, and the user will need to confirm it again when they click on the
                // directory.
                let tab_is_active = self
                    .workspace_controller
                    .as_ref()
                    .is_some_and(|controller| {
                        controller.snapshot().active_tab_id.as_ref() == Some(id)
                    });
                if !tab_is_active {
                    return;
                }
                if self.workspace_files.restore_state(id) != Some(&WorkspaceFileRestoreState::Ready)
                {
                    return;
                }
                let active_item = self.workspace_files.tabs.get(id).and_then(|runtime| {
                    let WorkspaceSessionTab::FileWorkspace { state, .. } = &runtime.tab else {
                        return None;
                    };
                    state.active_item_id.clone()
                });
                if active_item.as_ref() != Some(item) {
                    return;
                }
                if lookup == HostProtocolLookup::Failed {
                    self.status = Some(crate::locale::text(
                        "主机配置读取失败，目录暂未打开；原标签和材料已保留，可稍后重试。",
                        "Reading the host configuration failed, so the directory was not opened. The tab and its data were kept; try again later.",
                    ));
                    cx.notify();
                    return;
                }
                let Some(gate) = self.file_workspace_confirmed_gate(target, lookup) else {
                    return;
                };
                if let Some((_, error)) = gate.rejection() {
                    // Ready has been established, but the current configuration does not allow access to this directory. The recovery results will be retained for retrying after the function is enabled.
                    self.status = Some(file_workspace_gate_display_message(gate, &error));
                    cx.notify();
                    return;
                }
                self.activate_host_file_workspace_with_protocol(id, Some(lookup), window, cx);
            }
        }
    }

    /// Directory entities are cached based on their internal stable IDs. Therefore, when files are deleted or activated again, the directory will not be scanned once more.
    ///
    /// `confirmed` is the authoritative agreement conclusion obtained during this process. Bringing
    /// down the recovery receipt of the same process allows the synchronization creation pane path
    /// to avoid re-reading the configuration when the snapshot is still missing.
    ///
    /// @author kongweiguang
    fn ensure_host_directory(
        &mut self,
        owner: &TabId,
        item: &TabId,
        confirmed: Option<HostProtocolLookup>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AppResult<()> {
        let key = (owner.clone(), item.clone());
        if self.workspace_files.directories.contains_key(&key) {
            return Ok(());
        }
        // The runtime is only borrowed within the closure. For protocol gatekeeping and entity construction, it is necessary to read the root state again according to the current target.
        let (target, path, lease, origins) = {
            let runtime = self
                .workspace_files
                .tabs
                .get(owner)
                .ok_or_else(|| AppError::not_found("文件工作区已关闭"))?;
            let WorkspaceSessionTab::FileWorkspace { target, state, .. } = &runtime.tab else {
                return Err(AppError::conflict("文件工作区类型已变化"));
            };
            let FileWorkspaceItem::Directory { path, .. } = state
                .items
                .iter()
                .find(|entry| entry.id() == item)
                .ok_or_else(|| AppError::not_found("目录标签已关闭"))?
            else {
                return Err(AppError::invalid("当前标签不是目录"));
            };
            (
                target.clone(),
                path.clone(),
                runtime.external_target_lease.clone(),
                workspace_origins(owner, state),
            )
        };
        // The gate must be created before the FilesPane is created: The panel will subscribe to and
        // read the remote directory as soon as it is constructed. If it fails, the operation cannot
        // be undone, and no I/O can be recovered. The synchronization path does not wait for the
        // navigation to synchronize; instead, it confirms and freezes based on the existing
        // snapshot and host configuration. Enabling view rejection ensures that the authoritative
        // conclusions derived from the recovery path are applicable to subsequent directory
        // assemblies.
        if let Some((_, error)) = self
            .file_workspace_gate_with_protocol(&target, confirmed, cx)
            .rejection()
        {
            return Err(error);
        }
        let endpoint = endpoint_at_path(
            &self
                .workspace_files
                .host_workspace_anchor(owner)
                .ok_or_else(|| AppError::conflict("目录目标已失效"))?,
            &path,
        )?;
        let files = self
            .services
            .files
            .clone()
            .ok_or_else(|| AppError::conflict("文件服务尚未配置"))?;
        let transfers = self
            .services
            .transfers
            .clone()
            .ok_or_else(|| AppError::conflict("传输服务尚未配置"))?;
        let executor = self.services.executor.clone();
        let lookup = crate::features::files::FileTargetNameLookup::new(
            self.services.hosts.clone(),
            self.services.operations.clone(),
        );
        let pane = cx.new(|_| FilesPane::new(files, transfers, executor, lookup, endpoint.clone()));
        let density = super::super::super::preferences::current_interface_density(self);
        pane.update(cx, |pane, cx| {
            pane.set_interface_density(density, cx);
            pane.configure_file_workspace(endpoint, lease, origins, cx)
        })?;
        let subscriptions = Self::subscribe_files_pane_events(&pane, window, cx);
        self.workspace_files
            .directories
            .insert(key, (pane, subscriptions));
        Ok(())
    }

    /// The host's directory and documents share the same central surface, but only the current content is activated, without reconstructing other states.
    ///
    /// The only protocol source for external calls is the navigation snapshot. Therefore, no
    /// authoritative conclusions will be provided at this time. If the directory assembly still
    /// encounters issues with missing snapshots, a new confirmation process will be initiated
    /// below, rather than reusing the conclusions from the previous recovery attempt.
    ///
    /// @author kongweiguang
    pub(in crate::root) fn activate_host_file_workspace(
        &mut self,
        id: &TabId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.activate_host_file_workspace_with_protocol(id, None, window, cx);
    }

    /// Activated with the authoritative conclusions of this process. These conclusions will only remain valid until the completion of this directory assembly process, and will not remain active in the long-term.
    ///
    /// @author kongweiguang
    fn activate_host_file_workspace_with_protocol(
        &mut self,
        id: &TabId,
        confirmed: Option<HostProtocolLookup>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // Navigation projection, recovery of receipts, and retries for error pages will continue to
        // be activated after the recovery results are obtained. If there is a failure or pending
        // status, it must be closed out here; otherwise, a directory pane will be created, remote
        // reading will be initiated, and the central page will be converted into an editor,
        // overwriting any existing error messages. No changes to the central state will occur
        // outside of the “Ready” determination.
        if !matches!(
            self.workspace_files.restore_state(id),
            Some(WorkspaceFileRestoreState::Ready)
        ) {
            return;
        }
        let Some(WorkspaceFileTabRuntime {
            tab: WorkspaceSessionTab::FileWorkspace { target, state, .. },
            ..
        }) = self.workspace_files.tabs.get(id)
        else {
            return;
        };
        let target = target.clone();
        let Some(item) = state
            .active_item_id
            .as_ref()
            .and_then(|active| state.items.iter().find(|item| item.id() == active))
            .or_else(|| {
                state
                    .items
                    .iter()
                    .find(|item| matches!(item, FileWorkspaceItem::Directory { .. }))
            })
            .cloned()
        else {
            return;
        };
        if let Some(editor) = self.file_editor_workspace.clone() {
            editor.update(cx, |editor, cx| editor.set_embedded_navigation(true, cx));
        }
        if let FileWorkspaceItem::Directory { id: item_id, .. } = item {
            // The cached directory pane will no longer trigger remote reads, eliminating the need
            // for repeated confirmation for the same target. Only when the directory is assembled
            // for the first time and the snapshot is missing is a authoritative conclusion
            // required.
            let directory_cached = self
                .workspace_files
                .directories
                .contains_key(&(id.clone(), item_id.clone()));
            if !directory_cached
                && confirmed.is_none()
                && self.file_workspace_gate(&target, cx)
                    == FileWorkspaceTargetGate::ProtocolUnconfirmed
            {
                self.start_host_protocol_confirmation(
                    id,
                    target,
                    ProtocolConfirmationPurpose::Directory { item: item_id },
                    window,
                    cx,
                );
                self.center_panel = CenterPanel::Editor;
                cx.notify();
                return;
            }
            if let Some(editor) = self.file_editor_workspace.clone() {
                editor.update(cx, |editor, cx| editor.deactivate_document(cx));
            }
            // `ensure_host_directory`'s internal gate is retained for defense purposes. Before
            // assembly, the authority of this process is used to complete the cleanup process in
            // advance. This ensures that when the container capabilities are disabled, the shared
            // editor’s current document will still be cleared, and the status will be displayed
            // according to the current language. Additionally, no directories or remote reads will
            // be initiated.
            if !directory_cached {
                let gate = self.file_workspace_gate_with_protocol(&target, confirmed, cx);
                if let Some((_, error)) = gate.rejection() {
                    self.status = Some(file_workspace_gate_display_message(gate, &error));
                    self.center_panel = CenterPanel::Editor;
                    cx.notify();
                    return;
                }
            }
            if let Err(error) = self.ensure_host_directory(id, &item_id, confirmed, window, cx) {
                self.status = Some(error.public_message().into());
            }
        } else if let Some(endpoint) = self.workspace_files.host_active_document(id)
            && let Some(editor) = self.file_editor_workspace.clone()
        {
            editor.update(cx, |editor, cx| {
                editor.activate_open_file(endpoint, cx);
            });
        }
        self.center_panel = CenterPanel::Editor;
        cx.notify();
    }
}

/// The freeze determination of the file workspace target before creating the directory entity.
///
/// The directory assembly is a synchronous process, and it cannot wait for the host navigation to
/// synchronize. If the snapshot is missing and the SSH unit is also disabled, the system will first
/// return `ProtocolUnconfirmed`. The recovery path will then use the host configuration to make an
/// authoritative confirmation. After confirmation, the result will be returned to subsequent
/// directory assemblies. The container directory is executed via SSH and belongs to the containers
/// unit. Neither can be missing in order to create a remote pane.
///
/// @author kongweiguang
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum FileWorkspaceTargetGate {
    Allowed,
    ProtocolDisabled(RemoteProtocol),
    ContainersDisabled,
    ProtocolUnconfirmed,
}

/// When the snapshot is missing, follow the authoritative protocol conclusions provided by `load_host`.
///
/// `Unpersisted` indicates that the identity represents a non-persistent host, including targets
/// that use external or temporary leases. It cannot be combined with `Failed`; otherwise,
/// configuration-related errors will be misrepresented as valid SFTP targets, allowing remote I/O
/// operations to proceed.
///
/// @author kongweiguang
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum HostProtocolLookup {
    Persisted(RemoteProtocol),
    Unpersisted,
    Failed,
}

/// The pure gate judgment for the file workspace target; parameters only come from navigation snapshots and frozen enabled views, making it convenient for offline overwriting.
///
/// When the snapshot explicitly refers to an SSH host, then an SSH unit is required. However, when
/// the snapshot uses other protocols (such as a pure SFTP host), it is only determined based on
/// SFTP. This prevents misidentifying hosts that are allowed for recovery as SSH targets. Container
/// targets always include host_id, so both SSH capabilities and container units are necessary.
///
/// @author kongweiguang
pub(super) fn file_workspace_target_gate(
    target: &WorkspaceTargetRef,
    host_protocol: Option<RemoteProtocol>,
    protocol_enabled: impl Fn(RemoteProtocol) -> bool,
    containers_enabled: bool,
) -> FileWorkspaceTargetGate {
    match target {
        WorkspaceTargetRef::Local { .. } => FileWorkspaceTargetGate::Allowed,
        WorkspaceTargetRef::Ssh { .. } => {
            if !protocol_enabled(RemoteProtocol::Sftp) {
                return FileWorkspaceTargetGate::ProtocolDisabled(RemoteProtocol::Sftp);
            }
            match host_protocol {
                Some(RemoteProtocol::Ssh) if !protocol_enabled(RemoteProtocol::Ssh) => {
                    FileWorkspaceTargetGate::ProtocolDisabled(RemoteProtocol::Ssh)
                }
                None if !protocol_enabled(RemoteProtocol::Ssh) => {
                    FileWorkspaceTargetGate::ProtocolUnconfirmed
                }
                _ => FileWorkspaceTargetGate::Allowed,
            }
        }
        WorkspaceTargetRef::DockerContainer { .. } => {
            if !protocol_enabled(RemoteProtocol::Ssh) {
                FileWorkspaceTargetGate::ProtocolDisabled(RemoteProtocol::Ssh)
            } else if !containers_enabled {
                FileWorkspaceTargetGate::ContainersDisabled
            } else {
                FileWorkspaceTargetGate::Allowed
            }
        }
        // Telnet/Serial/RDP/Unavailable are not targets within the file workspace directory. They
        // continue to be allowed as per the original policy, and no additional target categories
        // are inferred for them in this synchronization process.
        _ => FileWorkspaceTargetGate::Allowed,
    }
}

/// Use the authoritative host to read the conclusions and re-evaluate the SSH file workspace target; if the reading fails, return `None`, and no further processing will be performed.
///
/// Persistent SSH hosts still require an SSH unit. If disabled, the existing
/// `ProtocolDisabled(Ssh)` will continue to be used. Pure SFTP hosts, as well as those that are not
/// part of the configuration (i.e., external/temporary targets), only require SFTP support, with no
/// need to simulate SSH dependencies. The semantics of this confirmation path do not change for
/// containers or other targets; they continue to be handled according to the original pure SFTP
/// criteria.
///
/// @author kongweiguang
pub(super) fn file_workspace_confirmed_target_gate(
    target: &WorkspaceTargetRef,
    lookup: HostProtocolLookup,
    protocol_enabled: impl Fn(RemoteProtocol) -> bool,
    containers_enabled: bool,
) -> Option<FileWorkspaceTargetGate> {
    let protocol = match lookup {
        HostProtocolLookup::Failed => return None,
        HostProtocolLookup::Unpersisted => None,
        HostProtocolLookup::Persisted(protocol) => Some(protocol),
    };
    match target {
        WorkspaceTargetRef::Ssh { .. } => {
            if !protocol_enabled(RemoteProtocol::Sftp) {
                return Some(FileWorkspaceTargetGate::ProtocolDisabled(
                    RemoteProtocol::Sftp,
                ));
            }
            if protocol == Some(RemoteProtocol::Ssh) && !protocol_enabled(RemoteProtocol::Ssh) {
                return Some(FileWorkspaceTargetGate::ProtocolDisabled(
                    RemoteProtocol::Ssh,
                ));
            }
            Some(FileWorkspaceTargetGate::Allowed)
        }
        _ => Some(file_workspace_target_gate(
            target,
            protocol,
            protocol_enabled,
            containers_enabled,
        )),
    }
}

/// The authoritative confirmation when the navigation snapshot is missing only applies to in-transit deduplication; it does not retain the conclusions of long-term protocols.
///
/// Each time it is necessary to restore the directory, an confirmation process is required. The
/// results are only used for the current request, thereby avoiding the possibility of permanently
/// occupying the process-level state after the window is closed. The Root field and workspace_files
/// are not included in this write operation, so they are stored in the module-level registry. The
/// key includes the actual ID of Root, to prevent conflicts or miscommunications when multiple
/// windows attempt to use the same persistent TabId. All result paths will remove their own entries
/// from the registry.
type RootProtocolConfirmationKey = (u64, TabId);
static PROTOCOL_CONFIRMATIONS: OnceLock<
    Mutex<BTreeMap<RootProtocolConfirmationKey, InFlightProtocolConfirmation>>,
> = OnceLock::new();
static NEXT_PROTOCOL_CONFIRMATION: AtomicU64 = AtomicU64::new(1);

/// The purpose of one-time confirmation during transit; when it fails, the semantics of cleanup and directory assembly are different.
#[derive(Clone, Debug, PartialEq, Eq)]
enum ProtocolConfirmationPurpose {
    /// First recovery: After successful completion, the system marks the state as “Ready” and continues with the document assembly process.
    Restore,
    /// After the “Ready” step, only the directory entities are created. The recovery state remains unchanged.
    Directory { item: TabId },
}

/// During the process, only the token, target, and purpose are retained. The token is used to prevent old notifications from overwriting new requests.
struct InFlightProtocolConfirmation {
    token: u64,
    target: WorkspaceTargetRef,
    purpose: ProtocolConfirmationPurpose,
}

/// The status of the message during transmission, which is required by the receipt application.
///
/// Combining the Root entity ID, token, and purpose into a single request response prevents
/// excessive use of application parameters, thereby improving readability. This structure is only
/// involved during one asynchronous task and does not remain in any persistent state. The “owner”
/// field ensures that the response is associated with the same Root from which the request
/// originated, rather than other windows sharing the same persistent TabId.
struct ProtocolConfirmationReceipt {
    owner: u64,
    token: u64,
    purpose: ProtocolConfirmationPurpose,
}

/// The Registry is only read and written during the short lock periods of the UI thread. When lock poisoning occurs, the internal state is restored instead of causing the recovery process to panic.
fn protocol_confirmations() -> std::sync::MutexGuard<
    'static,
    BTreeMap<RootProtocolConfirmationKey, InFlightProtocolConfirmation>,
> {
    PROTOCOL_CONFIRMATIONS
        .get_or_init(|| Mutex::new(BTreeMap::new()))
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Registration is completed during the process; the same Root, Tab, target, and purpose can be reused for subsequent activations, avoiding unnecessary repeated requests.
fn begin_protocol_confirmation(
    owner: u64,
    id: &TabId,
    target: &WorkspaceTargetRef,
    purpose: &ProtocolConfirmationPurpose,
) -> Option<u64> {
    let mut entries = protocol_confirmations();
    let key = (owner, id.clone());
    if matches!(
        entries.get(&key),
        Some(InFlightProtocolConfirmation {
            target: pending,
            purpose: pending_purpose,
            ..
        }) if pending == target && pending_purpose == purpose
    ) {
        return None;
    }
    let token = NEXT_PROTOCOL_CONFIRMATION.fetch_add(1, Ordering::Relaxed);
    entries.insert(
        key,
        InFlightProtocolConfirmation {
            token,
            target: target.clone(),
            purpose: purpose.clone(),
        },
    );
    Some(token)
}

/// Consuming one’s own items in transit; tokens/targets do not match, indicating that there are already updated requests pending, and other people’s items cannot be removed.
fn take_protocol_confirmation(
    owner: u64,
    id: &TabId,
    token: u64,
    target: &WorkspaceTargetRef,
) -> bool {
    let mut entries = protocol_confirmations();
    let key = (owner, id.clone());
    let accepts = matches!(
        entries.get(&key),
        Some(InFlightProtocolConfirmation {
            token: current,
            target: pending,
            ..
        }) if *current == token && pending == target
    );
    if accepts {
        entries.remove(&key);
    }
    accepts
}

impl FileWorkspaceTargetGate {
    /// Map the pure decision to the existing categories for failed recoveries; `None` indicates allowing the request to proceed.
    ///
    /// The unified text for disabling protocol reuse is missing for containers and snapshots. It is
    /// necessary to provide static instructions to avoid misreporting start/stop or navigation
    /// actions as configuration deletions. Additionally, it is important to retain the original
    /// tags and materials for retrying after refresh.
    ///
    /// @author kongweiguang
    pub(super) fn rejection(self) -> Option<(WorkspaceRestoreFailure, AppError)> {
        match self {
            Self::Allowed => None,
            Self::ProtocolDisabled(protocol) => {
                Some(crate::root::workspace_sessions::workspace_protocol_disabled(protocol))
            }
            Self::ContainersDisabled => {
                // Directly reuse the content of the display layer to avoid discrepancies between
                // the Chinese and English texts after the amount of Chinese text doubles; the
                // fallback content for `AppError` remains in Chinese.
                Some(crate::root::workspace_sessions::workspace_unit_disabled(
                    container_capability_disabled_message(crate::locale::UiLanguage::ZhCn),
                ))
            }
            Self::ProtocolUnconfirmed => Some((
                WorkspaceRestoreFailure::UnavailableTarget(
                    WorkspaceTargetUnavailableReason::UnknownKind,
                ),
                AppError::conflict("主机目录尚未同步，无法确认协议；已保留材料，请刷新后重试"),
            )),
        }
    }
}

impl RootView {
    /// After reading the current navigation snapshot, freeze the gate according to the target in the file workspace. The processes of creating and restoring directories use the same criteria.
    ///
    /// This snapshot-based path does not query any in-transit or historically confirmed results.
    /// When the snapshot is missing, it still indicates “not confirmed” using
    /// `ProtocolUnconfirmed`. The caller should initiate an authoritative read operation according
    /// to its purpose, to avoid treating old results as current configurations.
    ///
    /// @author kongweiguang
    fn file_workspace_gate(
        &self,
        target: &WorkspaceTargetRef,
        cx: &Context<Self>,
    ) -> FileWorkspaceTargetGate {
        let host_protocol = match target {
            WorkspaceTargetRef::Ssh { host_id } => self
                .host_navigation
                .as_ref()
                .and_then(|navigation| navigation.read(cx).host_snapshot(host_id))
                .map(|host| host.protocol),
            _ => None,
        };
        let protocol_enabled = |protocol| {
            self.services
                .hosts
                .as_ref()
                .is_none_or(|hosts| hosts.protocol_enabled(protocol))
        };
        let containers_enabled = self.services.plugins.tools().is_empty()
            || self.services.plugins.tool_enabled("containers");
        file_workspace_target_gate(target, host_protocol, protocol_enabled, containers_enabled)
    }

    /// Use the authoritative conclusions obtained during this process for the same activation/directory assembly operation. If there are no conclusions, revert to the snapshot-based decision-making.
    ///
    /// There is no authoritative conclusion regarding the failure to read data. It is necessary to remain in a “unconfirmed” state, and it is not allowed to fall back to the navigation snapshot while allowing remote I/O to proceed.
    ///
    /// @author kongweiguang
    pub(super) fn file_workspace_gate_with_protocol(
        &self,
        target: &WorkspaceTargetRef,
        confirmed: Option<HostProtocolLookup>,
        cx: &Context<Self>,
    ) -> FileWorkspaceTargetGate {
        match confirmed {
            Some(HostProtocolLookup::Failed) => FileWorkspaceTargetGate::ProtocolUnconfirmed,
            Some(lookup) => self
                .file_workspace_confirmed_gate(target, lookup)
                .unwrap_or(FileWorkspaceTargetGate::ProtocolUnconfirmed),
            None => self.file_workspace_gate(target, cx),
        }
    }

    /// Re-evaluate the authoritative protocol conclusions using the frozen state at the time of injection. `None` indicates a failure in reading the data; such cases must never be treated as valid results.
    ///
    /// @author kongweiguang
    fn file_workspace_confirmed_gate(
        &self,
        target: &WorkspaceTargetRef,
        lookup: HostProtocolLookup,
    ) -> Option<FileWorkspaceTargetGate> {
        let protocol_enabled = |protocol| {
            self.services
                .hosts
                .as_ref()
                .is_none_or(|hosts| hosts.protocol_enabled(protocol))
        };
        let containers_enabled = self.services.plugins.tools().is_empty()
            || self.services.plugins.tool_enabled("containers");
        file_workspace_confirmed_target_gate(target, lookup, protocol_enabled, containers_enabled)
    }
}
