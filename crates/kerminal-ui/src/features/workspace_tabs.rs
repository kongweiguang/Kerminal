//! The pure projection views of the workspace tags and tag groups are only published to the Root for user interaction events.
//!
//! @author kongweiguang

use std::{
    cell::Cell,
    collections::{HashMap, HashSet},
    rc::Rc,
};

use gpui_kit::{
    AppContext as _, Bounds, Context, Entity, EventEmitter, ParentElement as _, Pixels, Point,
    ScrollHandle, SharedString, Styled as _, Subscription, Task, Window,
    component::{
        Disableable as _, FocusableExt as _, Sizable as _, WindowExt as _,
        button::ButtonVariant,
        checkbox::Checkbox,
        input::{InputEvent, InputState},
    },
    div,
    prelude::FluentBuilder as _,
    px,
};
use kerminal_application::workspace::{WorkspaceTabGroupColor, WorkspaceTargetRef};
use kerminal_domain::{identity::TabId, workspace::TerminalLayoutNode};

use crate::{features::connections::HostNavigation, theme::ThemeTokens};

/// Root provides stable Tab identities, names, groups, selected states, and layout trees; components do not hold session resources.
#[derive(Clone, Debug, PartialEq)]
pub struct WorkspaceTabProjection {
    pub id: TabId,
    pub title: SharedString,
    pub group_id: Option<String>,
    pub active: bool,
    pub kind: WorkspaceTabKind,
    pub layout: Option<TerminalLayoutNode>,
}

/// The tag group’s read-only projection feature allows empty groups to still have visible and draggable targets. This does not require any additional UI efforts to maintain a second level of state.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WorkspaceTabGroupProjection {
    pub id: String,
    pub title: SharedString,
    pub color: Option<WorkspaceTabGroupColor>,
    pub collapsed: bool,
    pub order: usize,
}

/// The component only displays the types of tabs that are known. Future possible types will retain their original names, without being disguised as either terminals or file labels.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WorkspaceTabKind {
    Terminal,
    SftpTransfer,
    SftpWorkbench,
    /// The host does not represent any variable activity documents. File operations must be frozen using internal tags to identify the identity.
    FileWorkspace,
    WorkspaceFile,
    /// The single window temporarily sets a label; it only exists in the current window’s projection and is not persisted to the workspace snapshot.
    Preferences,
    Extension(SharedString),
    Unsupported(SharedString),
}

impl WorkspaceTabKind {
    /// The unified identifier only exists as a temporary label within the current window. It cannot be dragged, grouped with other elements, renamed, or moved to another window.
    ///
    /// @author kongweiguang
    pub(crate) fn is_transient(&self) -> bool {
        matches!(self, Self::SftpWorkbench | Self::Preferences)
    }
}

/// The automatic scrolling task is bound to a real drag source. It will stop the unique timing loop when the source becomes invalid, the dragging stops, or the window becomes blurred.
///
/// @author kongweiguang
#[derive(Clone, Debug, Eq, PartialEq)]
enum WorkspaceTabDragSource {
    Tab(TabId),
    Group(String),
}

/// Use the Tab key to drag and drop the item in the desired position. The insertion direction is determined based on the boundaries of the target area. The controller then verifies this position using the stable ID for confirmation.
///
/// @author kongweiguang
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TabDropPlacement {
    Before,
    After,
}

/// The file tag menu only indicates immediate UI intentions. The target of the operation is always the stable TabId captured when the menu is opened.
///
/// @author kongweiguang
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum WorkspaceFileTabAction {
    CopyFullPath,
    Reload,
}

/// The tag component only describes the user's intentions; the Root validation is passed, and the actual workspace is modified through WorkspaceService.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WorkspaceTabEvent {
    FileAction {
        tab_id: TabId,
        action: WorkspaceFileTabAction,
    },
    Activate(TabId),
    /// The terminal’s label identity remains fixed during right-click operations. The window’s role is determined by the “Root” entity.
    TransferWindow(TabId),
    Close(TabId),
    CloseBatch(WorkspaceCloseBatchIntent),
    Reorder {
        tab_id: TabId,
        target_index: usize,
    },
    DropOnTab {
        tab_id: TabId,
        target_tab_id: TabId,
        placement: TabDropPlacement,
    },
    MoveToUngroupedEnd(TabId),
    MoveWithinGroup {
        tab_id: TabId,
        group_id: String,
        direction: GroupTabMoveDirection,
    },
    MoveToGroup {
        tab_id: TabId,
        group_id: Option<String>,
    },
    CreateGroupForTab {
        tab_id: TabId,
        title: String,
    },
    RenameTab {
        tab_id: TabId,
        title: String,
    },
    RenameGroup {
        group_id: String,
        title: String,
    },
    SetGroupColor {
        group_id: String,
        color: Option<WorkspaceTabGroupColor>,
    },
    SetGroupCollapsed {
        group_id: String,
        collapsed: bool,
    },
    MoveGroup {
        group_id: String,
        before_group_id: Option<String>,
    },
    MoveGroupStep {
        group_id: String,
        direction: GroupTabMoveDirection,
    },
    DropGroupOnTab {
        group_id: String,
        target_tab_id: TabId,
        placement: TabDropPlacement,
    },
    Ungroup(String),
}

/// Single-label confirmation captures the original focus before the popover opens, and then only confirms or cancels the same request ticket.
///
/// @author kongweiguang
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum WorkspaceTabCloseConfirmationFocusPhase {
    Requested,
    Confirmed,
    Cancelled,
}

/// Close confirmation binds focus capture to either one tab or the batch's frozen target list.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum WorkspaceTabCloseConfirmationFocusTarget {
    Tab(TabId),
    Batch(WorkspaceCloseBatchIntent),
}

/// The synchronous callback hands over the confirmation lifecycle to Root, avoiding reliance on GPUI events to complete the distribution before the popover opens. The variable Window is used for real dialog gate operations.
pub(crate) type WorkspaceTabCloseConfirmationFocusHook = Rc<
    dyn Fn(
        WorkspaceTabCloseConfirmationFocusPhase,
        &WorkspaceTabCloseConfirmationFocusTarget,
        u64,
        &mut Window,
        &mut Context<WorkspaceTabs>,
    ),
>;

/// Close the confirmation dialog box by checking the “No further notifications” checkbox. The permission check is performed on read-only independent preference entities, and writing operations are carried out after confirming the end of the borrow period. This prevents reentrancy of Root or tag entities.
///
/// @author kongweiguang
#[derive(Clone)]
pub(crate) struct WorkspaceTabCloseConfirmationPreferenceHook {
    pub(crate) can_disable: Rc<dyn Fn(&gpui_kit::App) -> bool>,
    pub(crate) disable: Rc<dyn Fn(&mut gpui_kit::App)>,
}

/// The current generation-based status of confirmation for closing the screen; binding the request
/// generation, focus target, and the "no further prompts" option ensures that confirmations,
/// cancellations, or external closures are processed at most once, preventing any deadlocks in the
/// gate system.
///
/// @author kongweiguang
#[derive(Clone, Debug, Eq, PartialEq)]
struct ActiveCloseConfirmation {
    request_id: u64,
    target: Option<WorkspaceTabCloseConfirmationFocusTarget>,
    dont_ask_again: bool,
}

/// Add window-level temporary tags for projection; when activated, it occupies the selected state without overwriting the persistent snapshot. Duplicate IDs are ignored directly.
///
/// @author kongweiguang
fn append_transient_tab_projection(
    projections: &mut Vec<WorkspaceTabProjection>,
    tab_id: &TabId,
    title: SharedString,
    kind: WorkspaceTabKind,
    active: bool,
) -> bool {
    if projections.iter().any(|tab| &tab.id == tab_id) {
        return false;
    }
    if active {
        for tab in projections.iter_mut() {
            tab.active = false;
        }
    }
    projections.push(WorkspaceTabProjection {
        id: tab_id.clone(),
        title,
        group_id: None,
        active,
        kind,
        layout: None,
    });
    true
}

/// The shared SFTP workspace is only visible in the current window. When activated, it must occupy the selected state exclusively and cannot overwrite the persistent snapshot.
///
/// @author kongweiguang
pub(crate) fn append_shared_sftp_workbench_projection(
    projections: &mut Vec<WorkspaceTabProjection>,
    tab_id: &TabId,
    active: bool,
) -> bool {
    append_transient_tab_projection(
        projections,
        tab_id,
        crate::locale::text("SFTP 工作台", "SFTP Workbench"),
        WorkspaceTabKind::SftpWorkbench,
        active,
    )
}

/// The settings page is displayed as a singleton temporary label of the current window. When activated, it occupies the selected state permanently, but does not persist to the workspace snapshot.
///
/// @author kongweiguang
pub(crate) fn append_preferences_tab_projection(
    projections: &mut Vec<WorkspaceTabProjection>,
    tab_id: &TabId,
    active: bool,
) -> bool {
    append_transient_tab_projection(
        projections,
        tab_id,
        crate::locale::text("设置", "Settings"),
        WorkspaceTabKind::Preferences,
        active,
    )
}

