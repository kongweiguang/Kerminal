//! Multi-level terminal split pane projection and GPUI Kit native scaling drag-and-drop components.
//!
//! @author kongweiguang

use std::{
    cell::RefCell,
    collections::{BTreeSet, HashMap},
    rc::Rc,
};

use gpui_kit::base::ElementExt as _;
use gpui_kit::{
    Anchor, AnyElement, AppContext as _, Bounds, ClickEvent, Context, Entity, EventEmitter,
    FocusHandle, Hsla, InteractiveElement as _, IntoElement, MouseButton, Pixels, Render,
    SharedString, StatefulInteractiveElement as _, StyleRefinement, Window,
    assets::IconName,
    component::resizable::{ResizableState, h_resizable, resizable_panel, v_resizable},
    component::{
        Disableable as _,
        button::{Button, ButtonCustomVariant, ButtonVariants as _},
        checkbox::Checkbox,
        menu::{ContextMenuExt as _, DropdownMenu as _, PopupMenuItem},
        spinner::Spinner,
        tooltip::Tooltip,
    },
    div,
    prelude::*,
    px,
};
use kerminal_application::sessions::{UiSessionBinding, logging::SessionLogFormat};
use kerminal_domain::{
    identity::{PaneId, TabId},
    sessions::TerminalSize,
    workspace::{SplitDirection, SplitLayoutSizes, TerminalLayoutNode},
};

use crate::{
    features::{
        host_picker::{HostPickerPopoverConfig, HostPickerPopoverProjection, host_picker_popover},
        workspace_broadcast::PaneBroadcastProjection,
    },
    keybindings::KeybindingAction,
    theme::ThemeTokens,
};

/// The split pane is populated with the real terminal canvas by Root; this component does not create or terminate any sessions.
pub(crate) type PaneRenderer = dyn for<'a> Fn(
        &PaneId,
        Option<SplitCandidateProbeContext>,
        &mut Window,
        &mut Context<'a, WorkspacePanes>,
    ) -> gpui_kit::AnyElement
    + 'static;

/// The title of the session and the target of the session operations are projected by Root together, without having to guess the terminal source within the component.
pub(crate) type PaneTitleRenderer = dyn Fn(&PaneId) -> PaneHeaderProjection + 'static;

/// The recording button in the title bar is set to read-only mode. Its status, whether active or not, as well as its format, are all derived from the real log service status held by Root.
///
/// @author kongweiguang
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) struct PaneRecordingProjection {
    pub(crate) available: bool,
    pub(crate) active: bool,
    pub(crate) pending: bool,
    pub(crate) format: Option<SessionLogFormat>,
}

/// The title bar only displays the stable title and precise session operations from Root. It does not derive the session identity on its own.
///
/// @author kongweiguang
#[derive(Clone)]
pub(crate) struct PaneHeaderProjection {
    pub(crate) title: SharedString,
    pub(crate) split_enabled: bool,
    pub(crate) session_action: Option<PaneSessionActionProjection>,
    pub(crate) host_picker: Option<HostPickerPopoverProjection>,
    pub(crate) broadcast: PaneBroadcastProjection,
    pub(crate) recording: PaneRecordingProjection,
    /// When the session is disconnected, a fixed status indicator is displayed in the title bar. The text does not include a status bar, and it disappears automatically after reconnection.
    pub(crate) session_disconnected: bool,
    /// The candidate split pane has entered a failed state; the title badge must be displayed accurately, and no further claims that it is still in preparation should be made.
    pub(crate) candidate_failed: bool,
}

/// The session operation in the title bar comes from the current service observation; switching to the same slot may result in reconnection or cancellation of reconnection.
///
/// The disconnected state no longer occupies an entire line, preventing the terminal text from
/// being squeezed by the status bar. Even when there are no available operations, the button slot
/// is still retained, ensuring that the toolbar does not shift horizontally during the session
/// lifecycle.
///
/// @author kongweiguang
#[derive(Clone)]
pub(crate) struct PaneSessionActionProjection {
    pub(crate) binding: UiSessionBinding,
    pub(crate) kind: PaneSessionActionKind,
    pub(crate) enabled: bool,
    /// Used solely to distinguish between “busy” and “stably available”. It does not carry the identity of the session.
    pub(crate) busy: bool,
    /// To cancel a reconnection, it is necessary to return the attempt made at the beginning, to avoid canceling a new attempt due to lateness.
    pub(crate) attempt_id: Option<u64>,
    /// Whether the automatic reconnection in the background is active (including the stages of avoidance and establishment).
    pub(crate) auto_reconnecting: bool,
    /// Automatically reconnect to the current attempt number (starting from 1; 0 if no attempt has been made).
    pub(crate) attempt: u8,
    /// The maximum number of attempts to reconnect automatically.
    pub(crate) max_attempts: u8,
    /// The reason for the deactivation due to the most recent disconnection or reconnection failure, used for hover description.
    pub(crate) last_error: Option<String>,
}

/// The action type of the unique session operation slot in the title bar; both running and disconnected states indicate "reconnecting".
///
/// @author kongweiguang
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum PaneSessionActionKind {
    Reconnect,
    CancelReconnect,
}

/// The Root represents a read-only identity for those who have not yet submitted the CreatePane request. Candidates only modify the interface without becoming the session owner.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct SplitCandidatePreview {
    pub(crate) operation_id: String,
    pub(crate) tab_id: TabId,
    pub(crate) source_pane_id: PaneId,
    pub(crate) pane_id: PaneId,
}

/// Canvas sends back precise measurement reports from the Root; the Root still needs to recheck the status of the controller and the running owner.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct SplitCandidateMeasurement {
    pub(crate) preview: SplitCandidatePreview,
    pub(crate) layout_generation: u64,
    pub(crate) size: TerminalSize,
}

/// The Candidate Canvas uses the geometric path from the root to the target node to determine which grids are ready to be activated.
#[derive(Clone)]
pub(crate) struct SplitCandidateProbeContext {
    pub(crate) preview: SplitCandidatePreview,
    pub(crate) layout_generation: u64,
    pub(crate) ancestors: Vec<SplitResizerAncestorProbe>,
}

/// Each layer of splits carries information about the resizer and all associated slots. This allows Canvas to verify the same frame after deferment occurs.
#[derive(Clone)]
pub(crate) struct SplitResizerAncestorProbe {
    pub(crate) split_id: String,
    pub(crate) direction: SplitDirection,
    pub(crate) child_index: usize,
    pub(crate) state: Entity<ResizableState>,
    pub(crate) group_bounds: Rc<RefCell<Option<Bounds<Pixels>>>>,
    pub(crate) child_bounds: Rc<RefCell<Vec<Option<Bounds<Pixels>>>>>,
}

type PaneBoundsCache = Rc<RefCell<HashMap<PaneId, (u64, Bounds<Pixels>)>>>;

/// Only the geometric snapshots of the splits at each level of the candidate branch are retained; no layout or terminal resources are held.
struct CandidateMeasureFrame {
    group_bounds: Rc<RefCell<Option<Bounds<Pixels>>>>,
    child_bounds: Rc<RefCell<Vec<Option<Bounds<Pixels>>>>>,
}

/// The pure user interaction intentions are verified by the Root module and then processed by the WorkspaceService.
#[derive(Clone, Debug, PartialEq)]
pub enum WorkspacePaneEvent {
    Activate(PaneId),
    Split {
        pane_id: PaneId,
        direction: SplitDirection,
        before: bool,
    },
    ChooseSplitTarget {
        pane_id: PaneId,
        direction: SplitDirection,
        before: bool,
    },
    CancelSplitTarget {
        pane_id: PaneId,
        direction: SplitDirection,
        before: bool,
        request_generation: u64,
    },
    /// The target selection is maintained by the current running state of the Root tab, and no persistent split pane layout is written.
    ToggleBroadcastTarget {
        pane_id: PaneId,
    },
    /// After the group posting section is closed, keep the entry point for reopening in the same slot to avoid adding additional tool buttons in the narrow split pane.
    ShowBroadcast {
        pane_id: PaneId,
    },
    Close(PaneId),
    /// It is generated solely by the click event of the close button itself. The focus is immediately set to “Close” after being processed by the Root component. It does not enter any resources or persistent models.
    CloseFromKeyboard {
        pane_id: PaneId,
        close_focus: FocusHandle,
    },
    Swap {
        first: PaneId,
        second: PaneId,
    },
    Resize {
        split_id: String,
        sizes: SplitLayoutSizes,
    },
}

/// During the render process, freeze the session identity and attempt of the top-bar session actions. This prevents late-clicking effects from affecting new sessions with the same PaneId.
///
/// @author kongweiguang
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct WorkspacePaneSessionActionEvent {
    pub(crate) pane_id: PaneId,
    pub(crate) binding: UiSessionBinding,
    pub(crate) kind: PaneSessionActionKind,
    pub(crate) attempt_id: Option<u64>,
}

/// The "More Terminal Operations" menu item in the page header allows for the execution of strongly typed actions. It utilizes the same unified shortcut keys, and also provides interfaces for exporting and recording data. This approach prevents any contamination of the persistent shortcut key table.
///
/// @author kongweiguang
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum PaneMoreAction {
    Keybinding(KeybindingAction),
    Reconnect,
    ExportOutput,
    OpenRecordings,
}

