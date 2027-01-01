//! A drag-and-drop interface between the file panel and the operating system’s file manager.
//!
//! @author kongweiguang

use std::{collections::HashSet, sync::Arc};

use gpui_kit::{
    Context, InteractiveElement as _, IntoElement, ParentElement, Pixels, Point, Render, Styled,
    Window, div,
};
use kerminal_core::model::files::{
    ConflictPolicy, FileEndpoint, FileEntry, FileEntryKind, TransferKind, TransferRequest,
};

use crate::{locale, theme::ThemeTokens};

mod external;
#[cfg(windows)]
mod native_drag;

use super::{
    BatchEnqueueLabels, FilesPane, TransferBatchPlan, TransferEnqueueItem, child_endpoint,
    endpoint_name, parent_endpoint, valid_item_name,
};

/// Drag the load freeze source panel, the directory generation, and the selected root item to avoid using a new directory during mouse movement.
#[derive(Clone)]
pub(super) struct FileTransferDrag {
    source_pane_id: u64,
    pub(super) source_side: usize,
    source_directory: FileEndpoint,
    source_generation: u64,
    entries: DraggedEntries,
    included_descendants: usize,
    tree_selection: Option<Arc<Vec<FileEntry>>>,
}

#[derive(Clone)]
enum DraggedEntries {
    Selection(Arc<Vec<FileEntry>>),
    Single(FileEntry),
}

impl FileTransferDrag {
    /// Reuse the same snapshot when making multiple selections in the list, avoiding the need to copy the entire set of entries for each row.
    ///
    /// @author kongweiguang
    pub(super) fn new(
        source_pane_id: u64,
        source_side: usize,
        source_directory: FileEndpoint,
        source_generation: u64,
        entries: Arc<Vec<FileEntry>>,
        included_descendants: usize,
    ) -> Self {
        Self {
            source_pane_id,
            source_side,
            source_directory,
            source_generation,
            entries: DraggedEntries::Selection(entries),
            included_descendants,
            tree_selection: None,
        }
    }

    /// Single-row dragging allows for directly placing the row snapshot into the payload, thereby avoiding the need to allocate temporary Vecs for each visible file row.
    ///
    /// @author kongweiguang
    pub(super) fn single(
        source_pane_id: u64,
        source_side: usize,
        source_directory: FileEndpoint,
        source_generation: u64,
        entry: FileEntry,
    ) -> Self {
        Self {
            source_pane_id,
            source_side,
            source_directory,
            source_generation,
            entries: DraggedEntries::Single(entry),
            included_descendants: 0,
            tree_selection: None,
        }
    }

    /// By using a unified slice view, single-item and multiple-item paths can share the same set of validation and queue logic.
    ///
    /// @author kongweiguang
    fn entries(&self) -> &[FileEntry] {
        match &self.entries {
            DraggedEntries::Selection(entries) => entries.as_slice(),
            DraggedEntries::Single(entry) => std::slice::from_ref(entry),
        }
    }

    /// Internal replication preserves the entire tree structure of the selected items, ensuring
    /// that the target’s insecure parent directories do not overwrite the copied child items.
    /// External dragging still uses the original root structure, preventing the need to expose
    /// parent-child paths multiple times to the operating system.
    ///
    /// @author kongweiguang
    pub(super) fn with_tree_selection(mut self, entries: Arc<Vec<FileEntry>>) -> Self {
        self.tree_selection = Some(entries);
        self
    }

    /// Internal replication uses a full tree-based selection method; lists and single lines still utilize the traditional drag-and-drop interface.
    ///
    /// @author kongweiguang
    fn copy_entries(&self) -> &[FileEntry] {
        self.tree_selection
            .as_deref()
            .map_or_else(|| self.entries(), |entries| entries.as_slice())
    }
    /// The preview mode will display the number of items selected originally. The collapsed sub-items selected in the tree structure will also be counted towards the total number of items submitted by the user.
    ///
    /// @author kongweiguang
    pub(super) fn selected_count(&self) -> usize {
        self.entries().len() + self.included_descendants
    }
}

/// The drag-and-drop preview only displays the number of items, and continues to use the current theme’s tokens. It does not re-create the file lines when dragging across different windows.
pub(super) struct FileDragPreview {
    label: String,
    theme: ThemeTokens,
    cursor_offset: Point<Pixels>,
}

