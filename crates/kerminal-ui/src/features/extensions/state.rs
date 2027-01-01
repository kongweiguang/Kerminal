//! Extends the pure data model of the page, includes state determination functions, and supports list/detail views.
//!
//! Separate the rule evaluation from the view model, allowing for direct verification through unit
//! tests. Consider priorities, drop-in security gates, version projection, and empty state
//! classification.
//!
//! @author kongweiguang

use crate::plugins::tools::ToolIcon;
use crate::theme::ThemeTokens;
use gpui_kit::{Hsla, SharedString, assets::IconName};
use kerminal_application::extensions::{
    CatalogIdentity, CatalogPlugin, CatalogSelection, DropInInspection, ExtensionChange,
    ExtensionIcon, ExtensionsOverview, InstallProgress, InstalledPluginView,
    LocalPackageInspection, PendingPluginOperation,
};
use kerminal_domain::plugins::{PluginId, PluginInstallStatus};
use kerminal_plugin_protocol::Platform;
use std::{path::PathBuf, sync::Arc};

/// How many additional market icons can be drawn in a single operation?
///
/// The directory may contain thousands of entries, but the icons serve only as auxiliary
/// identifiers. Unlimited pre-fetching can result in hundreds or even thousands of network requests
/// during scrolling, causing the list to remain stuck on placeholder icons for a long time.
/// Installation records are always read in full, while directory entries only supplement the first
/// few entries. Entries that fail to load or exceed the budget are uniformly displayed as "Puzzle"
/// items. This does not block the list, nor does it change the line height due to delayed icons.
pub(super) const MAX_CATALOG_ICON_PREFETCH: usize = 32;

/// List filtering only affects the visibility of the directory groups, and does not alter the installation status or the selected identities.
///
/// The unified list no longer includes both “Market” and “Installed” options for viewing items. The
/// categories only narrow down the “Installable” group; the “Installed” and “Pending Restart”
/// groups remain fully visible, ensuring that filtering does not hide any items from the local
/// management interface.
///
/// @author kongweiguang
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(super) struct Filter {
    pub(super) category: Option<String>,
}

/// Select the source: either the directory, installation records, or pending entries. The results will be displayed according to the rules specified in the directory and record entries.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) enum SelectedEntry {
    Plugin(PluginId),
}

impl SelectedEntry {
    /// For lists, README receipts, and detailed information queries, only a stable identity is required. The source of the information is determined by the party making the request.
    pub(super) fn id(&self) -> &PluginId {
        match self {
            Self::Plugin(id) => id,
        }
    }
}

/// Details tab: The overview description, permissions information, and additional metadata are
/// displayed in separate columns. This prevents all the information from being crammed into a
/// single fixed area at the top, thereby reducing the space available for reading the main content.
///
/// @author kongweiguang
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(super) enum DetailTab {
    #[default]
    Overview,
    Permissions,
    Info,
}

impl DetailTab {
    /// TabBar selects items based on their consecutive indices; explicit mapping is maintained to avoid relying on the underlying ordinal numbers used in enumeration.
    pub(super) fn index(self) -> usize {
        match self {
            Self::Overview => 0,
            Self::Permissions => 1,
            Self::Info => 2,
        }
    }

    /// When the subscript exceeds the limit, the overview will be returned to avoid abnormal clicks that may lead to details being displayed in unknown tabs.
    pub(super) fn from_index(index: usize) -> Self {
        match index {
            1 => Self::Permissions,
            2 => Self::Info,
            _ => Self::Overview,
        }
    }
}

/// Documents that have not been reviewed by the market, irreversible data deletions, and unconfirmed drop-ins must be confirmed before implementation.
#[derive(Clone)]
pub(super) enum Confirmation {
    File(PathBuf, LocalPackageInspection),
    Install(CatalogSelection),
    /// During batch updates, the entire plan is frozen at the time of confirmation. This means that
    /// the same identity for all items in the same directory is confirmed once, and no
    /// re-resolution of the directory is required during the execution phase. This helps prevent
    /// situations where packages or versions are changed silently after confirmation.
    BatchUpdate(BatchUpdatePlan),
    DeleteData(PluginId),
    /// Manual deployment is recorded, and it remains bound to the observed fingerprints and any modifications made during the confirmation process. If the directory is replaced, the deployment cannot continue.
    DropIn(DropInInspection),
}