/// The typed actions intended by the "More Terminal Operations" dropdown menu at the page header;
/// the pane identity is fixed during triggering, and is directly distributed to the Root through
/// `WorkspaceRender` without interfering with the persistent layout reducer.
///
/// @author kongweiguang
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct WorkspacePaneTerminalActionEvent {
    pub(crate) pane_id: PaneId,
    pub(crate) action: PaneMoreAction,
}

/// The record button at the top of the page allows users to start or stop recording with left-click, and to select recording formats or manage existing recordings using right-click. All actions are tied to the current user identity.
///
/// @author kongweiguang
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum PaneRecordingAction {
    ToggleDefault,
    Start(SessionLogFormat),
    Stop,
    OpenRecordings,
    OpenDirectory,
}

/// A standardized event is emitted by the "Record at Header" button. This event is called upon to update logs and directory services after the Root verifies the binding between sessions of the same generation.
///
/// @author kongweiguang
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct WorkspacePaneRecordingEvent {
    pub(crate) pane_id: PaneId,
    pub(crate) action: PaneRecordingAction,
}

/// The multi-level layout component only retains the structure published by the Root component, as well as the focus projection and terminal canvas renderer.
pub struct WorkspacePanes {
    layout: TerminalLayoutNode,
    layout_generation: u64,
    active_pane: PaneId,
    /// The zoom function only affects the running state of the current tab, and never changes the layout tree or the session of other panes.
    zoomed_pane: Option<PaneId>,
    resizable_states: HashMap<String, Entity<ResizableState>>,
    candidate_preview: Option<SplitCandidatePreview>,
    candidate_split_id: Option<String>,
    candidate_seed_extent: Option<Pixels>,
    /// The separator line can only be dragged when the candidate has not been measured yet. It no longer blocks the title bar or cancels the entry, preventing any delays in completing the task.
    candidate_interaction_locked: bool,
    pane_bounds: PaneBoundsCache,
    pane_renderer: Box<PaneRenderer>,
    pane_title_renderer: Box<PaneTitleRenderer>,
}

impl EventEmitter<WorkspacePaneEvent> for WorkspacePanes {}
impl EventEmitter<WorkspacePaneSessionActionEvent> for WorkspacePanes {}
impl EventEmitter<WorkspacePaneTerminalActionEvent> for WorkspacePanes {}
impl EventEmitter<WorkspacePaneRecordingEvent> for WorkspacePanes {}

/// The styles on the split pane surface are analyzed in detail to prevent the activation state from reappearing as a full panel mask under transparent or wallpaper windows.
///
/// All split panes share the same workspace material, with the focus only indicated by a
/// low-transparency accent border. The border is fixed at 1px in the render_pane, and when
/// switching between active panes, the terminal grid and split pane proportions do not rearrange.
/// The drag drop feedback still uses the existing 2px accent border, without being incorporated
/// into the normal surface.
///
/// @author kongweiguang
/// The split pane stroke style is projected from the main color palette; the background color is drawn separately by the page header and the terminal text, to avoid duplicate accumulation under a transparent window.
///
/// @author kongweiguang
#[derive(Clone, Copy)]
struct PaneSurfaceStyle {
    border: Hsla,
}

impl PaneSurfaceStyle {
    /// In the activated state, only the color of the outline is changed, while the background color remains unchanged. This prevents bright colors from appearing too prominent on light-colored backgrounds, or from becoming dull when used on dark-colored surfaces.
    ///
    /// @author kongweiguang
    fn resolve(theme: ThemeTokens, active: bool) -> Self {
        Self {
            border: if active {
                theme.accent.opacity(0.55)
            } else {
                theme.border
            },
        }
    }
}