/// Batch deletion can involve multiple temporary tabs at the window level. However, only permanent
/// tabs are considered for deletion. Temporary tabs cannot be designated as anchors for ToRight,
/// Others, GroupOthers, or OutsideGroup categories, nor can they be assigned to Group or
/// GroupOthers categories. The system accurately identifies the temporary tabs that are affected by
/// this deletion process, and returns a list of those deleted temporary tabs in their original
/// order.
///
/// @author kongweiguang
pub(crate) fn partition_transient_tabs_close_batch(
    intent: &WorkspaceCloseBatchIntent,
    transient_ids: &[&TabId],
) -> Option<(Vec<TabId>, WorkspaceCloseBatchIntent)> {
    if transient_ids.is_empty() {
        return Some((Vec::new(), intent.clone()));
    }
    let is_transient_id = |candidate: &TabId| transient_ids.contains(&candidate);
    let invalid_anchor = match intent {
        WorkspaceCloseBatchIntent::Group { .. } => false,
        WorkspaceCloseBatchIntent::ToRight { anchor_tab_id, .. } => is_transient_id(anchor_tab_id),
        WorkspaceCloseBatchIntent::Others { keep_tab_id, .. }
        | WorkspaceCloseBatchIntent::GroupOthers { keep_tab_id, .. } => {
            is_transient_id(keep_tab_id)
        }
        WorkspaceCloseBatchIntent::OutsideGroup { keep_tab_ids, .. } => {
            keep_tab_ids.iter().any(is_transient_id)
        }
    };
    let mut removed_transient_ids = Vec::new();
    for tab_id in intent.tab_ids() {
        if is_transient_id(tab_id) && !removed_transient_ids.contains(tab_id) {
            removed_transient_ids.push(tab_id.clone());
        }
    }
    if invalid_anchor
        || (!removed_transient_ids.is_empty()
            && matches!(
                intent,
                WorkspaceCloseBatchIntent::Group { .. }
                    | WorkspaceCloseBatchIntent::GroupOthers { .. }
            ))
    {
        return None;
    }
    if removed_transient_ids.is_empty() {
        return Some((Vec::new(), intent.clone()));
    }

    let remaining = intent
        .tab_ids()
        .iter()
        .filter(|tab_id| !is_transient_id(tab_id))
        .cloned()
        .collect::<Vec<_>>();
    let filtered = match intent {
        WorkspaceCloseBatchIntent::Group { group_id, .. } => WorkspaceCloseBatchIntent::Group {
            group_id: group_id.clone(),
            tab_ids: remaining,
        },
        WorkspaceCloseBatchIntent::ToRight { anchor_tab_id, .. } => {
            WorkspaceCloseBatchIntent::ToRight {
                anchor_tab_id: anchor_tab_id.clone(),
                tab_ids: remaining,
            }
        }
        WorkspaceCloseBatchIntent::Others { keep_tab_id, .. } => {
            WorkspaceCloseBatchIntent::Others {
                keep_tab_id: keep_tab_id.clone(),
                tab_ids: remaining,
            }
        }
        WorkspaceCloseBatchIntent::GroupOthers {
            group_id,
            keep_tab_id,
            ..
        } => WorkspaceCloseBatchIntent::GroupOthers {
            group_id: group_id.clone(),
            keep_tab_id: keep_tab_id.clone(),
            tab_ids: remaining,
        },
        WorkspaceCloseBatchIntent::OutsideGroup {
            group_id,
            keep_tab_ids,
            ..
        } => WorkspaceCloseBatchIntent::OutsideGroup {
            group_id: group_id.clone(),
            keep_tab_ids: keep_tab_ids.clone(),
            tab_ids: remaining,
        },
    };
    Some((removed_transient_ids, filtered))
}

/// The event targets that require processing by the Root temporary view should be identified properly, to prevent reducers from falsely reporting successes or failures that aren’t actually relevant.
///
/// @author kongweiguang
pub(crate) fn workspace_tab_event_targets(event: &WorkspaceTabEvent, tab_id: &TabId) -> bool {
    match event {
        WorkspaceTabEvent::FileAction { tab_id: target, .. }
        | WorkspaceTabEvent::Activate(target)
        | WorkspaceTabEvent::TransferWindow(target)
        | WorkspaceTabEvent::Close(target)
        | WorkspaceTabEvent::Reorder { tab_id: target, .. }
        | WorkspaceTabEvent::MoveWithinGroup { tab_id: target, .. }
        | WorkspaceTabEvent::MoveToGroup { tab_id: target, .. }
        | WorkspaceTabEvent::MoveToUngroupedEnd(target)
        | WorkspaceTabEvent::CreateGroupForTab { tab_id: target, .. }
        | WorkspaceTabEvent::RenameTab { tab_id: target, .. } => target == tab_id,
        WorkspaceTabEvent::DropOnTab {
            tab_id: source,
            target_tab_id,
            ..
        } => source == tab_id || target_tab_id == tab_id,
        WorkspaceTabEvent::CloseBatch(intent) => {
            intent.tab_ids().contains(tab_id)
                || match intent {
                    WorkspaceCloseBatchIntent::ToRight { anchor_tab_id, .. } => {
                        anchor_tab_id == tab_id
                    }
                    WorkspaceCloseBatchIntent::Others { keep_tab_id, .. }
                    | WorkspaceCloseBatchIntent::GroupOthers { keep_tab_id, .. } => {
                        keep_tab_id == tab_id
                    }
                    WorkspaceCloseBatchIntent::OutsideGroup { keep_tab_ids, .. } => {
                        keep_tab_ids.contains(tab_id)
                    }
                    WorkspaceCloseBatchIntent::Group { .. } => false,
                }
        }
        WorkspaceTabEvent::DropGroupOnTab { target_tab_id, .. } => target_tab_id == tab_id,
        WorkspaceTabEvent::RenameGroup { .. }
        | WorkspaceTabEvent::SetGroupColor { .. }
        | WorkspaceTabEvent::SetGroupCollapsed { .. }
        | WorkspaceTabEvent::MoveGroup { .. }
        | WorkspaceTabEvent::MoveGroupStep { .. }
        | WorkspaceTabEvent::Ungroup(_) => false,
    }
}

/// The intention to create a new terminal is handled separately from the workspace reducer events. The Root can first review the navigation snapshot before admitting resources for creation.
///
/// @author kongweiguang
#[derive(Clone, Debug, PartialEq)]
pub enum WorkspaceTabsCreateEvent {
    Local,
    Target(WorkspaceTargetRef),
}

/// Only generate path-related events for file labels, to prevent terminals or unknown labels from being used as targets for files.
///
/// @author kongweiguang
pub(super) fn workspace_file_context_action_events(
    kind: &WorkspaceTabKind,
    tab_id: &TabId,
) -> Vec<WorkspaceTabEvent> {
    if !matches!(kind, WorkspaceTabKind::WorkspaceFile) {
        return Vec::new();
    }

    [
        WorkspaceFileTabAction::CopyFullPath,
        WorkspaceFileTabAction::Reload,
    ]
    .into_iter()
    .map(|action| WorkspaceTabEvent::FileAction {
        tab_id: tab_id.clone(),
        action,
    })
    .collect()
}

/// The menu within the group only indicates adjacent movement directions. It does not contain array indices that may become invalid due to dragging or asynchronous updates.
///
/// @author kongweiguang
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum GroupTabMoveDirection {
    Earlier,
    Later,
}

/// Batchly disable the target snapshot when the user clicks. Asynchronous confirmation and retries will not expand the scope of the issue.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum WorkspaceCloseBatchIntent {
    Group {
        group_id: String,
        tab_ids: Vec<TabId>,
    },
    ToRight {
        anchor_tab_id: TabId,
        tab_ids: Vec<TabId>,
    },
    Others {
        keep_tab_id: TabId,
        tab_ids: Vec<TabId>,
    },
    GroupOthers {
        group_id: String,
        keep_tab_id: TabId,
        tab_ids: Vec<TabId>,
    },
    OutsideGroup {
        group_id: String,
        keep_tab_ids: Vec<TabId>,
        tab_ids: Vec<TabId>,
    },
}

impl WorkspaceCloseBatchIntent {
    /// Return the original target snapshots carried by the event. The controller will only perform the closure based on these IDs individually.
    ///
    /// @author kongweiguang
    pub fn tab_ids(&self) -> &[TabId] {
        match self {
            Self::Group { tab_ids, .. }
            | Self::ToRight { tab_ids, .. }
            | Self::Others { tab_ids, .. }
            | Self::GroupOthers { tab_ids, .. }
            | Self::OutsideGroup { tab_ids, .. } => tab_ids,
        }
    }
}

/// The Tag View only saves the read-only projections and temporary forms of the Root node. It does not copy the active tab or persist the business state.
pub struct WorkspaceTabs {
    projection: Vec<WorkspaceTabProjection>,
    /// It only provides temporary prompts for the background tabs in this window, without persisting in the workspace.
    attention_tabs: HashSet<TabId>,
    groups: Vec<WorkspaceTabGroupProjection>,
    host_navigation: Option<Entity<HostNavigation>>,
    create_target_picker_open: bool,
    create_target_query: String,
    create_target_search_input: Option<Entity<InputState>>,
    create_target_search_subscription: Option<Subscription>,
    show_tab_numbers: bool,
    name_input: Option<Entity<InputState>>,
    name_subscription: Option<Subscription>,
    name_key_subscription: Option<Subscription>,
    name_key_snapshot: Rc<Cell<Option<WorkspaceNameEditKeySnapshot>>>,
    name_error: Option<SharedString>,
    name_edit_target: Option<WorkspaceNameEditTarget>,
    name_edit_generation: u64,
    confirm_terminal_close: bool,
    /// The menu only consumes the window's role, without attempting to infer the ownership of the active workspace.
    secondary_window: bool,
    active_close_confirmation: Option<ActiveCloseConfirmation>,
    close_confirmation_generation: u64,
    close_confirmation_focus_hook: Option<WorkspaceTabCloseConfirmationFocusHook>,
    close_confirmation_preference_hook: Option<WorkspaceTabCloseConfirmationPreferenceHook>,
    /// The handle of the stable focus corresponds one-to-one with the TabId. Repainting and rearrangement will not shift the keyboard focus to another session.
    tab_focus_handles: HashMap<TabId, gpui_kit::FocusHandle>,
    /// The fold button for the group head uses the stable focus handle bound to the group ID, ensuring that the entire group head capsule natively supports keyboard focus and Enter/Space key combinations.
    group_focus_handles: HashMap<String, gpui_kit::FocusHandle>,
    /// The focus of keyboard navigation is independent of the currently active tab. This only affects the roving tab position, and no events related to business switching are triggered.
    roving_focus_tab_id: Option<TabId>,
    /// Used to ensure that the dividing lines around the hovered labels match the background color of the current panel.
    hovered_tab_id: Option<TabId>,
    /// Only one edge scrolling task is retained for the same drag operation. When the source is changed/canceled, the handle is discarded and the generation is incremented.
    drag_scroll_task: Option<Task<()>>,
    drag_scroll_generation: u64,
    drag_scroll_source: Option<WorkspaceTabDragSource>,
    scroll_handle: ScrollHandle,
    show_tab_picker: bool,
    tab_reveal_generation: u64,
    pending_tab_reveal: Option<PendingTabReveal>,
}

