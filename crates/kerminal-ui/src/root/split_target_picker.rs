//! Split pane target selection popover; responsible only for searching, explicitly selecting, and disabling, without initiating connections or changing the workspace.
//!
//! @author kongweiguang

use std::{
    collections::{BTreeSet, VecDeque},
    rc::Rc,
};

use gpui_kit::{
    AnyView, App, AppContext as _, Context, Entity, EventEmitter, FocusHandle, Focusable as _,
    IntoElement, Render, SharedString, Subscription, Window,
    component::button::{Button, ButtonVariants as _},
    component::input::{InputEvent, InputState},
    prelude::*,
    px,
};
use kerminal_core::model::identity::{PaneId, SessionId, TabId};
use kerminal_core::{connections::management::HostGroup, workspace::WorkspaceTargetRef};

use crate::features::{
    connections::HostNavigation,
    host_picker::{
        HostPickerGroup, HostPickerList, HostPickerListMessage, HostPickerMultiSelect,
        HostPickerOption, HostPickerPopoverProjection, HostPickerPopoverRequest,
        HostPickerRowSelection, toggled_host_keys,
    },
    workspace_controller::WorkspaceSplitTargetOption,
};

use super::{PendingPaneFocusIntent, RootView};

/// When the menu is opened, the original tab/pane/session and the split pane direction become frozen. Upon confirmation, the Root will re-check whether this identity is still valid.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct SplitTargetPickerRequest {
    pub tab_id: TabId,
    pub pane_id: PaneId,
    pub source_session_id: SessionId,
    pub direction: kerminal_core::model::workspace::SplitDirection,
    pub before: bool,
    pub request_generation: u64,
}

impl SplitTargetPickerRequest {
    /// When the session pane is replaced, closed, or loses its original tab owner, the late confirmation will be rejected, and the action will not be redirected to the new session.
    ///
    /// @author kongweiguang
    pub(super) fn matches_source(
        &self,
        tab_id: &TabId,
        pane_id: &PaneId,
        session_id: Option<&SessionId>,
        ready: bool,
    ) -> bool {
        ready
            && &self.tab_id == tab_id
            && &self.pane_id == pane_id
            && session_id == Some(&self.source_session_id)
    }
}

/// Only the sources that have been captured by Root will be returned to the selected target. The resource lifecycle remains within the unique Root restore path.
#[derive(Clone, Debug, PartialEq)]
pub(super) enum SplitTargetPickerEvent {
    Confirm {
        request: SplitTargetPickerRequest,
        target: WorkspaceSplitTargetOption,
    },
    /// Multiple selections can be opened in batches. The Root starts the next target serially after each session ACK.
    ConfirmMany {
        request: SplitTargetPickerRequest,
        targets: Vec<WorkspaceSplitTargetOption>,
    },
}

/// Select the popover without holding any connection configurations. The target will be recalculated based on the current group projection of HostNavigation.
pub(super) struct SplitTargetPicker {
    navigation: Option<Entity<HostNavigation>>,
    search: Entity<InputState>,
    _search_subscription: Subscription,
    query: String,
    request: Option<SplitTargetPickerRequest>,
    status: Option<SharedString>,
    return_focus: Option<FocusHandle>,
    /// Select the option to save the data based on the host. The grouped rows will only include hosts within the same group. There is no need to distinguish between “directories” and “hosts” when using this feature.
    selected_keys: BTreeSet<String>,
    /// For Shift-selective anchor points, use the “stable line” key; after finding hidden anchors, they are re-established in the next line.
    selection_anchor: Option<String>,
}

impl EventEmitter<SplitTargetPickerEvent> for SplitTargetPicker {}

impl SplitTargetPicker {
    /// The search input and menu sharing features focus on traps; both local and remote systems use the same host directory. Internal storage types are not considered as part of the second category of navigation options.
    ///
    /// @author kongweiguang
    pub(super) fn new(
        navigation: Option<Entity<HostNavigation>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let search = cx.new(|cx| {
            InputState::new(window, cx).placeholder(crate::locale::text(
                "搜索主机、地址、协议或分组",
                "Search hosts, addresses, protocols, or groups",
            ))
        });
        let search_subscription = cx.subscribe(&search, |picker, input, event, cx| {
            if matches!(event, InputEvent::Change) {
                picker.query = input.read(cx).value().to_string();
                picker.status = None;
                cx.notify();
            }
        });
        Self {
            navigation,
            search,
            _search_subscription: search_subscription,
            query: String::new(),
            request: None,
            status: None,
            return_focus: None,
            selected_keys: BTreeSet::new(),
            selection_anchor: None,
        }
    }

    /// Right-click on the source to keep the original pane unchanged; opening the popover does not activate the workspace or create any connected resources.
    ///
    /// @author kongweiguang
    pub(super) fn open(
        &mut self,
        request: SplitTargetPickerRequest,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if self.request.is_some() {
            return false;
        }
        self.return_focus = window.focused(cx);
        self.request = Some(request);
        self.query.clear();
        self.status = None;
        self.selected_keys.clear();
        self.selection_anchor = None;
        self.search.update(cx, |input, cx| {
            input.set_value(String::new(), window, cx);
            input.focus(window, cx);
        });
        cx.notify();
        true
    }