impl FileDragPreview {
    /// Save the grabber offset relative to the entire line. The compact preview needs to compensate
    /// for this offset, so that it remains close to the mouse pointer, rather than the left edge of
    /// the original line. The preview only shows quantities; singular and plural forms are used
    /// accordingly, to avoid errors when dragging individual items.
    ///
    /// @author kongweiguang
    pub(super) fn new(count: usize, cursor_offset: Point<Pixels>, theme: ThemeTokens) -> Self {
        Self {
            label: locale::text(
                format!("{count} 个项目"),
                format!("{count} {}", if count == 1 { "item" } else { "items" }),
            )
            .to_string(),
            theme,
            cursor_offset,
        }
    }
}

impl Render for FileDragPreview {
    /// GPUI draws the root node based on the mouse's grip offset. The offset is applied to child
    /// nodes, as the root layout ignores its own relative positioning. Child nodes offset the
    /// entire row's grip offset and leave space between them, allowing the compact preview to be
    /// close to the mouse without obstructing the drop point.
    ///
    /// @author kongweiguang
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        div().child(
            div()
                .relative()
                .left(self.cursor_offset.x)
                .top(self.cursor_offset.y)
                .debug_selector(|| "files-drag-preview".into())
                .ml_3()
                .mt_3()
                .px_3()
                .py_2()
                .rounded_md()
                .border_1()
                .border_color(self.theme.border)
                .bg(self.theme.secondary)
                .text_color(self.theme.foreground)
                .text_size(self.theme.text_sm)
                .child(self.label.clone()),
        )
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum DropRejection {
    UnsupportedKind,
    InvalidName,
    SourceOutsideSnapshot,
    SameParent,
    SameObject,
    TargetInsideSourceDirectory,
    InvalidDestination,
}

/// The internal drag-and-drop process retains detailed error records. This allows some valid selections to continue being added to the queue, while rejected items are explicitly reported as such.
struct InternalDropPlan {
    items: Vec<(String, TransferRequest)>,
    issues: Vec<String>,
    included_descendants: usize,
}

/// The snapshot is bound to both the endpoint and the generation, preventing users from accidentally dragging old items into the new view after switching directories.
#[derive(Clone, Copy)]
pub(super) struct DropDirectorySnapshot<'a> {
    pub(super) endpoint: &'a FileEndpoint,
    pub(super) generation: u64,
    pub(super) loading: bool,
    pub(super) listing_directory: Option<&'a FileEndpoint>,
}

/// Determine whether the local path dragged into by the system file manager can be accessed from the current remote or container directory.
///
/// @author kongweiguang
pub(super) fn external_paths_drop_is_allowed(
    destination: &FileEndpoint,
    directory_ready: bool,
    busy: bool,
    has_paths: bool,
) -> bool {
    directory_ready && !busy && has_paths && !matches!(destination, FileEndpoint::Local { .. })
}

/// Determine whether a single source entry can be copied to the target directory. Copies to the same directory, the same object, or directories that are self-contained are not allowed.
///
/// @author kongweiguang
fn validate_drop_entry(
    entry: &FileEntry,
    source_directory: &FileEndpoint,
    destination_directory: &FileEndpoint,
) -> Result<(String, TransferKind), DropRejection> {
    let kind = match entry.kind {
        FileEntryKind::File => TransferKind::File,
        FileEntryKind::Directory => TransferKind::Directory,
        FileEntryKind::Symlink | FileEntryKind::Other => {
            return Err(DropRejection::UnsupportedKind);
        }
    };
    let name = endpoint_name(&entry.endpoint).ok_or(DropRejection::InvalidName)?;
    if !valid_item_name(&name) || name != entry.name {
        return Err(DropRejection::InvalidName);
    }
    if !entry.endpoint.same_filesystem(source_directory)
        || !endpoint_is_same_or_descendant(&entry.endpoint, source_directory)
    {
        return Err(DropRejection::SourceOutsideSnapshot);
    }
    if parent_endpoint(&entry.endpoint).as_ref() == Some(destination_directory) {
        return Err(DropRejection::SameParent);
    }
    let destination =
        child_endpoint(destination_directory, &name).ok_or(DropRejection::InvalidDestination)?;
    if entry.endpoint.same_object(&destination) {
        return Err(DropRejection::SameObject);
    }
    if kind == TransferKind::Directory
        && endpoint_is_same_or_descendant(destination_directory, &entry.endpoint)
    {
        return Err(DropRejection::TargetInsideSourceDirectory);
    }
    Ok((name, kind))
}