/// Both individual and batch operations can utilize the same updated candidates. The interface is only responsible for displaying and freezing these candidates.
#[derive(Clone, Debug)]
pub(super) struct UpdateCandidate {
    pub(super) id: PluginId,
    pub(super) name: String,
    pub(super) from: String,
    pub(super) selection: CatalogSelection,
    /// Full access is confirmed for each item marked in the popover; the list permissions are merely declarations, not actual sandbox environments.
    pub(super) full_access: bool,
}

/// Once a batch plan is confirmed, it cannot be changed. Retries require the recalculation of all candidates and reconfirmation of the plan. Old identities cannot be used again.
#[derive(Clone, Debug)]
pub(super) struct BatchUpdatePlan {
    pub(super) items: Vec<UpdateCandidate>,
}

/// The reasons for batch termination should be retained during the cleanup process, so that feedback can distinguish between submitted, unknown, and unprocessed cases.
#[derive(Clone, Debug)]
pub(super) struct BatchFailure {
    pub(super) id: PluginId,
    pub(super) name: String,
    pub(super) reason: String,
    /// The submission result is unknown (including failures outside the executor). It must be read-back before writing can be resumed.
    pub(super) unknown: bool,
    /// The installation was successful, but the subsequent authoritative read-back failed. This fact must not be forgotten.
    pub(super) committed: bool,
}

/// It represents the current item being executed in batch mode. Both the progress indicator within the row and the activities in the toolbar are derived from this source.
#[derive(Clone, Debug)]
pub(super) struct BatchProgress {
    pub(super) index: usize,
    pub(super) total: usize,
    pub(super) id: PluginId,
}

/// Classification of write operations during the process; clear descriptions of busy states are provided for details and operation buttons, ensuring that none of them appear in a state other than “submitted”.
///
/// @author kongweiguang
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum WriteStage {
    Enabling,
    Disabling,
    Uninstalling,
    ConfirmingDropIn,
    DeletingData,
    InstallingFile,
    InstallingCatalog,
    BatchUpdating,
}

impl WriteStage {
    /// The writing phase has been mapped to localized status messages, ensuring that the text used for buttons and headers is consistent across different regions.
    ///
    /// @author kongweiguang
    pub(super) fn label(self) -> SharedString {
        match self {
            Self::Enabling => crate::locale::text("正在启用…", "Enabling…"),
            Self::Disabling => crate::locale::text("正在禁用…", "Disabling…"),
            Self::Uninstalling => crate::locale::text("正在提交卸载…", "Submitting uninstall…"),
            Self::ConfirmingDropIn => {
                crate::locale::text("正在确认并启用…", "Confirming and enabling…")
            }
            Self::DeletingData => crate::locale::text("正在删除数据…", "Deleting data…"),
            Self::InstallingFile => {
                crate::locale::text("正在安装本地包…", "Installing local package…")
            }
            Self::InstallingCatalog => crate::locale::text("正在安装…", "Installing…"),
            Self::BatchUpdating => crate::locale::text("正在批量更新…", "Updating extensions…"),
        }
    }
}

/// Record the extension and stage to which the current write operations belong; the cleanup process is to clear these records.
///
/// @author kongweiguang
#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct ActiveWrite {
    pub(super) id: PluginId,
    pub(super) stage: WriteStage,
}

/// Individual requests in the icon queue: The plugin installed is used to read icons from packages, while market entries are used to read icons from directories.
#[derive(Clone)]
pub(super) enum IconJob {
    Installed(PluginId),
    Catalog(PluginId),
}

/// The results of the read operation are completed; `None` indicates that there are no icons to render, not that the data has not been read.
pub(super) enum IconLoaded {
    Installed(Option<ExtensionIcon>),
    Catalog(Option<Arc<[u8]>>),
}

#[derive(Clone)]
pub(super) enum Operation {
    Install(CatalogSelection),
    /// The entire plan is executed in a serial manner after being confirmed once. Any retries require recalculation of the plan; no old plans from previous executions are allowed to be reused.
    BatchUpdate(BatchUpdatePlan),
    File(PathBuf, LocalPackageInspection),
    Change(ExtensionChange),
    /// Confirm to use the fingerprint data that is frozen during observation periods. Any changes in the directory content will be treated as conflicts, rather than being reattempted.
    ConfirmDropIn {
        id: PluginId,
        fingerprint: String,
    },
    Delete(PluginId),
}