impl WorkspacePanes {
    /// The verified layout, actual title, and canvas renderer have been injected; the persistent structure is still managed by WorkspaceService.
    ///
    /// @author kongweiguang
    pub(crate) fn new(
        layout: TerminalLayoutNode,
        active_pane: PaneId,
        pane_renderer: impl for<'a> Fn(
            &PaneId,
            Option<SplitCandidateProbeContext>,
            &mut Window,
            &mut Context<'a, WorkspacePanes>,
        ) -> gpui_kit::AnyElement
        + 'static,
        pane_title_renderer: impl Fn(&PaneId) -> PaneHeaderProjection + 'static,
    ) -> Self {
        Self {
            layout,
            layout_generation: 0,
            active_pane,
            zoomed_pane: None,
            resizable_states: HashMap::new(),
            candidate_preview: None,
            candidate_split_id: None,
            candidate_seed_extent: None,
            candidate_interaction_locked: false,
            pane_bounds: Rc::new(RefCell::new(HashMap::new())),
            pane_renderer: Box::new(pane_renderer),
            pane_title_renderer: Box::new(pane_title_renderer),
        }
    }

    /// Switch between committed or view-only projection modes. The lock mechanism only prevents the dragging of pending separator lines; it does not participate in the determination of which projection mode to use.
    ///
    /// The sourceBounds must come from the actual pane prepaint during the same layout generation before the switch occurred.
    ///
    /// @author kongweiguang
    pub(crate) fn set_projection(
        &mut self,
        layout: TerminalLayoutNode,
        active_pane: PaneId,
        preview: Option<SplitCandidatePreview>,
        source_bounds: Option<(u64, Bounds<Pixels>)>,
        candidate_interaction_locked: bool,
        cx: &mut Context<Self>,
    ) {
        let previous_generation = self.layout_generation;
        let structure_changed = !same_layout_structure(&self.layout, &layout);
        if structure_changed {
            // The ResizableState is cached by GPUI based on the element ID. When the topology changes, the key is updated to prevent the reuse of the dragging state from other tabs.
            self.layout_generation = self.layout_generation.wrapping_add(1);
            self.resizable_states.clear();
            self.pane_bounds.borrow_mut().clear();
        }
        self.layout = layout;
        self.active_pane = active_pane;
        self.zoomed_pane = zoom_for_projection(
            self.zoomed_pane.as_ref(),
            &self.layout,
            &self.active_pane,
            preview.is_some(),
        );
        self.candidate_interaction_locked = candidate_interaction_locked;

        if self.candidate_preview != preview {
            self.candidate_preview = preview.clone();
            self.candidate_split_id = preview.as_ref().and_then(|preview| {
                find_candidate_split_id(&self.layout, &preview.source_pane_id, &preview.pane_id)
            });
            self.candidate_seed_extent = preview.as_ref().and_then(|preview| {
                source_bounds
                    .filter(|(generation, _)| *generation == previous_generation)
                    .and_then(|(_, bounds)| {
                        candidate_split_direction(&self.layout, preview)
                            .map(|direction| axis_extent(bounds, direction))
                    })
            });
        } else if self.candidate_seed_extent.is_none() && preview.is_some() && !structure_changed {
            // A same-operation refresh may supply a prepaint measured before the preview began.
            self.candidate_seed_extent = preview.as_ref().and_then(|preview| {
                source_bounds
                    .filter(|(generation, _)| *generation == previous_generation)
                    .and_then(|(_, bounds)| {
                        candidate_split_direction(&self.layout, preview)
                            .map(|direction| axis_extent(bounds, direction))
                    })
            });
        }
        cx.notify();
    }

    /// When the cursor, temporary font size, or keyboard overlay changes, only the content of the pane is redrawn, without reconfiguring the layout or session.
    ///
    /// @author kongweiguang
    pub(crate) fn invalidate_pane_contents(&mut self, cx: &mut Context<Self>) {
        cx.notify();
    }

    /// Only the view projection is changed; the candidate split pane cannot hide its measurement and cancel entries when it has not been submitted yet.
    ///
    /// @author kongweiguang
    pub(crate) fn toggle_pane_zoom(&mut self, pane_id: &PaneId, cx: &mut Context<Self>) -> bool {
        if self.candidate_preview.is_some()
            || self.candidate_interaction_locked
            || self.layout.pane_ids().len() <= 1
            || !self.layout.contains_pane(pane_id)
        {
            return false;
        }
        self.zoomed_pane = if self.zoomed_pane.as_ref() == Some(pane_id) {
            None
        } else {
            Some(pane_id.clone())
        };
        cx.notify();
        true
    }

    /// After the keyboard is submitted in proportional dimensions for each area, the size cache of the Kit is recreated. This prevents the controls from continuing to use the old drag-and-drop pixels.
    ///
    /// @author kongweiguang
    pub(crate) fn reset_resizable_after_keyboard(&mut self, cx: &mut Context<Self>) {
        self.layout_generation = self.layout_generation.wrapping_add(1);
        self.resizable_states.clear();
        self.pane_bounds.borrow_mut().clear();
        cx.notify();
    }

    /// Read the last valid pane card prepaint. The Root component is used to associate the candidate seed with the source viewport.
    pub(crate) fn measured_pane_bounds(&self, pane_id: &PaneId) -> Option<(u64, Bounds<Pixels>)> {
        self.pane_bounds.borrow().get(pane_id).copied()
    }

    /// Confirm that the preview identity is still consistent with the topology generation, to prevent the reuse of pane IDs or the initiation of outdated layouts due to delayed measurements.
    pub(crate) fn candidate_matches(
        &self,
        preview: &SplitCandidatePreview,
        layout_generation: u64,
    ) -> bool {
        self.layout_generation == layout_generation
            && self.candidate_preview.as_ref() == Some(preview)
            && self.candidate_split_id.is_some()
    }

    /// Recursively draw the split tree and accumulate probe data at each level for candidate
    /// branches. Only measure the actual ancestor paths to avoid guessing the geometry of the Kit.
    /// Leave a 2px gap between adjacent split panes to create a compact separation zone. Nested
    /// layouts do not overlap with outer margins, ensuring proper alignment with the toolbar above.
    ///
    /// @author kongweiguang
    fn render_node(
        &mut self,
        node: &TerminalLayoutNode,
        pane_count: usize,
        theme: ThemeTokens,
        probe_context: Option<SplitCandidateProbeContext>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> gpui_kit::AnyElement {
        match node {
            TerminalLayoutNode::Pane { pane_id } => self
                .render_pane(pane_id, pane_count, theme, probe_context, window, cx)
                .into_any_element(),
            TerminalLayoutNode::Split {
                id,
                direction,
                children,
                sizes,
            } => {
                let child_ids = children.iter().map(layout_child_id).collect::<Vec<_>>();
                let initial_sizes = normalized_initial_sizes(&child_ids, sizes.as_ref());
                let split_id = id.clone();
                let resizer_key = format!("workspace-split-{}-{id}", self.layout_generation);
                let state = self
                    .resizable_states
                    .entry(resizer_key.clone())
                    .or_insert_with(|| cx.new(|_| ResizableState::default()))
                    .clone();
                let candidate_split = self.candidate_split_id.as_deref() == Some(id.as_str());
                let candidate_child_index = self
                    .candidate_preview
                    .as_ref()
                    .and_then(|preview| candidate_path_child_index(children, &preview.pane_id));
                let candidate_path =
                    candidate_child_index.is_some() && self.candidate_seed_extent.is_some();
                let measure_frame = candidate_path.then(|| CandidateMeasureFrame {
                    group_bounds: Rc::new(RefCell::new(None)),
                    child_bounds: Rc::new(RefCell::new(vec![None; children.len()])),
                });
                let seed_sizes = if candidate_split {
                    self.candidate_seed_extent
                        .map(|extent| initial_panel_sizes(extent, &initial_sizes))
                } else {
                    None
                };
                let resize_ids = child_ids.clone();
                let workspace = cx.weak_entity();
                let on_resize = move |state: &Entity<ResizableState>,
                                      _: &mut Window,
                                      app: &mut gpui_kit::App| {
                    let pixels = state.read(app).sizes().clone();
                    if let Some(sizes) = normalize_child_sizes(&resize_ids, &pixels) {
                        let event = WorkspacePaneEvent::Resize {
                            split_id: split_id.clone(),
                            sizes,
                        };
                        let _ = workspace.update(app, |_, cx| cx.emit(event));
                    }
                };
                let mut group = match direction {
                    SplitDirection::Horizontal => h_resizable(resizer_key),
                    SplitDirection::Vertical => v_resizable(resizer_key),
                }
                .with_state(&state);
                // The candidate resize only allows temporary changes to the Kit view; it is not possible to write the view-only preview back into the submitted layout.
                if !candidate_split
                    && self.candidate_preview.is_none()
                    && !self.candidate_interaction_locked
                {
                    group = group.on_resize(on_resize);
                }

                for (index, child) in children.iter().enumerate() {
                    let child_probe = match (
                        self.candidate_preview.as_ref(),
                        candidate_child_index,
                        measure_frame.as_ref(),
                    ) {
                        (Some(preview), Some(candidate_index), Some(frame))
                            if candidate_index == index =>
                        {
                            let mut ancestors = probe_context
                                .as_ref()
                                .filter(|probe| {
                                    &probe.preview == preview
                                        && probe.layout_generation == self.layout_generation
                                })
                                .map(|probe| probe.ancestors.clone())
                                .unwrap_or_default();
                            ancestors.push(SplitResizerAncestorProbe {
                                split_id: id.clone(),
                                direction: *direction,
                                child_index: index,
                                state: state.clone(),
                                group_bounds: frame.group_bounds.clone(),
                                child_bounds: frame.child_bounds.clone(),
                            });
                            Some(SplitCandidateProbeContext {
                                preview: preview.clone(),
                                layout_generation: self.layout_generation,
                                ancestors,
                            })
                        }
                        _ => None,
                    };
                    let child_view =
                        self.render_node(child, pane_count, theme, child_probe, window, cx);
                    let initial_size = seed_sizes
                        .as_ref()
                        .and_then(|sizes| sizes.get(index).copied())
                        .unwrap_or_else(|| {
                            let ratio = initial_sizes.get(index).copied().unwrap_or(1.0);
                            // Candidate topology must never inherit the Kit's 1000px placeholder basis.
                            px(if candidate_split {
                                100.0
                            } else {
                                (ratio * 1_000.0).max(120.0) as f32
                            })
                        });
                    let before = if index == 0 { 0. } else { 2. };
                    let after = if index + 1 == children.len() { 0. } else { 2. };
                    // For the split pane boundaries, use a 4px gap that does not overlap with the
                    // terminal cards. This ensures that there are no empty vertical or horizontal
                    // bars visible under transparent windows. At the same time, maintain the
                    // geometric consistency between the `measure_frame` border and the sub-area.
                    let mut panel_slot = match direction {
                        SplitDirection::Horizontal => div()
                            .size_full()
                            .flex()
                            .flex_row()
                            .when(before > 0., |slot| {
                                slot.child(
                                    div()
                                        .w(px(before))
                                        .h_full()
                                        .flex_shrink_0()
                                        .bg(theme.materials.workspace),
                                )
                            })
                            .child(
                                div()
                                    .flex_1()
                                    .min_w(px(0.))
                                    .h_full()
                                    .flex()
                                    .flex_col()
                                    .child(child_view),
                            )
                            .when(after > 0., |slot| {
                                slot.child(
                                    div()
                                        .w(px(after))
                                        .h_full()
                                        .flex_shrink_0()
                                        .bg(theme.materials.workspace),
                                )
                            }),
                        SplitDirection::Vertical => div()
                            .size_full()
                            .flex()
                            .flex_col()
                            .when(before > 0., |slot| {
                                slot.child(
                                    div()
                                        .h(px(before))
                                        .w_full()
                                        .flex_shrink_0()
                                        .bg(theme.materials.workspace),
                                )
                            })
                            .child(
                                div()
                                    .flex_1()
                                    .min_h(px(0.))
                                    .w_full()
                                    .flex()
                                    .flex_col()
                                    .child(child_view),
                            )
                            .when(after > 0., |slot| {
                                slot.child(
                                    div()
                                        .h(px(after))
                                        .w_full()
                                        .flex_shrink_0()
                                        .bg(theme.materials.workspace),
                                )
                            }),
                    };
                    if let Some(frame) = measure_frame.as_ref() {
                        let bounds = frame.child_bounds.clone();
                        panel_slot = panel_slot.on_prepaint(move |slot, _, _| {
                            if let Some(measured) = bounds.borrow_mut().get_mut(index) {
                                *measured = Some(slot);
                            }
                        });
                    }
                    group = group.child(resizable_panel().size(initial_size).child(panel_slot));
                }
                let element = group.into_any_element();
                if let Some(frame) = measure_frame {
                    let bounds = frame.group_bounds;
                    div()
                        .size_full()
                        .on_prepaint(move |group, _, _| {
                            *bounds.borrow_mut() = Some(group);
                        })
                        .child(element)
                        .into_any_element()
                } else {
                    element
                }
            }
        }
    }

    /// Each leaf provides rounded-ended cards; the title occupies only the remaining width and is
    /// truncated to avoid squeezing the control area and text in narrow split panes. Uncheck the
    /// “no bubbling activation” option for the target; uncheck “group sending” and “reopen
    /// entrance” to share a fixed slot, ensuring the control area in narrow split panes remains
    /// accessible. When the keyboard is turned off, only the native callback from the button
    /// provides the actual focus source, allowing the Root to perform limited transitions after
    /// ACK. Reconnect and directory replacement only disable the fixed split pane slots, without
    /// inserting placeholder text or changing the geometry of the terminals. During candidate
    /// creation, the entire set of title buttons is retained: only the split pane buttons are
    /// temporarily disabled, and the startup state is indicated by a fixed logo. This ensures that
    /// the toolbar does not jump horizontally, and the entry for turning off/canceling the split
    /// pane is always accessible, preventing any situations where measurements get stuck and
    /// prevent proper cleanup.
    ///
    /// @author kongweiguang
    fn render_pane(
        &self,
        pane_id: &PaneId,
        pane_count: usize,
        theme: ThemeTokens,
        probe_context: Option<SplitCandidateProbeContext>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let candidate_pane = self
            .candidate_preview
            .as_ref()
            .is_some_and(|preview| preview.pane_id == *pane_id);
        let preview_locked = self.candidate_preview.is_some();
        let pane_for_click = pane_id.clone();
        let pane_for_drag = pane_id.clone();
        let pane_for_swap = pane_id.clone();
        let pane_for_close = pane_id.clone();
        let header_projection = (self.pane_title_renderer)(pane_id);
        let title = header_projection.title;
        let tooltip_title = title.clone();
        let active = *pane_id == self.active_pane;
        let surface = PaneSurfaceStyle::resolve(theme, active);

        // During the candidate creation period, the split pane entry is only disabled and does not
        // disappear. Keeping the slot unchanged can prevent the narrow split pane from shifting
        // horizontally. At the same time, the cancel button remains available. Users can always
        // cancel the split pane when the measurement or connection process fails to progress
        // smoothly.
        let split_enabled = header_projection.split_enabled && !preview_locked;
        let split_disabled_reason = if preview_locked {
            crate::locale::text(
                "分屏正在准备，请稍后再试",
                "A split is being prepared; retry shortly",
            )
        } else {
            crate::locale::text(
                "终端目录同步中，请稍后分屏",
                "Terminal directory syncing; split shortly",
            )
        };

        let mut header =
            div()
                .id(format!("workspace-pane-header-{}", pane_id.as_str()))
                .h(px(32.))
                .w_full()
                .min_w(px(0.))
                .px_2()
                .flex()
                .items_center()
                .gap(px(2.))
                .bg(theme.materials.terminal_header)
                .text_color(if active {
                    theme.foreground
                } else {
                    theme.muted
                })
                .text_size(px(12.))
                // Sending selections for targets that are already part of a session is allowed; the candidate pane does not have any sessions yet, so only the slots in other panes remain unchanged.
                .children((pane_count >= 2 && !candidate_pane).then(|| {
                    pane_broadcast_control(pane_id.clone(), header_projection.broadcast, cx)
                }))
                .child(
                    div()
                        .id(format!("workspace-pane-title-{}", pane_id.as_str()))
                        .flex_1()
                        .min_w(px(0.))
                        .overflow_hidden()
                        .whitespace_nowrap()
                        .text_ellipsis()
                        .tooltip(move |window, cx| {
                            Tooltip::new(tooltip_title.clone()).build(window, cx)
                        })
                        .child(title.clone()),
                );

        let reconnecting = header_projection
            .session_action
            .as_ref()
            .is_some_and(|action| action.busy);
        if header_projection.session_disconnected || reconnecting {
            header = header.child(pane_connection_badge(
                pane_id,
                reconnecting,
                header_projection.session_action.as_ref(),
                theme,
            ));
        }

        if candidate_pane {
            // Replace the entire sentence with a short logo of fixed width, to avoid the prompt
            // text crowding out the operation buttons on the right side. Continuing to display
            // "Preparing" in the failed state can mislead users into waiting for the process to
            // complete. Therefore, the text and colors should be switched according to the actual
            // running stage.
            let (badge_label, badge_color) = if header_projection.candidate_failed {
                (
                    crate::locale::text("启动失败", "Start failed"),
                    theme.warning,
                )
            } else {
                (crate::locale::text("准备中…", "Preparing…"), theme.muted)
            };
            header = header.child(
                div()
                    .id(format!("workspace-pane-prepare-{}", pane_id.as_str()))
                    .debug_selector(|| "rr-workspace-pane-prepare".into())
                    .flex_none()
                    .px(px(4.))
                    .text_size(px(11.))
                    .text_color(badge_color)
                    .child(badge_label),
            );
        }

        let reconnect_enabled = header_projection
            .session_action
            .as_ref()
            .is_some_and(|action| {
                action.enabled && action.kind == PaneSessionActionKind::Reconnect
            });
        let recording = header_projection.recording;

        header = header
            .child(pane_session_action_button(
                pane_id.clone(),
                header_projection.session_action,
                header_projection.session_disconnected,
                cx,
            ))
            .child(split_button(
                SplitButtonSpec {
                    id: format!("pane-split-horizontal-after-{}", pane_id.as_str()),
                    icon: split_button_icon(SplitDirection::Horizontal),
                    label: crate::locale::text("在右侧分屏", "Split right"),
                    tooltip: crate::locale::text(
                        "向右分屏；右键选择要加入的主机",
                        "Split right with a host selected by right-click",
                    ),
                    pane_id: pane_id.clone(),
                    enabled: split_enabled,
                    disabled_reason: split_disabled_reason.clone(),
                    primary: SplitDirectionIntent {
                        direction: SplitDirection::Horizontal,
                        before: false,
                    },
                },
                header_projection.host_picker.clone(),
                cx,
            ))
            .child(split_button(
                SplitButtonSpec {
                    id: format!("pane-split-vertical-after-{}", pane_id.as_str()),
                    icon: split_button_icon(SplitDirection::Vertical),
                    label: crate::locale::text("在下方分屏", "Split below"),
                    tooltip: crate::locale::text(
                        "向下分屏；右键选择要加入的主机",
                        "Split below with a host selected by right-click",
                    ),
                    pane_id: pane_id.clone(),
                    enabled: split_enabled,
                    disabled_reason: split_disabled_reason,
                    primary: SplitDirectionIntent {
                        direction: SplitDirection::Vertical,
                        before: false,
                    },
                },
                header_projection.host_picker,
                cx,
            ));

        if !candidate_pane {
            if recording.available {
                header = header.child(pane_recording_button(pane_id.clone(), recording, theme, cx));
            }
            let zoomed = self.zoomed_pane.as_ref() == Some(pane_id);
            header = header.child(pane_more_actions_button(
                pane_id.clone(),
                PaneMoreMenuState {
                    pane_count,
                    zoomed,
                    preview_locked,
                    reconnect_enabled,
                    recording_available: recording.available,
                },
                theme,
                cx,
            ));
        }

        if self.zoomed_pane.as_ref() == Some(pane_id) {
            let pane_for_restore = pane_id.clone();
            let label = crate::locale::text("还原分屏", "Restore panes");
            header = header.child(
                Button::new(format!("pane-restore-{}", pane_id.as_str()))
                    .compact()
                    .ghost()
                    .icon(IconName::Minimize)
                    .w(px(22.))
                    .h(px(22.))
                    .flex_none()
                    .accessibility_label(label.clone())
                    .tooltip(label)
                    .on_click(cx.listener(move |panes, _, _, cx| {
                        cx.stop_propagation();
                        panes.zoomed_pane = None;
                        cx.emit(WorkspacePaneEvent::Activate(pane_for_restore.clone()));
                        cx.notify();
                    })),
            );
        }

        // Closing the candidate pane means canceling the unsent split pane; The Root will first cancel the creation and then reclaim the placeholder.
        let close_label = if candidate_pane {
            crate::locale::text("取消分屏", "Cancel split")
        } else if pane_count > 1 {
            crate::locale::text("关闭分屏", "Close pane")
        } else {
            crate::locale::text("关闭终端标签", "Close terminal tab")
        };
        header = header.child(
            Button::new(format!("pane-close-{}", pane_id.as_str()))
                .compact()
                .ghost()
                .icon(IconName::Close)
                .w(px(22.))
                .h(px(22.))
                // In the narrow split pane, the title is compressed first, rather than the buttons. This ensures that the close/cancel icons always remain within the title bar.
                .flex_none()
                .accessibility_label(close_label.clone())
                .tooltip(close_label)
                .tab_stop(true)
                .on_click(cx.listener(move |_, event: &ClickEvent, window, cx| {
                    cx.stop_propagation();
                    if event.is_keyboard() {
                        // GPUI has checked whether the focus has been moved between buttons when buttons are pressed/released. Only this closed callback is used to read the source, and Root cannot guess any buttons at will.
                        if let Some(close_focus) = window.focused(cx) {
                            cx.emit(WorkspacePaneEvent::CloseFromKeyboard {
                                pane_id: pane_for_close.clone(),
                                close_focus,
                            });
                        }
                    } else {
                        cx.emit(WorkspacePaneEvent::Close(pane_for_close.clone()));
                    }
                })),
        );

        let renderer = (self.pane_renderer)(pane_id, probe_context, window, cx);
        let preview_title = title;

        let pane_bounds = self.pane_bounds.clone();
        let measured_pane_id = pane_id.clone();
        let pane_generation = self.layout_generation;
        let mut pane = div()
            .id(format!("workspace-pane-{}", pane_id.as_str()))
            .flex_1()
            .min_w(px(0.))
            .min_h(px(0.))
            .flex()
            .flex_col()
            .overflow_hidden()
            .rounded(theme.radius_panel)
            .border_1()
            .border_color(surface.border)
            .child(header)
            .child(
                div()
                    .id(format!("workspace-pane-content-{}", pane_id.as_str()))
                    .flex_1()
                    .min_h(px(0.))
                    .child(renderer),
            )
            .on_prepaint(move |bounds, _, _| {
                pane_bounds
                    .borrow_mut()
                    .insert(measured_pane_id.clone(), (pane_generation, bounds));
            });

        if !preview_locked {
            pane = pane
                .on_click(cx.listener(move |_, _: &ClickEvent, _, cx| {
                    cx.emit(WorkspacePaneEvent::Activate(pane_for_click.clone()));
                }))
                .on_drag(pane_for_drag, move |_, _, _, cx| {
                    cx.new(|_| PaneDragPreview {
                        title: preview_title.clone(),
                    })
                })
                .drag_over::<PaneId>(move |style, _, _, _| {
                    style.border_2().border_color(theme.accent)
                })
                .on_drop(cx.listener(move |_, dragged: &PaneId, _, cx| {
                    if dragged != &pane_for_swap {
                        cx.emit(WorkspacePaneEvent::Swap {
                            first: dragged.clone(),
                            second: pane_for_swap.clone(),
                        });
                    }
                }));
        }
        pane
    }
}