/// It only returns reasons for failures when there are no replicable items available. Mixed electoral votes can still be submitted, along with any remaining reasons for rejection.
///
/// @author kongweiguang
pub(super) fn copy_target_rejection<'a>(
    entries: impl IntoIterator<Item = &'a FileEntry>,
    source_directory: &FileEndpoint,
    destination_directory: &FileEndpoint,
) -> Option<DropRejection> {
    let mut rejection = None;
    for entry in entries {
        match validate_drop_entry(entry, source_directory, destination_directory) {
            Ok(_) => return None,
            Err(reason) if reason != DropRejection::UnsupportedKind && rejection.is_none() => {
                rejection = Some(reason);
            }
            Err(_) => {}
        }
    }
    rejection
}

/// Only those safe, selected directories can be used to overwrite descendants. Parent directories that are rejected cannot cause their safe subdirectories to disappear from the list.
///
/// @author kongweiguang
pub(super) fn copy_selection_roots(
    entries: Vec<FileEntry>,
    source_directory: &FileEndpoint,
    destination_directory: &FileEndpoint,
) -> (Vec<FileEntry>, usize) {
    let safe_directories = entries
        .iter()
        .filter(|entry| {
            entry.kind == FileEntryKind::Directory
                && validate_drop_entry(entry, source_directory, destination_directory).is_ok()
        })
        .map(|entry| entry.endpoint.clone())
        .collect::<HashSet<_>>();
    let total = entries.len();
    let roots = entries
        .into_iter()
        .filter(|entry| {
            let mut parent = parent_endpoint(&entry.endpoint);
            while let Some(endpoint) = parent {
                if safe_directories.contains(&endpoint) {
                    return false;
                }
                parent = parent_endpoint(&endpoint).filter(|next| next != &endpoint);
            }
            true
        })
        .collect::<Vec<_>>();
    let included_descendants = total - roots.len();
    (roots, included_descendants)
}

/// The parent directory iteration only compares paths within the same logical file system. It takes into account both the local PathBuf and POSIX RemotePath path semantics.
///
/// @author kongweiguang
fn endpoint_is_same_or_descendant(candidate: &FileEndpoint, ancestor: &FileEndpoint) -> bool {
    if !candidate.same_filesystem(ancestor) {
        return false;
    }
    if candidate == ancestor {
        return true;
    }

    let mut current = candidate.clone();
    while let Some(parent) = parent_endpoint(&current) {
        if &parent == ancestor {
            return true;
        }
        if parent == current {
            break;
        }
        current = parent;
    }
    false
}

/// Internal cross-panel drag-and-drop validation context ensures that source/target snapshots and active states are properly organized, preventing long parameter lists from obscuring the meaning of fields.
///
/// @author kongweiguang
pub(super) struct InternalDropCheck<'a> {
    pub(super) current_pane_id: u64,
    pub(super) current_source_side: usize,
    pub(super) current_source: DropDirectorySnapshot<'a>,
    pub(super) destination_side: usize,
    pub(super) destination_directory: &'a FileEndpoint,
    pub(super) destination_ready: bool,
    pub(super) busy: bool,
}

/// Only when there is at least one safe copy item, across panels, and both directories have been
/// read, does GPUI mark the internal drag area as available for placement. The qualification
/// function explicitly receives the source identity and the render snapshots on both sides, without
/// adding another variable state to the drag and drop operation.
///
/// @author kongweiguang
pub(super) fn internal_drop_is_allowed(
    drag: &FileTransferDrag,
    check: InternalDropCheck<'_>,
) -> bool {
    if check.busy
        || !check.destination_ready
        || drag.source_pane_id != check.current_pane_id
        || drag.source_side != check.current_source_side
        || !drop_directory_is_current(
            &drag.source_directory,
            drag.source_generation,
            check.current_source,
        )
        || drag.source_side == check.destination_side
        || drag.copy_entries().is_empty()
    {
        return false;
    }

    drag.copy_entries().iter().any(|entry| {
        validate_drop_entry(entry, &drag.source_directory, check.destination_directory).is_ok()
    })
}