/// Bind explicit visibility requests for active items or keyboard focus to the stable TabId, generation, and initial offset.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum TabRevealReason {
    ActiveSelection,
    KeyboardFocus,
}

/// The explicit visible requests are bound to their targets, reasons, and initial offsets. Late callbacks cannot override the newly selected settings or user-defined configurations.
#[derive(Clone)]
struct PendingTabReveal {
    tab_id: TabId,
    generation: u64,
    expected_offset: Point<Pixels>,
    reason: TabRevealReason,
}

/// Use a common draft editing group and tags to avoid leaving multiple invisible input entities after switching between different operations.
#[derive(Clone, Debug, Eq, PartialEq)]
enum WorkspaceNameEditTarget {
    CreateGroup { tab_id: TabId },
    RenameTab { tab_id: TabId },
    RenameGroup { group_id: String },
}

/// The editing shortcuts only capture the combination state before processing the input data. This prevents the IME from clearing the markers prematurely, thereby avoiding accidental execution of document-related actions.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct WorkspaceNameEditKeySnapshot {
    generation: u64,
    action: WorkspaceNameEditKeyAction,
    was_composing: bool,
}

/// Single-line renaming only interprets Enter/Escape as save/cancel, while other keys are still fully handled by the input component.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum WorkspaceNameEditKeyAction {
    Submit,
    Cancel,
}

/// Map the key names received by the key listener to specific editing actions. This does not affect the button pressing behavior of the input components.
///
/// @author kongweiguang
fn workspace_name_edit_key_action(key: &str) -> Option<WorkspaceNameEditKeyAction> {
    match key.to_ascii_lowercase().as_str() {
        "enter" => Some(WorkspaceNameEditKeyAction::Submit),
        "escape" => Some(WorkspaceNameEditKeyAction::Cancel),
        _ => None,
    }
}

/// Record the combined state of focus inputs before the global action is dispatched. The interceptor only monitors these inputs, without consuming them.
///
/// @author kongweiguang
fn capture_workspace_name_edit_key(
    snapshot: &Cell<Option<WorkspaceNameEditKeySnapshot>>,
    generation: u64,
    key: &str,
    input_is_focused: bool,
    was_composing: bool,
) {
    let Some(action) = workspace_name_edit_key_action(key) else {
        snapshot.set(None);
        return;
    };
    snapshot.set(input_is_focused.then_some(WorkspaceNameEditKeySnapshot {
        generation,
        action,
        was_composing,
    }));
}

/// Only those in the same generation who are not in a combined state can end name editing by pressing Enter/Escape.
///
/// @author kongweiguang
fn take_workspace_name_edit_key_action(
    snapshot: &Cell<Option<WorkspaceNameEditKeySnapshot>>,
    generation: u64,
    key: &str,
) -> Option<WorkspaceNameEditKeyAction> {
    let captured = snapshot.take()?;
    let action = workspace_name_edit_key_action(key)?;
    (captured.generation == generation && captured.action == action && !captured.was_composing)
        .then_some(action)
}

/// Bind the edited target with the validated name, so that changes during editing are not transferred to another tag. This helps prevent issues when projections are refreshed.
///
/// @author kongweiguang
fn workspace_name_edit_event(target: WorkspaceNameEditTarget, title: String) -> WorkspaceTabEvent {
    match target {
        WorkspaceNameEditTarget::CreateGroup { tab_id } => {
            WorkspaceTabEvent::CreateGroupForTab { tab_id, title }
        }
        WorkspaceNameEditTarget::RenameTab { tab_id } => {
            WorkspaceTabEvent::RenameTab { tab_id, title }
        }
        WorkspaceNameEditTarget::RenameGroup { group_id } => {
            WorkspaceTabEvent::RenameGroup { group_id, title }
        }
    }
}

/// Bind both ends of the drag-and-drop operation to the stable identity at the time of capture, thereby avoiding issues caused by changes in projection order or incorrect use of old array indices to determine the target.
///
/// @author kongweiguang
fn tab_drop_event(
    tab_id: TabId,
    target_tab_id: TabId,
    placement: TabDropPlacement,
) -> WorkspaceTabEvent {
    WorkspaceTabEvent::DropOnTab {
        tab_id,
        target_tab_id,
        placement,
    }
}

/// The trailing blank characters only carry the source identity, thereby preventing temporary tags
/// from being mistaken for permanent storage points or being saved twice. Expired projections or
/// temporary tags are silently ignored; only the source identity is carried, ensuring that
/// temporary tags cannot become permanent storage points.
///
/// @author kongweiguang
pub(super) fn trailing_tab_drop_event(
    tab_id: &TabId,
    projection: &[WorkspaceTabProjection],
) -> Option<WorkspaceTabEvent> {
    if !projection
        .iter()
        .any(|tab| &tab.id == tab_id && !tab.kind.is_transient())
    {
        return None;
    }
    if projection
        .last()
        .is_some_and(|last| &last.id == tab_id && last.group_id.is_none())
    {
        return None;
    }
    Some(WorkspaceTabEvent::MoveToUngroupedEnd(tab_id.clone()))
}

/// Map the pointer to the first half of the target tag’s range. The left and right boundaries of this range are determined by the actual bounds of that frame.
///
/// @author kongweiguang
pub(super) fn tab_drop_placement(
    position: Point<Pixels>,
    bounds: Bounds<Pixels>,
) -> TabDropPlacement {
    if position.x < bounds.left() + bounds.size.width / 2. {
        TabDropPlacement::Before
    } else {
        TabDropPlacement::After
    }
}

/// When dragging an item from one group to another, it should be translated as `DropGroupOnTab`.
/// The left half of the item should be placed in front of the member at the head of the target
/// group, while the right half should be placed behind the last member of the target group. This
/// prevents any unexpected position changes or rejects due to crossing ungrouped labels or
/// encountering empty groups during the dragging process.
///
/// @author kongweiguang
pub(super) fn group_header_drop_event(
    dragged_group_id: &str,
    target_group_id: &str,
    target_first_tab_id: Option<&TabId>,
    target_last_tab_id: Option<&TabId>,
    placement: TabDropPlacement,
) -> Option<WorkspaceTabEvent> {
    if dragged_group_id == target_group_id {
        return None;
    }
    let target_tab_id = match placement {
        TabDropPlacement::Before => target_first_tab_id?,
        TabDropPlacement::After => target_last_tab_id?,
    };
    Some(WorkspaceTabEvent::DropGroupOnTab {
        group_id: dragged_group_id.to_owned(),
        target_tab_id: target_tab_id.clone(),
        placement,
    })
}

/// The keyboard direction keys only change the focus of the cursor. Enter or Space keys are still used to activate the current target, as determined by the corresponding label events.
///
/// @author kongweiguang
pub(super) fn workspace_tab_keyboard_target_index(
    ordered_tab_ids: &[TabId],
    current_tab_id: &TabId,
    key: &str,
) -> Option<usize> {
    if ordered_tab_ids.is_empty() {
        return None;
    }
    let current = ordered_tab_ids
        .iter()
        .position(|tab_id| tab_id == current_tab_id)?;
    match key.to_ascii_lowercase().as_str() {
        "left" | "arrowleft" => Some(if current == 0 {
            ordered_tab_ids.len() - 1
        } else {
            current - 1
        }),
        "right" | "arrowright" => Some((current + 1) % ordered_tab_ids.len()),
        "home" => Some(0),
        "end" => Some(ordered_tab_ids.len() - 1),
        _ => None,
    }
}

/// Move the pointer along both sides of the scroll viewport, advancing the offset based on the
/// distance between the pointer and the viewport. The movement is limited to a certain distance at
/// each step; the advancement stops when the pointer leaves the viewport, the dragging ends, or the
/// window becomes blurred.
///
/// @author kongweiguang
pub(super) fn next_tab_drag_scroll_offset(
    pointer: Point<Pixels>,
    viewport: Bounds<Pixels>,
    current_offset: Point<Pixels>,
    max_offset: Point<Pixels>,
) -> Option<Point<Pixels>> {
    const EDGE_ZONE: f32 = 28.;
    const MAX_STEP: f32 = 8.;

    if !viewport.contains(&pointer) {
        return None;
    }
    let pointer_x = pointer.x;
    let distance_from_left = (pointer_x - viewport.left()).as_f32();
    let distance_from_right = (viewport.right() - pointer_x).as_f32();
    let mut next = current_offset;
    if (0.0..EDGE_ZONE).contains(&distance_from_left) {
        let proximity = 1.0 - distance_from_left / EDGE_ZONE;
        next.x += px(MAX_STEP * proximity);
    } else if (0.0..EDGE_ZONE).contains(&distance_from_right) {
        let proximity = 1.0 - distance_from_right / EDGE_ZONE;
        next.x -= px(MAX_STEP * proximity);
    } else {
        return None;
    }

    next.x = next.x.clamp(-max_offset.x, px(0.));
    (next != current_offset).then_some(next)
}

/// Calculate the horizontal offset at which the active tab becomes visible, based on actual
/// measurements of labels and viewport boundaries. Avoid guessing the width of groups or scrolling
/// to the end. The bounds of each label are obtained through the GPUI prepaint callback for that
/// row, thereby ensuring that ScrollHandle only measures the outer wrapper without affecting other
/// elements.
///
/// @author kongweiguang
fn minimal_active_tab_reveal_offset(
    current_offset: Point<Pixels>,
    viewport: Bounds<Pixels>,
    tab: Bounds<Pixels>,
) -> Point<Pixels> {
    let delta = if tab.size.width > viewport.size.width || tab.left() < viewport.left() {
        viewport.left() - tab.left()
    } else if tab.right() > viewport.right() {
        viewport.right() - tab.right()
    } else {
        px(0.)
    };
    gpui_kit::point(current_offset.x + delta, current_offset.y)
}

