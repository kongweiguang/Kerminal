//! 左右文件浏览面板的状态容器、键盘焦点、排序与导航历史纯状态规则。
//!
//! @author kongweiguang

use std::{cell::RefCell, rc::Rc, sync::Arc};

use gpui_kit::{
    Entity, Pixels, Size, Subscription, base::VirtualListScrollHandle, component::input::InputState,
};
use kerminal_application::preferences::InterfaceDensity;
use kerminal_domain::files::{DirectoryListing, FileEndpoint, FileEntry};
use tokio_util::sync::CancellationToken;

/// 缓存排序/过滤后的目录快照与有序文件名列表，使万级目录滚动/悬停帧保持零全量分配。
///
/// @author kongweiguang
#[derive(Clone)]
pub(super) struct BrowserProjection {
    pub(super) all_count: usize,
    pub(super) file_count: usize,
    pub(super) directory_count: usize,
    pub(super) entries: Rc<Vec<FileEntry>>,
    pub(super) ordered_names: Arc<Vec<String>>,
}

struct BrowserProjectionCacheEntry {
    listing_revision: u64,
    directory: FileEndpoint,
    sort: FileSort,
    entry_filter: view_mode::FileEntryFilter,
    show_hidden_files: bool,
    projection: BrowserProjection,
}

type BrowserRowSizesCacheEntry = (usize, u32, Rc<Vec<Size<Pixels>>>);

use super::{endpoint_same_filesystem, selection, tree, view_mode};

/// 恢复与权限回读要求目标仍存在，传输目标则可能尚未发布到父目录。
///
/// @author kongweiguang
pub(super) enum PendingSelection {
    Required(String),
    IfPresent(String),
}

/// 左右面板各自维护当前目录和选择，切换目标不会重建后台传输任务。
pub(super) struct BrowserPanel {
    pub(super) endpoint: FileEndpoint,
    /// 根目录读取的取消 owner 独立于 FileTreeBrowser 的子树请求生命周期。
    pub(super) root_request_cancellation: Option<RootDirectoryRequestCancellation>,
    /// 正在读取时保留用户最新请求的目录；成功回执前 endpoint 仍是旧的已提交清单位置。
    pub(super) requested_endpoint: Option<FileEndpoint>,
    pub(super) listing: Option<DirectoryListing>,
    pub(super) selected: Option<FileEntry>,
    pub(super) selection: selection::FileSelection,
    /// 每侧只持有一个列表焦点句柄，虚拟行滚动复用同一复合控件焦点。
    pub(super) list_focus_handle: Option<gpui_kit::FocusHandle>,
    pub(super) keyboard_focus: FileListKeyboardFocus,
    pub(super) pending_selection: Option<PendingSelection>,
    /// 树子目录写操作（如 chmod）回读后按完整 endpoint 恢复选择，不借用根列表名称匹配。
    pub(super) pending_tree_selection: Option<FileEndpoint>,
    pub(super) path_input: Option<Entity<InputState>>,
    pub(super) path_input_endpoint: Option<String>,
    pub(super) _path_subscription: Option<Subscription>,
    pub(super) loading: bool,
    pub(super) directory_error: Option<String>,
    /// 失败读取仍指向原请求，重试不能退回保留旧清单的已提交目录。
    pub(super) failed_directory: Option<FileEndpoint>,
    /// 仅最近仍可续接的握手保留资格，重试原请求时消费。
    pub(super) host_key_endpoint: Option<FileEndpoint>,
    pub(super) generation: u64,
    listing_revision: u64,
    pub(super) tree: tree::FileTreeBrowser,
    pub(super) tree_widget: Option<tree::TreeWidget>,
    pub(super) list_scroll: VirtualListScrollHandle,
    pub(super) sort: FileSort,
    pub(super) entry_filter: view_mode::FileEntryFilter,
    pub(super) navigation_history: NavigationHistory,
    /// 纯渲染缓存：仅在目录/排序/筛选/隐藏开关变化时重建，不触发 `cx.notify()`。
    projection_cache: RefCell<Option<BrowserProjectionCacheEntry>>,
    /// 缓存虚拟列表 `Size` 数组，确保稳态滚动/悬停帧 O(1) 复用且零万级分配。
    row_sizes_cache: RefCell<Option<BrowserRowSizesCacheEntry>>,
}