/// Description of the "More Terminal Operations" menu item at the top of the page, used for rendering a group definition that is shared with unit tests.
///
/// @author kongweiguang
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct PaneMoreMenuEntry {
    action: PaneMoreAction,
    zh_label: &'static str,
    en_label: &'static str,
    enabled: bool,
}

/// Generate streamlined and end-to-end split pane header menu items based on three groups: "Session
/// and Search / Split Pane and View / Save and Cleanup". For single split pane or candidate
/// measurement periods, only multi-split pane options are disabled, without adding or removing menu
/// entries, maintaining a stable menu muscle memory.
///
/// @author kongweiguang
fn pane_more_menu_groups(
    pane_count: usize,
    zoomed: bool,
    preview_locked: bool,
    reconnect_enabled: bool,
    recording_available: bool,
) -> [Vec<PaneMoreMenuEntry>; 3] {
    let (zoom_zh, zoom_en) = if zoomed {
        ("还原分屏", "Restore panes")
    } else {
        ("放大分屏", "Zoom pane")
    };
    let multi_pane_enabled = pane_count > 1 && !preview_locked;
    [
        vec![
            PaneMoreMenuEntry {
                action: PaneMoreAction::Keybinding(KeybindingAction::TerminalSearch),
                zh_label: "搜索终端",
                en_label: "Search terminal",
                enabled: true,
            },
            PaneMoreMenuEntry {
                action: PaneMoreAction::Keybinding(KeybindingAction::TerminalDuplicateTab),
                zh_label: "复制当前会话",
                en_label: "Duplicate session",
                enabled: true,
            },
            PaneMoreMenuEntry {
                action: PaneMoreAction::Reconnect,
                zh_label: "重新连接",
                en_label: "Reconnect",
                enabled: reconnect_enabled && !preview_locked,
            },
        ],
        vec![
            PaneMoreMenuEntry {
                action: PaneMoreAction::Keybinding(KeybindingAction::TerminalToggleBroadcast),
                zh_label: "同步输入",
                en_label: "Broadcast input",
                enabled: multi_pane_enabled,
            },
            PaneMoreMenuEntry {
                action: PaneMoreAction::Keybinding(KeybindingAction::TerminalTogglePaneZoom),
                zh_label: zoom_zh,
                en_label: zoom_en,
                enabled: multi_pane_enabled,
            },
            PaneMoreMenuEntry {
                action: PaneMoreAction::Keybinding(KeybindingAction::TerminalZoomReset),
                zh_label: "还原字号",
                en_label: "Reset font size",
                enabled: true,
            },
        ],
        vec![
            PaneMoreMenuEntry {
                action: PaneMoreAction::ExportOutput,
                zh_label: "导出终端输出",
                en_label: "Export terminal output",
                enabled: recording_available,
            },
            PaneMoreMenuEntry {
                action: PaneMoreAction::OpenRecordings,
                zh_label: "查看录制记录",
                en_label: "View recordings",
                enabled: recording_available,
            },
            PaneMoreMenuEntry {
                action: PaneMoreAction::Keybinding(KeybindingAction::TerminalClearScrollback),
                zh_label: "清空终端与历史",
                en_label: "Clear terminal and scrollback",
                enabled: true,
            },
        ],
    ]
}

