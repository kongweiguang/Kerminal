//! 文件面板导航、路径输入、选择、键盘焦点与跨栏打开用例。
//!
//! @author kongweiguang

use std::path::PathBuf;

use gpui_kit::{
    AppContext as _, Context, Entity, KeyDownEvent, Window,
    component::input::{InputEvent, InputState},
};
use kerminal_application::{
    AppError, AppResult, platform::external_launch::ExternalTargetLease, preferences::ThemeMode,
};
use kerminal_domain::{
    files::{FileEndpoint, FileEntry, FileEntryKind, TransferRequest},
    identity::HostId,
};

use crate::locale;

use super::{
    FileListMovement, FileListNavigation, FilePaneSide, FilesPane, OpenFileRequested,
    PendingSelection, endpoint_matches_locked_host, endpoint_name, endpoint_same_filesystem,
    localized_error, parent_endpoint, render, retain_file_target_lease, selection,
    should_apply_shared_host_local_start, view_mode,
};

impl FilesPane {
    /// 外部连接入口将文件面板切换到明确提供的 endpoint，不推断当前终端或其它主机。
    ///
    /// @author kongweiguang
    pub fn open_endpoint(&mut self, endpoint: FileEndpoint, cx: &mut Context<Self>) {
        let side = if matches!(endpoint, FileEndpoint::Local { .. }) {
            0
        } else {
            1
        };
        self.open_endpoint_on_side(side, endpoint, cx);
    }

    /// 主机默认目录仅用于首次绑定；共享工作台延迟选主机时只在左侧仍处初始路径时应用本机默认目录。
    /// 同一远端再次打开保留用户位置，恢复或显式导航优先于默认值。
    /// 本机起点重绑也撤销旧写入的展示资格，不释放在途请求的 busy。
    ///
    /// @author kongweiguang
    pub(crate) fn open_host_endpoint(
        &mut self,
        endpoint: FileEndpoint,
        initial_local_directory: Option<PathBuf>,
        cx: &mut Context<Self>,
    ) {
        let apply_shared_local_start = self.initialized
            && should_apply_shared_host_local_start(
                self.host_picker.enabled,
                self.host_picker.target_unselected[1],
                &self.panels[0].endpoint,
                self.panels[0].navigation_history.is_initial(),
                self.locked_left_host_id.is_some(),
            );
        self.cancel_pending_host_selection(FilePaneSide::Right, cx);
        self.host_picker.target_unselected[1] = false;
        self.host_picker.expanded_side = None;
        if (self.initialized || self.panels[1].generation > 0)
            && endpoint_same_filesystem(&self.panels[1].endpoint, &endpoint)
        {
            if !self.initialized {
                self.initialize(cx);
            }
            self.activate_side(1, cx);
            self.reload_transfers(cx);
            return;
        }
        if !self.initialized {
            if let Some(path) = initial_local_directory
                && self.panels[0].generation == 0
                && self.locked_left_host_id.is_none()
            {
                self.invalidate_file_action_presentation(0);
                self.panels[0].endpoint = FileEndpoint::Local { path };
            }
            self.initialized = true;
            self.sync_target_name_requests(cx);
            // 无效初始目录沿原读取错误展示，不静默回退主目录或其它位置。
            self.load_panel(0, cx);
            self.reload_transfers(cx);
        } else if apply_shared_local_start && let Some(path) = initial_local_directory {
            let local_endpoint = FileEndpoint::Local { path };
            if self.panels[0].endpoint != local_endpoint {
                self.invalidate_file_action_presentation(0);
                self.panels[0].endpoint = local_endpoint.clone();
                self.panels[0]
                    .navigation_history
                    .reset(local_endpoint.clone());
                self.panels[0].set_listing(None);
                self.panels[0].selected = None;
                self.panels[0].selection.clear();
                self.panels[0].tree.cancel_pending_requests();
                self.load_panel_at(0, local_endpoint, cx);
            }
        }
        if self.host_picker.enabled {
            self.bind_selected_endpoint(FilePaneSide::Right, endpoint, cx);
        } else {
            self.open_endpoint(endpoint, cx);
        }
    }