/// The retry intention also includes details about the operations and sources of feedback, thereby avoiding incorrect failure notifications across different records.
#[derive(Clone)]
pub(super) struct RetryOperation {
    pub(super) operation: Operation,
    pub(super) feedback: Option<SelectedEntry>,
}

/// The "drop-in" field shares the same semantic state as the corresponding details. It is separated from the localized text, making it easier to test and reuse.
///
/// @author kongweiguang
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum DropInState {
    PendingConfirmation,
    Ready,
    Missing,
    Corrupt,
    Unsupported,
}

/// Detailed action strategies are determined as follows: The drop-in exposure is not confirmed yet. For the rest, existing management interfaces or unavailable unmount interfaces will be used.
///
/// @author kongweiguang
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum StoredActionsPolicy {
    ConfirmDropIn,
    Unavailable,
    Manage,
}

/// In the empty state, it’s necessary to distinguish between “state unknown”, “still being
/// processed”, “no matches found”, “no categories available”, “directory access failed”, and an
/// actual empty list. Referring to these results as “no additional information available” can be
/// misleading for users.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) enum EmptyStateKind {
    SearchNoMatch,
    StateUnknown,
    StateReading,
    CatalogUnavailable,
    CatalogReading,
    CategoryEmpty(String),
    Empty,
}

/// The row data only describes the current entry. Button actions are bound during the render process, ensuring that the content, filters, and installation status share the same source.
#[derive(Clone)]
pub(super) struct ExtensionRow {
    pub(super) element_key: String,
    pub(super) selection: SelectedEntry,
    /// The content of the icon slot at the beginning of each line; if it is not loaded or read successfully, the Puzzle will be returned by projection.
    pub(super) icon: ToolIcon,
    pub(super) name: String,
    pub(super) description: String,
    pub(super) progress: Option<String>,
    pub(super) status: Option<(SharedString, RowTone)>,
    pub(super) action: Option<ExtensionRowAction>,
    pub(super) installing: bool,
    pub(super) cancel_enabled: bool,
    pub(super) selected: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum RowGroup {
    Market,
    External,
    Pending,
    OrphanData,
}

impl RowGroup {
    /// The native acceptance and snapshot usage rely on stable strings, and the localized group titles are not used as selectors.
    pub(super) fn acceptance_kind(self) -> &'static str {
        match self {
            RowGroup::External => "installed",
            RowGroup::Pending => "pending",
            RowGroup::Market => "market",
            RowGroup::OrphanData => "orphan-data",
        }
    }
}

/// The list entries combine the group title with the row into a single sequence: The render, keyboard movement, and scroll positioning all consume the same index.
///
/// @author kongweiguang
#[derive(Clone)]
pub(super) enum ListEntry {
    Header {
        group: RowGroup,
        count: usize,
    },
    /// The row structure is much larger than the title. The packing mechanism ensures that the entries are arranged in a vector format, with pointers pointing to their positions within the vector.
    Row(Box<ExtensionRow>),
}

/// Intra-page quick actions target: installing/updating directory extensions, or clearing the residual data of extensions that have been completely unmounted.
///
/// @author kongweiguang
#[derive(Clone)]
pub(super) enum ExtensionRowActionKind {
    Install(CatalogSelection),
    DeleteData(PluginId),
}

/// Install the selected trusted directory version for action binding. Clean up orphan data extensions for action binding. Do not recalculate targets after rendering.
#[derive(Clone)]
pub(super) struct ExtensionRowAction {
    pub(super) label: SharedString,
    pub(super) kind: ExtensionRowActionKind,
    pub(super) disabled: bool,
}

/// The status is represented solely using semantic roles, without the need for colors to convey meaning separately.
#[derive(Clone, Copy)]
pub(super) enum RowTone {
    Muted,
    Warning,
    Error,
}

impl RowTone {
    /// Map the semantic tones to the current theme tokens, ensuring that the shades of the different themes are consistent with those in the color palette.
    pub(super) fn color(self, theme: ThemeTokens) -> Hsla {
        match self {
            RowTone::Muted => theme.muted,
            RowTone::Warning => theme.warning,
            RowTone::Error => theme.error,
        }
    }
}