/// The independent recording control button on the right side of the split pane header: When not in
/// recording mode, it displays a 22×22 icon button with a quiet state. Clicking the button once
/// starts `.log` recording. During recording, it transforms into a prominent red dot capsule;
/// clicking the button once stops the recording. The right-click option always provides options for
/// format selection, recording records, and access to the directory.
///
/// @author kongweiguang
fn pane_recording_button(
    pane_id: PaneId,
    recording: PaneRecordingProjection,
    theme: ThemeTokens,
    cx: &mut Context<WorkspacePanes>,
) -> impl IntoElement {
    let panes_weak = cx.weak_entity();
    let click_pane_id = pane_id.clone();
    let menu_pane_id = pane_id.clone();
    let active_format_ext = match recording.format {
        Some(SessionLogFormat::AsciicastV2) => ".cast",
        _ => ".log",
    };
    let tooltip = if recording.pending {
        crate::locale::text("正在切换录制状态…", "Updating recording state…")
    } else if recording.active {
        crate::locale::text(
            format!("正在录制终端 ({active_format_ext}) · 点击停止；右键查看更多"),
            format!(
                "Recording terminal ({active_format_ext}) · click to stop; right-click for more"
            ),
        )
    } else {
        crate::locale::text(
            "开始录制终端 (.log)；右键选择格式或查看记录",
            "Start terminal recording (.log); right-click for format or recordings",
        )
    };
    let accessibility_label = if recording.active {
        crate::locale::text("停止录制终端", "Stop terminal recording")
    } else {
        crate::locale::text("开始录制终端", "Start terminal recording")
    };

    let mut trigger = Button::new(format!("pane-recording-{}", pane_id.as_str()))
        .compact()
        .ghost()
        .h(px(22.))
        .flex_none()
        .accessibility_label(accessibility_label)
        .tooltip(tooltip)
        .tab_stop(true)
        .disabled(recording.pending);

    if recording.pending {
        trigger = trigger.w(px(22.)).icon(Spinner::new());
    } else if recording.active {
        // During the recording process, the capsule declares hover/active colors through
        // ButtonCustomVariant. This prevents the direct invocation of InteractiveElement::hover on
        // the Kit Button, which could cause panics due to repeated setting during the rendering
        // phase.
        let recording_variant = ButtonCustomVariant::new(cx)
            .color(theme.error.opacity(0.38))
            .foreground(theme.error)
            .hover_foreground(theme.error)
            .hover(theme.error.opacity(0.22))
            .active(theme.error.opacity(0.28));
        trigger = trigger
            .custom(recording_variant)
            .px(px(6.))
            .rounded_full()
            .bg(theme.error.opacity(0.14))
            .border_1()
            .border_color(theme.error.opacity(0.38))
            .text_color(theme.error)
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(4.))
                    .child(
                        div()
                            .w(px(6.))
                            .h(px(6.))
                            .rounded_full()
                            .flex_shrink_0()
                            .bg(theme.error),
                    )
                    .child(
                        div()
                            .text_size(px(11.))
                            .font_weight(gpui_kit::FontWeight::MEDIUM)
                            .child(crate::locale::text("录制中", "REC")),
                    ),
            );
    } else {
        trigger = trigger.w(px(22.)).icon(IconName::CircleDot);
    }

    if !recording.pending {
        let action = if recording.active {
            PaneRecordingAction::Stop
        } else {
            PaneRecordingAction::ToggleDefault
        };
        trigger = trigger.on_click(cx.listener(move |_, _: &ClickEvent, _, cx| {
            cx.stop_propagation();
            cx.emit(WorkspacePaneRecordingEvent {
                pane_id: click_pane_id.clone(),
                action,
            });
        }));
    }

    let is_active = recording.active;
    let is_pending = recording.pending;
    div()
        .id(format!("pane-recording-slot-{}", pane_id.as_str()))
        .flex_none()
        .on_click(|_, _, cx| cx.stop_propagation())
        .child(trigger)
        .context_menu(move |menu, _, _| {
            let mut menu = crate::ui_popup::context_menu(menu, theme, Some(px(196.)));
            if is_active {
                let panes = panes_weak.clone();
                let pane_id = menu_pane_id.clone();
                let mut stop_item =
                    PopupMenuItem::new(crate::locale::text("停止录制", "Stop recording"))
                        .disabled(is_pending);
                if !is_pending {
                    stop_item = stop_item.on_click(move |_, _, app| {
                        let _ = panes.update(app, |_, cx| {
                            cx.emit(WorkspacePaneRecordingEvent {
                                pane_id: pane_id.clone(),
                                action: PaneRecordingAction::Stop,
                            });
                        });
                    });
                }
                menu = menu.item(stop_item);
            } else {
                let panes_log = panes_weak.clone();
                let pane_log = menu_pane_id.clone();
                let mut log_item = PopupMenuItem::new(crate::locale::text(
                    "录制纯文本 (.log)",
                    "Record plain text (.log)",
                ))
                .disabled(is_pending);
                if !is_pending {
                    log_item = log_item.on_click(move |_, _, app| {
                        let _ = panes_log.update(app, |_, cx| {
                            cx.emit(WorkspacePaneRecordingEvent {
                                pane_id: pane_log.clone(),
                                action: PaneRecordingAction::Start(SessionLogFormat::PlainText),
                            });
                        });
                    });
                }
                let panes_cast = panes_weak.clone();
                let pane_cast = menu_pane_id.clone();
                let mut cast_item = PopupMenuItem::new(crate::locale::text(
                    "录制终端回放 (.cast)",
                    "Record terminal replay (.cast)",
                ))
                .disabled(is_pending);
                if !is_pending {
                    cast_item = cast_item.on_click(move |_, _, app| {
                        let _ = panes_cast.update(app, |_, cx| {
                            cx.emit(WorkspacePaneRecordingEvent {
                                pane_id: pane_cast.clone(),
                                action: PaneRecordingAction::Start(SessionLogFormat::AsciicastV2),
                            });
                        });
                    });
                }
                menu = menu.item(log_item).item(cast_item);
            }
            let panes_history = panes_weak.clone();
            let pane_history = menu_pane_id.clone();
            let panes_dir = panes_weak.clone();
            let pane_dir = menu_pane_id.clone();
            menu.separator()
                .item(
                    PopupMenuItem::new(crate::locale::text("查看录制记录", "View recordings"))
                        .on_click(move |_, _, app| {
                            let _ = panes_history.update(app, |_, cx| {
                                cx.emit(WorkspacePaneRecordingEvent {
                                    pane_id: pane_history.clone(),
                                    action: PaneRecordingAction::OpenRecordings,
                                });
                            });
                        }),
                )
                .item(
                    PopupMenuItem::new(crate::locale::text(
                        "打开录制目录",
                        "Open recordings folder",
                    ))
                    .on_click(move |_, _, app| {
                        let _ = panes_dir.update(app, |_, cx| {
                            cx.emit(WorkspacePaneRecordingEvent {
                                pane_id: pane_dir.clone(),
                                action: PaneRecordingAction::OpenDirectory,
                            });
                        });
                    }),
                )
        })
}