    /// 切换活动面板时复用目标级书签缓存。
    ///
    /// @author kongweiguang
    pub(super) fn activate_side(&mut self, side: usize, cx: &mut Context<Self>) {
        if self.active_side == side {
            return;
        }
        self.active_side = side;
        self.load_bookmarks(side, cx);
        cx.notify();
    }

    /// 将 endpoint 放入指定面板；工作区锁定只约束左侧，不影响右侧复制目标。
    ///
    /// @author kongweiguang
    pub(super) fn open_endpoint_on_side(
        &mut self,
        side: usize,
        endpoint: FileEndpoint,
        cx: &mut Context<Self>,
    ) {
        self.open_endpoint_on_side_with_selection(side, endpoint, None, cx);
    }

    /// 将 endpoint 与待选策略一次写入面板，再发起目录读取，避免响应快于选择设置。
    ///
    /// @author kongweiguang
    pub(super) fn open_endpoint_on_side_with_selection(
        &mut self,
        side: usize,
        endpoint: FileEndpoint,
        pending_selection: Option<PendingSelection>,
        cx: &mut Context<Self>,
    ) {
        if self.host_picker.enabled && side < self.panels.len() {
            if self.host_picker.target_pending[side]
                && self.panels[side].endpoint != endpoint
                && let Some(side) = FilePaneSide::from_index(side)
            {
                self.cancel_pending_host_selection(side, cx);
            }
            self.host_picker.target_unselected[side] = false;
            self.host_picker.expanded_side = None;
        }
        if side == 0 && !endpoint_matches_locked_host(&endpoint, self.locked_left_host_id.as_ref())
        {
            self.status = Some(
                locale::text(
                    "目标不属于左侧锁定的主机。",
                    "The target is outside the host locked to the left panel.",
                )
                .to_string(),
            );
            cx.notify();
            return;
        }
        self.active_side = side;
        self.panels[side].pending_selection = pending_selection;
        self.panels[side].navigation_history.push(endpoint.clone());
        self.delete_confirmation = None;
        self.load_panel_at(side, endpoint, cx);
        cx.notify();
    }