/// By default, feedback is attributed to the corresponding plugins.
///
/// @author kongweiguang
pub(super) fn operation_entry(operation: &Operation) -> Option<SelectedEntry> {
    match operation {
        Operation::Install(selection) => Some(SelectedEntry::Plugin(selection.id.clone())),
        Operation::BatchUpdate(_) => None,
        Operation::File(_, inspection) => Some(SelectedEntry::Plugin(inspection.id.clone())),
        Operation::Change(change) => match change {
            ExtensionChange::Enable(id)
            | ExtensionChange::Disable(id)
            | ExtensionChange::Uninstall(id)
            | ExtensionChange::RemoveMissingRecord(id) => Some(SelectedEntry::Plugin(id.clone())),
        },
        Operation::ConfirmDropIn { id, .. } => Some(SelectedEntry::Plugin(id.clone())),
        Operation::Delete(id) => Some(SelectedEntry::Plugin(id.clone())),
    }
}

/// The installed versions and directory versions are only compared using semantic versioning, without any string sorting being performed.
///
/// Select to freeze the identity of the current signature verification directory at the same time. If there is no real directory, return None to avoid creating targets without snapshot bindings.
///
/// @author kongweiguang
pub(super) fn selection(
    plugin: &CatalogPlugin,
    host_api: &str,
    identity: Option<&CatalogIdentity>,
) -> Option<CatalogSelection> {
    let identity = identity?.clone();
    let platform = Platform::current()?;
    let version = plugin
        .versions
        .iter()
        .filter(|version| {
            version.compatible_with(host_api).unwrap_or(false)
                && version
                    .assets
                    .iter()
                    .any(|asset| asset.platform == platform || asset.platform == Platform::Any)
        })
        .max_by(|a, b| a.version.as_semver().cmp(b.version.as_semver()))?;
    let asset = version
        .assets
        .iter()
        .find(|asset| asset.platform == platform)
        .or_else(|| {
            version
                .assets
                .iter()
                .find(|asset| asset.platform == Platform::Any)
        })?;
    Some(CatalogSelection {
        id: plugin.id.clone(),
        version: version.version.clone(),
        platform: asset.platform,
        identity,
    })
}

/// When localized information is missing, it is necessary to fall back on the English name or plugin ID. It cannot be assumed that all market entries will have Chinese versions.
pub(super) fn label<'a>(
    map: &'a std::collections::BTreeMap<String, String>,
    fallback: &'a str,
) -> &'a str {
    let (preferred, fallback_language) = match crate::locale::current_language() {
        crate::locale::UiLanguage::ZhCn => ("zh-CN", "en"),
        crate::locale::UiLanguage::EnUs => ("en", "zh-CN"),
    };
    map.get(preferred)
        .or_else(|| {
            if preferred == "en" {
                map.get("en-US")
            } else {
                map.get("zh")
            }
        })
        .or_else(|| map.get(fallback_language))
        .or_else(|| {
            if fallback_language == "en" {
                map.get("en-US")
            } else {
                map.get("zh")
            }
        })
        .map_or(fallback, String::as_str)
}

/// The extended count has been installed. Only the records of external plugin installations are counted (for use in snapshot verification).
#[cfg(feature = "right-rail-acceptance")]
pub(super) fn installed_total(overview: Option<&ExtensionsOverview>) -> usize {
    overview.map_or(0, |overview| overview.installed.len())
}

/// Extensions that have been registered in `state.enabled` (whether enabled or disabled) are considered managed records and cannot be treated as manual drop-ins.
///
/// @author kongweiguang
pub(super) fn is_registered_plugin(overview: Option<&ExtensionsOverview>, id: &PluginId) -> bool {
    overview.is_some_and(|overview| overview.state.enabled.contains_key(id))
}

/// Even if a manually placed item appears in the market catalog with the same ID, it must still be
/// confirmed through the corresponding record entry. Market items or local extensions that have
/// been marked as inactive (`false`) in `state.enabled` should not be mistakenly categorized as
/// unconfirmed items.
///
/// @author kongweiguang
pub(super) fn unconfirmed_drop_in<'a>(
    overview: Option<&'a ExtensionsOverview>,
    id: &PluginId,
) -> Option<&'a InstalledPluginView> {
    let overview = overview?;
    if overview.state.enabled.contains_key(id) {
        return None;
    }
    overview.installed.get(id).filter(|installed| {
        !installed.enabled && !installed.dev_link && installed.status == PluginInstallStatus::Ready
    })
}