/// Topological or active identity changes can render old prepaint measurements ineffective. Only
/// when the active TabId changes does an active item reveal occur. Updates to metadata such as
/// titles within the same topology will increment the generation number and retain valid requests,
/// allowing new frames to re-measure the status, while old callbacks become invalid.
///
/// @author kongweiguang
fn reconcile_active_tab_reveal_projection(
    current_projection: &[WorkspaceTabProjection],
    next_projection: &[WorkspaceTabProjection],
    generation: &mut u64,
    pending: &mut Option<PendingTabReveal>,
    expected_offset: Point<Pixels>,
) {
    if current_projection == next_projection {
        return;
    }

    let same_tab_topology = current_projection.len() == next_projection.len()
        && current_projection
            .iter()
            .zip(next_projection)
            .all(|(current, next)| {
                current.id == next.id
                    && current.group_id == next.group_id
                    && current.active == next.active
            });
    if same_tab_topology {
        if let Some(pending) = pending.as_mut() {
            *generation = (*generation).wrapping_add(1);
            pending.generation = *generation;
        }
        return;
    }

    let previous_active = current_projection
        .iter()
        .find(|tab| tab.active)
        .map(|tab| &tab.id);
    let next_active = next_projection
        .iter()
        .find(|tab| tab.active)
        .map(|tab| &tab.id);

    invalidate_tab_reveal(generation, pending);
    if previous_active != next_active {
        *pending = next_active.map(|tab_id| PendingTabReveal {
            tab_id: tab_id.clone(),
            generation: *generation,
            expected_offset,
            reason: TabRevealReason::ActiveSelection,
        });
    }
}

/// Group-based topology changes may result in the movement or hiding of tag rows. Therefore, it’s
/// necessary to remove old measurements and avoid generating new automatic scrolling requests. The
/// caller should update the group projections first, then update the tag projections, so that
/// changes to the active status within the same batch are reflected in the creation of new
/// requests.
///
/// @author kongweiguang
fn invalidate_tab_reveal_for_group_change(
    current_groups: &[WorkspaceTabGroupProjection],
    next_groups: &[WorkspaceTabGroupProjection],
    generation: &mut u64,
    pending: &mut Option<PendingTabReveal>,
) {
    if current_groups != next_groups {
        invalidate_tab_reveal(generation, pending);
    }
}

/// Incremental measurement generation and discarding of requests; the late callback must also match the stable TabId with this generation.
///
/// @author kongweiguang
fn invalidate_tab_reveal(generation: &mut u64, pending: &mut Option<PendingTabReveal>) {
    *generation = (*generation).wrapping_add(1);
    *pending = None;
}

impl EventEmitter<WorkspaceTabEvent> for WorkspaceTabs {}

impl EventEmitter<WorkspaceTabsCreateEvent> for WorkspaceTabs {}

mod render;

impl WorkspaceTabs {
    /// The initial view does not rely on window-based construction of control elements. This prevents the need for a second assembly path in the Root’s constructor.
    ///
    /// @author kongweiguang
    pub fn new(projection: Vec<WorkspaceTabProjection>) -> Self {
        Self {
            projection,
            attention_tabs: HashSet::new(),
            groups: Vec::new(),
            host_navigation: None,
            create_target_picker_open: false,
            create_target_query: String::new(),
            create_target_search_input: None,
            create_target_search_subscription: None,
            show_tab_numbers: false,
            name_input: None,
            name_subscription: None,
            name_key_subscription: None,
            name_key_snapshot: Rc::new(Cell::new(None)),
            name_error: None,
            name_edit_target: None,
            name_edit_generation: 0,
            confirm_terminal_close: true,
            secondary_window: false,
            active_close_confirmation: None,
            close_confirmation_generation: 0,
            close_confirmation_focus_hook: None,
            close_confirmation_preference_hook: None,
            tab_focus_handles: HashMap::new(),
            group_focus_handles: HashMap::new(),
            roving_focus_tab_id: None,
            hovered_tab_id: None,
            drag_scroll_task: None,
            drag_scroll_generation: 0,
            drag_scroll_source: None,
            scroll_handle: ScrollHandle::new(),
            show_tab_picker: false,
            tab_reveal_generation: 0,
            pending_tab_reveal: None,
        }
    }

    /// The role of these components is set during the creation process by the Root. This ensures that the right-click actions only refer to the actual target of this window.
    ///
    /// @author kongweiguang
    pub(crate) fn set_secondary_window(&mut self, secondary: bool) {
        self.secondary_window = secondary;
    }

    /// The tag projections come from the controller. Any real topology changes will first cause the old measurements to become invalid. Only when the active ID changes does a reveal operation need to be performed.
    ///
    /// @author kongweiguang
    pub fn set_projection(
        &mut self,
        projection: Vec<WorkspaceTabProjection>,
        cx: &mut Context<Self>,
    ) {
        reconcile_active_tab_reveal_projection(
            &self.projection,
            &projection,
            &mut self.tab_reveal_generation,
            &mut self.pending_tab_reveal,
            self.scroll_handle.offset(),
        );
        self.attention_tabs
            .retain(|id| projection.iter().any(|tab| &tab.id == id && !tab.active));
        self.projection = projection;
        cx.notify();
    }

    /// Only those tags that actually exist and are not selected will be highlighted in the background. Duplicate signals will be merged. Tags that are activated or disabled will be cleared during projection updates.
    ///
    /// @author kongweiguang
    pub(crate) fn mark_background_attention(&mut self, tab_id: &TabId, cx: &mut Context<Self>) {
        if self
            .projection
            .iter()
            .any(|tab| &tab.id == tab_id && !tab.active)
            && self.attention_tabs.insert(tab_id.clone())
        {
            cx.notify();
        }
    }

    /// Using the complete set of controllers to refresh the empty groups and their titles. Any actual changes to the groups will cause the old label bounds measurements to become invalid.
    ///
    /// @author kongweiguang
    pub fn set_groups(&mut self, groups: Vec<WorkspaceTabGroupProjection>, cx: &mut Context<Self>) {
        invalidate_tab_reveal_for_group_change(
            &self.groups,
            &groups,
            &mut self.tab_reveal_generation,
            &mut self.pending_tab_reveal,
        );
        self.groups = groups;
        cx.notify();
    }

    /// Only requests the same real boundary measurements when the user explicitly moves the focus using the keyboard. Regular repaints do not change the user’s scrolling position.
    ///
    /// @author kongweiguang
    fn request_keyboard_tab_reveal(&mut self, tab_id: TabId) {
        invalidate_tab_reveal(
            &mut self.tab_reveal_generation,
            &mut self.pending_tab_reveal,
        );
        self.pending_tab_reveal = Some(PendingTabReveal {
            tab_id,
            generation: self.tab_reveal_generation,
            expected_offset: self.scroll_handle.offset(),
            reason: TabRevealReason::KeyboardFocus,
        });
    }

    /// When creating a menu, read the same host navigation snapshot at the time of opening, to avoid UI duplication of host directories or using expired targets.
    ///
    /// @author kongweiguang
    pub fn set_host_navigation(
        &mut self,
        host_navigation: Option<Entity<HostNavigation>>,
        cx: &mut Context<Self>,
    ) {
        self.host_navigation = host_navigation;
        cx.notify();
    }