    /// 首次绘制时创建路径输入，并只在 endpoint 真正变化后同步其值，保留未提交草稿。
    ///
    /// @author kongweiguang
    pub(super) fn ensure_path_input(
        &mut self,
        side: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Entity<InputState> {
        let current_path = render::browser::endpoint_path(&self.panels[side].endpoint);
        if let Some(input) = self.panels[side].path_input.as_ref().cloned() {
            if self.panels[side].path_input_endpoint.as_deref() != Some(current_path.as_str()) {
                self.panels[side].path_input_endpoint = Some(current_path.clone());
                input.update(cx, |state, cx| state.set_value(current_path, window, cx));
            }
            return input;
        }

        let input = cx.new(|cx| {
            InputState::new(window, cx)
                .default_value(current_path.clone())
                .placeholder(locale::text("输入目录路径", "Enter a directory path"))
        });
        let subscription = cx.subscribe(&input, |_, _, event, cx| {
            if matches!(event, InputEvent::Change) {
                cx.notify();
            }
        });
        let panel = &mut self.panels[side];
        panel.path_input = Some(input.clone());
        panel.path_input_endpoint = Some(current_path);
        panel._path_subscription = Some(subscription);
        input
    }

    /// 用当前已打开目录覆盖路径草稿；取消不发起 IO，也不改变当前列表。
    ///
    /// @author kongweiguang
    pub(super) fn cancel_path_edit(
        &mut self,
        side: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let current_path = render::browser::endpoint_path(&self.panels[side].endpoint);
        if let Some(input) = self.panels[side].path_input.as_ref() {
            input.update(cx, |state, cx| {
                state.set_value(current_path.clone(), window, cx)
            });
        }
        self.panels[side].path_input_endpoint = Some(current_path);
        self.status = None;
        cx.notify();
    }

    /// Enter 和跳转按钮共用路径提交；输入法组合未结束时保留草稿与目录，避免提交未确认文本。
    ///
    /// @author kongweiguang
    pub(super) fn commit_path_edit(&mut self, side: usize, cx: &mut Context<Self>) {
        let Some(input) = self.panels[side].path_input.as_ref().cloned() else {
            return;
        };
        if input.read(cx).is_composing() {
            return;
        }
        let draft = input.update(cx, |state, _| state.value().to_string());
        let endpoint = match render::browser::endpoint_for_path(&self.panels[side].endpoint, &draft)
        {
            Ok(endpoint) => endpoint,
            Err(error) => {
                self.status = Some(localized_error(&error));
                cx.notify();
                return;
            }
        };
        if side == 0 && !endpoint_matches_locked_host(&endpoint, self.locked_left_host_id.as_ref())
        {
            self.status = Some(
                locale::text(
                    "目标不属于左侧锁定的主机。",
                    "The target is outside the host locked to the left panel.",
                )
                .to_string(),
            );
            cx.notify();
            return;
        }

        self.active_side = side;
        self.panels[side].pending_selection = None;
        self.panels[side].selected = None;
        self.panels[side].selection.clear();
        self.delete_confirmation = None;
        self.status = None;
        self.panels[side].navigation_history.push(endpoint.clone());
        self.load_panel_at(side, endpoint, cx);
        cx.notify();
    }

    /// 隐藏文件同时裁剪不可见选择，结果由行和计数表达，不额外插入选择裁剪提示。
    ///
    /// @author kongweiguang
    pub(super) fn toggle_hidden_files(&mut self, cx: &mut Context<Self>) {
        self.show_hidden_files = !self.show_hidden_files;
        for panel in &mut self.panels {
            panel.tree.retain_visible_selection(self.show_hidden_files);
        }
        if !self.show_hidden_files {
            for side in 0..self.panels.len() {
                let visible_names = self.visible_names(side);
                self.panels[side].selection.retain_visible(&visible_names);
                let hidden_selection = self.panels[side]
                    .selected
                    .as_ref()
                    .is_some_and(render::browser::is_hidden_entry);
                if hidden_selection {
                    self.panels[side].selected = None;
                }
            }
        }
        cx.notify();
    }

    /// 按当前可见且已排序的目录投影返回名称，范围选择、筛选与绘制共享同一顺序。
    ///
    /// @author kongweiguang
    pub(super) fn visible_names(&self, side: usize) -> Vec<String> {
        let Some(listing) = self.panels[side].listing.as_ref() else {
            return Vec::new();
        };
        let entry_filter = self.panels[side].entry_filter;
        let mut entries = listing
            .entries
            .iter()
            .filter(|entry| {
                (self.show_hidden_files || !render::browser::is_hidden_entry(entry))
                    && entry_filter.matches(entry.kind)
            })
            .collect::<Vec<_>>();
        entries.sort_by(|left, right| {
            render::browser::compare_entries(left, right, self.panels[side].sort)
        });
        entries
            .into_iter()
            .map(|entry| entry.name.clone())
            .collect()
    }

    /// 从当前列表投影出仍然存在且符合当前类型筛选的多选项；旧恢复入口的单项选择保留兼容回退。
    ///
    /// @author kongweiguang
    pub(super) fn selected_entries(&self, side: usize) -> Vec<FileEntry> {
        let panel = &self.panels[side];
        if self.view_mode == view_mode::FilesViewMode::Tree {
            return panel.tree.selected_entries(self.show_hidden_files);
        }
        let Some(listing) = panel.listing.as_ref() else {
            return panel.selected.clone().into_iter().collect();
        };
        let mut entries = listing
            .entries
            .iter()
            .filter(|entry| {
                (self.show_hidden_files || !render::browser::is_hidden_entry(entry))
                    && panel.entry_filter.matches(entry.kind)
                    && panel.selection.contains(&entry.name)
            })
            .cloned()
            .collect::<Vec<_>>();
        entries.sort_by(|left, right| render::browser::compare_entries(left, right, panel.sort));
        entries
    }

    /// 更新选择并绑定稳定身份；切换侧别时同时加载该侧书签。
    ///
    /// @author kongweiguang
    pub(super) fn select_entry(
        &mut self,
        side: usize,
        entry: FileEntry,
        gesture: selection::SelectionGesture,
        ordered_names: &[String],
        cx: &mut Context<Self>,
    ) {
        if side == 0
            && !endpoint_matches_locked_host(&entry.endpoint, self.locked_left_host_id.as_ref())
        {
            self.status = Some(
                locale::text(
                    "文件项不属于左侧锁定的主机。",
                    "The file entry is outside the host locked to the left panel.",
                )
                .to_string(),
            );
            cx.notify();
            return;
        }
        if self.active_side != side {
            self.active_side = side;
            self.load_bookmarks(side, cx);
        }
        self.delete_confirmation = None;
        let directory = self.panels[side].endpoint.clone();
        self.panels[side]
            .keyboard_focus
            .set_active(&directory, &entry.name, ordered_names);
        self.panels[side]
            .selection
            .apply(&entry.name, ordered_names, gesture);
        let focused_entry = if self.panels[side].selection.contains(&entry.name) {
            Some(entry)
        } else {
            self.panels[side]
                .listing
                .as_ref()
                .and_then(|listing| {
                    let entry_filter = self.panels[side].entry_filter;
                    listing.entries.iter().find(|candidate| {
                        self.panels[side].selection.contains(&candidate.name)
                            && (self.show_hidden_files
                                || !render::browser::is_hidden_entry(candidate))
                            && entry_filter.matches(candidate.kind)
                    })
                })
                .cloned()
        };
        self.panels[side].selected = focused_entry;
        cx.notify();
    }

    /// 鼠标行不保留独立焦点，点击后回到列表 owner 以便箭头键跨虚拟行持续工作。
    ///
    /// @author kongweiguang
    pub(super) fn focus_browser_list(
        &self,
        side: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(handle) = self
            .panels
            .get(side)
            .and_then(|panel| panel.list_focus_handle.as_ref())
        {
            window.focus(handle, cx);
        }
    }

    /// 校验目标后按当前 viewport 移动，并直接滚动到活动行；行高沿用触发事件的绘制帧，避免文字缩放后翻页错位。
    ///
    /// @author kongweiguang
    pub(super) fn move_list_keyboard_focus(
        &mut self,
        navigation: FileListNavigation<'_>,
        event: &KeyDownEvent,
        cx: &mut Context<Self>,
    ) {
        let FileListNavigation {
            side,
            generation,
            directory,
            ordered_names,
            row_height,
        } = navigation;
        let movement = match event.keystroke.key.to_ascii_lowercase().as_str() {
            "up" => FileListMovement::Previous,
            "down" => FileListMovement::Next,
            "pageup" => FileListMovement::PagePrevious {
                visible_rows: self.panels.get(side).map_or(0, |panel| {
                    (f32::from(panel.list_scroll.bounds().size.height) / row_height).floor()
                        as usize
                }),
            },
            "pagedown" => FileListMovement::PageNext {
                visible_rows: self.panels.get(side).map_or(0, |panel| {
                    (f32::from(panel.list_scroll.bounds().size.height) / row_height).floor()
                        as usize
                }),
            },
            "home" => FileListMovement::First,
            "end" => FileListMovement::Last,
            _ => return,
        };
        if !self.browser_action_snapshot_is_current(side, generation, directory) {
            return;
        }
        let Some(panel) = self.panels.get_mut(side) else {
            return;
        };
        if panel.loading {
            return;
        }
        let Some(listing) = panel
            .listing
            .as_ref()
            .filter(|listing| &listing.directory == directory)
        else {
            return;
        };
        let Some(index) = panel
            .keyboard_focus
            .move_active(directory, ordered_names, movement)
        else {
            return;
        };
        let Some(name) = ordered_names.get(index) else {
            return;
        };
        let Some(entry) = listing
            .entries
            .iter()
            .find(|entry| &entry.name == name)
            .cloned()
        else {
            return;
        };
        let scroll = panel.list_scroll.clone();

        self.select_entry(
            side,
            entry,
            if event.keystroke.modifiers.shift {
                selection::SelectionGesture::Extend
            } else {
                selection::SelectionGesture::Replace
            },
            ordered_names,
            cx,
        );
        scroll.scroll_to_item(index, gpui_kit::ScrollStrategy::Nearest);
    }

    /// 键盘操作只读取当前 generation 的可见活动项，避免回收行或迟到事件操作旧目录。
    ///
    /// @author kongweiguang
    pub(super) fn keyboard_active_entry(
        &self,
        side: usize,
        generation: u64,
        directory: &FileEndpoint,
        ordered_names: &[String],
    ) -> Option<FileEntry> {
        if !self.browser_action_snapshot_is_current(side, generation, directory) {
            return None;
        }
        let panel = self.panels.get(side)?;
        if panel.loading {
            return None;
        }
        let listing = panel
            .listing
            .as_ref()
            .filter(|listing| &listing.directory == directory)?;
        let active_name = panel.keyboard_focus.active_name(directory, ordered_names)?;
        listing
            .entries
            .iter()
            .find(|entry| entry.name.as_str() == active_name)
            .cloned()
    }

    /// 对活动目录执行全选或清空；全选严格作用于当前过滤后的可见行。
    ///
    /// @author kongweiguang
    pub(super) fn toggle_select_all(&mut self, side: usize, cx: &mut Context<Self>) {
        self.activate_side(side, cx);
        if self.view_mode == view_mode::FilesViewMode::Tree {
            let visible = self.panels[side]
                .tree
                .visible_endpoints(self.show_hidden_files);
            if visible.is_empty() {
                self.status = Some(
                    locale::text(
                        "当前树视图没有已加载且可见的项目。",
                        "There are no loaded visible items in the tree.",
                    )
                    .to_string(),
                );
                cx.notify();
                return;
            }
            self.panels[side].tree.toggle_select_all(&visible);
            let selected = self.panels[side]
                .tree
                .selected_entries(self.show_hidden_files);
            self.panels[side].selected = selected.first().cloned();
            self.delete_confirmation = None;
            cx.notify();
            return;
        }
        let visible_names = self.visible_names(side);
        if visible_names.is_empty() {
            self.status = Some(
                locale::text(
                    "当前目录没有可选择的项目。",
                    "There are no visible items to select.",
                )
                .to_string(),
            );
            cx.notify();
            return;
        }
        let all_selected = visible_names
            .iter()
            .all(|name| self.panels[side].selection.contains(name));
        if all_selected {
            self.panels[side].selection.clear();
            self.panels[side].selected = None;
        } else {
            self.panels[side].selection.select_all(&visible_names);
            if let Some(entry) = self.panels[side]
                .listing
                .as_ref()
                .and_then(|listing| {
                    let entry_filter = self.panels[side].entry_filter;
                    listing.entries.iter().find(|entry| {
                        self.panels[side].selection.contains(&entry.name)
                            && (self.show_hidden_files || !render::browser::is_hidden_entry(entry))
                            && entry_filter.matches(entry.kind)
                    })
                })
                .cloned()
            {
                self.panels[side].selected = Some(entry);
            }
        }
        cx.notify();
    }

    /// Enter 与双击共用文件打开门禁，临时目标必须在离开源面板前取得独立租约。
    /// 树形模式下仅更新端点级树选区，不向根列表 `selection` 写入子目录文件名，避免跨标签交接误拒树快照。
    ///
    /// @author kongweiguang
    pub(super) fn open_entry(&mut self, side: usize, entry: FileEntry, cx: &mut Context<Self>) {
        if entry.kind == FileEntryKind::Directory {
            self.activate_entry(side, entry, cx);
            return;
        }
        if entry.kind != FileEntryKind::File {
            self.status = Some(
                locale::text(
                    "只有普通文件可以在编辑器中打开。",
                    "Only regular files can be opened in the editor.",
                )
                .to_string(),
            );
            cx.notify();
            return;
        }
        self.activate_side(side, cx);
        if self.view_mode == view_mode::FilesViewMode::Tree {
            self.panels[side].tree.select_only(&entry.endpoint);
        } else {
            self.panels[side].selection.select_only(
                endpoint_name(&entry.endpoint)
                    .as_deref()
                    .unwrap_or(entry.name.as_str()),
            );
        }
        self.panels[side].selected = Some(entry.clone());
        self.request_open_file(entry.endpoint, cx);
        cx.notify();
    }

    /// 所有文件入口共用租约检查；目标已失效时保留原面板并显示错误，不改投当前主机。
    ///
    /// @author kongweiguang
    pub(super) fn request_open_file(&mut self, endpoint: FileEndpoint, cx: &mut Context<Self>) {
        let external_target_lease =
            match retain_file_target_lease(&endpoint, self.external_target_lease.as_ref()) {
                Ok(lease) => lease,
                Err(error) => {
                    self.status = Some(
                        locale::text(
                            error.public_message(),
                            "The temporary connection is unavailable; the file cannot be opened.",
                        )
                        .to_string(),
                    );
                    cx.notify();
                    return;
                }
            };
        cx.emit(OpenFileRequested {
            endpoint,
            external_target_lease,
        });
    }

    /// 打开传输目标的父目录；目标可能尚未发布，只有存在时才选择它。
    ///
    /// @author kongweiguang
    pub(super) fn locate_transfer_destination(
        &mut self,
        destination: FileEndpoint,
        cx: &mut Context<Self>,
    ) {
        let Some(parent) = parent_endpoint(&destination) else {
            self.status = Some(
                locale::text(
                    "目标路径没有可显示的父目录。",
                    "The destination has no parent directory to display.",
                )
                .to_string(),
            );
            cx.notify();
            return;
        };
        let side = if endpoint_same_filesystem(&self.panels[0].endpoint, &destination) {
            0
        } else if endpoint_same_filesystem(&self.panels[1].endpoint, &destination) {
            1
        } else if matches!(parent, FileEndpoint::Local { .. }) {
            0
        } else {
            1
        };
        let selection = endpoint_name(&destination).map(PendingSelection::IfPresent);
        self.open_endpoint_on_side_with_selection(side, parent, selection, cx);
    }

    /// 恢复一个独立的双面板传输工作区，并校验左侧锁定主机与初始选择。
    /// 两侧重绑均更换导航身份，旧写入只收尾资源，不干扰恢复后的工作区。
    ///
    /// @author kongweiguang
    pub fn open_workspace_transfer(
        &mut self,
        left: FileEndpoint,
        right: Option<FileEndpoint>,
        locked_left_host_id: Option<HostId>,
        initial_right_selection: Option<String>,
        cx: &mut Context<Self>,
    ) -> AppResult<()> {
        if !endpoint_matches_locked_host(&left, locked_left_host_id.as_ref()) {
            return Err(AppError::invalid("左侧文件 endpoint 与锁定主机不匹配"));
        }

        self.initialized = true;
        self.host_picker.target_unselected = [false, right.is_none()];
        self.host_picker.targets_initialized = true;
        self.host_picker.restored_targets = true;
        self.host_picker.expanded_side = None;
        self.locked_left_host_id = None;
        if let FileEndpoint::Local { path } = &left {
            self.local_directories[0] = path.clone();
        }
        if let Some(FileEndpoint::Local { path }) = &right {
            self.local_directories[1] = path.clone();
        }
        self.host_picker.last_emitted_endpoints = Some((left.clone(), right.clone()));
        let right_endpoint = right.unwrap_or_else(|| FileEndpoint::Local {
            path: self.local_directories[1].clone(),
        });
        self.invalidate_file_action_presentation(0);
        self.invalidate_file_action_presentation(1);
        self.panels[0].endpoint = left;
        let left_endpoint = self.panels[0].endpoint.clone();
        self.panels[0].navigation_history.reset(left_endpoint);
        self.panels[0].pending_selection = None;
        self.panels[0].selected = None;
        self.panels[0].selection.clear();
        self.panels[1].endpoint = right_endpoint;
        let right_endpoint = self.panels[1].endpoint.clone();
        self.panels[1].navigation_history.reset(right_endpoint);
        self.panels[1].pending_selection = initial_right_selection.map(PendingSelection::Required);
        self.panels[1].selected = None;
        self.panels[1].selection.clear();
        self.sync_target_name_requests(cx);
        self.bookmarks.clear();
        self.bookmarks_target = None;
        self.bookmark_request_target = None;
        self.bookmark_error = None;
        self.bookmark_error_target = None;
        self.bookmark_gate.cancel();
        self.status = None;
        self.delete_confirmation = None;
        self.name_action = None;
        self.active_side = 1;
        self.external_target_lease = None;
        self.load_panel(0, cx);
        if !self.host_picker.target_unselected[1] {
            self.load_panel(1, cx);
        }
        self.reload_transfers(cx);
        cx.notify();
        Ok(())
    }

    /// 原子接收 Root 转交的一次性 SFTP 目标：校验成功且 retain 后才改动当前面板。
    ///
    /// @author kongweiguang
    pub fn open_external_endpoint(
        &mut self,
        endpoint: FileEndpoint,
        lease: &ExternalTargetLease,
        cx: &mut Context<Self>,
    ) -> AppResult<()> {
        let FileEndpoint::Remote { host_id, .. } = &endpoint else {
            return Err(AppError::invalid(
                "临时外部文件目标必须是 SSH/SFTP endpoint",
            ));
        };
        if host_id != lease.host_id() {
            return Err(AppError::invalid("临时连接 lease 与文件 endpoint 不匹配"));
        }

        let retained = match self.external_target_lease.as_ref() {
            Some(current) if current.host_id() == host_id => current.clone(),
            _ => lease.retain()?,
        };
        self.external_target_lease = Some(retained);
        self.open_endpoint(endpoint, cx);
        Ok(())
    }

    /// Root 在外部 workspace 确认关闭时释放 pane scope；进行中的 I/O 克隆会延长它的寿命。
    ///
    /// @author kongweiguang
    pub fn release_external_target(&mut self, host_id: &HostId) -> bool {
        if self
            .external_target_lease
            .as_ref()
            .is_some_and(|lease| lease.host_id() == host_id)
        {
            self.external_target_lease = None;
            true
        } else {
            false
        }
    }

    /// 根视图同步偏好主题；页面绘制统一消费 Kit 的当前语义色板。
    pub fn set_theme_mode(&mut self, _mode: ThemeMode, cx: &mut Context<Self>) {
        cx.notify();
    }

    /// 首次绘制才启动 I/O，并为左右列表各创建一个持久焦点 owner，避免随虚拟行反复分配。
    ///
    /// @author kongweiguang
    pub(super) fn initialize(&mut self, cx: &mut Context<Self>) {
        for panel in &mut self.panels {
            if panel.list_focus_handle.is_none() {
                panel.list_focus_handle = Some(cx.focus_handle().tab_stop(true));
            }
        }
        if self.initialized {
            return;
        }
        self.initialized = true;
        self.sync_target_name_requests(cx);
        if !self.compact_layout && !self.file_workspace_layout {
            self.load_panel(0, cx);
        }
        if (!self.host_picker.enabled || !self.host_picker.target_unselected[1])
            && (!self.compact_layout || self.compact_target_is_available())
            && !self.panels[1].loading
            && self.panels[1].listing.is_none()
            && self.panels[1].failed_directory.is_none()
        {
            self.load_panel(1, cx);
        }
        self.reload_transfers(cx);
    }

    /// 手动刷新同时核对左右目录与统一传输队列，未选择远端时不重复读取左侧本机目录。
    ///
    /// @author kongweiguang
    pub(super) fn refresh_workbench(&mut self, cx: &mut Context<Self>) {
        for side in 0..2 {
            if !self.host_picker.enabled || !self.host_picker.target_unselected[side] {
                self.refresh_panel(side, cx);
            }
        }
        self.reload_transfers(cx);
    }

    /// 为当前远端文件用例借用 pane scope；异步操作持有 clone 到 IO 清理结束。
    ///
    /// @author kongweiguang
    pub(super) fn external_target_lease_for_endpoint(
        &self,
        endpoint: &FileEndpoint,
    ) -> Option<ExternalTargetLease> {
        let lease = self.external_target_lease.as_ref()?;
        (endpoint.host_id() == Some(lease.host_id())).then(|| lease.clone())
    }

    /// 仅当传输端点实际引用当前临时 HostId 时传递 lease，保存主机仍走普通队列入口。
    ///
    /// @author kongweiguang
    pub(super) fn external_target_lease_for_request(
        &self,
        request: &TransferRequest,
    ) -> Option<ExternalTargetLease> {
        let lease = self.external_target_lease.as_ref()?;
        [&request.source, &request.destination]
            .into_iter()
            .any(|endpoint| endpoint.host_id() == Some(lease.host_id()))
            .then(|| lease.clone())
    }
}