    /// Closing this panel will only return the focus to the previous state. The Root component is responsible for restoring it, along with deciding whether to trigger a new panel upon confirmation of the action.
    ///
    /// @author kongweiguang
    pub(super) fn close(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<FocusHandle> {
        self.request = None;
        self.query.clear();
        self.status = None;
        self.selected_keys.clear();
        self.selection_anchor = None;
        self.search
            .update(cx, |input, cx| input.set_value(String::new(), window, cx));
        cx.notify();
        self.return_focus.take()
    }

    /// The Root only handles the confirmation of the current popover. Cances are handled by the anchor point, which carries the complete source and generation information. This prevents duplicate event paths.
    ///
    /// @author kongweiguang
    pub(super) fn matches_request(&self, request: &SplitTargetPickerRequest) -> bool {
        self.request.as_ref() == Some(request)
    }

    /// Root only projects the popover onto the pane corresponding to the capture request and the direction buttons.
    ///
    /// @author kongweiguang
    pub(super) fn popover_request(&self) -> Option<HostPickerPopoverRequest> {
        self.request
            .as_ref()
            .map(|request| HostPickerPopoverRequest {
                tab_id: request.tab_id.clone(),
                pane_id: request.pane_id.clone(),
                source_session_id: request.source_session_id.clone(),
                direction: request.direction,
                before: request.before,
                generation: request.request_generation,
            })
    }

    /// Popover focuses on the persistent search input; the state of the input method is maintained by the picker itself.
    ///
    /// @author kongweiguang
    pub(super) fn search_focus_handle(&self, cx: &App) -> FocusHandle {
        self.search.read(cx).focus_handle(cx)
    }

    /// During the modal state, the root layer blocks both application shortcuts and terminal inputs. Zero-sized entities that are disabled do not occupy any input resources.
    ///
    /// @author kongweiguang
    pub(super) fn is_open(&self) -> bool {
        self.request.is_some()
    }

    /// The selection is only performed if the current directory still contains the same typed target. Any old targets configured after the reload will be rejected.
    ///
    /// @author kongweiguang
    fn select_target(&mut self, selected_target: WorkspaceTargetRef, cx: &mut Context<Self>) {
        let Some(request) = self.request.clone() else {
            return;
        };
        let options = self.options(cx);
        let Some(target) = current_selected_option(&options, &selected_target) else {
            self.status = Some(crate::locale::text(
                "目标列表已变化，请重新选择。",
                "The target list changed. Select a target again.",
            ));
            cx.notify();
            return;
        };
        cx.emit(SplitTargetPickerEvent::Confirm { request, target });
    }

    /// Check one line or an entire group: Cancel the selection of the entire group. Otherwise, fill in the gaps. Thus, the selection for individual hosts is simply a standard toggle between checked and unchecked states.
    ///
    /// If this option is checked, only the host keys will be saved. The groups of hosts will not be persisted separately. When the interface is opened, these groups will be displayed as individual hosts within the group.
    ///
    /// @author kongweiguang
    fn toggle_selected_row(&mut self, row: HostPickerRowSelection, cx: &mut Context<Self>) {
        self.selected_keys = toggled_host_keys(&self.selected_keys, &row.host_keys);
        if row.adopt_anchor {
            self.selection_anchor = Some(row.row_key);
        }
        self.status = None;
        cx.notify();
    }

    /// When Shift is used for consecutive selections, only new selections are added, no selections are canceled. This maintains the multi-selection functionality of the file list. The anchor point still points to the last selected item.
    ///
    /// @author kongweiguang
    fn extend_selection(&mut self, row: HostPickerRowSelection, cx: &mut Context<Self>) {
        self.selected_keys.extend(row.host_keys);
        if row.adopt_anchor {
            self.selection_anchor = Some(row.row_key);
        }
        self.status = None;
        cx.notify();
    }

    /// After the configuration is reloaded, hosts that were previously selected as targets will no longer be included in the batch startup process.
    ///
    /// @author kongweiguang
    fn selected_options(&mut self, cx: &Context<Self>) -> Vec<WorkspaceSplitTargetOption> {
        let options = self.options(cx);
        let current_keys = options
            .iter()
            .map(|option| target_option_key(&option.target))
            .collect::<BTreeSet<_>>();
        self.selected_keys.retain(|key| current_keys.contains(key));
        options
            .into_iter()
            .filter(|option| {
                self.selected_keys
                    .contains(&target_option_key(&option.target))
            })
            .collect()
    }

    /// All selected targets are opened at once. If you want to select individual targets, the usual confirmation process still applies. The batch creation is performed by Root in a serial manner.
    ///
    /// @author kongweiguang
    fn open_selected_targets(&mut self, cx: &mut Context<Self>) {
        let Some(request) = self.request.clone() else {
            return;
        };
        let targets = self.selected_options(cx);
        match targets.len() {
            0 => {
                self.status = Some(crate::locale::text(
                    "所选目标已不在当前目录，请重新勾选。",
                    "The selected targets are no longer in the current directory; select them again.",
                ));
                cx.notify();
            }
            1 => cx.emit(SplitTargetPickerEvent::Confirm {
                request,
                target: targets[0].clone(),
            }),
            _ => cx.emit(SplitTargetPickerEvent::ConfirmMany { request, targets }),
        }
    }

    /// Each rendering process selects candidates based on the latest directory in the navigation tree. The complete connection configuration and credentials are not saved in the picker.
    ///
    /// @author kongweiguang
    fn options(&self, cx: &Context<Self>) -> Vec<WorkspaceSplitTargetOption> {
        self.navigation
            .as_ref()
            .map(|navigation| navigation.read(cx).split_target_options(""))
            .unwrap_or_default()
    }

    /// The selected elements, anchors, and three actions are packaged into a universal list. The list does not hold the selector’s business state in reverse order.
    ///
    /// @author kongweiguang
    fn multi_select_projection(&self, cx: &Context<Self>) -> HostPickerMultiSelect {
        let toggle_picker = cx.entity();
        let range_picker = cx.entity();
        let open_picker = cx.entity();
        HostPickerMultiSelect {
            selected_keys: self.selected_keys.clone(),
            anchor: self.selection_anchor.clone(),
            on_toggle: Rc::new(move |row, _window, app| {
                toggle_picker.update(app, |picker, cx| picker.toggle_selected_row(row, cx));
            }),
            on_range: Rc::new(move |row, _window, app| {
                range_picker.update(app, |picker, cx| picker.extend_selection(row, cx));
            }),
            on_open_selected: Rc::new(move |_window, app| {
                open_picker.update(app, |picker, cx| picker.open_selected_targets(cx));
            }),
        }
    }

    /// The group title and loading/error status are read-only for existing navigation snapshots, and do not trigger any additional requests or fallback targets.
    ///
    /// @author kongweiguang
    fn directory_state(&self, cx: &Context<Self>) -> (Vec<HostGroup>, bool, Option<String>) {
        self.navigation.as_ref().map_or_else(
            || (Vec::new(), false, None),
            |navigation| {
                let navigation = navigation.read(cx);
                (
                    navigation.split_target_groups(),
                    navigation.split_target_loading(),
                    navigation.split_target_status(),
                )
            },
        )
    }

    /// Map the navigation directory to a universal list projection. The search results include protocol summaries as well as actual group names.
    ///
    /// @author kongweiguang
    fn render_options(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = crate::theme::ThemeTokens::current(window, cx);
        let (groups, loading, directory_status) = self.directory_state(cx);
        let options = self.options(cx);
        let list_options = options
            .iter()
            .map(|option| HostPickerOption {
                key: target_option_key(&option.target).into(),
                target: option.clone(),
                title: option.title.clone().into(),
                detail: option.detail.clone().map(Into::into),
                group_id: option.group_id.clone(),
            })
            .collect::<Vec<_>>();
        let list_groups = groups
            .into_iter()
            .map(|group| HostPickerGroup {
                id: group.id,
                title: group.name.into(),
            })
            .collect::<Vec<_>>();
        let picker = cx.entity().clone();
        let mut list = HostPickerList::new(
            "split-target-picker-options",
            list_options,
            move |selected, app_window, app| {
                let selected_target = selected.target;
                picker.update(app, |picker, cx| picker.select_target(selected_target, cx));
                app_window.prevent_default();
            },
        )
        .search_input(self.search.clone())
        .query(self.query.clone())
        .groups(list_groups)
        .multi_select(self.multi_select_projection(cx))
        .theme(theme);

        let has_directory_error = directory_status.is_some();
        if loading {
            list = list.message(HostPickerListMessage::Loading(crate::locale::text(
                "正在加载连接目录…",
                "Loading the connection directory…",
            )));
        } else if let Some(status) = directory_status {
            list = list.message(HostPickerListMessage::Error(status.into()));
        } else if options.is_empty() && self.query.trim().is_empty() {
            list = list.message(HostPickerListMessage::Empty(crate::locale::text(
                "没有可用于分屏的本地、SSH、Telnet 或 Serial 主机。",
                "No Local, SSH, Telnet, or Serial split targets are available.",
            )));
        }
        let mut has_footer = false;
        let mut footer = gpui_kit::div()
            .w_full()
            .flex()
            .items_center()
            .justify_between()
            .gap_2();
        if let Some(status) = self.status.clone() {
            footer = footer.child(
                gpui_kit::div()
                    .text_size(theme.text_xs)
                    .text_color(theme.warning)
                    .child(status),
            );
            has_footer = true;
        }
        if has_directory_error
            && !loading
            && let Some(navigation) = self.navigation.clone()
        {
            footer = footer.child(
                Button::new("split-target-picker-retry")
                    .compact()
                    .ghost()
                    .label(crate::locale::text("重试加载", "Retry loading"))
                    .on_click(move |_, window, app| {
                        navigation.update(app, |navigation, cx| navigation.reload(cx));
                        window.prevent_default();
                    }),
            );
            has_footer = true;
        }
        if has_footer {
            list = list.footer(footer);
        }
        list
    }
}

/// Confirm that only the same target reference that is still visible in the current directory will be accepted. Changes made after the selection process will not be considered for search purposes.
///
/// @author kongweiguang
fn current_selected_option(
    options: &[WorkspaceSplitTargetOption],
    selected_target: &WorkspaceTargetRef,
) -> Option<WorkspaceSplitTargetOption> {
    options
        .iter()
        .find(|option| &option.target == selected_target)
        .cloned()
}

impl Render for SplitTargetPicker {
    /// The selector only renders the list of hosts. The layout, orientation, and closing are controlled by the anchored Popover and the Root.
    ///
    /// @author kongweiguang
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if self.request.is_none() {
            return gpui_kit::div()
                .id("split-target-picker-closed")
                .w(px(0.))
                .h(px(0.))
                .into_any_element();
        }
        self.render_options(window, cx).into_any_element()
    }
}
impl RootView {
    /// Anchor points are created only for those tabs that they belong to. The popovers use the same picker entity and persistent search focus.
    ///
    /// @author kongweiguang
    pub(super) fn split_target_picker_projection(
        &self,
        tab_id: &TabId,
        cx: &App,
    ) -> Option<HostPickerPopoverProjection> {
        let picker = self.split_target_picker.clone();
        let picker_state = picker.read(cx);
        let request = picker_state.popover_request()?;
        if &request.tab_id != tab_id {
            return None;
        }
        Some(HostPickerPopoverProjection {
            request,
            content: AnyView::from(picker.clone()),
            focus_handle: picker_state.search_focus_handle(cx),
        })
    }