pub(super) struct RootDirectoryRequestCancellation {
    pub(super) generation: u64,
    pub(super) cancellation: CancellationToken,
}

/// 键盘活动项按目录与文件名绑定；虚拟列表滚动和排序不会留下行索引焦点。
///
/// @author kongweiguang
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct FileListKeyboardFocus {
    directory: Option<FileEndpoint>,
    pub(super) active_name: Option<String>,
}

/// 键盘事件绑定到绘制帧的目标、顺序和尺寸，避免在缩放或切换目录时混用不同快照。
///
/// @author kongweiguang
pub(super) struct FileListNavigation<'a> {
    pub(super) side: usize,
    pub(super) generation: u64,
    pub(super) directory: &'a FileEndpoint,
    pub(super) ordered_names: &'a [String],
    pub(super) row_height: f32,
}

/// 将文件列表行高统一映射到共享 `UiMetrics::row_height`，使列表与树形模式行高完全一致。
///
/// @author kongweiguang
pub(super) fn file_list_row_height(density: InterfaceDensity) -> f32 {
    crate::theme::UiMetrics::resolve(density, gpui_kit::px(16.))
        .row_height
        .as_f32()
}

/// 支持相邻、按视口翻页与首尾定位；翻页留一行上下文并在列表边界钳制。
///
/// @author kongweiguang
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum FileListMovement {
    Previous,
    Next,
    PagePrevious { visible_rows: usize },
    PageNext { visible_rows: usize },
    First,
    Last,
}

impl FileListKeyboardFocus {
    /// 目录身份改变时清除活动文件；同目录刷新会由可见项回读再裁剪。
    ///
    /// @author kongweiguang
    pub(super) fn reset_for_directory(&mut self, directory: &FileEndpoint) {
        if self.directory.as_ref() != Some(directory) {
            self.directory = Some(directory.clone());
            self.active_name = None;
        }
    }

    /// 目录回读后清理已消失项，避免旧文件名成为下一次范围移动的起点。
    ///
    /// @author kongweiguang
    pub(super) fn retain_visible(&mut self, directory: &FileEndpoint, visible_names: &[String]) {
        self.reset_for_directory(directory);
        if self
            .active_name
            .as_ref()
            .is_some_and(|name| !visible_names.iter().any(|visible| visible == name))
        {
            self.active_name = None;
        }
    }

    /// 将鼠标或键盘命中绑定到当前目录中的稳定名称，而不是虚拟行的瞬时索引。
    ///
    /// @author kongweiguang
    pub(super) fn set_active(
        &mut self,
        directory: &FileEndpoint,
        name: &str,
        visible_names: &[String],
    ) {
        self.retain_visible(directory, visible_names);
        if visible_names.iter().any(|visible| visible == name) {
            self.active_name = Some(name.to_owned());
        }
    }

    /// 按当前投影移动活动项；翻页以视口行数减一保留上下文，空视口也至少前进一行。
    ///
    /// @author kongweiguang
    pub(super) fn move_active(
        &mut self,
        directory: &FileEndpoint,
        visible_names: &[String],
        movement: FileListMovement,
    ) -> Option<usize> {
        self.retain_visible(directory, visible_names);
        let last = visible_names.len().checked_sub(1)?;
        let current = self
            .active_name
            .as_ref()
            .and_then(|active| visible_names.iter().position(|name| name == active));
        let next = match movement {
            FileListMovement::Previous => current.map_or(last, |index| index.saturating_sub(1)),
            FileListMovement::Next => current.map_or(0, |index| index.saturating_add(1).min(last)),
            FileListMovement::PagePrevious { visible_rows } => current.map_or(last, |index| {
                index.saturating_sub(visible_rows.saturating_sub(1).max(1))
            }),
            FileListMovement::PageNext { visible_rows } => current.map_or(0, |index| {
                index
                    .saturating_add(visible_rows.saturating_sub(1).max(1))
                    .min(last)
            }),
            FileListMovement::First => 0,
            FileListMovement::Last => last,
        };
        self.active_name = Some(visible_names[next].clone());
        Some(next)
    }