/// The recorded status is derived from both disk and overview projections. The observed results serve as additional evidence to support the current disk situation.
///
/// @author kongweiguang
pub(super) fn drop_in_state(
    installed: &InstalledPluginView,
    inspection: Option<&DropInInspection>,
) -> DropInState {
    let status = inspection.map_or(installed.status, |value| value.status);
    match status {
        PluginInstallStatus::Ready if !installed.enabled && !installed.dev_link => {
            if inspection.is_some_and(drop_in_confirmable) {
                DropInState::PendingConfirmation
            } else {
                DropInState::Ready
            }
        }
        PluginInstallStatus::Ready => DropInState::Ready,
        PluginInstallStatus::Missing => DropInState::Missing,
        PluginInstallStatus::Corrupt => DropInState::Corrupt,
        PluginInstallStatus::Unsupported { .. } => DropInState::Unsupported,
    }
}

/// Only those observation results that are ready, have been verified with fingerprints, and have not yet been activated can be sent to the confirmation stage. Damaged content cannot be disguised as valid results.
///
/// @author kongweiguang
pub(super) fn drop_in_confirmable(inspection: &DropInInspection) -> bool {
    !inspection.enabled
        && inspection.status == PluginInstallStatus::Ready
        && inspection.fingerprint.is_some()
}

/// Determine the details and possible actions based on the disk status and enablement flags. If the disk is damaged, missing, or not supported, the unmount option will still be retained.
///
/// @author kongweiguang
pub(super) fn stored_actions_policy(
    installed: &InstalledPluginView,
    inspection: Option<&DropInInspection>,
) -> StoredActionsPolicy {
    match drop_in_state(installed, inspection) {
        DropInState::PendingConfirmation => StoredActionsPolicy::ConfirmDropIn,
        DropInState::Ready => StoredActionsPolicy::Manage,
        DropInState::Missing | DropInState::Corrupt | DropInState::Unsupported => {
            StoredActionsPolicy::Unavailable
        }
    }
}

/// The fingerprint used for confirmation is frozen during the observation phase. Without a valid fingerprint, it is not possible to create any executable intentions.
///
/// @author kongweiguang
pub(super) fn drop_in_confirmation_operation(inspection: &DropInInspection) -> Option<Operation> {
    if !drop_in_confirmable(inspection) {
        return None;
    }
    inspection
        .fingerprint
        .clone()
        .map(|fingerprint| Operation::ConfirmDropIn {
            id: inspection.id.clone(),
            fingerprint,
        })
}

/// In cases where the status indicates failure or reading is in progress, search/category
/// descriptions take precedence. Only when the directory is still being refreshed will
/// `CatalogReading` be returned. If the first refresh is canceled or the directory is missing but
/// not yet being refreshed, then `CatalogUnavailable` will be displayed, providing a button to
/// “refresh the directory/source of the store” to avoid users getting stuck permanently after
/// canceling the first refresh and seeing a loading prompt.
///
/// @author kongweiguang
pub(super) fn empty_state_kind(
    query: &str,
    category: Option<&str>,
    catalog_present: bool,
    catalog_error: bool,
    catalog_refreshing: bool,
    state_present: bool,
    state_error: bool,
) -> EmptyStateKind {
    if state_error {
        EmptyStateKind::StateUnknown
    } else if !state_present {
        EmptyStateKind::StateReading
    } else if !query.trim().is_empty() {
        EmptyStateKind::SearchNoMatch
    } else if catalog_refreshing && (!catalog_present || catalog_error) {
        EmptyStateKind::CatalogReading
    } else if catalog_error || !catalog_present {
        EmptyStateKind::CatalogUnavailable
    } else if let Some(category) = category {
        EmptyStateKind::CategoryEmpty(category.to_owned())
    } else {
        EmptyStateKind::Empty
    }
}

/// It can be seen that the subindex of each item is indicated. Group titles do not affect the movement controlled by direction keys, but they still occupy the scrolling sequence numbers.
///
/// @author kongweiguang
pub(super) fn row_entry_indices(entries: &[ListEntry]) -> Vec<usize> {
    entries
        .iter()
        .enumerate()
        .filter_map(|(index, entry)| matches!(entry, ListEntry::Row(_)).then_some(index))
        .collect()
}