/// The status snapshot of the "More Terminal Operations" menu on the split pane page, eliminating `pane_more_actions_button` multi-parameter suppression.
///
/// @author kongweiguang
struct PaneMoreMenuState {
    pane_count: usize,
    zoomed: bool,
    preview_locked: bool,
    reconnect_enabled: bool,
    recording_available: bool,
}

/// On the right side of the split pane header, there is a unique 22×22 `···` progressive expansion
/// menu. It does not add any new toolbar rows nor occupies any space for the title. Clicking on the
/// items triggers a typed action event of type `PaneId`. The host first focuses on it before
/// reusing the unified distribution entry point.
///
/// @author kongweiguang
fn pane_more_actions_button(
    pane_id: PaneId,
    state: PaneMoreMenuState,
    theme: ThemeTokens,
    cx: &mut Context<WorkspacePanes>,
) -> impl IntoElement {
    let label = crate::locale::text("更多终端操作", "More terminal actions");
    let panes_weak = cx.weak_entity();
    let groups = pane_more_menu_groups(
        state.pane_count,
        state.zoomed,
        state.preview_locked,
        state.reconnect_enabled,
        state.recording_available,
    );
    let menu_pane_id = pane_id.clone();
    let trigger = Button::new(format!("pane-more-actions-{}", pane_id.as_str()))
        .compact()
        .ghost()
        .icon(IconName::Ellipsis)
        .w(px(22.))
        .h(px(22.))
        .flex_none()
        .accessibility_label(label.clone())
        .tooltip(label)
        .tab_stop(true)
        .dropdown_menu_with_anchor(Anchor::TopRight, move |menu, _, _| {
            let mut menu = crate::ui_popup::dropdown_menu(menu, theme)
                .min_w(px(204.))
                .max_h(px(420.));
            for (group_index, group) in groups.iter().enumerate() {
                if group_index > 0 {
                    menu = menu.separator();
                }
                for entry in group {
                    let panes_weak = panes_weak.clone();
                    let pane_id = menu_pane_id.clone();
                    let action = entry.action;
                    let enabled = entry.enabled;
                    let mut item =
                        PopupMenuItem::new(crate::locale::text(entry.zh_label, entry.en_label))
                            .disabled(!enabled);
                    if enabled {
                        item = item.on_click(move |_, _, app| {
                            let _ = panes_weak.update(app, |_, cx| {
                                cx.emit(WorkspacePaneTerminalActionEvent {
                                    pane_id: pane_id.clone(),
                                    action,
                                });
                            });
                        });
                    }
                    menu = menu.item(item);
                }
            }
            menu
        })
        .auto_flip();

    // Prevent clicks from being routed to the outer panel cards. This helps avoid accidentally clicking on regular cards when the menu is displayed. Enable this feature if needed.
    div()
        .id(format!("pane-more-actions-slot-{}", pane_id.as_str()))
        .flex_none()
        .on_click(|_, _, cx| cx.stop_propagation())
        .child(trigger)
}

/// Check and re-enable the shared 22px hit area. The callback function will only submit intentions, while bubbling is prevented to maintain the original focus semantics of “current target”.
///
/// @author kongweiguang
fn pane_broadcast_control(
    pane_id: PaneId,
    projection: PaneBroadcastProjection,
    cx: &mut Context<WorkspacePanes>,
) -> AnyElement {
    if projection.visible {
        Checkbox::new(format!("pane-broadcast-target-{}", pane_id.as_str()))
            .w(px(22.))
            .h(px(22.))
            .flex_none()
            .flex()
            .items_center()
            .justify_center()
            .checked(projection.selected)
            .disabled(!projection.enabled)
            .accessibility_label(crate::locale::text(
                "选择群发目标",
                "Select broadcast target",
            ))
            .tooltip(crate::locale::text(
                "选择群发目标",
                "Select broadcast target",
            ))
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_change(cx.listener(move |_, _, _, cx| {
                cx.stop_propagation();
                cx.emit(WorkspacePaneEvent::ToggleBroadcastTarget {
                    pane_id: pane_id.clone(),
                });
            }))
            .into_any_element()
    } else {
        Button::new(format!("pane-show-broadcast-{}", pane_id.as_str()))
            .compact()
            .ghost()
            .icon(IconName::Send)
            .w(px(22.))
            .h(px(22.))
            .flex_none()
            .accessibility_label(crate::locale::text("显示群发栏", "Show broadcast bar"))
            .tooltip(crate::locale::text("显示群发栏", "Show broadcast bar"))
            .on_click(cx.listener(move |_, _, _, cx| {
                cx.stop_propagation();
                cx.emit(WorkspacePaneEvent::ShowBroadcast {
                    pane_id: pane_id.clone(),
                });
            }))
            .into_any_element()
    }
}

impl Render for WorkspacePanes {
    /// The ineffective recovery layout causes visible errors; the candidate period no longer covers the entire transparent shield, and the color scheme shares the main projection with the workbench.
    ///
    /// @author kongweiguang
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = ThemeTokens::current(window, cx).for_workbench();
        if self.layout.validate().is_err() {
            return div()
                .id("workspace-invalid-layout")
                .w_full()
                .h_full()
                .flex()
                .items_center()
                .justify_center()
                .bg(theme.materials.workspace)
                .text_color(theme.error)
                .child(crate::locale::text(
                    "终端分屏布局无效，请从工作区恢复会话",
                    "The terminal pane layout is invalid. Restore the session from the workspace.",
                ))
                .into_any_element();
        }
        let pane_count = self.layout.pane_ids().len();
        // The input isolation for the candidate measurement period is achieved by prohibiting
        // elements that interact with the pane using separators. The shield that covers the entire
        // workspace will be canceled along with the split pane and title bar closure. This is
        // precisely why cleanup cannot be carried out after the issue occurs, so this method is no
        // longer used.
        if let Some(pane_id) = self.zoomed_pane.clone() {
            return self
                .render_pane(&pane_id, pane_count, theme, None, window, cx)
                .into_any_element();
        }
        self.render_node(&self.layout.clone(), pane_count, theme, None, window, cx)
            .into_any_element()
    }
}

/// The zoom effect is disabled when the enlarged panel is closed, or when the interface reverts to a single panel configuration. The focus also follows the actual target during navigation.
///
/// @author kongweiguang
fn zoom_for_projection(
    zoomed: Option<&PaneId>,
    layout: &TerminalLayoutNode,
    focused: &PaneId,
    preview_active: bool,
) -> Option<PaneId> {
    let zoomed = zoomed?;
    if preview_active || layout.pane_ids().len() <= 1 || !layout.contains_pane(zoomed) {
        return None;
    }
    layout.contains_pane(focused).then(|| focused.clone())
}

#[cfg(test)]
#[path = "../../tests/unit/workspace_pane_zoom_wp3b.rs"]
mod zoom_tests;

/// Normalize the actual UI size using the stable ID of adjacent children, ignoring snapshots with IDs of 0, infinity, or those that have not been laid out yet.
pub fn normalize_child_sizes(child_ids: &[String], pixels: &[Pixels]) -> Option<SplitLayoutSizes> {
    if child_ids.len() < 2 || child_ids.len() != pixels.len() {
        return None;
    }
    let unique_ids = child_ids.iter().collect::<BTreeSet<_>>();
    if unique_ids.len() != child_ids.len() || child_ids.iter().any(|id| id.is_empty()) {
        return None;
    }
    let raw_sizes = pixels.iter().map(|size| size.to_f64()).collect::<Vec<_>>();
    if raw_sizes
        .iter()
        .any(|size| !size.is_finite() || *size <= 0.0)
    {
        return None;
    }
    let total = raw_sizes.iter().sum::<f64>();
    if !total.is_finite() || total <= 0.0 {
        return None;
    }
    Some(
        child_ids
            .iter()
            .cloned()
            .zip(raw_sizes.into_iter().map(|size| size / total))
            .collect(),
    )
}