    /// 仅对当前目录且仍处于当前投影中的项目报告活动身份，供渲染和操作入口复核。
    ///
    /// @author kongweiguang
    pub(super) fn active_name<'a>(
        &'a self,
        directory: &FileEndpoint,
        visible_names: &[String],
    ) -> Option<&'a str> {
        if self.directory.as_ref() != Some(directory) {
            return None;
        }
        self.active_name
            .as_deref()
            .filter(|active| visible_names.iter().any(|name| name == active))
    }

    /// 切换到无可见目标的文件系统时撤销旧路径上的活动行。
    ///
    /// @author kongweiguang
    pub(super) fn clear(&mut self) {
        self.directory = None;
        self.active_name = None;
    }
}

/// 每个浏览侧只记录当前路径是否离开过初始目录；共享工作台据此决定是否应用主机本地起始目录。
///
/// @author kongweiguang
#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct NavigationHistory {
    pub(super) current: FileEndpoint,
    moved: bool,
}

impl NavigationHistory {
    /// 初始化时当前目录就是初始目录。
    ///
    /// @author kongweiguang
    pub(super) fn new(endpoint: FileEndpoint) -> Self {
        Self {
            current: endpoint,
            moved: false,
        }
    }

    /// 切换连接身份时重置为新的初始目录，避免旧目标影响共享工作台判断。
    ///
    /// @author kongweiguang
    pub(super) fn reset(&mut self, endpoint: FileEndpoint) {
        self.current = endpoint;
        self.moved = false;
    }

    /// 只有真正切换目录才标记离开初始路径；重复打开当前目录不改变判断。
    ///
    /// @author kongweiguang
    pub(super) fn push(&mut self, endpoint: FileEndpoint) {
        if self.current == endpoint {
            return;
        }
        self.current = endpoint;
        self.moved = true;
    }

    /// 非初始目录只用于首次绑定主机时的默认目录决策。
    ///
    /// @author kongweiguang
    pub(super) fn is_initial(&self) -> bool {
        !self.moved
    }
}

/// 紧凑文件栏区分失效、切换文件系统、保留本机浏览位置和显式 SSH 目录跟随。
///
/// @author kongweiguang
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum CompactTargetUpdateAction {
    Unavailable,
    BindTarget,
    PreservePath,
    FollowDirectory,
    Unchanged,
}

/// 本机终端共享同一文件系统，切换本机 Tab 或 CWD 不覆盖手动目录；SSH 仍按主机校验并尊重显式跟随。
///
/// @author kongweiguang
pub(super) fn compact_target_update_action(
    previous_terminal: Option<&FileEndpoint>,
    browser_endpoint: &FileEndpoint,
    next_terminal: Option<&FileEndpoint>,
    follow_directory: bool,
) -> CompactTargetUpdateAction {
    let Some(next_terminal @ (FileEndpoint::Local { .. } | FileEndpoint::Remote { .. })) =
        next_terminal
    else {
        return CompactTargetUpdateAction::Unavailable;
    };
    if previous_terminal == Some(next_terminal) {
        return CompactTargetUpdateAction::Unchanged;
    }
    let same_filesystem = previous_terminal
        .is_some_and(|previous| endpoint_same_filesystem(previous, next_terminal))
        && endpoint_same_filesystem(browser_endpoint, next_terminal);
    if !same_filesystem {
        CompactTargetUpdateAction::BindTarget
    } else if !follow_directory || matches!(next_terminal, FileEndpoint::Local { .. }) {
        CompactTargetUpdateAction::PreservePath
    } else if browser_endpoint == next_terminal {
        CompactTargetUpdateAction::Unchanged
    } else {
        CompactTargetUpdateAction::FollowDirectory
    }
}