/// Only non-empty groups will have titles assigned to them; empty groups will be completely ignored. The order of groups is determined by the party that calls the function.
pub(super) fn push_group(entries: &mut Vec<ListEntry>, group: RowGroup, rows: Vec<ExtensionRow>) {
    if rows.is_empty() {
        return;
    }
    entries.push(ListEntry::Header {
        group,
        count: rows.len(),
    });
    entries.extend(rows.into_iter().map(|row| ListEntry::Row(Box::new(row))));
}

/// When the system is restarted, any records related to the initial installation will not be displayed. Instead, they will be listed separately, indicating that they have been successfully submitted.
pub(super) fn pending_only_row(id: &PluginId, selected: bool) -> ExtensionRow {
    ExtensionRow {
        element_key: id.as_str().to_owned(),
        selection: SelectedEntry::Plugin(id.clone()),
        icon: ToolIcon::builtin(IconName::Puzzle),
        name: id.as_str().to_owned(),
        description: crate::locale::text(
            "安装已提交 · 重启后生效",
            "Installation submitted; restart required",
        )
        .to_string(),
        progress: None,
        status: Some((
            crate::locale::text("重启生效", "Restart required"),
            RowTone::Warning,
        )),
        action: None,
        installing: false,
        cancel_enabled: false,
        selected,
    }
}

/// The data directory rows that have been completely unmounted but still contain `plugins/data/<id>` or encrypted credentials; provides an explicit cleanup option.
///
/// @author kongweiguang
pub(super) fn orphan_data_row(
    id: &PluginId,
    name: String,
    icon: ToolIcon,
    disabled: bool,
    selected: bool,
) -> ExtensionRow {
    ExtensionRow {
        element_key: id.as_str().to_owned(),
        selection: SelectedEntry::Plugin(id.clone()),
        icon,
        name,
        description: crate::locale::text(
            "已卸载，仍保留配置或数据目录",
            "Uninstalled; settings or data directory remains",
        )
        .to_string(),
        progress: None,
        status: None,
        action: Some(ExtensionRowAction {
            label: crate::locale::text("清理数据…", "Clean up…"),
            kind: ExtensionRowActionKind::DeleteData(id.clone()),
            disabled,
        }),
        installing: false,
        cancel_enabled: false,
        selected,
    }
}

/// The search function can match results based on both name, identity, author, and description. You can find whatever appears on the interface.
pub(super) fn query_matches(query: &str, values: &[&str]) -> bool {
    query.is_empty()
        || values
            .iter()
            .any(|value| value.to_lowercase().contains(query))
}

/// The status of rows with installation records; disk failures and damages take precedence over those marked as pending restart.
///
/// @author kongweiguang
pub(super) fn installed_row_status(
    drop_state: Option<DropInState>,
    pending_change: bool,
    installed: &InstalledPluginView,
) -> (SharedString, RowTone) {
    match drop_state {
        Some(state @ (DropInState::Missing | DropInState::Corrupt | DropInState::Unsupported)) => {
            drop_in_status_label(state)
        }
        Some(DropInState::PendingConfirmation) if !pending_change => {
            drop_in_status_label(DropInState::PendingConfirmation)
        }
        _ if pending_change => (
            crate::locale::text("重启生效", "Restart required"),
            RowTone::Warning,
        ),
        _ => (
            if installed.enabled {
                crate::locale::text("已启用", "Enabled")
            } else {
                crate::locale::text("已禁用", "Disabled")
            },
            RowTone::Muted,
        ),
    }
}

/// The second line of the installation record indicates the source and disk details, ensuring that only relevant information is displayed at a time.
///
/// @author kongweiguang
pub(super) fn installed_description(
    drop_state: Option<DropInState>,
    installed: &InstalledPluginView,
    catalog_description: Option<&str>,
) -> String {
    match drop_state {
        Some(DropInState::PendingConfirmation) => crate::locale::text(
            "手动放入，等待确认",
            "Manually added; awaiting confirmation",
        )
        .to_string(),
        _ if installed.dev_link => {
            crate::locale::text("开发链接扩展", "Dev-linked extension").to_string()
        }
        _ => catalog_description
            .filter(|value| !value.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| {
                crate::locale::text(
                    "本地安装或目录中不可用",
                    "Installed locally or unavailable in the catalog",
                )
                .to_string()
            }),
    }
}