/// Establish a stable initial ratio based on the verified weight mappings. If there are errors or missing weights, they will be reverted to a uniform distribution.
fn normalized_initial_sizes(child_ids: &[String], stored: Option<&SplitLayoutSizes>) -> Vec<f64> {
    let values = child_ids
        .iter()
        .map(|id| {
            stored
                .and_then(|sizes| sizes.get(id))
                .copied()
                .unwrap_or(1.0)
        })
        .collect::<Vec<_>>();
    let total = values.iter().sum::<f64>();
    if !total.is_finite()
        || total <= 0.0
        || values
            .iter()
            .any(|value| !value.is_finite() || *value <= 0.0)
    {
        let equal = 1.0 / child_ids.len().max(1) as f64;
        return vec![equal; child_ids.len()];
    }
    values.into_iter().map(|value| value / total).collect()
}

/// Use the existing workspace v3 key rules to associate proportions and layouts with children, without relying on the drawing order to generate identities.
fn layout_child_id(node: &TerminalLayoutNode) -> String {
    match node {
        TerminalLayoutNode::Pane { pane_id } => pane_id.as_str().to_owned(),
        TerminalLayoutNode::Split { id, .. } => id.clone(),
    }
}

/// Find a direct child node that contains the candidate pane, and maintain the order of the Resizable slot consistent with the recursive probe path.
///
/// @author kongweiguang
fn candidate_path_child_index(
    children: &[TerminalLayoutNode],
    candidate_pane_id: &PaneId,
) -> Option<usize> {
    children
        .iter()
        .position(|child| child.contains_pane(candidate_pane_id))
}

/// The split topology is compared, but the resizing ratios are ignored. Only when there are changes to the pane/tree structure will the cache status of the control library be recreated.
fn same_layout_structure(first: &TerminalLayoutNode, second: &TerminalLayoutNode) -> bool {
    match (first, second) {
        (
            TerminalLayoutNode::Pane { pane_id: first_id },
            TerminalLayoutNode::Pane { pane_id: second_id },
        ) => first_id == second_id,
        (
            TerminalLayoutNode::Split {
                id: first_id,
                direction: first_direction,
                children: first_children,
                ..
            },
            TerminalLayoutNode::Split {
                id: second_id,
                direction: second_direction,
                children: second_children,
                ..
            },
        ) => {
            first_id == second_id
                && first_direction == second_direction
                && first_children.len() == second_children.len()
                && first_children
                    .iter()
                    .zip(second_children)
                    .all(|(first, second)| same_layout_structure(first, second))
        }
        _ => false,
    }
}

/// Find the deepest resizable node that effectively separates the candidate new pane from its source, thereby avoiding incorrect measurements on ancestor groups.
///
/// @author kongweiguang
fn find_candidate_split_id(
    layout: &TerminalLayoutNode,
    source_pane_id: &PaneId,
    candidate_pane_id: &PaneId,
) -> Option<String> {
    let TerminalLayoutNode::Split { id, children, .. } = layout else {
        return None;
    };
    for child in children {
        if let Some(found) = find_candidate_split_id(child, source_pane_id, candidate_pane_id) {
            return Some(found);
        }
    }
    let source_child = children
        .iter()
        .position(|child| child.contains_pane(source_pane_id));
    let candidate_child = children
        .iter()
        .position(|child| child.contains_pane(candidate_pane_id));
    (source_child.is_some() && candidate_child.is_some() && source_child != candidate_child)
        .then(|| id.clone())
}

/// Confirm the candidate split direction. It is necessary to ensure that the actual logical dimensions of the source slots match those of the target slot.
///
/// @author kongweiguang
fn candidate_split_direction(
    layout: &TerminalLayoutNode,
    preview: &SplitCandidatePreview,
) -> Option<SplitDirection> {
    let TerminalLayoutNode::Split { id, direction, .. } = layout else {
        return None;
    };
    if find_candidate_split_id(layout, &preview.source_pane_id, &preview.pane_id).as_deref()
        == Some(id.as_str())
    {
        return Some(*direction);
    }
    match layout {
        TerminalLayoutNode::Split { children, .. } => children
            .iter()
            .find_map(|child| candidate_split_direction(child, preview)),
        TerminalLayoutNode::Pane { .. } => None,
    }
}

/// The source pane’s corresponding real-world logic boundaries are projected onto the candidate split axes, allowing for pixel-based initialization during the first frame of the game.
///
/// @author kongweiguang
fn axis_extent(bounds: Bounds<Pixels>, direction: SplitDirection) -> Pixels {
    match direction {
        SplitDirection::Horizontal => bounds.size.width,
        SplitDirection::Vertical => bounds.size.height,
    }
}

/// Use the real source slots and candidate ratios to avoid using Kit’s default large panel basis; the 100px minimum size is still subject to Kit’s panel constraints.
///
/// @author kongweiguang
fn initial_panel_sizes(extent: Pixels, ratios: &[f64]) -> Vec<Pixels> {
    let total = extent.to_f64();
    if !total.is_finite() || total <= 0.0 || ratios.is_empty() {
        return Vec::new();
    }
    ratios
        .iter()
        .map(|ratio| px((total * ratio).max(100.0) as f32))
        .collect()
}

/// The split pane only requires carrying the direction of the area and the front-back position, so that the main button and the right-click menu can share this information.
///
/// @author kongweiguang
#[derive(Clone, Copy)]
struct SplitDirectionIntent {
    direction: SplitDirection,
    before: bool,
}

/// The button, the focused target, and the reverse menu intention should all come from the same snapshot.
///
/// @author kongweiguang
struct SplitButtonSpec {
    id: String,
    icon: IconName,
    label: SharedString,
    tooltip: SharedString,
    pane_id: PaneId,
    enabled: bool,
    /// The reason for disabling is provided by the caller: Directory synchronization and split pane preparation share the same slot, but they cannot impersonate each other.
    disabled_reason: SharedString,
    primary: SplitDirectionIntent,
}

/// Two fixed buttons each determine the split pane direction; the right-click button only anchors
/// the host list and freezes the original pane as well as the requesting generation. In disabled
/// state, both left-click and popover requests are prevented, ensuring that the outer popover does
/// not bypass the unavailable state of the button.
///
/// @author kongweiguang
fn split_button(
    spec: SplitButtonSpec,
    picker: Option<HostPickerPopoverProjection>,
    cx: &mut Context<WorkspacePanes>,
) -> impl IntoElement {
    let SplitButtonSpec {
        id,
        icon,
        label,
        tooltip,
        pane_id,
        enabled,
        disabled_reason,
        primary,
    } = spec;
    let view = cx.entity();
    let picker_matches = picker.as_ref().is_some_and(|picker| {
        picker.request.pane_id == pane_id
            && picker.request.direction == primary.direction
            && picker.request.before == primary.before
    });
    let open = picker_matches && enabled;
    let request_generation = picker
        .as_ref()
        .map_or(0, |picker| picker.request.generation);
    let focus_handle = picker.as_ref().map(|picker| picker.focus_handle.clone());
    let content = picker.as_ref().map(|picker| picker.content.clone());
    let choose_pane_id = pane_id.clone();
    host_picker_popover(HostPickerPopoverConfig {
        id: id.clone().into(),
        trigger: Button::new(format!("{id}-trigger"))
            .compact()
            .ghost()
            .icon(icon)
            .w(px(22.))
            .h(px(22.))
            .accessibility_label(label.clone())
            .tooltip(if enabled { tooltip } else { disabled_reason })
            .tab_stop(true)
            .disabled(!enabled)
            .on_click(cx.listener(move |_, _: &ClickEvent, _, cx| {
                cx.stop_propagation();
                if enabled {
                    cx.emit(split_event(pane_id.clone(), primary));
                }
            })),
        mouse_button: MouseButton::Right,
        open,
        trigger_style: StyleRefinement::default().w(px(22.)).h(px(22.)).flex_none(),
        focus_handle,
        on_open_change: move |open: &bool, _: &mut Window, app: &mut gpui_kit::App| {
            let pane_id = choose_pane_id.clone();
            let generation = request_generation;
            view.update(app, |_, cx| {
                if *open && enabled {
                    cx.emit(split_target_request_event(pane_id, primary));
                } else if picker_matches {
                    cx.emit(WorkspacePaneEvent::CancelSplitTarget {
                        pane_id,
                        direction: primary.direction,
                        before: primary.before,
                        request_generation: generation,
                    });
                }
            });
        },
        content: move |_: &mut gpui_kit::component::popover::PopoverState,
                       _: &mut Window,
                       _: &mut Context<gpui_kit::component::popover::PopoverState>|
              -> AnyElement {
            content
                .clone()
                .map(|content| content.into_any_element())
                .unwrap_or_else(|| div().id("split-target-picker-pending").into_any_element())
        },
    })
}