    /// Only terminals that are still in the original tab and have a valid “Ready” status can send selector requests.
    ///
    /// @author kongweiguang
    pub(super) fn open_split_target_picker(
        &mut self,
        tab_id: kerminal_core::model::identity::TabId,
        pane_id: kerminal_core::model::identity::PaneId,
        direction: kerminal_core::model::workspace::SplitDirection,
        before: bool,
        window: &mut Window,
        cx: &mut Context<RootView>,
    ) {
        if window.has_active_prompt()
            || self.connections_modal_is_active()
            || self.connection_prompt_modal_open
            || self.root_confirmation_owner.is_some()
            || self.snippet_editor_modal_open
            || self.pending_quit_intent.is_some()
        {
            self.status = Some(crate::locale::text(
                "请先关闭当前弹层，再发起分屏。",
                "Close the current modal before starting a split.",
            ));
            cx.notify();
            return;
        }
        if self.host_navigation.is_none() {
            self.status = Some(crate::locale::text(
                "连接目录尚不可用，无法选择分屏目标。",
                "The connection directory is unavailable, so no split target can be selected.",
            ));
            cx.notify();
            return;
        }
        let source = self.workspace_runtime.pane(&pane_id);
        let Some(source) = source.filter(|pane| {
            pane.tab_id == tab_id
                && pane.phase == super::workspace_runtime::RuntimePanePhase::Ready
                && pane.session_id.is_some()
        }) else {
            self.status = Some(crate::locale::text(
                "分屏来源已失效或尚未就绪。",
                "The split source is unavailable or not ready.",
            ));
            cx.notify();
            return;
        };
        let layout_contains_source = self
            .workspace_controller
            .as_ref()
            .is_some_and(|controller| {
                controller.snapshot().terminal_tabs.iter().any(|tab| {
                    tab.id() == &tab_id
                        && tab
                            .terminal_layout()
                            .is_some_and(|layout| layout.contains_pane(&pane_id))
                })
            });
        let Some(source_session_id) = source.session_id.clone().filter(|_| layout_contains_source)
        else {
            self.status = Some(crate::locale::text(
                "分屏来源已从当前工作区移除。",
                "The split source is no longer in the current workspace.",
            ));
            cx.notify();
            return;
        };
        if self.center_panel != super::CenterPanel::Terminal {
            self.status = Some(crate::locale::text(
                "请先返回终端工作区，再选择分屏目标。",
                "Return to the terminal workspace before choosing a split target.",
            ));
            cx.notify();
            return;
        }
        self.split_target_picker_generation =
            self.split_target_picker_generation.wrapping_add(1).max(1);
        let request = SplitTargetPickerRequest {
            tab_id,
            pane_id,
            source_session_id,
            direction,
            before,
            request_generation: self.split_target_picker_generation,
        };
        let opened = self
            .split_target_picker
            .update(cx, |picker, cx| picker.open(request, window, cx));
        if !opened {
            self.status = Some(crate::locale::text(
                "目标选择器已打开，请先完成或取消当前选择。",
                "A target picker is already open. Confirm or cancel it first.",
            ));
            cx.notify();
        }
    }