/// The disk evidence displayed in the list and detailed information use the same wording and color scheme, thereby avoiding any potential discrepancies in the interpretation of the data.
///
/// @author kongweiguang
pub(super) fn drop_in_status_label(state: DropInState) -> (SharedString, RowTone) {
    match state {
        DropInState::PendingConfirmation => (
            crate::locale::text("待确认", "Needs confirmation"),
            RowTone::Warning,
        ),
        DropInState::Ready => (crate::locale::text("就绪", "Ready"), RowTone::Muted),
        DropInState::Missing => (
            crate::locale::text("文件缺失", "Files missing"),
            RowTone::Error,
        ),
        DropInState::Corrupt => (crate::locale::text("损坏", "Broken"), RowTone::Error),
        DropInState::Unsupported => (
            crate::locale::text("不受支持", "Unsupported"),
            RowTone::Muted,
        ),
    }
}

/// The classification filter values remain unchanged, preserving the original directory structure.
pub(super) fn category_label(category: &str) -> SharedString {
    SharedString::from(category.to_owned())
}

/// For details on the available versions, please refer to the current version information. Additionally, please note the restart status to avoid users mistakenly assuming that changes are already effective when they haven’t been officially implemented yet.
///
/// @author kongweiguang
pub(super) fn detail_version_line(
    available: Option<&CatalogSelection>,
    current: Option<&InstalledPluginView>,
    pending: Option<&PendingPluginOperation>,
) -> String {
    if let Some(change) = pending {
        return match change {
            PendingPluginOperation::Install { .. } => crate::locale::text(
                "安装已提交 · 重启后生效",
                "Installation submitted · Restart required",
            )
            .to_string(),
            PendingPluginOperation::Update { version } => {
                match (current.and_then(|item| item.version.as_ref()), version) {
                    (Some(current_ver), Some(to)) => crate::locale::text(
                        format!("当前 v{current_ver} · 更新至 v{to} 已提交 · 重启后生效"),
                        format!(
                            "Current v{current_ver} · Update to v{to} submitted · Restart required"
                        ),
                    )
                    .to_string(),
                    _ => crate::locale::text(
                        "更新已提交 · 重启后生效",
                        "Update submitted · Restart required",
                    )
                    .to_string(),
                }
            }
            PendingPluginOperation::Remove => {
                match current.and_then(|item| item.version.as_ref()) {
                    Some(current_ver) => crate::locale::text(
                        format!("当前 v{current_ver} · 变更已提交 · 重启后生效"),
                        format!("Current v{current_ver} · Change submitted · Restart required"),
                    )
                    .to_string(),
                    None => crate::locale::text(
                        "变更已提交 · 重启后生效",
                        "Change submitted · Restart required",
                    )
                    .to_string(),
                }
            }
        };
    }
    match (current.and_then(|item| item.version.as_ref()), available) {
        (Some(current_ver), Some(available)) => {
            if available.version.as_semver() > current_ver.as_semver() {
                format!("v{current_ver} → v{}", available.version)
            } else if &available.version == current_ver {
                format!("v{current_ver}")
            } else {
                crate::locale::text(
                    format!("当前 v{current_ver} · 目录 v{}", available.version),
                    format!("Current v{current_ver} · Catalog v{}", available.version),
                )
                .to_string()
            }
        }
        (Some(current_ver), None) => format!("v{current_ver}"),
        (None, Some(available)) => format!("v{}", available.version),
        (None, None) => {
            crate::locale::text("不支持当前平台", "Not supported on this platform").to_string()
        }
    }
}

/// The progress is indicated for the current installation step. The percentage and MB amount shown during downloading make it easier to determine the size of the file, as the number of raw bytes can be difficult to interpret.
pub(super) fn progress_label(progress: &InstallProgress) -> String {
    match progress {
        InstallProgress::Preparing => crate::locale::text("准备中", "Preparing").to_string(),
        InstallProgress::Downloading { received, total } => {
            let received_mb = *received as f64 / 1_048_576.0;
            if *total == 0 {
                crate::locale::text(
                    format!("下载中 · {received_mb:.1} MB"),
                    format!("Downloading · {received_mb:.1} MB"),
                )
                .to_string()
            } else {
                let percent = (*received as f64 / *total as f64 * 100.).round() as u32;
                let total_mb = *total as f64 / 1_048_576.0;
                crate::locale::text(
                    format!("下载中 · {percent}% · {received_mb:.1}/{total_mb:.1} MB"),
                    format!("Downloading · {percent}% · {received_mb:.1}/{total_mb:.1} MB"),
                )
                .to_string()
            }
        }
        InstallProgress::Verifying => crate::locale::text("校验中", "Verifying").to_string(),
        InstallProgress::Publishing => crate::locale::text("保存中", "Saving").to_string(),
    }
}