/// Convert the dragged snapshot into a unified transfer request; the filter items remain in the issues for users to see, rather than being silently discarded.
///
/// @author kongweiguang
fn plan_internal_drop(
    drag: &FileTransferDrag,
    destination_directory: &FileEndpoint,
    conflict_policy: ConflictPolicy,
) -> InternalDropPlan {
    let (selected, included_descendants) = if drag.tree_selection.is_some() {
        copy_selection_roots(
            drag.copy_entries().to_vec(),
            &drag.source_directory,
            destination_directory,
        )
    } else {
        (drag.entries().to_vec(), drag.included_descendants)
    };
    let (items, issues) = plan_copy_entries(
        &selected,
        &drag.source_directory,
        destination_directory,
        conflict_policy,
    );
    InternalDropPlan {
        items,
        issues,
        included_descendants,
    }
}

/// Menus, toolbars, and drag-and-drop operations all share the same planning mechanism. This ensures that requests from the same directory or self-contained directories do not conflict with each other during preprocessing stages.
///
/// @author kongweiguang
pub(super) fn plan_copy_entries(
    entries: &[FileEntry],
    source_directory: &FileEndpoint,
    destination_directory: &FileEndpoint,
    conflict_policy: ConflictPolicy,
) -> (Vec<(String, TransferRequest)>, Vec<String>) {
    let mut plan = InternalDropPlan {
        items: Vec::with_capacity(entries.len()),
        issues: Vec::new(),
        included_descendants: 0,
    };
    for entry in entries {
        let (name, kind) = match validate_drop_entry(entry, source_directory, destination_directory)
        {
            Ok(candidate) => candidate,
            Err(rejection) => {
                plan.issues.push(format!(
                    "{}: {}",
                    entry.name,
                    drop_rejection_message(rejection)
                ));
                continue;
            }
        };
        let Some(destination) = child_endpoint(destination_directory, &name) else {
            plan.issues.push(format!(
                "{}: {}",
                name,
                locale::text(
                    "目标文件系统不支持该名称。",
                    "The destination does not support this name."
                )
            ));
            continue;
        };
        plan.items.push((
            name,
            TransferRequest {
                source: entry.endpoint.clone(),
                destination,
                kind,
                conflict_policy,
                idle_timeout_seconds: None,
            },
        ));
    }
    (plan.items, plan.issues)
}

/// The drag-and-drop operation can be completed only when the directories and generations recorded at the beginning of the dragging process are still displayed in the corresponding lists.
///
/// @author kongweiguang
fn drop_directory_is_current(
    expected_endpoint: &FileEndpoint,
    expected_generation: u64,
    current: DropDirectorySnapshot<'_>,
) -> bool {
    current.endpoint == expected_endpoint
        && current.generation == expected_generation
        && !current.loading
        && current.listing_directory == Some(expected_endpoint)
}

/// When the panel is dragged and released, the source and target generations are rechecked. Expired
/// lists cannot trigger implicit operations on old paths. Internal copying is only allowed when the
/// source is at the beginning of the drag operation and the target is still in the original
/// directory generation.
///
/// @author kongweiguang
fn drop_targets_are_current(
    pane: &FilesPane,
    pane_id: u64,
    drag: &FileTransferDrag,
    destination_side: usize,
    destination_directory: &FileEndpoint,
    destination_generation: u64,
) -> bool {
    if drag.source_pane_id != pane_id
        || drag.source_side == destination_side
        || drag.source_side >= pane.panels.len()
        || destination_side >= pane.panels.len()
    {
        return false;
    }
    let source = &pane.panels[drag.source_side];
    let destination = &pane.panels[destination_side];
    !pane.transfer_submission_busy
        && drop_directory_is_current(
            &drag.source_directory,
            drag.source_generation,
            DropDirectorySnapshot {
                endpoint: &source.endpoint,
                generation: source.generation,
                loading: source.loading,
                listing_directory: source.listing.as_ref().map(|listing| &listing.directory),
            },
        )
        && drop_directory_is_current(
            destination_directory,
            destination_generation,
            DropDirectorySnapshot {
                endpoint: &destination.endpoint,
                generation: destination.generation,
                loading: destination.loading,
                listing_directory: destination
                    .listing
                    .as_ref()
                    .map(|listing| &listing.directory),
            },
        )
}