    /// Only closes events that still correspond to the current popover request are accepted. Old directions or old generations cannot cancel the new selection.
    ///
    /// @author kongweiguang
    pub(super) fn cancel_split_target_picker_request(
        &mut self,
        pane_id: &PaneId,
        direction: kerminal_core::model::workspace::SplitDirection,
        before: bool,
        request_generation: u64,
        window: &mut Window,
        cx: &mut Context<RootView>,
    ) {
        let matches = self
            .split_target_picker
            .read(cx)
            .popover_request()
            .is_some_and(|request| {
                &request.pane_id == pane_id
                    && request.direction == direction
                    && request.before == before
                    && request.generation == request_generation
            });
        if !matches {
            return;
        }
        let picker_had_focus = self
            .split_target_picker
            .read(cx)
            .search_focus_handle(cx)
            .is_focused(window);
        let return_focus = self
            .split_target_picker
            .update(cx, |picker, cx| picker.close(window, cx));
        if picker_had_focus && let Some(focus) = return_focus {
            window.focus(&focus, cx);
        }
    }

    /// Switching between tags, source sessions, or terminal pages will unmount the anchors; only the old requests are canceled, and the focus of the left-off panes is not restored.
    ///
    /// @author kongweiguang
    pub(super) fn reconcile_split_target_picker(
        &mut self,
        window: &mut Window,
        cx: &mut Context<RootView>,
    ) {
        let Some(request) = self.split_target_picker.read(cx).popover_request() else {
            return;
        };
        let active_tab = self
            .workspace_controller
            .as_ref()
            .and_then(|controller| controller.snapshot().active_tab_id.clone());
        let source_is_current = self
            .workspace_runtime
            .pane(&request.pane_id)
            .is_some_and(|pane| {
                pane.tab_id == request.tab_id
                    && pane.persisted.id == request.pane_id
                    && pane.session_id.as_ref() == Some(&request.source_session_id)
                    && pane.phase == super::workspace_runtime::RuntimePanePhase::Ready
            });
        let layout_contains_source = self
            .workspace_controller
            .as_ref()
            .is_some_and(|controller| {
                controller.snapshot().terminal_tabs.iter().any(|tab| {
                    tab.id() == &request.tab_id
                        && tab
                            .terminal_layout()
                            .is_some_and(|layout| layout.contains_pane(&request.pane_id))
                })
            });
        if active_tab.as_ref() == Some(&request.tab_id)
            && source_is_current
            && layout_contains_source
            && self.center_panel == super::CenterPanel::Terminal
            && self.pending_quit_intent.is_none()
        {
            return;
        }
        let still_same_request = self
            .split_target_picker
            .read(cx)
            .popover_request()
            .is_some_and(|current| current == request);
        if still_same_request {
            // The source or tags have changed, and the focus snapshot of the old pane is no longer a safe target for recovery.
            self.split_target_picker
                .update(cx, |picker, cx| picker.close(window, cx));
        }
    }