/// Reconnect and canceling reconnection share the same icon slot to avoid adding additional
/// controls during disconnection. Clicking to continue using a rendering-bound/attempt that is
/// frozen prevents changes in session identity verification through icons. Both manual reconnection
/// and automatic reconnection by the backend can be canceled. Canceling cleanup disables the
/// operation and indicates the current status. The same interface is used for both running and
/// disconnected states; when disconnected, the button changes to a warning style with a
/// corresponding title bar indicator. Only when disconnected or busy does the Tab focus ring
/// appear, preventing accidentally clicking the restart button on terminals that are still running
/// smoothly.
///
/// @author kongweiguang
fn pane_session_action_button(
    pane_id: PaneId,
    action: Option<PaneSessionActionProjection>,
    disconnected: bool,
    cx: &mut Context<WorkspacePanes>,
) -> impl IntoElement {
    let kind = action.as_ref().map(|action| action.kind);
    let enabled = action.as_ref().is_some_and(|action| action.enabled);
    let busy = action.as_ref().is_some_and(|action| action.busy);
    let auto_reconnecting = action
        .as_ref()
        .is_some_and(|action| action.auto_reconnecting);
    let attempt = action.as_ref().map_or(0, |action| action.attempt);
    let max_attempts = action.as_ref().map_or(0, |action| action.max_attempts);
    let last_error = action
        .as_ref()
        .and_then(|action| action.last_error.as_deref())
        .filter(|reason| !reason.trim().is_empty())
        .map(str::to_owned);
    let binding = action.as_ref().map(|action| action.binding.clone());
    let attempt_id = action.as_ref().and_then(|action| action.attempt_id);
    let label: SharedString = match kind {
        Some(PaneSessionActionKind::Reconnect) if busy => {
            crate::locale::text("正在重新连接", "Reconnecting")
        }
        Some(PaneSessionActionKind::Reconnect) if disconnected => {
            if let Some(reason) = last_error.as_deref() {
                crate::locale::text(
                    format!("终端未连接（{reason}），按 Enter 或点击重新连接"),
                    format!("Terminal disconnected ({reason}); press Enter or click to reconnect"),
                )
            } else {
                crate::locale::text(
                    "终端未连接，按 Enter 或点击重新连接",
                    "Terminal is not connected; press Enter or click to reconnect",
                )
            }
        }
        Some(PaneSessionActionKind::Reconnect) => {
            crate::locale::text("重新连接当前终端", "Reconnect terminal")
        }
        Some(PaneSessionActionKind::CancelReconnect) if !enabled => {
            crate::locale::text("正在取消重新连接", "Cancelling reconnect")
        }
        Some(PaneSessionActionKind::CancelReconnect)
            if auto_reconnecting && attempt > 0 && max_attempts > 0 =>
        {
            crate::locale::text(
                format!("正在自动重连 ({attempt}/{max_attempts})，点击取消"),
                format!("Reconnecting automatically ({attempt}/{max_attempts}); click to cancel"),
            )
        }
        Some(PaneSessionActionKind::CancelReconnect) => {
            crate::locale::text("取消重新连接", "Cancel reconnect")
        }
        None if disconnected => crate::locale::text(
            "终端未连接，当前没有可执行的重连操作",
            "Terminal is not connected; no reconnect action is available yet",
        ),
        None => crate::locale::text("当前没有可执行的会话操作", "No session action available"),
    };
    // Only the executable reconnection is emphasized; the cancel reconnection uses the same icon as normal, to avoid rendering interrupted operations as alarms.
    let emphasize =
        disconnected && enabled && matches!(kind, Some(PaneSessionActionKind::Reconnect));
    let mut button = Button::new(format!("pane-session-action-{}", pane_id.as_str())).compact();
    button = if emphasize {
        button.warning()
    } else {
        button.ghost()
    };
    // In the busy state, it directly mounts Spinner instead of the static LoaderCircle. During
    // manual and automatic reconnection, the button continues to have a rotating animation, and it
    // is not blocked by Button::loading when clicked, thus providing stable support for canceling
    // clicks.
    button = if busy {
        button.icon(Spinner::new())
    } else {
        button.icon(IconName::RefreshCw)
    };
    let mut button = button
        .w(px(22.))
        .h(px(22.))
        .flex_shrink_0()
        .accessibility_label(label.clone())
        .tooltip(label)
        .tab_stop(disconnected || busy)
        .disabled(!enabled);
    if enabled && let (Some(binding), Some(kind)) = (binding, kind) {
        button = button.on_click(cx.listener(move |_, _: &ClickEvent, _, cx| {
            cx.stop_propagation();
            cx.emit(WorkspacePaneSessionActionEvent {
                pane_id: pane_id.clone(),
                binding: binding.clone(),
                kind,
                attempt_id,
            });
        }));
    }
    button
}

/// The status markers for connections occupy the same narrow space in the title bar. During
/// reconnection, they use a neutral color, while during disconnection, they use a warning color.
/// The Chinese characters are also arranged so that there is no horizontal overlap between them.
/// Detailed information about the reconnection progress and the reasons for the disconnection are
/// displayed in the hover prompts, without disrupting the layout of the title bar.
///
/// @author kongweiguang
fn pane_connection_badge(
    pane_id: &PaneId,
    reconnecting: bool,
    action: Option<&PaneSessionActionProjection>,
    theme: ThemeTokens,
) -> impl IntoElement {
    let (label, background, foreground) = if reconnecting {
        (
            crate::locale::text("重连中", "Reconnecting"),
            theme.secondary,
            theme.muted,
        )
    } else {
        (
            crate::locale::text("未连接", "Not connected"),
            theme.warning.opacity(0.16),
            theme.warning,
        )
    };
    let badge_tooltip = pane_connection_badge_tooltip(reconnecting, action);
    let mut badge = div()
        .id(format!("workspace-pane-disconnected-{}", pane_id.as_str()))
        .flex_shrink_0()
        .px_1()
        .rounded(theme.radius_sm)
        .bg(background)
        .text_color(foreground)
        .text_size(px(11.))
        .child(label);
    if let Some(tooltip_text) = badge_tooltip {
        badge =
            badge.tooltip(move |window, cx| Tooltip::new(tooltip_text.clone()).build(window, cx));
    }
    badge
}

/// Generate hover descriptions for the status indicators in the title bar; only use progress and failure messages that have been masked by the backend.
///
/// @author kongweiguang
fn pane_connection_badge_tooltip(
    reconnecting: bool,
    action: Option<&PaneSessionActionProjection>,
) -> Option<SharedString> {
    let action = action?;
    let reason = action
        .last_error
        .as_deref()
        .filter(|text| !text.trim().is_empty());
    if reconnecting && action.auto_reconnecting && action.attempt > 0 && action.max_attempts > 0 {
        let progress = format!("{}/{}", action.attempt, action.max_attempts);
        return Some(match reason {
            Some(reason) => crate::locale::text(
                format!("正在自动重连 ({progress})：{reason}"),
                format!("Reconnecting automatically ({progress}): {reason}"),
            ),
            None => crate::locale::text(
                format!("正在自动重连 ({progress})"),
                format!("Reconnecting automatically ({progress})"),
            ),
        });
    }
    reason.map(|reason| {
        if reconnecting {
            crate::locale::text(
                format!("正在重新连接：{reason}"),
                format!("Reconnecting: {reason}"),
            )
        } else {
            crate::locale::text(
                format!("连接已断开：{reason}；按 Enter 或点击右侧按钮重连"),
                format!("Disconnected: {reason}; press Enter or click the button to reconnect"),
            )
        }
    })
}

/// The split pane direction should be mapped to fixed icons that do not suggest the opening or closing of drawers, to avoid visual inversion of graphics after repainting.
///
/// @author kongweiguang
fn split_button_icon(direction: SplitDirection) -> IconName {
    match direction {
        SplitDirection::Horizontal => IconName::Columns2,
        SplitDirection::Vertical => IconName::Rows2,
    }
}

/// Convert the main button click or right-click action into a similar type of event. It’s important to keep the PaneId intact when the menu is open.
///
/// @author kongweiguang
fn split_event(pane_id: PaneId, intent: SplitDirectionIntent) -> WorkspacePaneEvent {
    WorkspacePaneEvent::Split {
        pane_id,
        direction: intent.direction,
        before: intent.before,
    }
}

/// The explicit target selection retains the direction and source of the trigger button. The terminal panel will not be activated when the menu is opened or items are selected.
///
/// @author kongweiguang
fn split_target_request_event(pane_id: PaneId, intent: SplitDirectionIntent) -> WorkspacePaneEvent {
    WorkspacePaneEvent::ChooseSplitTarget {
        pane_id,
        direction: intent.direction,
        before: intent.before,
    }
}

/// The split pane drag-and-drop preview only displays the Pane icon, without cloning terminal entities or running resources.
struct PaneDragPreview {
    title: SharedString,
}

impl Render for PaneDragPreview {
    /// Drag the card to synchronize the theme of the main window. The dragging process will not cause any flickering during the process of selecting the default color scheme for components.
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = ThemeTokens::current(window, cx).for_workbench();
        div()
            .px_3()
            .py_2()
            .rounded_md()
            .bg(theme.materials.panel)
            .text_color(theme.foreground)
            .child(self.title.clone())
    }
}

#[cfg(test)]
#[path = "../../tests/unit/workspace_panes_directions.rs"]
mod tests;

#[cfg(test)]
#[path = "../../tests/unit/workspace_panes_candidate_path.rs"]
mod candidate_path_tests;

#[cfg(test)]
#[path = "../../tests/unit/workspace_panes_candidate_header.rs"]
mod candidate_header_tests;

#[cfg(test)]
#[path = "../../tests/unit/workspace_panes_surface.rs"]
mod surface_tests;