impl FilesPane {
    /// After freezing the target that was dragged or dropped internally, it is sent to the unified queue. The source data remains intact, and this operation is essentially considered a copy operation.
    ///
    /// @author kongweiguang
    pub(super) fn handle_internal_file_drop(
        &mut self,
        drag: FileTransferDrag,
        destination_side: usize,
        destination_directory: FileEndpoint,
        destination_generation: u64,
        cx: &mut Context<Self>,
    ) {
        if self.transfer_submission_busy {
            let _ = self.begin_transfer_submission(cx);
            return;
        }
        if !drop_targets_are_current(
            self,
            cx.entity_id().as_u64(),
            &drag,
            destination_side,
            &destination_directory,
            destination_generation,
        ) {
            self.status = Some(
                locale::text(
                    "目录已变化或尚未读取完成，请刷新后重新拖放。",
                    "A source or target directory changed. Refresh it and drop again.",
                )
                .to_string(),
            );
            cx.notify();
            return;
        }
        let Some(target) = self.capture_transfer_target_snapshot(destination_side) else {
            self.status = Some(
                locale::text(
                    "目标目录尚未读取完成，请刷新后重新拖放。",
                    "The destination folder is not ready. Refresh it and drop again.",
                )
                .to_string(),
            );
            cx.notify();
            return;
        };

        let InternalDropPlan {
            items,
            issues,
            included_descendants,
        } = plan_internal_drop(&drag, &destination_directory, self.queue.conflict_policy);
        let items = items
            .into_iter()
            .map(|(name, request)| TransferEnqueueItem {
                name,
                external_target_lease: self.external_target_lease_for_request(&request),
                request,
            })
            .collect::<Vec<_>>();

        if items.is_empty() {
            self.status = Some(format!(
                "{} {}",
                locale::text("拖放未创建任务：", "No transfer was queued:"),
                issues.join("；")
            ));
            cx.notify();
            return;
        }

        self.enqueue_transfer_batch(
            TransferBatchPlan {
                items,
                total: drag.selected_count(),
                included_by_selected_directories: included_descendants,
                issues,
                labels: BatchEnqueueLabels {
                    action_zh: "拖放复制任务已入队",
                    action_en: "Dropped copy tasks queued",
                },
                target,
            },
            cx,
        );
    }
}

/// The reasons for rejecting individual items can now be presented in both Chinese and English, making it easier for users to understand the reasons for failure. The failed items will not disappear silently without any notification.
///
/// @author kongweiguang
pub(super) fn drop_rejection_message(rejection: DropRejection) -> String {
    locale::text(
        match rejection {
            DropRejection::UnsupportedKind => "不传输符号链接或特殊文件。",
            DropRejection::InvalidName => "文件名无法安全表示。",
            DropRejection::SourceOutsideSnapshot => "项目已不属于来源目录。",
            DropRejection::SameParent => "来源和目标是同一目录。",
            DropRejection::SameObject => "来源和目标指向同一项目。",
            DropRejection::TargetInsideSourceDirectory => "不能把目录复制到自身或其子目录。",
            DropRejection::InvalidDestination => "目标文件系统不支持该名称。",
        },
        match rejection {
            DropRejection::UnsupportedKind => {
                "symbolic links and special files are not transferred."
            }
            DropRejection::InvalidName => "the name cannot be represented safely.",
            DropRejection::SourceOutsideSnapshot => {
                "the item no longer belongs to the source directory."
            }
            DropRejection::SameParent => "source and target are the same directory.",
            DropRejection::SameObject => "source and target identify the same item.",
            DropRejection::TargetInsideSourceDirectory => {
                "a directory cannot be copied into itself or a descendant."
            }
            DropRejection::InvalidDestination => "the destination does not support this name.",
        },
    )
    .to_string()
}

/// Has there already been any visible read results for this target? Expired lists do not support files dragged in by the operating system.
///
/// @author kongweiguang
pub(super) fn external_drop_directory_ready(
    endpoint: &FileEndpoint,
    listing_directory: Option<&FileEndpoint>,
    loading: bool,
) -> bool {
    !loading && listing_directory == Some(endpoint)
}

#[cfg(test)]
#[path = "../../../tests/unit/files_drag_drop.rs"]
mod drag_drop_tests;