    /// Split pane reuse: CreatePane ACK; explicitly close the split pane to capture the limited focus transition. The variable Window continues to be checked at the resource entry to determine the actual Dialog.
    ///
    /// @author kongweiguang
    pub(super) fn dispatch_split_resource_operation(
        &mut self,
        operation: crate::features::workspace_controller::WorkspaceResourceOperation,
        window: &mut Window,
        cx: &mut Context<RootView>,
    ) {
        let focus_target = match &operation {
            crate::features::workspace_controller::WorkspaceResourceOperation::CreatePane {
                tab_id,
                pane,
                ..
            } => Some((tab_id.clone(), pane.id.clone())),
            _ => None,
        };
        self.handle_workspace_resource_operation_from_window(operation, None, window, cx);
        if let Some((tab_id, pane_id)) = focus_target
            && self.workspace_runtime.pane(&pane_id).is_some_and(|pane| {
                pane.tab_id == tab_id
                    && pane.phase == super::workspace_runtime::RuntimePanePhase::RestorePending
                    && pane.session_id.is_none()
            })
        {
            self.remember_split_focus_intent(tab_id, pane_id, window, cx);
        }
    }

    /// It will only accept confirmation when the source still has the same Ready session and still belongs to the original workspace layout.
    ///
    /// @author kongweiguang
    fn split_target_source_is_current(&self, request: &SplitTargetPickerRequest) -> bool {
        let runtime_source_is_current =
            self.workspace_runtime
                .pane(&request.pane_id)
                .is_some_and(|pane| {
                    request.matches_source(
                        &pane.tab_id,
                        &pane.persisted.id,
                        pane.session_id.as_ref(),
                        pane.phase == super::workspace_runtime::RuntimePanePhase::Ready,
                    )
                });
        let layout_still_contains_source =
            self.workspace_controller
                .as_ref()
                .is_some_and(|controller| {
                    controller.snapshot().terminal_tabs.iter().any(|tab| {
                        tab.id() == &request.tab_id
                            && tab
                                .terminal_layout()
                                .is_some_and(|layout| layout.contains_pane(&request.pane_id))
                    })
                });
        runtime_source_is_current
            && layout_still_contains_source
            && self.center_panel == super::CenterPanel::Terminal
    }

    /// When the Picker is closed, the focus is restored to its previous position. Only after the
    /// new panel is successfully bound can it take over the input process, provided that the user
    /// has not changed the focus yet. The confirmation for multiple selections uses the same
    /// validation mechanism. Batch operations are initiated by the Root component. The Picker
    /// itself does not possess any resources related to resource lifecycle management.
    ///
    /// @author kongweiguang
    pub(super) fn handle_split_target_picker_event(
        &mut self,
        event: SplitTargetPickerEvent,
        window: &mut Window,
        cx: &mut Context<RootView>,
    ) {
        let (request, mut targets) = match event {
            SplitTargetPickerEvent::Confirm { request, target } => (request, vec![target]),
            SplitTargetPickerEvent::ConfirmMany { request, targets } => (request, targets),
        };
        if !self.split_target_picker.read(cx).matches_request(&request) {
            return;
        }
        let return_focus = self
            .split_target_picker
            .update(cx, |picker, cx| picker.close(window, cx));
        if let Some(focus) = return_focus {
            window.focus(&focus, cx);
        }

        if targets.is_empty() {
            return;
        }
        if !self.split_target_source_is_current(&request) {
            self.status = Some(crate::locale::text(
                "分屏来源已变化；没有创建终端，请重新发起操作。",
                "The split source changed. No terminal was created; start again from the intended pane.",
            ));
            cx.notify();
            return;
        }
        if targets.len() == 1 {
            if let Some(target) = targets.pop() {
                self.start_split_target(request, target, window, cx);
            }
            return;
        }
        self.start_split_target_batch(request, targets, window, cx);
    }

    /// Click on the split pane to maintain the existing single CreatePane path, without adding additional queue states for batch sharing.
    ///
    /// @author kongweiguang
    fn start_split_target(
        &mut self,
        request: SplitTargetPickerRequest,
        target: WorkspaceSplitTargetOption,
        window: &mut Window,
        cx: &mut Context<RootView>,
    ) {
        let Some(controller) = self.workspace_controller.as_mut() else {
            self.status = Some(crate::locale::text(
                "工作区尚未就绪，无法创建分屏。",
                "The workspace is not ready to create a split.",
            ));
            cx.notify();
            return;
        };
        let result = controller.begin_split_for_target(
            &request.tab_id,
            &request.pane_id,
            target.target,
            target.title,
            request.direction,
            request.before,
        );
        match result {
            Ok(
                crate::features::workspace_controller::WorkspaceControllerEffect::ResourceOperation(
                    operation,
                ),
            ) => self.dispatch_split_resource_operation(operation, window, cx),
            Ok(_) => {
                self.status = Some(crate::locale::text(
                    "未能生成分屏操作，请重试。",
                    "No split operation was produced. Please retry.",
                ));
                cx.notify();
            }
            Err(error) => {
                self.status = Some(error.public_message().to_owned().into());
                cx.notify();
            }
        }
    }