/// 共享工作台先展示本机目录，只有首次选中远端且左侧仍停留在初始路径时才采用主机本地起始目录。
///
/// @author kongweiguang
pub(super) fn should_apply_shared_host_local_start(
    host_picker_enabled: bool,
    right_target_unselected: bool,
    left_endpoint: &FileEndpoint,
    left_path_is_initial: bool,
    left_host_locked: bool,
) -> bool {
    host_picker_enabled
        && right_target_unselected
        && matches!(left_endpoint, FileEndpoint::Local { .. })
        && left_path_is_initial
        && !left_host_locked
}

/// 中央工作台两端都必须明确选择，避免内部本机占位被当作传输来源或目标。
///
/// @author kongweiguang
pub(super) fn can_transfer_to_other_side(
    host_picker_enabled: bool,
    target_unselected: [bool; 2],
    source_side: usize,
) -> bool {
    source_side < 2 && (!host_picker_enabled || !target_unselected.into_iter().any(|value| value))
}

/// 文件列表排序仅属于各自浏览面板，避免视图排序影响冻结的传输目标。
///
/// @author kongweiguang
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(super) struct FileSort {
    pub(super) column: FileSortColumn,
    pub(super) descending: bool,
}

/// 只对真实存在的名称、大小和修改时间列提供排序。
///
/// @author kongweiguang
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(super) enum FileSortColumn {
    #[default]
    Name,
    Size,
    Modified,
}

impl FileSort {
    /// 同一列重复点击反转顺序，改选列时从升序开始，保持目录优先规则不变。
    ///
    /// @author kongweiguang
    pub(super) fn toggle(&mut self, column: FileSortColumn) {
        if self.column == column {
            self.descending = !self.descending;
        } else {
            self.column = column;
            self.descending = false;
        }
    }
}

impl BrowserPanel {
    /// 新根读取替换旧 owner，并将同一 token 交给 application executor 驱动 provider 取消。
    ///
    /// @author kongweiguang
    pub(super) fn begin_root_request_cancellation(&mut self, generation: u64) -> CancellationToken {
        self.cancel_root_request_cancellation();
        let cancellation = CancellationToken::new();
        self.root_request_cancellation = Some(RootDirectoryRequestCancellation {
            generation,
            cancellation: cancellation.clone(),
        });
        cancellation
    }

    /// 目标失效、tab 离开或 panel Drop 时同步通知根 provider，不改变 tree 的子树取消状态。
    ///
    /// @author kongweiguang
    pub(super) fn cancel_root_request_cancellation(&mut self) {
        if let Some(request) = self.root_request_cancellation.take() {
            request.cancellation.cancel();
        }
    }

    /// 仅清理匹配的根读取 owner，迟到旧回执不能移除当前请求 token。
    ///
    /// @author kongweiguang
    pub(super) fn finish_root_request_cancellation(&mut self, generation: u64) {
        if self
            .root_request_cancellation
            .as_ref()
            .is_some_and(|request| request.generation == generation)
        {
            self.root_request_cancellation = None;
        }
    }

    /// 新面板区分已提交清单与空请求，并从无键盘滚动意图开始，避免跨目录继承旧视口目标。
    ///
    /// @author kongweiguang
    pub(super) fn new(endpoint: FileEndpoint) -> Self {
        let navigation_history = NavigationHistory::new(endpoint.clone());
        Self {
            endpoint,
            root_request_cancellation: None,
            requested_endpoint: None,
            listing: None,
            selected: None,
            selection: selection::FileSelection::default(),
            list_focus_handle: None,
            keyboard_focus: FileListKeyboardFocus::default(),
            pending_selection: None,
            pending_tree_selection: None,
            path_input: None,
            path_input_endpoint: None,
            _path_subscription: None,
            loading: false,
            directory_error: None,
            failed_directory: None,
            host_key_endpoint: None,
            generation: 0,
            listing_revision: 0,
            tree: tree::FileTreeBrowser::default(),
            tree_widget: None,
            list_scroll: VirtualListScrollHandle::new(),
            sort: FileSort::default(),
            entry_filter: view_mode::FileEntryFilter::default(),
            navigation_history,
            projection_cache: RefCell::new(None),
            row_sizes_cache: RefCell::new(None),
        }
    }