    /// Delay creating a persistent search input to prevent losing focus, IME state, or filtering content during the repaint of the tag bar.
    ///
    /// @author kongweiguang
    pub(super) fn ensure_create_target_search_input(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Entity<InputState> {
        if let Some(input) = self.create_target_search_input.as_ref() {
            return input.clone();
        }
        let input = cx.new(|cx| {
            InputState::new(window, cx).placeholder(crate::locale::text(
                "搜索名称、地址、协议或分组",
                "Search names, addresses, protocols, or groups",
            ))
        });
        self.create_target_search_subscription =
            Some(cx.subscribe(&input, |tabs, input, event: &InputEvent, cx| {
                if matches!(event, InputEvent::Change) {
                    tabs.create_target_query = input.read(cx).value().to_string();
                    cx.notify();
                }
            }));
        self.create_target_search_input = Some(input.clone());
        input
    }

    /// The controlled state of the right-click popover is managed by the tag bar owner. When the
    /// popover is closed and the old query is cleared, it always starts from the complete directory
    /// upon reopening. The focus is transferred uniformly by the popover when it is turned on or
    /// off, preventing the search box from being focused before the keyboard is opened, which could
    /// cause the baseline of the return trigger to be lost.
    ///
    /// @author kongweiguang
    pub(super) fn set_create_target_picker_open(
        &mut self,
        open: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.create_target_picker_open == open {
            return;
        }
        self.create_target_picker_open = open;
        self.create_target_query.clear();
        let input = if open {
            Some(self.ensure_create_target_search_input(window, cx))
        } else {
            self.create_target_search_input.clone()
        };
        if let Some(input) = input {
            input.update(cx, |input, cx| {
                input.set_value(String::new(), window, cx);
            });
        }
        cx.notify();
    }

    /// Root needs to recognize this modal input panel, so as to prevent the search key from being used as a global shortcut and going to the background terminal.
    ///
    /// @author kongweiguang
    pub(crate) fn is_create_target_picker_open(&self) -> bool {
        self.create_target_picker_open
    }

    /// The preferences for snapshots originating from the Root have been disabled; the view itself no longer reads the configuration repository.
    pub fn set_confirm_terminal_close(&mut self, enabled: bool, cx: &mut Context<Self>) {
        if self.confirm_terminal_close != enabled {
            self.confirm_terminal_close = enabled;
            cx.notify();
        }
    }

    /// Root provides a synchronization confirmation callback. It captures the state before the popover opens, and only updates the status of the same request during confirmation/cancel operations.
    ///
    /// @author kongweiguang
    pub(crate) fn set_close_confirmation_focus_hook(
        &mut self,
        hook: Option<WorkspaceTabCloseConfirmationFocusHook>,
        cx: &mut Context<Self>,
    ) {
        self.close_confirmation_focus_hook = hook;
        cx.notify();
    }

    /// The Root injects the "no further prompts when closed" preference hook; the pop-up window is persisted to disk through a single writer, without bypassing the CAS or read-only gate.
    ///
    /// @author kongweiguang
    pub(crate) fn set_close_confirmation_preference_hook(
        &mut self,
        hook: Option<WorkspaceTabCloseConfirmationPreferenceHook>,
        cx: &mut Context<Self>,
    ) {
        self.close_confirmation_preference_hook = hook;
        cx.notify();
    }

    /// The theme settings only control the display, and do not affect the tab order, shortcut keys, or persistent snapshots.
    pub fn set_show_tab_numbers(&mut self, enabled: bool, cx: &mut Context<Self>) {
        if self.show_tab_numbers != enabled {
            self.show_tab_numbers = enabled;
            cx.notify();
        }
    }

    /// Sort the consecutive tags within the same group together in a sequential manner using
    /// Chrome/Edge. Tags that are not grouped together will be arranged in their original order.
    /// Any empty groups that remain from previous sessions will be appended at the end, ensuring
    /// that those tags can still be used for cleaning purposes.
    ///
    /// @author kongweiguang
    fn grouped_indices(&self) -> Vec<(Option<String>, Vec<usize>)> {
        let mut sections: Vec<(Option<String>, Vec<usize>)> = Vec::new();
        for (index, tab) in self.projection.iter().enumerate() {
            match tab.group_id.as_ref() {
                Some(group_id) => {
                    if let Some((_, indices)) = sections
                        .iter_mut()
                        .find(|(existing, _)| existing.as_ref() == Some(group_id))
                    {
                        indices.push(index);
                    } else {
                        sections.push((Some(group_id.clone()), vec![index]));
                    }
                }
                None => {
                    if let Some((None, indices)) = sections.last_mut() {
                        indices.push(index);
                    } else {
                        sections.push((None, vec![index]));
                    }
                }
            }
        }
        let mut ordered_groups = self.groups.iter().collect::<Vec<_>>();
        ordered_groups.sort_by_key(|group| group.order);
        for group in ordered_groups {
            if !sections
                .iter()
                .any(|(existing, _)| existing.as_deref() == Some(group.id.as_str()))
            {
                sections.push((Some(group.id.clone()), Vec::new()));
            }
        }
        sections
    }

    /// Determining whether a grouped element can continue to move left or right within the top-level block sequence is based on the same logic as determined by the `MoveGroupStep` property of the controller.
    ///
    /// @author kongweiguang
    fn can_move_group_step(&self, group_id: &str) -> (bool, bool) {
        let mut blocks: Vec<Option<&str>> = Vec::new();
        for (section_group_id, indices) in self.grouped_indices() {
            match section_group_id {
                Some(id) if !indices.is_empty() => {
                    let group_ref = self
                        .groups
                        .iter()
                        .find(|group| group.id == id)
                        .map(|group| group.id.as_str());
                    if let Some(group_ref) = group_ref {
                        blocks.push(Some(group_ref));
                    }
                }
                None => {
                    for index in indices {
                        if !self.projection[index].kind.is_transient() {
                            blocks.push(None);
                        }
                    }
                }
                _ => {}
            }
        }
        let Some(position) = blocks.iter().position(|block| *block == Some(group_id)) else {
            return (false, false);
        };
        (position > 0, position + 1 < blocks.len())
    }

    /// The sequence numbers will be displayed alongside the sorted projections, thereby avoiding any confusion regarding the renumbering based on groups or visible areas. This ensures that quick navigation is not affected by such changes.
    fn display_title(&self, index: usize) -> SharedString {
        let title = &self.projection[index].title;
        if self.show_tab_numbers {
            SharedString::from(format!("{}  {}", index + 1, title))
        } else {
            title.clone()
        }
    }

    /// The color projection of the group members is adjusted to match that of the overflow list labels. This makes it easy for users to identify the members who are not visible on the screen, even when viewing from the dropdown menu.
    ///
    /// @author kongweiguang
    pub(super) fn tab_picker_entries_with_groups(
        &self,
    ) -> Vec<(
        TabId,
        SharedString,
        bool,
        Option<Option<WorkspaceTabGroupColor>>,
    )> {
        self.grouped_indices()
            .into_iter()
            .flat_map(|(_, indices)| indices)
            .map(|index| {
                let tab = &self.projection[index];
                let group_color = tab.group_id.as_deref().map(|group_id| {
                    self.groups
                        .iter()
                        .find(|group| group.id == group_id)
                        .and_then(|group| group.color.clone())
                });
                (
                    tab.id.clone(),
                    self.display_title(index),
                    tab.active,
                    group_color,
                )
            })
            .collect()
    }

    /// The edited target is obtained from the currently stable projection. Subsequent saves will be verified by the controller to ensure that the IDs remain valid. Temporary tags cannot be renamed.
    ///
    /// @author kongweiguang
    fn begin_tab_rename(&mut self, tab_id: TabId, window: &mut Window, cx: &mut Context<Self>) {
        let Some(tab) = self.projection.iter().find(|tab| tab.id == tab_id) else {
            self.name_error = Some(crate::locale::text(
                "标签已关闭，无法重命名。",
                "The tab is no longer available to rename.",
            ));
            cx.notify();
            return;
        };
        if tab.kind.is_transient() {
            return;
        }
        let title = tab.title.to_string();
        self.begin_name_edit(
            WorkspaceNameEditTarget::RenameTab { tab_id },
            title,
            crate::locale::text("标签名称", "Tab name"),
            window,
            cx,
        );
    }

    /// When renaming a group, only the selected group ID is used. Even if the projection changes during editing, only the original target will be updated.
    fn begin_group_rename(
        &mut self,
        group_id: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(title) = self
            .groups
            .iter()
            .find(|group| group.id == group_id)
            .map(|group| group.title.to_string())
        else {
            self.name_error = Some(crate::locale::text(
                "分组已不存在，无法重命名。",
                "The group no longer exists to rename.",
            ));
            cx.notify();
            return;
        };
        self.begin_name_edit(
            WorkspaceNameEditTarget::RenameGroup { group_id },
            title,
            crate::locale::text("分组名称", "Group name"),
            window,
            cx,
        );
    }

    /// The name input fixes the replacement of the 36px tag row, avoiding adding invisible forms below the clip area of the title bar. The keyboard observation is only bound to the input and editing of the generation for this focus.
    ///
    /// @author kongweiguang
    fn begin_name_edit(
        &mut self,
        target: WorkspaceNameEditTarget,
        initial: String,
        placeholder: SharedString,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.name_edit_generation = self.name_edit_generation.wrapping_add(1);
        let generation = self.name_edit_generation;
        self.name_subscription = None;
        self.name_key_subscription = None;
        self.name_key_snapshot.set(None);
        let input = cx.new(|cx| {
            InputState::new(window, cx)
                .default_value(initial)
                .placeholder(placeholder)
        });
        self.name_input = Some(input.clone());
        self.name_subscription = Some(cx.subscribe(&input, |tabs, _, event: &InputEvent, cx| {
            if matches!(event, InputEvent::Change) && tabs.name_error.take().is_some() {
                cx.notify();
            }
        }));
        self.name_edit_target = Some(target);
        self.name_error = None;

        let input_focus_handle = input.read(cx).presentation().focus_handle().clone();
        let input_for_key_snapshot = input.clone();
        let tabs_for_key_snapshot = cx.weak_entity();
        let key_snapshot = self.name_key_snapshot.clone();
        self.name_key_subscription = Some(cx.intercept_keystrokes(move |event, window, cx| {
            let focused = input_focus_handle.is_focused(window)
                && tabs_for_key_snapshot.upgrade().is_some_and(|tabs| {
                    let tabs = tabs.read(cx);
                    tabs.name_edit_generation == generation && tabs.name_edit_target.is_some()
                });
            let was_composing = focused && input_for_key_snapshot.read(cx).is_composing();
            capture_workspace_name_edit_key(
                &key_snapshot,
                generation,
                &event.keystroke.key,
                focused,
                was_composing,
            );
        }));
        cx.notify();

        let tabs_entity = cx.entity().clone();
        window.on_next_frame(move |window, app| {
            tabs_entity.update(app, |tabs, cx| {
                if tabs.name_edit_generation != generation || tabs.name_edit_target.is_none() {
                    return;
                }
                input.update(cx, |state, cx| state.focus(window, cx));
            });
        });
    }

    /// Name verification is performed before sending events. If it fails, both the focus and draft versions will be retained. However, the final confirmation of uniqueness and validity of the group ID will still be carried out by the controller.
    ///
    /// @author kongweiguang
    fn submit_name_edit(&mut self, cx: &mut Context<Self>) {
        let Some(input) = self.name_input.as_ref() else {
            return;
        };
        let title = input.read(cx).value().to_string();
        let Some(target) = self.name_edit_target.clone() else {
            return;
        };
        let validation = match &target {
            WorkspaceNameEditTarget::CreateGroup { .. } => {
                validate_group_title(&title, &self.groups, None)
            }
            WorkspaceNameEditTarget::RenameGroup { group_id } => {
                validate_group_title(&title, &self.groups, Some(group_id))
            }
            WorkspaceNameEditTarget::RenameTab { .. } => validate_workspace_title(&title),
        };
        let title = match validation {
            Ok(title) => title,
            Err(error) => {
                self.name_error = Some(workspace_name_error_text(error));
                cx.notify();
                return;
            }
        };
        let event = workspace_name_edit_event(target, title);
        self.name_input = None;
        self.name_subscription = None;
        self.name_key_subscription = None;
        self.name_key_snapshot.set(None);
        self.name_edit_target = None;
        self.name_error = None;
        self.name_edit_generation = self.name_edit_generation.wrapping_add(1);
        cx.emit(event);
        cx.notify();
    }

    /// The cancel operation only releases the name draft and shortcut keys. It does not trigger any workspace events, nor does it affect any existing tag groups or tags.
    ///
    /// @author kongweiguang
    fn cancel_name_edit(&mut self, cx: &mut Context<Self>) {
        self.name_input = None;
        self.name_subscription = None;
        self.name_key_subscription = None;
        self.name_key_snapshot.set(None);
        self.name_edit_target = None;
        self.name_error = None;
        self.name_edit_generation = self.name_edit_generation.wrapping_add(1);
        cx.notify();
    }

    /// When the window no longer has any active popovers, but there are still old confirmation
    /// states remaining inside, it will automatically recover and release the focus accordingly.
    /// This prevents the window from being closed, which could result in all terminal tabs being
    /// unable to be closed permanently.
    ///
    /// @author kongweiguang
    fn reconcile_stale_close_confirmation(
        &mut self,
        notify_focus_hook: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.active_close_confirmation.is_none() || window.has_active_dialog(cx) {
            return;
        }
        let Some(stale) = self.active_close_confirmation.take() else {
            return;
        };
        if notify_focus_hook
            && let (Some(target), Some(hook)) = (
                stale.target.as_ref(),
                self.close_confirmation_focus_hook.clone(),
            )
        {
            hook(
                WorkspaceTabCloseConfirmationFocusPhase::Cancelled,
                target,
                stale.request_id,
                window,
                cx,
            );
        }
        cx.notify();
    }

    /// Only the popovers that exactly match the current generation can be settled, ensuring that confirmations, cancellations, and external closures are not triggered repeatedly.
    ///
    /// @author kongweiguang
    fn settle_close_confirmation(&mut self, request_id: u64) -> Option<ActiveCloseConfirmation> {
        if self
            .active_close_confirmation
            .as_ref()
            .is_some_and(|active| active.request_id == request_id)
        {
            self.active_close_confirmation.take()
        } else {
            None
        }
    }

    /// Only the checked state of “No more notifications” in the current confirmation box will be updated. After canceling or disabling it, the settings will be discarded automatically, without any prior writing to the settings.
    ///
    /// @author kongweiguang
    fn set_active_close_confirmation_dont_ask_again(
        &mut self,
        request_id: u64,
        dont_ask_again: bool,
    ) {
        if let Some(active) = self.active_close_confirmation.as_mut()
            && active.request_id == request_id
        {
            active.dont_ask_again = dont_ask_again;
        }
    }

    /// The pop-up window will only appear when the draft preferences have been loaded and it is currently possible to save changes. In read-only or conflicting states, no attempts will be made to simulate saveable interactions.
    ///
    /// @author kongweiguang
    fn can_disable_confirm_terminal_close(&self, app: &gpui_kit::App) -> bool {
        self.close_confirmation_preference_hook
            .as_ref()
            .is_some_and(|hook| (hook.can_disable)(app))
    }

    /// The terminal closure follows preference confirmation; batch focus tickets are bound to the
    /// freeze target list, and captured before the menu is dismissed and the alert takes focus.
    /// This ensures that the popover is closed synchronously through this entry, preventing delays
    /// in restoring the previous focus and avoiding subsequent transfers of ACK resources. At the
    /// same time, the generation-based approach and on-close fallback mechanisms prevent the
    /// popover from becoming stuck or causing focus tickets to be leaked.
    ///
    /// @author kongweiguang
    fn request_close_event(
        &mut self,
        event: WorkspaceTabEvent,
        tab_ids: Vec<TabId>,
        capture_focus_before_dialog: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<u64> {
        self.reconcile_stale_close_confirmation(capture_focus_before_dialog, window, cx);
        let focus_target = match &event {
            WorkspaceTabEvent::Close(tab_id) if tab_ids.len() == 1 => Some(
                WorkspaceTabCloseConfirmationFocusTarget::Tab(tab_id.clone()),
            ),
            WorkspaceTabEvent::CloseBatch(intent) => Some(
                WorkspaceTabCloseConfirmationFocusTarget::Batch(intent.clone()),
            ),
            _ => None,
        };
        let terminal_count = tab_ids
            .iter()
            .filter(|tab_id| {
                self.projection.iter().any(|tab| {
                    &tab.id == *tab_id && matches!(&tab.kind, WorkspaceTabKind::Terminal)
                })
            })
            .count();
        if !self.confirm_terminal_close || terminal_count == 0 {
            // A batch still needs its original focus intent when close confirmation is disabled;
            // synthesize the same one-shot acceptance before publishing the event.
            if !self.confirm_terminal_close
                && terminal_count > 0
                && capture_focus_before_dialog
                && let (
                    Some(target @ WorkspaceTabCloseConfirmationFocusTarget::Batch(_)),
                    Some(hook),
                ) = (
                    focus_target.as_ref(),
                    self.close_confirmation_focus_hook.clone(),
                )
            {
                self.close_confirmation_generation =
                    self.close_confirmation_generation.wrapping_add(1);
                let request_id = self.close_confirmation_generation;
                hook(
                    WorkspaceTabCloseConfirmationFocusPhase::Requested,
                    target,
                    request_id,
                    window,
                    cx,
                );
                hook(
                    WorkspaceTabCloseConfirmationFocusPhase::Confirmed,
                    target,
                    request_id,
                    window,
                    cx,
                );
            }
            cx.emit(event);
            return None;
        }
        if self.active_close_confirmation.is_some() {
            return None;
        }

        self.close_confirmation_generation = self.close_confirmation_generation.wrapping_add(1);
        let request_id = self.close_confirmation_generation;
        self.active_close_confirmation = Some(ActiveCloseConfirmation {
            request_id,
            target: focus_target.clone(),
            dont_ask_again: false,
        });
        let focus_hook = self.close_confirmation_focus_hook.clone();
        let show_dont_ask_again = self.can_disable_confirm_terminal_close(cx);
        if capture_focus_before_dialog
            && let (Some(target), Some(hook)) = (&focus_target, &focus_hook)
        {
            // Run directly before open_alert_dialog moves focus to its confirmation button.
            hook(
                WorkspaceTabCloseConfirmationFocusPhase::Requested,
                target,
                request_id,
                window,
                cx,
            );
        }
        cx.notify();
        let entity = cx.entity().clone();
        let total = tab_ids.len();
        let title = if total == 1 {
            crate::locale::text("关闭终端标签？", "Close terminal tab?")
        } else {
            crate::locale::text("关闭所选标签？", "Close selected tabs?")
        };
        let ok_text = if total == 1 {
            crate::locale::text("关闭标签", "Close tab")
        } else {
            crate::locale::text("关闭所选标签", "Close tabs")
        };
        let cancel_text = crate::locale::text("取消", "Cancel");
        let (zh_description, en_description) =
            self.close_confirmation_description(&tab_ids, terminal_count);
        let description = crate::locale::text(zh_description, en_description);
        window.open_alert_dialog(cx, move |alert, window, app| {
            let theme = ThemeTokens::current(window, app);
            let read_tabs = entity.read(app);
            let dont_ask_again = read_tabs
                .active_close_confirmation
                .as_ref()
                .is_some_and(|active| active.request_id == request_id && active.dont_ask_again);
            let can_disable_now = read_tabs.can_disable_confirm_terminal_close(app);
            let checkbox_entity = entity.clone();
            let confirm_entity = entity.clone();
            let cancel_entity = entity.clone();
            let close_entity = entity.clone();
            let confirmed_event = event.clone();
            let confirm_focus_hook = focus_hook.clone();
            let cancel_focus_hook = focus_hook.clone();
            let close_focus_hook = focus_hook.clone();
            alert
                .centered()
                .title(title.clone())
                .description(description.clone())
                .confirm()
                .ok_text(ok_text.clone())
                .ok_variant(ButtonVariant::Danger)
                .cancel_text(cancel_text.clone())
                .when(show_dont_ask_again, |alert| {
                    alert.child(
                        Checkbox::new("workspace-tab-close-dont-ask-again")
                            .w_full()
                            .small()
                            .focus_ring(true)
                            .checked(dont_ask_again)
                            .disabled(!can_disable_now)
                            .label(crate::locale::text(
                                "关闭时不再提示",
                                "Don't ask again when closing",
                            ))
                            .child(
                                div()
                                    .text_size(theme.text_xs)
                                    .text_color(theme.muted)
                                    .child(crate::locale::text(
                                        "可在「设置 → 终端 → 操作与连接」中重新开启。",
                                        "Re-enable anytime in Settings → Terminal → Interaction and connections.",
                                    )),
                            )
                            .on_change(move |checked, window, app| {
                                let next = *checked;
                                checkbox_entity.update(app, |tabs, cx| {
                                    tabs.set_active_close_confirmation_dont_ask_again(
                                        request_id, next,
                                    );
                                    cx.notify();
                                });
                                window.refresh();
                            }),
                    )
                })
                .on_ok(move |_, window, app| {
                    // Close synchronously before publishing the resource operation: Kit otherwise
                    // restores this dialog's old focus after 250ms and can overwrite the ACK handoff.
                    window.close_dialog(app);
                    let disable_preference = confirm_entity.update(app, |tabs, cx| {
                        let settled = tabs.settle_close_confirmation(request_id)?;
                        if let (Some(target), Some(hook)) =
                            (settled.target.as_ref(), &confirm_focus_hook)
                        {
                            hook(
                                WorkspaceTabCloseConfirmationFocusPhase::Confirmed,
                                target,
                                request_id,
                                window,
                                cx,
                            );
                        }
                        let disable = settled
                            .dont_ask_again
                            .then(|| {
                                tabs.close_confirmation_preference_hook
                                    .as_ref()
                                    .map(|hook| hook.disable.clone())
                            })
                            .flatten();
                        cx.emit(confirmed_event.clone());
                        cx.notify();
                        disable
                    });
                    // The preference for writing must be executed after releasing the borrow of WorkspaceTabs. This prevents reentrancy issues caused by the synchronization of SettingsPreview back to this entity.
                    if let Some(disable) = disable_preference {
                        disable(app);
                    }
                    // This callback owns dismissal; returning true would pop a second dialog.
                    false
                })
                .on_cancel(move |_, window, app| {
                    cancel_entity.update(app, |tabs, cx| {
                        let Some(settled) = tabs.settle_close_confirmation(request_id) else {
                            return;
                        };
                        if let (Some(target), Some(hook)) =
                            (settled.target.as_ref(), &cancel_focus_hook)
                        {
                            hook(
                                WorkspaceTabCloseConfirmationFocusPhase::Cancelled,
                                target,
                                request_id,
                                window,
                                cx,
                            );
                        }
                        cx.notify();
                    });
                    true
                })
                .on_close(move |_, window, app| {
                    close_entity.update(app, |tabs, cx| {
                        let Some(settled) = tabs.settle_close_confirmation(request_id) else {
                            return;
                        };
                        if let (Some(target), Some(hook)) =
                            (settled.target.as_ref(), &close_focus_hook)
                        {
                            hook(
                                WorkspaceTabCloseConfirmationFocusPhase::Cancelled,
                                target,
                                request_id,
                                window,
                                cx,
                            );
                        }
                        cx.notify();
                    });
                })
        });
        Some(request_id)
    }

    /// It should be noted that terminals, files, and temporary tags are identified by their capture IDs. The temporary workbench and settings are only disabled; there is no guarantee that the transmission will be stopped or that any saved settings will be changed.
    ///
    /// @author kongweiguang
    fn close_confirmation_description(
        &self,
        tab_ids: &[TabId],
        terminal_count: usize,
    ) -> (String, String) {
        let total = tab_ids.len();
        if total == 1 {
            if self
                .projection
                .iter()
                .any(|tab| tab.id == tab_ids[0] && tab.kind == WorkspaceTabKind::SftpWorkbench)
            {
                return (
                    "将关闭共享 SFTP 工作台视图，已有传输任务会继续运行。".to_owned(),
                    "This closes the shared SFTP workbench view; existing transfers keep running."
                        .to_owned(),
                );
            }
            if self
                .projection
                .iter()
                .any(|tab| tab.id == tab_ids[0] && tab.kind == WorkspaceTabKind::Preferences)
            {
                return (
                    "将关闭设置标签页，已保存的设置不会受影响。".to_owned(),
                    "This closes the settings tab; saved settings are not affected.".to_owned(),
                );
            }
            return (
                "将关闭此终端标签。关闭失败时，标签会保留。".to_owned(),
                "This terminal tab will close. If closing fails, the tab will stay open."
                    .to_owned(),
            );
        }
        if total == terminal_count {
            return (
                format!("将关闭 {terminal_count} 个终端标签。关闭失败的标签会保留。"),
                format!(
                    "This will close {terminal_count} terminal tabs. Tabs that fail to close will stay open."
                ),
            );
        }
        let file_count = tab_ids
            .iter()
            .filter(|tab_id| {
                self.projection.iter().any(|tab| {
                    &tab.id == *tab_id && matches!(&tab.kind, WorkspaceTabKind::WorkspaceFile)
                })
            })
            .count();
        let workbench_count = tab_ids
            .iter()
            .filter(|tab_id| {
                self.projection.iter().any(|tab| {
                    &tab.id == *tab_id && matches!(&tab.kind, WorkspaceTabKind::SftpWorkbench)
                })
            })
            .count();
        let terminal_label = if terminal_count == 1 {
            "terminal"
        } else {
            "terminals"
        };
        if workbench_count > 0 && terminal_count == 0 && file_count == 0 {
            return (
                format!(
                    "将关闭 {total} 个标签，其中 {workbench_count} 个共享 SFTP 工作台视图；已有传输任务会继续运行。"
                ),
                format!(
                    "This will close {total} tabs, including {workbench_count} shared SFTP workbench view(s); existing transfers keep running."
                ),
            );
        }
        if file_count == 0 {
            let workbench_note = if workbench_count > 0 {
                "工作台只会在其它标签全部关闭成功后移除；已有传输任务会继续运行。"
            } else {
                ""
            };
            let workbench_note_en = if workbench_count > 0 {
                " The workbench closes only after the other tabs close successfully; existing transfers keep running."
            } else {
                ""
            };
            return (
                format!(
                    "将关闭 {total} 个标签，其中 {terminal_count} 个终端。终端关闭失败时，标签会保留。{workbench_note}"
                ),
                format!(
                    "This will close {total} tabs, including {terminal_count} {terminal_label}. Terminal tabs that fail to close will stay open.{workbench_note_en}"
                ),
            );
        }
        let file_label = if file_count == 1 { "file" } else { "files" };
        (
            format!(
                "将关闭 {total} 个标签，包含 {terminal_count} 个终端和 {file_count} 个文件。未保存的文件会另行确认。终端关闭失败时，标签会保留。{}",
                if workbench_count > 0 {
                    "工作台只会在其它标签全部关闭成功后移除；已有传输任务会继续运行。"
                } else {
                    ""
                }
            ),
            format!(
                "This will close {total} tabs, including {terminal_count} {terminal_label} and {file_count} {file_label}. You'll be prompted about unsaved files. Terminal tabs that fail to close will stay open.{}",
                if workbench_count > 0 {
                    " The workbench closes only after the other tabs close successfully; existing transfers keep running."
                } else {
                    ""
                }
            ),
        )
    }

    /// The UI menu path should capture the focus before opening the confirmation box. When the Root holds a variable amount of resources that need to be borrowed, it is necessary to call the prepared-focus entry to prevent reentrancy through hooks.
    ///
    /// @author kongweiguang
    fn request_close_tab(&mut self, tab_id: TabId, window: &mut Window, cx: &mut Context<Self>) {
        let _ = self.request_close_event(
            WorkspaceTabEvent::Close(tab_id.clone()),
            vec![tab_id],
            true,
            window,
            cx,
        );
    }

    /// When the Root itself is in a state where it can be borrowed, it should first capture the focus. Then, it can associate with the popover using the returned generation, thereby avoiding synchronous reentrancy of the Root Entity.
    ///
    /// @author kongweiguang
    pub(crate) fn request_close_tab_from_root_with_prepared_focus(
        &mut self,
        tab_id: TabId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<u64> {
        self.request_close_event(
            WorkspaceTabEvent::Close(tab_id.clone()),
            vec![tab_id],
            false,
            window,
            cx,
        )
    }

    /// Batch deletion always uses the list of targets captured during construction. After the menu is dismissed, the focus is first set on the desired item, followed by the appearance of the confirmation dialog box.
    ///
    /// @author kongweiguang
    fn request_close_batch(
        &mut self,
        intent: WorkspaceCloseBatchIntent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let tab_ids = intent.tab_ids().to_vec();
        let _ = self.request_close_event(
            WorkspaceTabEvent::CloseBatch(intent),
            tab_ids,
            true,
            window,
            cx,
        );
    }

    /// Get the stable display order of the current tag bar, which corresponds to the `ordered_tab_indices` value in the controller.
    ///
    /// @author kongweiguang
    fn displayed_tab_ids(&self) -> Vec<TabId> {
        self.grouped_indices()
            .into_iter()
            .flat_map(|(_, indices)| {
                indices
                    .into_iter()
                    .map(|index| self.projection[index].id.clone())
            })
            .collect()
    }

    /// Fix the "close group" target to the display order snapshot of the current members of that group.
    ///
    /// @author kongweiguang
    fn close_group_intent(&self, group_id: &str) -> Option<WorkspaceCloseBatchIntent> {
        let indices = self
            .grouped_indices()
            .into_iter()
            .find(|(candidate, _)| candidate.as_deref() == Some(group_id))?
            .1;
        Some(WorkspaceCloseBatchIntent::Group {
            group_id: group_id.to_owned(),
            tab_ids: indices
                .into_iter()
                .map(|index| self.projection[index].id.clone())
                .collect(),
        })
    }

    /// Anchor points within a group are reserved for use by other members, allowing reuse in both batch disconnection processes and individual acknowledgment procedures. Temporary labels cannot be used as anchor points.
    ///
    /// @author kongweiguang
    fn close_group_others_intent(&self, keep_tab_id: &TabId) -> Option<WorkspaceCloseBatchIntent> {
        let anchor_tab = self.projection.iter().find(|tab| &tab.id == keep_tab_id)?;
        if anchor_tab.kind.is_transient() {
            return None;
        }
        let group_id = anchor_tab.group_id.clone()?;
        if !self.groups.iter().any(|group| group.id == group_id) {
            return None;
        }
        Some(WorkspaceCloseBatchIntent::GroupOthers {
            group_id: group_id.clone(),
            keep_tab_id: keep_tab_id.clone(),
            tab_ids: self
                .projection
                .iter()
                .filter(|tab| tab.group_id.as_deref() == Some(group_id.as_str()))
                .map(|tab| tab.id.clone())
                .filter(|tab_id| tab_id != keep_tab_id)
                .collect(),
        })
    }

    /// Capture the snapshot of the entire retention group and the target outside the group, to prevent changes in group members during confirmation from expanding or narrowing the scope.
    ///
    /// @author kongweiguang
    fn close_outside_group_intent(&self, group_id: &str) -> Option<WorkspaceCloseBatchIntent> {
        if !self.groups.iter().any(|group| group.id == group_id) {
            return None;
        }
        let keep_tab_ids = self
            .projection
            .iter()
            .filter(|tab| tab.group_id.as_deref() == Some(group_id))
            .map(|tab| tab.id.clone())
            .collect::<Vec<_>>();
        let displayed = self.displayed_tab_ids();
        Some(WorkspaceCloseBatchIntent::OutsideGroup {
            group_id: group_id.to_owned(),
            tab_ids: displayed
                .into_iter()
                .filter(|tab_id| !keep_tab_ids.contains(tab_id))
                .collect(),
            keep_tab_ids,
        })
    }

    /// To establish fixed anchor points, subsequent tags are created. The grouping and folding behavior does not affect the set of tags they contain. Temporary tags cannot be used as permanent anchor points.
    ///
    /// @author kongweiguang
    fn close_right_intent(&self, anchor_tab_id: &TabId) -> Option<WorkspaceCloseBatchIntent> {
        if self
            .projection
            .iter()
            .any(|tab| &tab.id == anchor_tab_id && tab.kind.is_transient())
        {
            return None;
        }
        let displayed = self.displayed_tab_ids();
        let anchor_index = displayed
            .iter()
            .position(|tab_id| tab_id == anchor_tab_id)?;
        Some(WorkspaceCloseBatchIntent::ToRight {
            anchor_tab_id: anchor_tab_id.clone(),
            tab_ids: displayed.into_iter().skip(anchor_index + 1).collect(),
        })
    }

    /// “Close other tags” will exclude the anchors that were right-clicked, and fix the remaining target list before proceeding with the operation. Temporary tags cannot be used as retained anchors.
    ///
    /// @author kongweiguang
    fn close_others_intent(&self, keep_tab_id: &TabId) -> Option<WorkspaceCloseBatchIntent> {
        if self
            .projection
            .iter()
            .any(|tab| &tab.id == keep_tab_id && tab.kind.is_transient())
        {
            return None;
        }
        let displayed = self.displayed_tab_ids();
        displayed
            .iter()
            .any(|tab_id| tab_id == keep_tab_id)
            .then(|| WorkspaceCloseBatchIntent::Others {
                keep_tab_id: keep_tab_id.clone(),
                tab_ids: displayed
                    .into_iter()
                    .filter(|tab_id| tab_id != keep_tab_id)
                    .collect(),
            })
    }
}

/// The validation for tag group names only applies to names created by users. Reading old v3 groups is still possible, as they remain fully compatible with existing codecs without any loss in quality.
fn validate_group_title(
    raw_title: &str,
    groups: &[WorkspaceTabGroupProjection],
    excluded_group_id: Option<&str>,
) -> Result<String, GroupTitleError> {
    let title = validate_workspace_title(raw_title)?;
    let normalized = title.to_lowercase();
    if groups.iter().any(|group| {
        Some(group.id.as_str()) != excluded_group_id
            && group.title.to_string().trim().to_lowercase() == normalized
    }) {
        return Err(GroupTitleError::Duplicate);
    }
    Ok(title)
}

/// Tag names and group names must follow the constraints regarding empty names and control characters. Tag titles themselves can be repeated.
fn validate_workspace_title(raw_title: &str) -> Result<String, GroupTitleError> {
    let title = raw_title.trim();
    if title.is_empty() {
        return Err(GroupTitleError::Empty);
    }
    if title.chars().any(char::is_control) {
        return Err(GroupTitleError::ControlCharacter);
    }
    Ok(title.to_owned())
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum GroupTitleError {
    Empty,
    ControlCharacter,
    Duplicate,
}

/// The reasons for verification are directly translated into localized form feedback, ensuring that invalid creations are not ignored silently.
fn workspace_name_error_text(error: GroupTitleError) -> SharedString {
    match error {
        GroupTitleError::Empty => crate::locale::text("请填写名称。", "Enter a name."),
        GroupTitleError::ControlCharacter => crate::locale::text(
            "名称不能包含控制字符。",
            "Names cannot contain control characters.",
        ),
        GroupTitleError::Duplicate => crate::locale::text(
            "已有同名分组，请换一个名称。",
            "A group with that name already exists.",
        ),
    }
}

/// Map the frozen v3 preset colors to a highlight color that is visible in both light and dark themes. Unknown values will remain with their neutral appearances.
///
/// @author kongweiguang
fn tab_group_color_tint(
    color: Option<&WorkspaceTabGroupColor>,
    theme: ThemeTokens,
) -> gpui_kit::Hsla {
    match color {
        Some(WorkspaceTabGroupColor::Blue) => gpui_kit::rgb(0x3b82f6).into(),
        Some(WorkspaceTabGroupColor::Pink) => gpui_kit::rgb(0xec4899).into(),
        Some(WorkspaceTabGroupColor::Purple) => gpui_kit::rgb(0x8b5cf6).into(),
        Some(WorkspaceTabGroupColor::Mint) => gpui_kit::rgb(0x10b981).into(),
        Some(WorkspaceTabGroupColor::Amber) => gpui_kit::rgb(0xf59e0b).into(),
        Some(WorkspaceTabGroupColor::Teal) => gpui_kit::rgb(0x14b8a6).into(),
        Some(WorkspaceTabGroupColor::Orange) => gpui_kit::rgb(0xf97316).into(),
        Some(custom @ WorkspaceTabGroupColor::Custom(_)) => custom
            .custom_rgb()
            .map(gpui_kit::rgb)
            .map(Into::into)
            .unwrap_or(theme.muted),
        Some(WorkspaceTabGroupColor::Gray | WorkspaceTabGroupColor::Unsupported(_)) | None => {
            theme.muted
        }
    }
}

/// Normalizes an HSLA picker color into a 6-digit lowercase hex string `#rrggbb` for persisting custom group colors.
///
/// @author kongweiguang
pub(super) fn hsla_to_custom_hex(color: gpui_kit::Hsla) -> String {
    let rgba = gpui_kit::Rgba::from(color);
    let r = (rgba.r.clamp(0., 1.) * 255.).round() as u8;
    let g = (rgba.g.clamp(0., 1.) * 255.).round() as u8;
    let b = (rgba.b.clamp(0., 1.) * 255.).round() as u8;
    format!("#{r:02x}{g:02x}{b:02x}")
}

/// A single definition of group color preset, used for rendering color dots, checking status verification, and sharing with persistent events.
///
/// @author kongweiguang
pub(super) fn group_color_presets()
-> [(&'static str, &'static str, Option<WorkspaceTabGroupColor>); 9] {
    [
        ("默认", "Default", None),
        ("蓝", "Blue", Some(WorkspaceTabGroupColor::Blue)),
        ("粉", "Pink", Some(WorkspaceTabGroupColor::Pink)),
        ("紫", "Purple", Some(WorkspaceTabGroupColor::Purple)),
        ("薄荷", "Mint", Some(WorkspaceTabGroupColor::Mint)),
        ("琥珀", "Amber", Some(WorkspaceTabGroupColor::Amber)),
        ("青", "Teal", Some(WorkspaceTabGroupColor::Teal)),
        ("橙", "Orange", Some(WorkspaceTabGroupColor::Orange)),
        ("灰", "Gray", Some(WorkspaceTabGroupColor::Gray)),
    ]
}

/// Only those groups with a real name will display a group title. Tags that are not grouped will always be displayed as regular tags, without any special “ungrouped” headers being generated.
///
/// @author kongweiguang
fn should_show_workspace_group_header(
    group_id: Option<&str>,
    _has_groups: bool,
    _has_tabs: bool,
    _has_active_drag: bool,
) -> bool {
    group_id.is_some()
}

/// The blank ungrouped areas only expand when there is a named group available, thereby preventing
/// idle tab bars from occupying unnecessary space. GPUI does not expose information about the
/// currently dragged object, so the actual hover/drop handling still relies strictly on TabId.
///
/// @author kongweiguang
fn should_enable_ungrouped_drop_target(has_groups: bool, has_active_drag: bool) -> bool {
    has_groups && has_active_drag
}

/// Described are the visible group headers required for budgeting the width of the scrolling track, as well as the fixed-width labels and the space allocated at the end of the display area.
///
/// @author kongweiguang
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct WorkspaceTabTrackSection {
    pub(super) header_text_units: Option<usize>,
    pub(super) collapsed_header: bool,
    pub(super) visible_tab_count: usize,
    pub(super) is_ungrouped_drop_target: bool,
}

/// The content of the track is arranged according to the actual width of the tags and the
/// conservative budget set by the group header. This helps prevent overflow from occurring, thereby
/// avoiding issues with scrolling around direct children of the GPUI. For normal states, the entire
/// content is included in the budget; `min_w_full` is responsible for determining the lower
/// boundary of the viewport. Only when dragging does the remaining 72px space at the end of the
/// text is included in the budget. For group headers, a budget of 16px per UTF-16 unit is
/// allocated, with additional space reserved for buttons/marks. Wide characters are handled
/// accordingly, and text is prevented from overflowing and cutting off the ending area of the
/// viewport. Any horizontal whitespace that was previously present within the group has been
/// removed, and the old 16px budget has also been eliminated, preventing empty spaces at the end of
/// the viewport.
///
/// @author kongweiguang
pub(super) fn workspace_tab_track_width_budget(sections: &[WorkspaceTabTrackSection]) -> f32 {
    const TAB_WIDTH: usize = 180;
    const TAB_GAP: usize = 1;
    const SECTION_GAP: usize = 4;
    const HEADER_GAP: usize = 4;
    const HEADER_CHROME: usize = 72;
    const COLLAPSED_HEADER_STATUS_WIDTH: usize = 24;
    const HEADER_CHAR_WIDTH: usize = 16;
    const DROP_TARGET_WIDTH: usize = 72;

    let mut track_width = 0usize;
    let mut rendered_sections = 0usize;
    for section in sections {
        let header_width = section.header_text_units.map_or(0, |text_units| {
            HEADER_CHROME
                .saturating_add(if section.collapsed_header {
                    COLLAPSED_HEADER_STATUS_WIDTH
                } else {
                    0
                })
                .saturating_add(text_units.saturating_mul(HEADER_CHAR_WIDTH))
        });
        let tabs_width = if section.visible_tab_count == 0 {
            0
        } else {
            section
                .visible_tab_count
                .saturating_mul(TAB_WIDTH)
                .saturating_add(
                    section
                        .visible_tab_count
                        .saturating_sub(1)
                        .saturating_mul(TAB_GAP),
                )
        };
        let mut section_width = header_width.saturating_add(tabs_width);
        if header_width > 0 && tabs_width > 0 {
            section_width = section_width.saturating_add(HEADER_GAP);
        }
        if section.is_ungrouped_drop_target {
            section_width = section_width.saturating_add(DROP_TARGET_WIDTH);
        }
        if section_width > 0 {
            if rendered_sections > 0 {
                track_width = track_width.saturating_add(SECTION_GAP);
            }
            track_width = track_width.saturating_add(section_width);
            rendered_sections += 1;
        }
    }
    track_width as f32
}

#[cfg(test)]
#[path = "../../tests/unit/workspace_tabs.rs"]
mod tests;

#[cfg(test)]
#[path = "../../tests/unit/workspace_tabs_drag.rs"]
mod drag_tests;