    /// For multiple split pane operations, start the first target first. The remaining ones should be queued in the order of session ACK to avoid overlapping among concurrent candidates from the controller.
    ///
    /// @author kongweiguang
    fn start_split_target_batch(
        &mut self,
        request: SplitTargetPickerRequest,
        mut targets: Vec<WorkspaceSplitTargetOption>,
        window: &mut Window,
        cx: &mut Context<RootView>,
    ) {
        let Some(first) = targets.first().cloned() else {
            return;
        };
        let remaining = targets
            .drain(1..)
            .map(|target| (target.target, target.title))
            .collect::<VecDeque<_>>();
        let total = remaining.len() + 1;
        let Some(controller) = self.workspace_controller.as_mut() else {
            self.status = Some(crate::locale::text(
                "工作区尚未就绪，无法创建分屏。",
                "The workspace is not ready to create a split.",
            ));
            cx.notify();
            return;
        };
        let result = controller.begin_split_for_target(
            &request.tab_id,
            &request.pane_id,
            first.target,
            first.title,
            request.direction,
            request.before,
        );
        match result {
            Ok(
                crate::features::workspace_controller::WorkspaceControllerEffect::ResourceOperation(
                    operation,
                ),
            ) => {
                let Some(pane_id) = created_split_pane_id(&operation) else {
                    self.status = Some(crate::locale::text(
                        "未能确认分屏操作身份，已停止批量打开。",
                        "The split operation identity could not be confirmed; batch opening stopped.",
                    ));
                    cx.notify();
                    return;
                };
                let label = split_batch_progress_label(1, total);
                // When starting a new batch, the summary from the previous attempt cannot be used. Otherwise, any failed candidates will be discarded, causing confusion in the current display of information.
                self.split_batch_abort_status = None;
                self.split_open_batch = Some(PendingSplitBatch {
                    tab_id: request.tab_id,
                    source_pane_id: request.pane_id,
                    direction: request.direction,
                    before: request.before,
                    total,
                    opened: 0,
                    current_pane: Some(pane_id),
                    last_added_pane: None,
                    remaining,
                    last_status: Some(label.clone()),
                });
                self.status = Some(label);
                self.dispatch_split_resource_operation(operation, window, cx);
            }
            Ok(_) => {
                self.status = Some(crate::locale::text(
                    "未能生成分屏操作，请重试。",
                    "No split operation was produced. Please retry.",
                ));
                cx.notify();
            }
            Err(error) => {
                self.status = Some(error.public_message().to_owned().into());
                cx.notify();
            }
        }
    }

    /// Only when the candidate sessions in the current batch are truly ready, the process will proceed to the next step. Late acknowledgments or duplicate acknowledgments will not trigger a restart.
    ///
    /// @author kongweiguang
    pub(super) fn note_split_batch_pane_opened(
        &mut self,
        pane_id: &PaneId,
        cx: &mut Context<RootView>,
    ) {
        let (finished, last_status) = {
            let Some(batch) = self.split_open_batch.as_mut() else {
                return;
            };
            if batch.current_pane.as_ref() != Some(pane_id) {
                return;
            }
            batch.current_pane = None;
            batch.opened += 1;
            batch.last_added_pane = Some(pane_id.clone());
            (batch.remaining.is_empty(), batch.last_status.clone())
        };
        if finished {
            self.split_open_batch = None;
            if self.status.is_some() && self.status == last_status {
                self.status = None;
                cx.notify();
            }
            return;
        }
        self.schedule_split_batch_continuation(cx);
    }

    /// The continuation of the process is scheduled for the next window update. The asynchronous ACK callback is used to reuse the existing window context and Dialog gate.
    ///
    /// @author kongweiguang
    fn schedule_split_batch_continuation(&mut self, cx: &mut Context<RootView>) {
        let window_handle = self.window_handle;
        cx.spawn(async move |this, cx| {
            let _ = cx.update_window(window_handle, move |_, window, app| {
                let _ = this.update(app, |root, cx| root.continue_split_batch(window, cx));
            });
        })
        .detach();
    }