    /// 统一写入或清空目录清单并递增 `listing_revision`，彻底杜绝分配器地址复用导致的投影缓存陈旧。
    ///
    /// @author kongweiguang
    pub(super) fn set_listing(&mut self, listing: Option<DirectoryListing>) {
        self.listing = listing;
        self.listing_revision = self.listing_revision.wrapping_add(1);
        self.projection_cache.borrow_mut().take();
    }

    /// 复用或按需重建当前目录的过滤排序投影；稳态渲染命中缓存时零克隆、零排序、零字符串拷贝。
    ///
    /// @author kongweiguang
    pub(super) fn cached_projection(
        &self,
        listing: Option<&DirectoryListing>,
        show_hidden_files: bool,
        is_hidden: impl Fn(&FileEntry) -> bool,
        compare: impl Fn(&FileEntry, &FileEntry, FileSort) -> std::cmp::Ordering,
    ) -> BrowserProjection {
        let Some(listing) = listing else {
            self.projection_cache.borrow_mut().take();
            return BrowserProjection {
                all_count: 0,
                file_count: 0,
                directory_count: 0,
                entries: Rc::new(Vec::new()),
                ordered_names: Arc::new(Vec::new()),
            };
        };
        if let Some(cached) = self.projection_cache.borrow().as_ref()
            && cached.listing_revision == self.listing_revision
            && cached.directory == listing.directory
            && cached.sort == self.sort
            && cached.entry_filter == self.entry_filter
            && cached.show_hidden_files == show_hidden_files
        {
            return cached.projection.clone();
        }
        let mut all_count = 0usize;
        let mut file_count = 0usize;
        let mut directory_count = 0usize;
        let mut entries = Vec::with_capacity(listing.entries.len());
        for entry in &listing.entries {
            if !show_hidden_files && is_hidden(entry) {
                continue;
            }
            all_count += 1;
            match entry.kind {
                kerminal_domain::files::FileEntryKind::File => file_count += 1,
                kerminal_domain::files::FileEntryKind::Directory => directory_count += 1,
                _ => {}
            }
            if self.entry_filter.matches(entry.kind) {
                entries.push(entry.clone());
            }
        }
        entries.sort_by(|left, right| compare(left, right, self.sort));
        let ordered_names = Arc::new(
            entries
                .iter()
                .map(|entry| entry.name.clone())
                .collect::<Vec<_>>(),
        );
        let projection = BrowserProjection {
            all_count,
            file_count,
            directory_count,
            entries: Rc::new(entries),
            ordered_names,
        };
        *self.projection_cache.borrow_mut() = Some(BrowserProjectionCacheEntry {
            listing_revision: self.listing_revision,
            directory: listing.directory.clone(),
            sort: self.sort,
            entry_filter: self.entry_filter,
            show_hidden_files,
            projection: projection.clone(),
        });
        projection
    }

    /// 复用或按需重建虚拟列表行高数组；相同行数与行高下实现 O(1) 引用克隆。
    ///
    /// @author kongweiguang
    pub(super) fn cached_row_sizes(
        &self,
        visible_len: usize,
        row_height: f32,
    ) -> Rc<Vec<Size<Pixels>>> {
        let bits = row_height.to_bits();
        if let Some((len, cached_bits, sizes)) = self.row_sizes_cache.borrow().as_ref()
            && *len == visible_len
            && *cached_bits == bits
        {
            return Rc::clone(sizes);
        }
        let sizes = Rc::new(vec![
            gpui_kit::size(
                gpui_kit::px(1.),
                gpui_kit::px(row_height)
            );
            visible_len
        ]);
        *self.row_sizes_cache.borrow_mut() = Some((visible_len, bits, Rc::clone(&sizes)));
        sizes
    }
}

impl Drop for BrowserPanel {
    /// panel 释放时取消根目录与子树读取，避免关闭的视图继续拥有远程工作。
    ///
    /// @author kongweiguang
    fn drop(&mut self) {
        self.cancel_root_request_cancellation();
        self.tree.cancel_pending_requests();
    }
}

#[cfg(test)]
#[path = "../../../tests/unit/files_browser_cache.rs"]
mod cache_tests;