/// The original names of permissions remain visible at all times. Unknown permissions should not be mistaken for security capabilities.
pub(super) fn permission_description(permission: &str) -> SharedString {
    match permission {
        "ui.notify" => crate::locale::text("显示通知", "Show notifications"),
        "ui.dialog" => crate::locale::text(
            "显示确认和输入对话框",
            "Show confirmation and input dialogs",
        ),
        "ui.file-picker" => crate::locale::text("请求用户选择文件", "Ask the user to select files"),
        "clipboard.read" => crate::locale::text("读取剪贴板", "Read the clipboard"),
        "clipboard.write" => crate::locale::text("写入剪贴板", "Write to the clipboard"),
        "open-external" => {
            crate::locale::text("在浏览器打开 HTTPS 链接", "Open HTTPS links in the browser")
        }
        "hosts.read" => {
            crate::locale::text("读取不含凭据的主机列表", "Read hosts without credentials")
        }
        "terminal.write" => crate::locale::text(
            "向所选终端粘贴文本",
            "Paste text into the selected terminal",
        ),
        "events.subscribe" => crate::locale::text("订阅宿主事件", "Subscribe to host events"),
        "secrets" => {
            crate::locale::text("访问此插件的密钥槽", "Access this extension's secret slots")
        }
        "full-access" => crate::locale::text(
            "以当前用户权限运行",
            "Run with the current user's permissions",
        ),
        value if value.starts_with("network:") => {
            crate::locale::text("访问指定网络主机", "Access the specified network host")
        }
        _ => crate::locale::text(
            "查看扩展文档了解此权限",
            "See the extension documentation for this permission",
        ),
    }
}

/// The isolation window only exposes the existing states within the page, without triggering any network operations or modifications to plugins.
#[cfg(feature = "right-rail-acceptance")]
#[derive(Clone, Debug, serde::Serialize)]
pub struct ExtensionsAcceptanceSnapshot {
    pub catalog_entries: usize,
    pub installed: usize,
    pub pending: usize,
    pub offline: bool,
    pub busy: bool,
    pub selected: Option<String>,
    pub error: Option<String>,
    /// The directory and status information are displayed separately, allowing for easy verification that neither of the failures has caused any disruptions in the other side.
    pub catalog_error: Option<String>,
    pub state_error: Option<String>,
    pub readme_error: Option<String>,
    pub confirmation_visible: bool,
    pub confirmation_kind: Option<&'static str>,
    pub confirmation_id: Option<String>,
    pub confirmation_permissions: Option<Vec<String>>,
    pub pending_restart: bool,
    /// Actual width of the text: Please wait until it drops back into the single-column range, then click on the row.
    pub content_width: Option<f32>,
    /// Whether the narrow window details are in the “Return to List” state.
    pub back_to_list: bool,
    /// Unify the group order and counts in the list.
    pub groups: Vec<ExtensionGroupSnapshot>,
    /// The number of candidates to be updated in bulk is not affected by search/categorization processes.
    pub update_candidates: usize,
    /// Items are being frozen during the batch confirmation process. Please note that the “ID, old version → target version” relationship is maintained for each item.
    pub batch_items: Vec<String>,
    /// Current item in batch execution: “Serial Number/Total Count ID”.
    pub batch_progress: Option<String>,
    /// The actual effective source address.
    pub source_url: String,
    /// Whether the popover has been opened.
    pub source_dialog_open: bool,
    /// Whether the source saving/read-back is still in progress.
    pub source_saving: bool,
    /// Reason for failure in saving or reading-back the source.
    pub source_error: Option<String>,
}

/// The acceptance process only involves reading the projected group headers, without any replication of the group rules.
#[cfg(feature = "right-rail-acceptance")]
#[derive(Clone, Debug, serde::Serialize)]
pub struct ExtensionGroupSnapshot {
    pub kind: &'static str,
    pub count: usize,
    pub collapsed: bool,
}