    /// Before continuing the batch process, recheck the source, insertion location, and whether the controller is idle. If any of these elements fails, stop the process and notify about the number of tasks that have been initiated.
    ///
    /// @author kongweiguang
    pub(super) fn continue_split_batch(&mut self, window: &mut Window, cx: &mut Context<RootView>) {
        let Some((tab_id, source_pane_id, direction, before, insert_neighbor, next_index, total)) =
            self.split_open_batch.as_ref().and_then(|batch| {
                if batch.remaining.is_empty() || batch.current_pane.is_some() {
                    return None;
                }
                let insert_neighbor = if batch.before {
                    batch.source_pane_id.clone()
                } else {
                    batch
                        .last_added_pane
                        .clone()
                        .unwrap_or_else(|| batch.source_pane_id.clone())
                };
                Some((
                    batch.tab_id.clone(),
                    batch.source_pane_id.clone(),
                    batch.direction,
                    batch.before,
                    insert_neighbor,
                    batch.opened + 1,
                    batch.total,
                ))
            })
        else {
            return;
        };
        let source_is_current = self
            .workspace_runtime
            .pane(&source_pane_id)
            .is_some_and(|pane| {
                pane.tab_id == tab_id
                    && pane.phase == super::workspace_runtime::RuntimePanePhase::Ready
                    && pane.session_id.is_some()
            })
            && self
                .workspace_controller
                .as_ref()
                .is_some_and(|controller| {
                    controller.snapshot().terminal_tabs.iter().any(|tab| {
                        tab.id() == &tab_id
                            && tab.terminal_layout().is_some_and(|layout| {
                                layout.contains_pane(&source_pane_id)
                                    && layout.contains_pane(&insert_neighbor)
                            })
                    })
                });
        if !source_is_current {
            self.abort_split_batch(
                Some(crate::locale::text(
                    "分屏来源或插入位置已变化。",
                    "The split source or insertion position changed.",
                )),
                cx,
            );
            return;
        }
        let Some((target, title)) = self
            .split_open_batch
            .as_mut()
            .and_then(|batch| batch.remaining.pop_front())
        else {
            return;
        };
        let Some(controller) = self.workspace_controller.as_mut() else {
            self.abort_split_batch(
                Some(crate::locale::text(
                    "工作区尚未就绪。",
                    "The workspace is not ready.",
                )),
                cx,
            );
            return;
        };
        let result = controller.append_split_for_target(
            &tab_id,
            &source_pane_id,
            crate::features::workspace_controller::WorkspaceSplitInsertion {
                neighbor_pane_id: insert_neighbor,
                target,
                title,
                direction,
                before,
            },
        );
        match result {
            Ok(
                crate::features::workspace_controller::WorkspaceControllerEffect::ResourceOperation(
                    operation,
                ),
            ) => {
                let Some(pane_id) = created_split_pane_id(&operation) else {
                    self.abort_split_batch(
                        Some(crate::locale::text(
                            "未能确认分屏操作身份。",
                            "The split operation identity could not be confirmed.",
                        )),
                        cx,
                    );
                    return;
                };
                let label = split_batch_progress_label(next_index, total);
                if let Some(batch) = self.split_open_batch.as_mut() {
                    batch.current_pane = Some(pane_id);
                    batch.last_status = Some(label.clone());
                }
                self.status = Some(label);
                self.dispatch_split_resource_operation(operation, window, cx);
            }
            Ok(_) => {
                self.abort_split_batch(
                    Some(crate::locale::text(
                        "未能生成分屏操作。",
                        "No split operation was produced.",
                    )),
                    cx,
                );
            }
            Err(error) => {
                self.abort_split_batch(Some(SharedString::from(error.public_message())), cx);
            }
        }
    }

    /// If the current candidate fails, the entire batch will be dismissed. The number of items that have been opened and the reasons for failure will be notified immediately. Any remaining targets will no longer be automatically processed.
    ///
    /// @author kongweiguang
    pub(super) fn abort_split_batch_for_pane(
        &mut self,
        pane_id: &PaneId,
        reason: Option<SharedString>,
        cx: &mut Context<RootView>,
    ) -> bool {
        let matches = self
            .split_open_batch
            .as_ref()
            .is_some_and(|batch| batch.current_pane.as_ref() == Some(pane_id));
        if !matches {
            return false;
        }
        self.abort_split_batch(reason, cx);
        true
    }

    /// When a user actively cancels or closes the current split pane, the batch will be silently dismissed, and only the result text related to the user's actions will be retained.
    ///
    /// @author kongweiguang
    pub(super) fn discard_split_batch_for_pane(
        &mut self,
        pane_id: &PaneId,
        cx: &mut Context<RootView>,
    ) {
        let matches = self.split_open_batch.as_ref().is_some_and(|batch| {
            batch.current_pane.as_ref() == Some(pane_id) || batch.source_pane_id == *pane_id
        });
        if !matches {
            return;
        }
        if let Some(batch) = self.split_open_batch.take()
            && self.status.is_some()
            && self.status == batch.last_status
        {
            self.status = None;
        }
        cx.notify();
    }

    /// After the cleanup is completed, combine the "Opened/Total/Remaining to Cancel" information into a single visible status, to avoid leaving any residual information in Chinese.
    ///
    /// @author kongweiguang
    fn abort_split_batch(
        &mut self,
        reason: Option<SharedString>,
        cx: &mut Context<RootView>,
    ) -> bool {
        let Some(batch) = self.split_open_batch.take() else {
            return false;
        };
        let cancelled = usize::from(batch.current_pane.is_some()) + batch.remaining.len();
        let label =
            split_batch_failure_label(batch.opened, batch.total, cancelled, reason.as_deref());
        // Only the summary of this abort operation is recorded. Failed candidates are automatically
        // discarded, and the database is cleaned up using the same string pattern. There is no
        // longer any reliance on potentially misleading prefixes to determine which entries need to
        // be removed.
        self.split_batch_abort_status = Some(label.clone());
        self.status = Some(label);
        self.refresh_workspace_views(cx);
        cx.notify();
        true
    }

    /// When the batch termination summary is in an occupied state, if attempts to clean up the
    /// information related to the “owner” fail, it is necessary to add new entries instead of
    /// overwriting the existing ones. Precise records must be updated simultaneously to prevent
    /// accidental deletion or retention of critical failure information during subsequent cleanup
    /// operations.
    ///
    /// @author kongweiguang
    pub(super) fn append_split_batch_abort_status(
        &mut self,
        critical: SharedString,
        cx: &mut Context<RootView>,
    ) {
        let label = match self.split_batch_abort_status.as_ref() {
            Some(current) => {
                SharedString::from(format!("{} {}", current.as_ref(), critical.as_ref()))
            }
            None => critical,
        };
        self.split_batch_abort_status = Some(label.clone());
        self.status = Some(label);
        cx.notify();
    }

    /// The input handler for the new pane is bound asynchronously. The current focused snapshot is retained, and it is only transferred when the new pane is ready and the user has not changed the focus.
    ///
    /// @author kongweiguang
    pub(super) fn remember_split_focus_intent(
        &mut self,
        tab_id: TabId,
        pane_id: PaneId,
        window: &Window,
        cx: &mut Context<RootView>,
    ) {
        self.pane_focus_intent_generation =
            self.pane_focus_intent_generation.wrapping_add(1).max(1);
        let restore_generation = self.workspace_restore_generations.get(&pane_id).copied();
        self.pending_pane_focus_intent = Some(PendingPaneFocusIntent {
            generation: self.pane_focus_intent_generation,
            tab_id,
            pane_id,
            session_id: None,
            restore_generation,
            expected_focus: window.focused(cx),
        });
    }
}

/// List the target variants and stable IDs as key values, ensuring that the keyboard entries are highlighted properly, even when the names may repeat.
///
/// @author kongweiguang
fn target_option_key(target: &WorkspaceTargetRef) -> String {
    match target {
        WorkspaceTargetRef::Local { profile_id } => {
            format!("local:{}", profile_id.as_deref().unwrap_or("default"))
        }
        WorkspaceTargetRef::Ssh { host_id } => format!("ssh:{}", host_id.as_str()),
        WorkspaceTargetRef::Telnet { host_id } => format!("telnet:{}", host_id.as_str()),
        WorkspaceTargetRef::Serial { host_id } => format!("serial:{}", host_id.as_str()),
        WorkspaceTargetRef::DockerContainer {
            host_id,
            container_id,
            runtime,
            ..
        } => format!("container:{runtime:?}:{}:{container_id}", host_id.as_str()),
        WorkspaceTargetRef::PluginHost { host_id } => {
            format!("plugin-host:{}", host_id.as_str())
        }
        WorkspaceTargetRef::Unavailable { raw, .. } => format!("unavailable:{raw}"),
    }
}

/// Multiple split pane selections: Only one candidate resource slot of the controller is occupied at a time, and the next one starts after each acknowledgment.
///
/// @author kongweiguang
pub(super) struct PendingSplitBatch {
    pub(super) tab_id: TabId,
    pub(super) source_pane_id: PaneId,
    pub(super) direction: kerminal_core::model::workspace::SplitDirection,
    pub(super) before: bool,
    pub(super) total: usize,
    pub(super) opened: usize,
    /// Candidates that have been dispatched but have not yet been acknowledged; old receipts or late cancellations will be matched precisely according to this criterion.
    pub(super) current_pane: Option<PaneId>,
    /// When before=false, the new panes are arranged next to those added last time, maintaining the order of selection. When before=true, the new panes are always placed alongside the original ones.
    pub(super) last_added_pane: Option<PaneId>,
    pub(super) remaining: VecDeque<(WorkspaceTargetRef, String)>,
    pub(super) last_status: Option<SharedString>,
}

/// Only “CreatePane” is accepted as a candidate for batch processing. This helps prevent the inclusion of other resource-related operations in the queue.
///
/// @author kongweiguang
fn created_split_pane_id(
    operation: &crate::features::workspace_controller::WorkspaceResourceOperation,
) -> Option<PaneId> {
    match operation {
        crate::features::workspace_controller::WorkspaceResourceOperation::CreatePane {
            pane,
            ..
        } => Some(pane.id.clone()),
        crate::features::workspace_controller::WorkspaceResourceOperation::ClosePane { .. }
        | crate::features::workspace_controller::WorkspaceResourceOperation::CloseTab { .. } => {
            None
        }
    }
}

/// The progress report only includes the actual ACK sequence numbers, preventing the situation where waiting targets are counted as already processed prematurely.
///
/// @author kongweiguang
fn split_batch_progress_label(next: usize, total: usize) -> SharedString {
    match crate::locale::current_language() {
        crate::locale::UiLanguage::ZhCn => {
            SharedString::from(format!("正在打开分屏 {next}/{total}…"))
        }
        crate::locale::UiLanguage::EnUs => {
            SharedString::from(format!("Opening split {next}/{total}…"))
        }
    }
}

/// The failure summary retains the number of tasks that have been started and the number of tasks that have been canceled, so that users can know which targets have not been executed.
///
/// @author kongweiguang
fn split_batch_failure_label(
    opened: usize,
    total: usize,
    cancelled: usize,
    reason: Option<&str>,
) -> SharedString {
    let base = match crate::locale::current_language() {
        crate::locale::UiLanguage::ZhCn => {
            if opened == 0 {
                "未能打开分屏。".to_owned()
            } else if cancelled > 0 {
                format!("已打开 {opened}/{total} 个分屏；其余目标已取消。")
            } else {
                format!("已打开 {opened}/{total} 个分屏。")
            }
        }
        crate::locale::UiLanguage::EnUs => {
            if opened == 0 {
                "No splits were opened.".to_owned()
            } else if cancelled > 0 {
                format!("Opened {opened} of {total} splits; the remaining targets were cancelled.")
            } else {
                format!("Opened {opened} of {total} splits.")
            }
        }
    };
    match reason {
        Some(reason) if !reason.trim().is_empty() => SharedString::from(format!("{base} {reason}")),
        _ => SharedString::from(base),
    }
}

#[cfg(test)]
#[path = "../../tests/unit/split_target_picker.rs"]
mod tests;
