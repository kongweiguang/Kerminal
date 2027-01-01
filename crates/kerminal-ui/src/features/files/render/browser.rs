//! 文件双栏面板的路径栏、工具栏和目录列表。该模块只投影现有 FileService 状态。
//!
//! @author kongweiguang

use chrono::{DateTime, Datelike, Local, Utc};
use gpui_kit::{
    AnyElement, App, ClickEvent, Context, ExternalPaths, InteractiveElement as _, IntoElement,
    KeyDownEvent, Pixels, SharedString, StatefulInteractiveElement as _, Window,
    base::v_virtual_list,
    canvas,
    component::{
        ActiveTheme as _, Disableable as _, Icon, IconName, Sizable as _,
        button::{Button, ButtonCustomVariant, ButtonVariants as _},
        input::{Enter, Escape, Input, InputGroup, InputGroupAddon, InputGroupText},
        menu::{ContextMenuExt as _, DropdownMenu as _, PopupMenuItem},
        scroll::ScrollableElement as _,
        tooltip::Tooltip,
    },
    div,
    prelude::*,
    px, relative, size,
};
use kerminal_application::{AppError, AppResult};
use kerminal_domain::files::{ConflictPolicy, FileEndpoint, FileEntry, FileEntryKind, RemotePath};
use std::{cmp::Ordering, path::PathBuf, rc::Rc, sync::Arc};

use crate::{locale, theme::ThemeTokens};
use gpui_kit::assets::IconName as AssetIconName;

use super::super::context_menu::{FileMenuSnapshot, FileMenuTarget, build_file_context_menu};
#[cfg(test)]
use super::super::context_menu::{select_context_entry, select_context_selection};
use super::super::drag_drop::{
    DropDirectorySnapshot, DropRejection, FileDragPreview, FileTransferDrag, InternalDropCheck,
    copy_target_rejection, drop_rejection_message, external_drop_directory_ready,
    external_paths_drop_is_allowed, internal_drop_is_allowed,
};
use super::super::{FileListNavigation, FileSort, FileSortColumn};
use super::{FilesPane, asset_icon_button, icon_button};

/// 单个目录面板的动作视图快照，宽窄布局共用同一份选择、目标和测量后的工具栏状态。
///
/// @author kongweiguang
#[derive(Clone, Copy)]
struct FileActionsView<'a> {
    side: usize,
    copy_target_available: bool,
    copy_target_rejection: Option<DropRejection>,
    transfer_submission_busy: bool,
    loading: bool,
    conflict_policy: ConflictPolicy,
    delete_confirmation: bool,
    delete_action_busy: bool,
    endpoint: &'a FileEndpoint,
    selected: Option<&'a FileEntry>,
    selected_count: usize,
    has_transferable_selection: bool,
    has_remote_selection: bool,
    visible_count: usize,
    total_entry_count: usize,
    file_count: usize,
    directory_count: usize,
    entry_filter: super::super::view_mode::FileEntryFilter,
    compact_layout: bool,
    show_hidden_files: bool,
    view_mode: super::super::view_mode::FilesViewMode,
}

/// 一行文件展示所需的列表位置、选择状态和主题，事件仍回到 FilesPane 用例。
///
/// @author kongweiguang
struct FileEntryRowView {
    source_directory: FileEndpoint,
    source_generation: u64,
    selected_drag_entries: Arc<Vec<FileEntry>>,
    side: usize,
    index: usize,
    entry: FileEntry,
    selected: bool,
    keyboard_active: bool,
    ordered_names: Arc<Vec<String>>,
    columns: FileTableColumns,
    compact_layout: bool,
    row_height: f32,
    show_hidden_files: bool,
    theme: ThemeTokens,
}

/// 表头与目录行共享断点：极窄时优先名称，320px 起显示时间，400px 起显示大小，540px 起显示权限。
///
/// @author kongweiguang
#[derive(Clone, Copy, PartialEq, Eq)]
struct FileTableColumns {
    size: bool,
    modified: bool,
    permissions: bool,
}

/// 目录面板尺寸决定表格列，避免缩窄时压缩大小和权限等辨识字段。
///
/// @author kongweiguang
#[derive(Clone, Copy, PartialEq, Eq)]
struct FileBrowserLayout {
    columns: FileTableColumns,
}

/// 路径栏控件只接收本次渲染所需快照，避免把导航状态和主题拆成脆弱的位置参数。
///
/// @author kongweiguang
struct FilePathBarView<'a> {
    endpoint: &'a FileEndpoint,
    path_input: &'a gpui_kit::Entity<gpui_kit::component::input::InputState>,
    side: usize,
    compact_layout: bool,
    show_scheme: bool,
    show_terminal_follow: bool,
    bookmarks: Vec<super::super::FileBookmark>,
    bookmarks_loading: bool,
    bookmark_error: Option<String>,
    current_path_bookmarkable: bool,
    current_path_is_bookmarked: bool,
    follow_terminal_directory: bool,
    theme: ThemeTokens,
}

/// 书签菜单的四种互斥状态，加载中必须优先于缓存项或旧错误。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum BookmarkMenuState<'a> {
    Loading,
    Error(&'a str),
    Empty,
    Items(&'a [super::super::FileBookmark]),
}

/// 将请求状态压成唯一菜单分支，避免旧错误或成功缓存遮住当前加载结果。
///
/// @author kongweiguang
fn bookmark_menu_state<'a>(
    loading: bool,
    error: Option<&'a str>,
    bookmarks: &'a [super::super::FileBookmark],
) -> BookmarkMenuState<'a> {
    if loading {
        BookmarkMenuState::Loading
    } else if let Some(error) = error {
        BookmarkMenuState::Error(error)
    } else if bookmarks.is_empty() {
        BookmarkMenuState::Empty
    } else {
        BookmarkMenuState::Items(bookmarks)
    }
}

/// 路径和动作固定分成两排；跟随控制只出现在可绑定当前 SSH pane 的紧凑右栏。
///
/// @author kongweiguang
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum FileBrowserToolbarRow {
    Path,
    Actions,
}

/// 双排工具栏的唯一布局投影，渲染器与回归测试共用顺序和紧凑 SSH 能力判断。
///
/// @author kongweiguang
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct FileBrowserToolbarProjection {
    rows: [FileBrowserToolbarRow; 2],
    show_terminal_follow: bool,
}

impl FileBrowserToolbarProjection {
    /// 固定路径先于动作，避免窄栏将地址与操作挤入同一行；跟随仅适用于紧凑 SSH 目标。
    ///
    /// @author kongweiguang
    fn for_endpoint(compact_layout: bool, endpoint: &FileEndpoint) -> Self {
        Self {
            rows: [FileBrowserToolbarRow::Path, FileBrowserToolbarRow::Actions],
            show_terminal_follow: compact_layout && matches!(endpoint, FileEndpoint::Remote { .. }),
        }
    }
}

/// 一个可排序列的轻量绘制快照，列样式与当前排序状态一起传递，不改变排序语义。
///
/// @author kongweiguang
struct SortableHeadingView {
    side: usize,
    column: FileSortColumn,
    label: gpui_kit::SharedString,
    sort: FileSort,
    width: Option<Pixels>,
    right_aligned: bool,
    theme: ThemeTokens,
}

/// 文件浏览表头与目录行共用的列宽与显示断点，集中维护以防止两处错位。
const MENU_OFFSET_PX: f32 = 6.;
const COL_MODIFIED_MIN_PANEL_WIDTH: f32 = 320.;
const COL_SIZE_MIN_PANEL_WIDTH: f32 = 400.;
const COL_PERMISSIONS_MIN_PANEL_WIDTH: f32 = 540.;
const COL_PERMISSIONS_WIDTH: f32 = 76.;
const COL_SIZE_WIDTH: f32 = 68.;
const COL_MODIFIED_WIDTH: f32 = 92.;

impl FileTableColumns {
    /// 极窄面板隐藏时间以保留文件名，较宽时沿用 main 的大小和权限列断点。
    ///
    /// @author kongweiguang
    fn for_width(width: Pixels) -> Self {
        Self {
            size: width >= px(COL_SIZE_MIN_PANEL_WIDTH),
            modified: width >= px(COL_MODIFIED_MIN_PANEL_WIDTH),
            permissions: width >= px(COL_PERMISSIONS_MIN_PANEL_WIDTH),
        }
    }
}

impl FileBrowserLayout {
    /// 只按面板宽度投影元数据列；动作条固定为同一组高频按钮，不随宽度换组。
    ///
    /// @author kongweiguang
    fn for_width(width: Pixels) -> Self {
        Self {
            columns: FileTableColumns::for_width(width),
        }
    }
}

/// 文件浏览动作栏图标按钮的共享尺寸，随密度和 `rem` 等比缩放，防止窄栏折行或硬编码像素。
///
/// @author kongweiguang
fn toolbar_button_size(theme: ThemeTokens) -> Pixels {
    theme.metrics.icon_size + theme.metrics.gap
}

/// 列表行与树形行共用的复选框槽宽，保证列表表头「名称」与文件名左缘精确对齐。
///
/// @author kongweiguang
fn entry_checkbox_width(theme: ThemeTokens) -> Pixels {
    theme.metrics.icon_size * (18. / 16.)
}

/// 轻量化工具栏图标按钮：采用无重描边方框的 `ghost` 形态，统一尺寸与不折行，仅在禁用时柔和降透明。
///
/// @author kongweiguang
fn toolbar_icon_button(button: Button, size: Pixels, disabled: bool) -> Button {
    button
        .ghost()
        .size(size)
        .flex_shrink_0()
        .when(disabled, |button| button.opacity(0.45))
}

/// 工具栏动作组之间的细竖分隔线，统一线宽、高度、水平留白与语义边框色。
///
/// @author kongweiguang
fn toolbar_divider(id: String, height: Pixels, theme: ThemeTokens) -> impl IntoElement {
    let selector = format!("files-{id}");
    div()
        .id(selector.clone())
        .debug_selector(move || selector.clone())
        .w(px(1.))
        .h(height)
        .mx(theme.metrics.gap / 4.)
        .flex_shrink_0()
        .bg(theme.border)
}

/// 视图、类型筛选和窄栏次要动作共享菜单，保证目录栏缩窄时命令仍可访问。
/// 在途删除只禁用对应菜单动作，保留导航、刷新与其它工具的可用性。
///
/// @author kongweiguang
fn render_file_more_menu(
    view: FileActionsView<'_>,
    theme: ThemeTokens,
    cx: &mut Context<FilesPane>,
) -> AnyElement {
    use super::super::view_mode::{FileEntryFilter, FilesViewMode};

    let FileActionsView {
        side,
        view_mode,
        conflict_policy,
        selected,
        selected_count,
        entry_filter,
        total_entry_count,
        file_count,
        directory_count,
        delete_confirmation,
        delete_action_busy,
        endpoint,
        has_remote_selection,
        transfer_submission_busy,
        compact_layout,
        ..
    } = view;
    let has_file =
        selected_count == 1 && selected.is_some_and(|entry| entry.kind == FileEntryKind::File);
    let has_selection = selected_count > 0;
    let can_upload = !matches!(endpoint, FileEndpoint::Local { .. });
    let entity = cx.entity().clone();
    let policies = [
        (
            ConflictPolicy::Rename,
            locale::text("重命名同名项（默认）", "Rename conflicts (default)"),
        ),
        (
            ConflictPolicy::Skip,
            locale::text("跳过同名项", "Skip conflicts"),
        ),
        (
            ConflictPolicy::Overwrite,
            locale::text("覆盖文件；合并目录", "Overwrite files; merge folders"),
        ),
    ];
    let button_size = toolbar_button_size(theme);
    toolbar_icon_button(
        Button::new(format!("files-more-menu-{side}")).compact(),
        button_size,
        false,
    )
    .debug_selector(move || format!("rr-files-more-menu-{side}"))
    .icon(IconName::Ellipsis)
    .tooltip(locale::text("更多文件操作", "More file actions"))
    .accessibility_label(locale::text("更多文件操作", "More file actions"))
    .dropdown_menu_with_anchor(
        gpui_kit::Anchor::TopRight,
        move |mut menu, window, menu_cx| {
            menu = crate::ui_popup::dropdown_menu(menu, theme);
            let mut has_leading_section = false;
            if view_mode != FilesViewMode::Tree {
                let filter_name = match entry_filter {
                    FileEntryFilter::All => locale::text("全部", "All"),
                    FileEntryFilter::Files => locale::text("文件", "Files"),
                    FileEntryFilter::Directories => locale::text("目录", "Folders"),
                };
                let filter_label = locale::text(
                    format!("文件类型：{filter_name}"),
                    format!("File type: {filter_name}"),
                );
                let filter_entity = entity.clone();
                menu = menu.submenu(filter_label, window, menu_cx, move |menu, _, _| {
                    let mut menu = crate::ui_popup::dropdown_menu(menu, theme);
                    for (filter, label) in [
                        (
                            FileEntryFilter::All,
                            locale::text(
                                format!("全部 {total_entry_count}"),
                                format!("All {total_entry_count}"),
                            ),
                        ),
                        (
                            FileEntryFilter::Files,
                            locale::text(
                                format!("文件 {file_count}"),
                                format!("Files {file_count}"),
                            ),
                        ),
                        (
                            FileEntryFilter::Directories,
                            locale::text(
                                format!("目录 {directory_count}"),
                                format!("Folders {directory_count}"),
                            ),
                        ),
                    ] {
                        let filter_entity = filter_entity.clone();
                        menu = menu.item(
                            PopupMenuItem::new(label)
                                .checked(entry_filter == filter)
                                .on_click(move |_, _, app| {
                                    filter_entity.update(app, |pane, cx| {
                                        pane.set_file_entry_filter(side, filter, cx)
                                    });
                                }),
                        );
                    }
                    menu
                });
                has_leading_section = true;
            }
            if !compact_layout {
                if has_leading_section {
                    menu = menu.separator();
                }
                let action = entity.clone();
                menu = menu.item(
                    PopupMenuItem::new(if delete_action_busy {
                        locale::text("删除中…", "Deleting…")
                    } else if delete_confirmation {
                        locale::text("确认删除所选项目", "Confirm deletion")
                    } else {
                        locale::text("删除所选项目", "Delete selected items")
                    })
                    .danger()
                    .icon(Icon::new(AssetIconName::Trash))
                    .disabled(delete_action_busy || !has_selection)
                    .on_click(move |_, _, app| {
                        action.update(app, |pane, cx| {
                            pane.activate_side(side, cx);
                            pane.delete_selected(cx);
                        })
                    }),
                );
                if can_upload {
                    let action = entity.clone();
                    menu = menu.item(
                        PopupMenuItem::new(locale::text("下载所选项目", "Download selected items"))
                            .icon(Icon::new(AssetIconName::Download))
                            .disabled(transfer_submission_busy || !has_remote_selection)
                            .on_click(move |_, _, app| {
                                action.update(app, |pane, cx| {
                                    pane.activate_side(side, cx);
                                    pane.prompt_download(cx);
                                })
                            }),
                    );
                }
                has_leading_section = true;
            }
            if has_leading_section {
                menu = menu.item(PopupMenuItem::separator());
            }
            menu = menu.item(
                PopupMenuItem::label(locale::text(
                    "默认冲突策略（作用于后续传输）",
                    "Default conflict policy (new transfers)",
                ))
                .disabled(true),
            );
            for (policy, label) in &policies {
                let policy = *policy;
                let entity = entity.clone();
                menu = menu.item(
                    PopupMenuItem::new(label.clone())
                        .checked(conflict_policy == policy)
                        .on_click(move |_, _, app| {
                            entity.update(app, |pane, cx| pane.set_conflict_policy(policy, cx));
                        }),
                );
            }
            let open_entity = entity.clone();
            menu = menu.item(PopupMenuItem::separator()).item(
                PopupMenuItem::new(locale::text("在编辑器中打开", "Open in editor"))
                    .icon(IconName::FileText)
                    .disabled(!has_file)
                    .on_click(move |_, _, app| {
                        open_entity.update(app, |pane, cx| {
                            pane.activate_side(side, cx);
                            if let Some(entry) = pane.panels[side].selected.as_ref()
                                && entry.kind == FileEntryKind::File
                            {
                                let endpoint = entry.endpoint.clone();
                                pane.request_open_file(endpoint, cx);
                            }
                        });
                    }),
            );
            menu
        },
    )
    .offset(px(MENU_OFFSET_PX))
    .into_any_element()
}

/// 路径和操作统一为两排；紧凑模式仅显示当前终端目标，工具栏和列按当前面板实际 bounds 分档。
/// 紧凑右栏复用 rail 自身外壳，独立边框只属于文件列表卡；中央工作区继续用 endpoint 边界显示活动面板。
/// 浏览器根层只绘制一次内容阅读面，路径、表头和目录行透出该面以避免透明度重复累积。
/// 键盘焦点留在列表 owner；实际行、虚拟尺寸和翻页共用当前帧的缩放行高。
/// 同目录刷新保留已提交清单；导航到其它目录时不冒用旧清单，忙态只由原刷新图标表达。
/// 删除忙态仅投影到对应菜单，避免阻止用户在后台删除时继续浏览。
///
/// @author kongweiguang
pub(super) fn render_browser(
    pane: &mut FilesPane,
    side: usize,
    data_opacity: f32,
    window: &mut Window,
    theme: ThemeTokens,
    cx: &mut Context<FilesPane>,
) -> impl IntoElement {
    let path_input = pane.ensure_path_input(side, window, cx);
    let shared_host_picker = pane.host_picker.enabled && !pane.compact_layout;
    let host_picker_header = shared_host_picker
        .then(|| super::host_picker::render_selector_header(pane, side, theme, window, cx));
    let layout_state = window.use_keyed_state(
        format!("files-browser-layout-{}-{side}", cx.entity_id().as_u64()),
        cx,
        |_, _| FileBrowserLayout::for_width(px(0.)),
    );
    let layout = *layout_state.read(cx);
    let columns = layout.columns;
    let column_measurement = canvas(
        move |bounds, _, cx| {
            let measured = FileBrowserLayout::for_width(bounds.size.width);
            if *layout_state.read(cx) == measured {
                return;
            }
            cx.defer(move |cx| {
                layout_state.update(cx, |layout, cx| {
                    if *layout != measured {
                        *layout = measured;
                        cx.notify();
                    }
                });
            });
        },
        |_, (), _, _| {},
    )
    .absolute()
    .inset_0();
    let selected_entries = pane.selected_entries(side);
    let selected_count = selected_entries.len();
    let has_transferable_selection = selected_entries
        .iter()
        .any(super::super::context_menu::is_transferable);
    let has_remote_selection = selected_entries.iter().any(|entry| {
        !matches!(&entry.endpoint, FileEndpoint::Local { .. })
            && super::super::context_menu::is_transferable(entry)
    });
    let panel = &pane.panels[side];
    let endpoint = panel.endpoint.clone();
    let copy_target_rejection = copy_target_rejection(
        selected_entries.iter(),
        &endpoint,
        &pane.panels[1 - side].endpoint,
    );
    let toolbar_projection =
        FileBrowserToolbarProjection::for_endpoint(pane.compact_layout, &endpoint);
    let active = pane.active_side == side;
    let locked = side == 0 && pane.locked_left_host_id.is_some();
    let selected = panel.selected.clone();
    let panel_generation = panel.generation;
    let directory_ready = !pane.host_picker.target_pending[side]
        && external_drop_directory_ready(
            &endpoint,
            panel.listing.as_ref().map(|listing| &listing.directory),
            panel.loading,
        );
    let transfer_submission_busy = pane.transfer_submission_busy;
    let delete_confirmation = pane.delete_confirmation.as_ref().is_some_and(|confirmed| {
        confirmed.len() == selected_entries.len()
            && confirmed
                .iter()
                .zip(&selected_entries)
                .all(|(left, right)| left.endpoint == right.endpoint)
    });
    let selected_drag_entries = if pane.view_mode == super::super::view_mode::FilesViewMode::Tree {
        Arc::new(Vec::new())
    } else {
        Arc::new(selected_entries)
    };
    let conflict_policy = pane.queue.conflict_policy;
    let loading = panel.loading;
    let listing = panel
        .listing
        .as_ref()
        .filter(|listing| {
            &listing.directory == panel.requested_endpoint.as_ref().unwrap_or(&endpoint)
        })
        .cloned();
    let show_hidden_files = pane.show_hidden_files;
    let mut all_entries = listing
        .as_ref()
        .map(|listing| listing.entries.clone())
        .unwrap_or_default();
    all_entries.retain(|entry| show_hidden_files || !is_hidden_entry(entry));
    let all_count = all_entries.len();
    let file_count = all_entries
        .iter()
        .filter(|entry| entry.kind == FileEntryKind::File)
        .count();
    let directory_count = all_entries
        .iter()
        .filter(|entry| entry.kind == FileEntryKind::Directory)
        .count();
    let mut entries = all_entries
        .into_iter()
        .filter(|entry| panel.entry_filter.matches(entry.kind))
        .collect::<Vec<_>>();
    entries.sort_by(|left, right| compare_entries(left, right, panel.sort));
    let ordered_names = Arc::new(
        entries
            .iter()
            .map(|entry| entry.name.clone())
            .collect::<Vec<_>>(),
    );
    let list_focus_handle = panel.list_focus_handle.clone();
    let keyboard_active_name = list_focus_handle
        .as_ref()
        .is_some_and(|handle| handle.is_focused(window))
        .then(|| {
            panel
                .keyboard_focus
                .active_name(&endpoint, ordered_names.as_slice())
                .map(str::to_owned)
        })
        .flatten();
    let tree_mode = pane.view_mode == super::super::view_mode::FilesViewMode::Tree;
    let tree_visible = if tree_mode {
        panel.tree.visible_endpoints(show_hidden_files)
    } else {
        Vec::new()
    };
    let visible_count = if tree_mode {
        tree_visible.len()
    } else {
        entries.len()
    };
    let bookmark_key = super::super::bookmark_target(&endpoint);
    let current_path_bookmarkable = bookmark_key.is_some();
    let current_path_is_bookmarked = bookmark_key.as_ref().is_some_and(|(target, path)| {
        pane.bookmarks
            .iter()
            .any(|bookmark| &bookmark.target == target && &bookmark.path == path)
    });
    let current_bookmark_target = bookmark_key.as_ref().map(|(target, _)| target);
    let bookmarks_loaded = current_bookmark_target
        .is_some_and(|target| pane.bookmarks_target.as_ref() == Some(target));
    let bookmarks_loading = current_bookmark_target
        .is_some_and(|target| pane.bookmark_request_target.as_ref() == Some(target));
    let bookmark_error = current_bookmark_target
        .filter(|target| pane.bookmark_error_target.as_ref() == Some(*target))
        .and_then(|_| pane.bookmark_error.clone());
    let path_bookmarks = if bookmarks_loaded {
        pane.bookmarks
            .iter()
            .filter(|bookmark| super::super::bookmark_endpoint(&endpoint, bookmark).is_some())
            .cloned()
            .collect::<Vec<_>>()
    } else {
        Vec::new()
    };

    let endpoint_heading: AnyElement = if pane.compact_layout || pane.file_workspace_layout {
        div().h(px(0.)).into_any_element()
    } else if let Some(header) = host_picker_header {
        header
    } else {
        render_endpoint_heading(
            &endpoint,
            side,
            locked,
            active,
            pane.target_names.display(&endpoint),
            pane.target_names.endpoint_detail(&endpoint),
            theme,
        )
        .into_any_element()
    };
    let mut panel_view = div()
        .id(format!("files-browser-{side}"))
        .debug_selector(move || format!("rr-files-browser-{side}"))
        .flex_1()
        .min_w_0()
        .h_full()
        .relative()
        .flex()
        .flex_col()
        .overflow_hidden()
        .when(!pane.compact_layout, |panel| {
            panel.rounded_md().border_1().border_color(if active {
                theme.accent.opacity(0.55)
            } else {
                theme.border
            })
        })
        .bg(theme.content_surface());
    let drop_endpoint_for_validation = endpoint.clone();
    let drop_endpoint_for_external = endpoint.clone();
    let drop_endpoint_for_internal = endpoint.clone();
    let drop_endpoint_for_external_feedback = endpoint.clone();
    let drop_endpoint_for_internal_feedback = endpoint.clone();
    let source_side_for_drop = 1 - side;
    let source_panel = &pane.panels[source_side_for_drop];
    let source_endpoint_for_drop = source_panel.endpoint.clone();
    let source_generation_for_drop = source_panel.generation;
    let source_loading_for_drop =
        source_panel.loading || pane.host_picker.target_pending[source_side_for_drop];
    let source_listing_directory_for_drop = source_panel
        .listing
        .as_ref()
        .map(|listing| listing.directory.clone());
    let source_endpoint_for_validation = source_endpoint_for_drop.clone();
    let source_listing_for_validation = source_listing_directory_for_drop.clone();
    let source_endpoint_for_feedback = source_endpoint_for_drop;
    let source_listing_for_feedback = source_listing_directory_for_drop;
    let pane_id_for_drop = cx.entity_id().as_u64();
    panel_view = panel_view
        .can_drop(move |payload, _, _| {
            if let Some(paths) = payload.downcast_ref::<ExternalPaths>() {
                external_paths_drop_is_allowed(
                    &drop_endpoint_for_validation,
                    directory_ready,
                    transfer_submission_busy,
                    !paths.paths().is_empty(),
                )
            } else if let Some(drag) = payload.downcast_ref::<FileTransferDrag>() {
                internal_drop_is_allowed(
                    drag,
                    InternalDropCheck {
                        current_pane_id: pane_id_for_drop,
                        current_source_side: source_side_for_drop,
                        current_source: DropDirectorySnapshot {
                            endpoint: &source_endpoint_for_validation,
                            generation: source_generation_for_drop,
                            loading: source_loading_for_drop,
                            listing_directory: source_listing_for_validation.as_ref(),
                        },
                        destination_side: side,
                        destination_directory: &drop_endpoint_for_validation,
                        destination_ready: directory_ready,
                        busy: transfer_submission_busy,
                    },
                )
            } else {
                false
            }
        })
        .drag_over::<ExternalPaths>(move |style, paths, _, _| {
            if external_paths_drop_is_allowed(
                &drop_endpoint_for_external_feedback,
                directory_ready,
                transfer_submission_busy,
                !paths.paths().is_empty(),
            ) {
                style.border_2().border_color(theme.accent)
            } else {
                style
            }
        })
        .drag_over::<FileTransferDrag>(move |style, drag, _, _| {
            if internal_drop_is_allowed(
                drag,
                InternalDropCheck {
                    current_pane_id: pane_id_for_drop,
                    current_source_side: source_side_for_drop,
                    current_source: DropDirectorySnapshot {
                        endpoint: &source_endpoint_for_feedback,
                        generation: source_generation_for_drop,
                        loading: source_loading_for_drop,
                        listing_directory: source_listing_for_feedback.as_ref(),
                    },
                    destination_side: side,
                    destination_directory: &drop_endpoint_for_internal_feedback,
                    destination_ready: directory_ready,
                    busy: transfer_submission_busy,
                },
            ) {
                style.border_2().border_color(theme.accent)
            } else {
                style
            }
        })
        .on_drop(cx.listener(move |pane, paths: &ExternalPaths, _, cx| {
            pane.handle_external_paths_drop(
                side,
                drop_endpoint_for_external.clone(),
                panel_generation,
                paths.paths().to_vec(),
                cx,
            );
        }))
        .on_drop(cx.listener(move |pane, drag: &FileTransferDrag, _, cx| {
            pane.handle_internal_file_drop(
                drag.clone(),
                side,
                drop_endpoint_for_internal.clone(),
                panel_generation,
                cx,
            );
        }))
        .child(column_measurement)
        .child(endpoint_heading);
    let path_bar = div()
        .w_full()
        .when(!pane.compact_layout && !pane.file_workspace_layout, |bar| {
            bar.capture_any_mouse_down(cx.listener(
                move |pane, _: &gpui_kit::MouseDownEvent, _, cx| {
                    pane.activate_side(side, cx);
                },
            ))
        })
        .child(render_path_bar(
            FilePathBarView {
                endpoint: &endpoint,
                path_input: &path_input,
                side,
                compact_layout: pane.compact_layout || pane.file_workspace_layout,
                // 紧凑右栏与文件工作区均不硬塞冗余协议前缀，保持路径输入最大化；宽传输工作台保留协议标识。
                show_scheme: !pane.file_workspace_layout && !pane.compact_layout,
                show_terminal_follow: toolbar_projection.show_terminal_follow
                    && pane.current_terminal_binding.is_some(),
                bookmarks: path_bookmarks,
                bookmarks_loading,
                bookmark_error,
                current_path_bookmarkable,
                current_path_is_bookmarked,
                follow_terminal_directory: pane.follow_terminal_directory,
                theme,
            },
            cx,
        ))
        .into_any_element();
    let actions_bar = render_file_actions(
        FileActionsView {
            side,
            copy_target_available: pane.can_transfer_selected_to_other_side(side),
            copy_target_rejection,
            transfer_submission_busy: pane.transfer_submission_busy,
            conflict_policy,
            delete_confirmation,
            delete_action_busy: pane.delete_action_busy,
            endpoint: &endpoint,
            selected: selected.as_ref(),
            selected_count,
            has_transferable_selection,
            has_remote_selection,
            visible_count,
            total_entry_count: all_count,
            file_count,
            directory_count,
            entry_filter: panel.entry_filter,
            compact_layout: pane.compact_layout || pane.file_workspace_layout,
            show_hidden_files,
            view_mode: pane.view_mode,
            loading,
        },
        theme,
        cx,
    );
    let mut path_bar = Some(path_bar);
    let mut actions_bar = Some(actions_bar);
    for row in toolbar_projection.rows {
        let element = match row {
            FileBrowserToolbarRow::Path => path_bar.take(),
            FileBrowserToolbarRow::Actions => actions_bar.take(),
        };
        if let Some(element) = element {
            panel_view = panel_view.child(element);
        }
    }
    // 根目录读取失败时树没有可展示节点；沿用列表内联错误卡，保持同一错误文案与唯一重试入口。
    // 树形模式不渲染无交互的纯文字「名称」表头，节省垂直空间并与列表平铺分隔线风格保持统一。
    if tree_mode && (listing.is_some() || panel.directory_error.is_none()) {
        let background_entity = cx.entity().clone();
        let background_snapshot = FileMenuSnapshot {
            side,
            generation: panel_generation,
            directory: endpoint.clone(),
            show_hidden: show_hidden_files,
            target: FileMenuTarget::Background,
        };
        let tree = div()
            .id(format!("files-browser-tree-{side}"))
            .flex_1()
            .min_h_0()
            .flex()
            .flex_col()
            .when(
                !pane.compact_layout && !pane.file_workspace_layout,
                |tree| {
                    tree.capture_any_mouse_down(cx.listener(
                        move |pane, _: &gpui_kit::MouseDownEvent, _, cx| {
                            pane.activate_side(side, cx);
                        },
                    ))
                },
            )
            .child(super::tree::render_tree_content(
                pane,
                side,
                loading,
                listing.as_ref(),
                show_hidden_files,
                theme,
                cx,
            ))
            .context_menu(move |menu, _, app| {
                build_file_context_menu(
                    menu,
                    theme,
                    background_entity.clone(),
                    background_snapshot.clone(),
                    app,
                )
            });
        // 树与列表共用同一数据入场：渲染路径不因视图模式分叉透明度，
        // 否则树模式下动画照跑、屏幕却无变化，只是空转请求帧。
        let tree = tree.when(data_opacity < 1.0, |tree| tree.opacity(data_opacity));
        return panel_view.child(tree);
    }

    let table_heading =
        render_table_heading(side, panel.sort, theme, columns, true, cx).into_any_element();

    let keyboard_names = Arc::clone(&ordered_names);
    let keyboard_directory = endpoint.clone();
    let keyboard_generation = panel_generation;
    let row_height = pane.file_row_height * window.rem_size().as_f32() / 16.;
    let list_debug_selector = if pane.compact_layout {
        format!("files-browser-list-{side}")
    } else {
        format!("central-files-browser-list-{side}")
    };
    let mut list = div()
        .id(format!("files-browser-list-{side}"))
        .debug_selector(move || list_debug_selector.clone())
        .flex_1()
        .min_h_0()
        .flex()
        .flex_col()
        .overflow_hidden()
        .tab_group()
        .when_some(list_focus_handle.as_ref(), |el, handle| {
            el.track_focus(handle)
        })
        .tab_stop(true)
        .role(gpui_kit::Role::List)
        .aria_label(locale::text("文件列表", "File list"))
        .aria_keyshortcuts(concat!(
            "ArrowUp ArrowDown Shift+ArrowUp Shift+ArrowDown ",
            "PageUp PageDown Shift+PageUp Shift+PageDown ",
            "Home End Enter Space Control+A Meta+A Delete F2",
        ))
        .on_key_down(cx.listener(move |pane, event: &KeyDownEvent, window, cx| {
            let key = event.keystroke.key.to_ascii_lowercase();
            if matches!(
                key.as_str(),
                "up" | "down" | "pageup" | "pagedown" | "home" | "end"
            ) {
                pane.move_list_keyboard_focus(
                    FileListNavigation {
                        side,
                        generation: keyboard_generation,
                        directory: &keyboard_directory,
                        ordered_names: keyboard_names.as_slice(),
                        row_height,
                    },
                    event,
                    cx,
                );
                cx.stop_propagation();
            } else if key == "enter" {
                if let Some(entry) = pane.keyboard_active_entry(
                    side,
                    keyboard_generation,
                    &keyboard_directory,
                    keyboard_names.as_slice(),
                ) {
                    pane.open_entry(side, entry, cx);
                }
                cx.stop_propagation();
            } else if matches!(key.as_str(), "space" | " ") {
                if let Some(entry) = pane.keyboard_active_entry(
                    side,
                    keyboard_generation,
                    &keyboard_directory,
                    keyboard_names.as_slice(),
                ) {
                    let modifiers = event.keystroke.modifiers;
                    let gesture = if modifiers.shift && modifiers.secondary(cx) {
                        super::super::selection::SelectionGesture::AddRange
                    } else if modifiers.shift {
                        super::super::selection::SelectionGesture::Extend
                    } else {
                        super::super::selection::SelectionGesture::Toggle
                    };
                    pane.select_entry(side, entry, gesture, keyboard_names.as_slice(), cx);
                }
                cx.stop_propagation();
            } else if key == "a" && event.keystroke.modifiers.secondary(cx) {
                let snapshot_is_current = pane.browser_action_snapshot_is_current(
                    side,
                    keyboard_generation,
                    &keyboard_directory,
                ) && pane.panels.get(side).is_some_and(|panel| {
                    !panel.loading
                        && panel
                            .listing
                            .as_ref()
                            .is_some_and(|listing| listing.directory == keyboard_directory)
                });
                if snapshot_is_current {
                    pane.toggle_select_all(side, cx);
                }
                cx.stop_propagation();
            } else if key == "delete" && !pane.selected_entries(side).is_empty() {
                pane.activate_side(side, cx);
                pane.delete_selected(cx);
                cx.stop_propagation();
            } else if key == "f2" && pane.selected_entries(side).len() == 1 {
                pane.activate_side(side, cx);
                pane.prepare_rename(window, cx);
                cx.stop_propagation();
            }
        }));

    if loading && listing.is_none() {
        // 首次读取没有可信内容时保持列表框架，避免重复加载文案与工具栏争夺空间。
        list = list.child(div().flex_1());
    } else if listing.is_none() {
        // 错误卡是这一侧唯一的失败说明，也承载原位恢复动作；重试始终命中失败目录本身。
        let can_retry = panel.directory_error.is_some() && panel.failed_directory.is_some();
        let retry_button = can_retry.then(|| {
            Button::new(format!("files-directory-error-retry-{side}"))
                .compact()
                .ghost()
                .icon(IconName::RefreshCw)
                .label(locale::text("重试", "Retry"))
                .accessibility_label(locale::text("重新读取当前目录", "Retry current directory"))
                .on_click(cx.listener(move |pane, _: &ClickEvent, _, cx| {
                    pane.retry_panel_load(side, cx);
                }))
                .into_any_element()
        });
        let (title, detail) = panel.directory_error.as_ref().map_or_else(
            || {
                (
                    locale::text("目录尚未读取", "Directory not loaded"),
                    locale::text(
                        "刷新即可重新读取当前路径。",
                        "Refresh to read the current path.",
                    ),
                )
            },
            |error| {
                (
                    locale::text("无法读取目录", "Could not read directory"),
                    error.clone().into(),
                )
            },
        );
        list = list.child(render_directory_state(
            IconName::FolderOpen,
            title,
            detail,
            false,
            retry_button,
            theme,
        ));
    } else if entries.is_empty() {
        if panel.entry_filter != super::super::view_mode::FileEntryFilter::All {
            list = list.child(render_directory_state(
                IconName::Search,
                locale::text("没有匹配项目", "No matching items"),
                locale::text(
                    "切换“全部”可查看当前目录中的其它项目。",
                    "Switch to All to see other items in this directory.",
                ),
                false,
                None,
                theme,
            ));
        } else {
            let hidden_only = listing
                .as_ref()
                .is_some_and(|listing| !listing.entries.is_empty());
            list = list.child(render_empty_directory(side, hidden_only, theme, cx));
        }
    } else {
        let rows = Rc::new(entries);
        let row_sizes = Rc::new(vec![size(px(1.), px(row_height)); rows.len()]);
        let selected_rows = Arc::new(
            rows.iter()
                .map(|entry| panel.selection.contains(&entry.name))
                .collect::<Vec<_>>(),
        );
        let list_scroll = panel.list_scroll.clone();
        let pane_entity = cx.entity().clone();
        let source_directory = endpoint.clone();
        let row_names = Arc::clone(&ordered_names);
        let drag_entries = Arc::clone(&selected_drag_entries);
        let source_generation = panel_generation;
        let active_name_for_rows = keyboard_active_name.clone();
        // 虚拟行回调跨帧保留；只捕获布局值，不能把当前 FilesPane 的可变借用带出 render。
        let compact_layout = pane.compact_layout;
        let list_rows = v_virtual_list(
            pane_entity,
            format!("files-list-rows-{side}"),
            row_sizes,
            move |_, range, _, cx| {
                range
                    .map(|index| {
                        let entry = rows[index].clone();
                        let selected = selected_rows[index];
                        let keyboard_active =
                            active_name_for_rows.as_deref() == Some(entry.name.as_str());
                        render_entry(
                            FileEntryRowView {
                                side,
                                index,
                                entry,
                                selected,
                                keyboard_active,
                                ordered_names: Arc::clone(&row_names),
                                columns,
                                compact_layout,
                                row_height,
                                show_hidden_files,
                                theme,
                                source_directory: source_directory.clone(),
                                source_generation,
                                selected_drag_entries: Arc::clone(&drag_entries),
                            },
                            cx,
                        )
                    })
                    .collect::<Vec<_>>()
            },
        )
        .track_scroll(&list_scroll);
        list = list.child(list_rows).vertical_scrollbar(&list_scroll);
    }

    let background_entity = cx.entity().clone();
    let background_snapshot = FileMenuSnapshot {
        side,
        generation: panel_generation,
        directory: endpoint.clone(),
        show_hidden: show_hidden_files,
        target: FileMenuTarget::Background,
    };
    // 只让目录数据层参与入场；路径、工具栏、传输和书签保持完整，不随目标切换一起淡化。
    let list = list
        .when(
            !pane.compact_layout && !pane.file_workspace_layout,
            |list| {
                list.capture_any_mouse_down(cx.listener(
                    move |pane, _: &gpui_kit::MouseDownEvent, _, cx| {
                        pane.activate_side(side, cx);
                    },
                ))
            },
        )
        .when(data_opacity < 1.0, |list| list.opacity(data_opacity))
        .context_menu(move |menu, _, app| {
            build_file_context_menu(
                menu,
                theme,
                background_entity.clone(),
                background_snapshot.clone(),
                app,
            )
        });

    panel_view.child(table_heading).child(list)
}

/// 端点身份留在面板标题，当前路径另放路径栏；标题透出根阅读面，侧栏序号提供稳定无障碍名称。
///
/// @author kongweiguang
fn render_endpoint_heading(
    endpoint: &FileEndpoint,
    side: usize,
    locked: bool,
    active: bool,
    display: super::super::target_names::FileTargetDisplay,
    full_target: String,
    theme: ThemeTokens,
) -> impl IntoElement {
    let label = endpoint_short_label(endpoint, locked, &display);
    let accessibility_label = full_target.clone();
    let tooltip_label = full_target;
    div()
        .id(format!("files-endpoint-heading-{side}"))
        .w_full()
        .h(theme.metrics.row_height)
        .flex_shrink_0()
        .px(theme.metrics.panel_padding)
        .flex()
        .items_center()
        .gap(theme.metrics.gap)
        .border_b_1()
        .border_color(theme.border)
        .aria_label(accessibility_label)
        .tooltip(move |window, cx| Tooltip::new(tooltip_label.clone()).build(window, cx))
        .child(div().w(px(6.)).h(px(6.)).rounded_full().bg(if active {
            theme.accent
        } else {
            theme.subtle
        }))
        .child(
            div()
                .flex_1()
                .text_size(theme.text_xs)
                .min_w_0()
                .overflow_hidden()
                .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                .text_color(if active {
                    theme.foreground
                } else {
                    theme.muted
                })
                .text_ellipsis()
                .child(label),
        )
}

/// 将 endpoint 身份浓缩到标签中，同时在锁定左端时显式保留约束提示。
///
/// @author kongweiguang
fn endpoint_short_label(
    endpoint: &FileEndpoint,
    locked: bool,
    display: &super::super::target_names::FileTargetDisplay,
) -> gpui_kit::SharedString {
    match endpoint {
        FileEndpoint::Local { .. } => locale::text("本机", "This device"),
        FileEndpoint::Remote { .. } if locked => locale::text(
            format!("{} · 已锁定", display.compact),
            format!("{} · locked", display.compact),
        ),
        FileEndpoint::Remote { .. } | FileEndpoint::Container { .. } => {
            display.compact.clone().into()
        }
    }
}

/// 地址、跳转和书签保持同一条导航带；只有输入区域收缩，固定控件不会换行或挤成两排。
/// 按钮和 Enter 共用导航校验，窄栏仍可通过编辑与完整路径提示访问长路径。
/// 书签空态保留保存路径的提示，使图标操作在无数据时也可发现。
/// 路径栏只保留目录跟随开关并暴露其开关状态；Shell 上报由会话集成负责，不在此写入远端启动文件。
/// 路径带透出浏览器根阅读面；InputGroup 独占地址边框和焦点态，组合输入优先消费 Enter/Escape。
///
/// @author kongweiguang
fn render_path_bar(view: FilePathBarView<'_>, cx: &mut Context<FilesPane>) -> impl IntoElement {
    let FilePathBarView {
        endpoint,
        path_input,
        side,
        compact_layout,
        show_scheme,
        show_terminal_follow,
        bookmarks,
        bookmarks_loading,
        bookmark_error,
        current_path_bookmarkable,
        current_path_is_bookmarked,
        follow_terminal_directory,
        theme,
    } = view;
    let scheme = match endpoint {
        FileEndpoint::Local { .. } => "file://",
        FileEndpoint::Remote { .. } => "sftp://",
        FileEndpoint::Container { .. } => "container://",
    };
    let full_path = endpoint_path(endpoint);
    let system_font_family = cx.theme().font_family.clone();
    let enter_input = path_input.clone();
    let escape_input = path_input.clone();
    let key_input = path_input.clone();
    let path_field = div()
        .id(format!("files-path-keyboard-{side}"))
        .debug_selector(move || format!("rr-files-path-input-{side}"))
        .min_w_0()
        .h(theme.metrics.control_height)
        .flex()
        .items_center()
        .tooltip(move |window, cx| Tooltip::new(full_path.clone()).build(window, cx))
        .capture_action(move |_: &Enter, _, cx| {
            if enter_input.read(cx).is_composing() {
                cx.stop_propagation();
            }
        })
        .capture_action(move |_: &Escape, window, cx| {
            crate::features::input_composition::cancel_input_composition(&escape_input, window, cx);
        })
        .on_key_down(cx.listener(move |pane, event: &KeyDownEvent, window, cx| {
            if key_input.read(cx).is_composing() {
                return;
            }
            match event.keystroke.key.to_ascii_lowercase().as_str() {
                "enter" => {
                    pane.commit_path_edit(side, cx);
                    cx.stop_propagation();
                }
                "escape" => {
                    pane.cancel_path_edit(side, window, cx);
                    cx.stop_propagation();
                }
                _ => {}
            }
        }))
        .child(
            InputGroup::new(format!("files-path-{side}"))
                .small()
                .h_full()
                .rounded_md()
                .border_color(theme.border)
                .bg(theme.background)
                .input(
                    Input::new(path_input)
                        .w_full()
                        .h_full()
                        .text_size(theme.text_sm)
                        .when(compact_layout, |input| {
                            input.font_family(system_font_family)
                        })
                        .aria_label(locale::text("目录路径", "Directory path")),
                )
                .when(show_scheme, |group| {
                    group.addon(
                        InputGroupAddon::new(format!("files-path-scheme-{side}"))
                            .child(InputGroupText::new().text_color(theme.muted).child(scheme)),
                    )
                }),
        );

    let btn_size = toolbar_button_size(theme);
    let jump = toolbar_icon_button(
        Button::new(format!("files-path-jump-{side}")).compact(),
        btn_size,
        false,
    )
    .icon(IconName::ArrowRight)
    .tooltip(locale::text(
        "跳转到输入路径（Enter）",
        "Go to entered path (Enter)",
    ))
    .accessibility_label(locale::text("跳转到输入路径", "Go to entered path"))
    .on_click(cx.listener(move |pane, _: &ClickEvent, _, cx| pane.commit_path_edit(side, cx)));
    let bookmark_toggle = toolbar_icon_button(
        Button::new(format!("files-bookmark-toggle-{side}")).compact(),
        btn_size,
        !current_path_bookmarkable,
    )
    .when(current_path_is_bookmarked, |button| {
        button.bg(theme.surface_selected()).text_color(theme.accent)
    })
    .icon(AssetIconName::Bookmark)
    .tooltip(locale::text(
        if current_path_is_bookmarked {
            "取消收藏当前路径"
        } else {
            "收藏当前路径"
        },
        if current_path_is_bookmarked {
            "Remove bookmark for this path"
        } else {
            "Bookmark this path"
        },
    ))
    .accessibility_label(locale::text("收藏当前路径", "Bookmark current path"))
    .disabled(!current_path_bookmarkable)
    .on_click(cx.listener(move |pane, _: &ClickEvent, _, cx| {
        pane.toggle_bookmark(side, cx);
    }));
    let current_endpoint = endpoint.clone();
    let entity = cx.entity().clone();
    let bookmark_menu_button = Button::new(format!("files-bookmark-menu-{side}"))
        .debug_selector(move || format!("rr-files-bookmarks-{side}"))
        .compact()
        .size(btn_size)
        .flex_shrink_0()
        .ghost()
        .icon(IconName::ChevronDown)
        .tooltip(locale::text("路径书签", "Path bookmarks"))
        .accessibility_label(locale::text("打开路径书签", "Open path bookmarks"))
        .dropdown_menu_with_anchor(gpui_kit::Anchor::TopRight, move |mut menu, window, _| {
            menu = crate::ui_popup::file_bookmark_menu(menu, theme, window.viewport_size().width);
            menu = menu.item(
                PopupMenuItem::label(locale::text("路径书签", "Path bookmarks")).disabled(true),
            );
            match bookmark_menu_state(bookmarks_loading, bookmark_error.as_deref(), &bookmarks) {
                BookmarkMenuState::Loading => {
                    menu = menu.item(
                        PopupMenuItem::label(locale::text("正在读取书签…", "Loading bookmarks…"))
                            .disabled(true),
                    );
                }
                BookmarkMenuState::Error(error) => {
                    menu = menu.item(PopupMenuItem::label(error.to_owned()).disabled(true));
                }
                BookmarkMenuState::Empty => {
                    menu = menu.item(
                        PopupMenuItem::label(locale::text(
                            "暂无书签；点击书签图标保存当前路径。",
                            "No bookmarks yet; click the bookmark icon to save the current path.",
                        ))
                        .disabled(true),
                    );
                }
                BookmarkMenuState::Items(bookmarks) => {
                    menu = menu.item(PopupMenuItem::separator());
                    for bookmark in bookmarks.iter().cloned() {
                        let Some(destination) =
                            super::super::bookmark_endpoint(&current_endpoint, &bookmark)
                        else {
                            continue;
                        };
                        let path = bookmark.path.clone();
                        let display_path = path.clone();
                        let remove_path = bookmark.clone();
                        let navigate_entity = entity.clone();
                        let remove_entity = entity.clone();
                        menu = menu.item(
                            PopupMenuItem::element(move |_, cx| {
                                let remove_entity = remove_entity.clone();
                                let remove_path = remove_path.clone();
                                let path = display_path.clone();
                                div()
                                    .flex()
                                    .min_w_0()
                                    .items_center()
                                    .gap_1()
                                    .child(
                                        div()
                                            .min_w_0()
                                            .flex_1()
                                            .overflow_hidden()
                                            .text_ellipsis()
                                            .child(path.clone()),
                                    )
                                    .child(
                                        Button::new(format!("files-bookmark-remove-{side}-{path}"))
                                            .compact()
                                            .ghost()
                                            .custom(
                                                ButtonCustomVariant::new(cx)
                                                    .foreground(theme.error)
                                                    .hover(theme.error.opacity(0.1))
                                                    .active(theme.error.opacity(0.16)),
                                            )
                                            .size(btn_size)
                                            .flex_shrink_0()
                                            .icon(Icon::new(AssetIconName::Trash))
                                            .tooltip(locale::text("删除书签", "Remove bookmark"))
                                            .accessibility_label(locale::text(
                                                format!("删除书签 {path}"),
                                                format!("Remove bookmark {path}"),
                                            ))
                                            .on_click(move |_, _, app| {
                                                app.stop_propagation();
                                                remove_entity.update(app, |pane, cx| {
                                                    pane.remove_bookmark(
                                                        side,
                                                        remove_path.clone(),
                                                        cx,
                                                    );
                                                });
                                            }),
                                    )
                            })
                            .on_click(move |_, _, app| {
                                navigate_entity.update(app, |pane, cx| {
                                    pane.open_endpoint_on_side(side, destination.clone(), cx);
                                });
                            }),
                        );
                    }
                }
            }
            menu
        })
        .offset(px(MENU_OFFSET_PX));

    let follow = show_terminal_follow.then(|| {
        toolbar_icon_button(
            Button::new(format!("files-follow-terminal-{side}")).compact(),
            btn_size,
            false,
        )
        .when(follow_terminal_directory, |button| {
            button.bg(theme.surface_selected()).text_color(theme.accent)
        })
        .icon(IconName::SquareTerminal)
        .tooltip(locale::text(
            if follow_terminal_directory {
                "正在跟随当前 SSH 终端目录（点击关闭）"
            } else {
                "跟随当前 SSH 终端目录"
            },
            if follow_terminal_directory {
                "Following current SSH terminal directory (click to pause)"
            } else {
                "Follow the current SSH terminal directory"
            },
        ))
        .accessibility_label(locale::text("跟随终端目录", "Follow terminal directory"))
        .on_click(cx.listener(move |pane, _: &ClickEvent, _, cx| {
            pane.set_follow_terminal_directory(!follow_terminal_directory, cx);
        }))
    });
    let bookmark_control = div()
        .flex()
        .flex_shrink_0()
        .items_center()
        .gap_0()
        .child(bookmark_toggle)
        .child(bookmark_menu_button);

    let path_controls = div()
        .w_full()
        .min_w_0()
        .min_h(theme.metrics.control_height)
        .flex()
        .flex_nowrap()
        .items_center()
        .gap(theme.metrics.gap / 2.)
        .child(path_field.flex_1())
        .child(jump)
        .child(bookmark_control)
        .when_some(follow, |bar, follow| bar.child(follow));

    div()
        .id(format!("files-path-bar-{side}"))
        .w_full()
        .min_h(theme.metrics.control_height + theme.metrics.gap / 2.)
        .flex_shrink_0()
        .px(theme.metrics.panel_padding)
        .pt(theme.metrics.gap / 2.)
        .flex()
        .items_center()
        .child(path_controls)
        .into_any_element()
}

/// 目录工具栏右侧只在筛选时展示比例；未筛选列表和树形直接显示当前项数，
/// 避免“31 / 31 项”这类冗余在紧凑栏挤占已选数量。
///
/// @author kongweiguang
fn file_toolbar_count_label(
    view_mode: super::super::view_mode::FilesViewMode,
    visible_count: usize,
    total_entry_count: usize,
    compact_layout: bool,
) -> SharedString {
    if view_mode == super::super::view_mode::FilesViewMode::Tree
        || visible_count == total_entry_count
    {
        let zh_cn = if compact_layout {
            format!("{visible_count}项")
        } else {
            format!("{visible_count} 项")
        };
        locale::text(zh_cn, format!("{visible_count} items"))
    } else {
        let zh_cn = if compact_layout {
            format!("{visible_count}/{total_entry_count}项")
        } else {
            format!("{visible_count} / {total_entry_count} 项")
        };
        locale::text(
            zh_cn,
            format!("{visible_count} / {total_entry_count} items"),
        )
    }
}

/// 已选数量独立成段，使用与目录计数不同的强调色，避免与总数混读。
///
/// @author kongweiguang
fn file_toolbar_selection_label(selected_count: usize, compact_layout: bool) -> SharedString {
    let zh_cn = if compact_layout {
        format!("已选{selected_count}")
    } else {
        format!("已选 {selected_count}")
    };
    locale::text(zh_cn, format!("Selected {selected_count}"))
}

/// 悬停说明补足计数口径；目录总量只在列表模式展示，树形不与单层目录项目作比。
///
/// @author kongweiguang
fn file_toolbar_count_tooltip(
    view_mode: super::super::view_mode::FilesViewMode,
    entry_filter: super::super::view_mode::FileEntryFilter,
    visible_count: usize,
    total_entry_count: usize,
    selected_count: usize,
) -> SharedString {
    let (count_scope, total_scope) = if view_mode == super::super::view_mode::FilesViewMode::Tree {
        (
            locale::text("展开项数：", "Expanded items: "),
            SharedString::default(),
        )
    } else {
        let scope = match entry_filter {
            super::super::view_mode::FileEntryFilter::All => {
                locale::text("当前显示项数：", "Visible items: ")
            }
            super::super::view_mode::FileEntryFilter::Files => {
                locale::text("显示文件数：", "Visible files: ")
            }
            super::super::view_mode::FileEntryFilter::Directories => {
                locale::text("显示目录数：", "Visible folders: ")
            }
        };
        let total_scope = if visible_count == total_entry_count {
            SharedString::default()
        } else {
            locale::text(
                format!(" · 目录项目：{total_entry_count}"),
                format!(" · Directory items: {total_entry_count}"),
            )
        };
        (scope, total_scope)
    };
    if selected_count == 0 {
        format!("{count_scope}{visible_count}{total_scope}").into()
    } else {
        let selection_scope = locale::text(" · 已选项数：", " · Selected items: ");
        format!("{count_scope}{visible_count}{total_scope}{selection_scope}{selected_count}").into()
    }
}

/// 宽窄工作台共用上级、刷新、隐藏、上传、新建、传输、计数和更多动作。
/// 动作组之间以细分隔线分组；右侧固定显示目录计数和已选数量，空间不足先压缩目录计数。
/// 工具条本身透出浏览器根阅读面；紧凑动作槽从同一密度投影计算，窄栏放大字号时换行以保留操作。
///
/// @author kongweiguang
fn render_file_actions(
    view: FileActionsView<'_>,
    theme: ThemeTokens,
    cx: &mut Context<FilesPane>,
) -> AnyElement {
    let FileActionsView {
        side,
        copy_target_available,
        copy_target_rejection,
        transfer_submission_busy,
        loading,
        endpoint,
        selected_count,
        has_transferable_selection,
        has_remote_selection,
        visible_count,
        total_entry_count,
        entry_filter,
        compact_layout,
        show_hidden_files,
        view_mode,
        delete_confirmation,
        delete_action_busy,
        ..
    } = view;
    let can_upload = !matches!(endpoint, FileEndpoint::Local { .. });

    let more_view = view;
    let button_size = toolbar_button_size(theme);
    let divider_height = theme.metrics.icon_size;
    let mode_entity = cx.entity().clone();
    let view_mode_icon = match view_mode {
        super::super::view_mode::FilesViewMode::List => AssetIconName::List,
        super::super::view_mode::FilesViewMode::Tree => AssetIconName::ListTree,
    };
    let view_switcher = toolbar_icon_button(
        Button::new(format!("files-view-mode-{side}")).compact(),
        button_size,
        false,
    )
    .icon(Icon::new(view_mode_icon))
    .tooltip(match view_mode {
        super::super::view_mode::FilesViewMode::List => locale::text(
            "切换文件视图（当前：列表）",
            "Switch file view (current: List)",
        ),
        super::super::view_mode::FilesViewMode::Tree => locale::text(
            "切换文件视图（当前：树形）",
            "Switch file view (current: Tree)",
        ),
    })
    .accessibility_label(locale::text("切换文件视图", "Switch file view"))
    .debug_selector(move || {
        if compact_layout {
            "rr-files-view-menu".into()
        } else {
            format!("rr-files-view-menu-{side}")
        }
    })
    .dropdown_menu_with_anchor(gpui_kit::Anchor::TopRight, move |mut menu, _, _| {
        menu = crate::ui_popup::file_view_menu(menu, theme);
        for (mode, label) in [
            (
                super::super::view_mode::FilesViewMode::List,
                locale::text("列表模式", "List mode"),
            ),
            (
                super::super::view_mode::FilesViewMode::Tree,
                locale::text("树形模式", "Tree mode"),
            ),
        ] {
            let action_entity = mode_entity.clone();
            menu = menu.item(
                PopupMenuItem::new(label)
                    .icon(match mode {
                        super::super::view_mode::FilesViewMode::List => AssetIconName::List,
                        super::super::view_mode::FilesViewMode::Tree => AssetIconName::ListTree,
                    })
                    .checked(view_mode == mode)
                    .on_click(move |_, _, app| {
                        action_entity.update(app, |pane, cx| {
                            pane.activate_side(side, cx);
                            pane.set_file_view_mode(mode, cx);
                        });
                    }),
            );
        }
        menu
    })
    .offset(px(MENU_OFFSET_PX));
    let more = render_file_more_menu(more_view, theme, cx);

    let parent_disabled = super::super::parent_endpoint(endpoint).is_none();
    let parent = toolbar_icon_button(
        icon_button(
            format!("files-parent-{side}"),
            IconName::ArrowUp,
            locale::text("上级目录", "Parent directory"),
            parent_disabled,
        ),
        button_size,
        parent_disabled,
    )
    .on_click(cx.listener(move |pane, _: &ClickEvent, _, cx| pane.navigate_parent(side, cx)));
    let refresh_disabled = loading;
    let refresh = toolbar_icon_button(
        icon_button(
            format!("files-refresh-{side}"),
            IconName::RefreshCw,
            locale::text("刷新目录", "Refresh directory"),
            refresh_disabled,
        ),
        button_size,
        false,
    )
    .loading(refresh_disabled)
    .loading_icon(IconName::RefreshCw)
    .on_click(cx.listener(move |pane, _: &ClickEvent, _, cx| pane.refresh_panel(side, cx)));

    let count_label =
        file_toolbar_count_label(view_mode, visible_count, total_entry_count, compact_layout);
    let count_tooltip = file_toolbar_count_tooltip(
        view_mode,
        entry_filter,
        visible_count,
        total_entry_count,
        selected_count,
    );
    let selection_label =
        (selected_count > 0).then(|| file_toolbar_selection_label(selected_count, compact_layout));

    let mut actions = div()
        .id(format!("files-actions-{side}"))
        .debug_selector(move || format!("rr-files-actions-{side}"))
        .w_full()
        .min_h(theme.metrics.row_height)
        .flex_shrink_0()
        .px(theme.metrics.panel_padding)
        .py(theme.metrics.gap / 2.)
        .flex()
        .flex_wrap()
        .items_center()
        .gap(theme.metrics.gap / 4.)
        .border_b_1()
        .border_color(theme.border)
        .child(parent)
        .child(refresh);
    actions = actions
        .child(
            toolbar_icon_button(
                icon_button(
                    format!("files-toggle-hidden-{side}"),
                    if show_hidden_files {
                        IconName::EyeOff
                    } else {
                        IconName::Eye
                    },
                    if show_hidden_files {
                        locale::text("隐藏隐藏文件", "Hide hidden files")
                    } else {
                        locale::text("显示隐藏文件", "Show hidden files")
                    },
                    false,
                ),
                button_size,
                false,
            )
            .when(show_hidden_files, |button| {
                button.bg(theme.surface_selected()).text_color(theme.accent)
            })
            .on_click(cx.listener(|pane, _: &ClickEvent, _, cx| pane.toggle_hidden_files(cx))),
        )
        .child(toolbar_divider(
            format!("navigation-divider-{side}"),
            divider_height,
            theme,
        ));
    if can_upload {
        let upload_files_entity = cx.entity().clone();
        let upload_directories_entity = cx.entity().clone();
        actions = actions.child(
            toolbar_icon_button(
                asset_icon_button(
                    format!("files-upload-{side}"),
                    AssetIconName::Upload,
                    locale::text("从本机选择并上传", "Choose local files and upload"),
                    transfer_submission_busy,
                ),
                button_size,
                transfer_submission_busy,
            )
            .debug_selector(|| "rr-files-upload-menu".into())
            .dropdown_menu(move |menu, _, _| {
                let menu = crate::ui_popup::file_upload_menu(menu, theme);
                let upload_files_entity = upload_files_entity.clone();
                let upload_directories_entity = upload_directories_entity.clone();
                menu.item(upload_menu_item(
                    format!("files-upload-menu-file-{side}"),
                    AssetIconName::Upload,
                    locale::text("上传文件", "Upload files"),
                    theme,
                    move |_, _, app| {
                        upload_files_entity.update(app, |pane, cx| {
                            pane.activate_side(side, cx);
                            pane.prompt_upload_files(cx);
                        });
                    },
                ))
                .item(upload_menu_item(
                    format!("files-upload-menu-folder-{side}"),
                    AssetIconName::FolderOpen,
                    locale::text("上传文件夹", "Upload folder"),
                    theme,
                    move |_, _, app| {
                        upload_directories_entity.update(app, |pane, cx| {
                            pane.activate_side(side, cx);
                            pane.prompt_upload_directories(cx);
                        });
                    },
                ))
            })
            .offset(px(MENU_OFFSET_PX)),
        );
    }
    actions = actions.child(
        toolbar_icon_button(
            asset_icon_button(
                format!("files-new-folder-{side}"),
                AssetIconName::FolderPlus,
                locale::text("在当前目录新建文件夹", "Create a folder in this directory"),
                false,
            ),
            button_size,
            false,
        )
        .debug_selector(move || format!("files-new-folder-{side}"))
        .on_click(cx.listener(move |pane, _: &ClickEvent, window, cx| {
            pane.activate_side(side, cx);
            pane.prepare_create_directory(window, cx);
        })),
    );
    // 删除必须与新建同级可见；窄栏中作为轻量化 ghost 图标按钮呈现。
    let delete_label = if delete_action_busy {
        locale::text("删除中…", "Deleting…")
    } else if delete_confirmation {
        locale::text("确认删除所选项目", "Confirm deletion")
    } else {
        locale::text("删除所选项目", "Delete selected items")
    };
    let delete_disabled = delete_action_busy || selected_count == 0;
    actions = actions.child(
        toolbar_icon_button(
            asset_icon_button(
                format!("files-delete-{side}"),
                AssetIconName::Trash,
                delete_label,
                delete_disabled,
            ),
            button_size,
            delete_disabled,
        )
        .debug_selector(move || format!("rr-files-delete-{side}"))
        .on_click(cx.listener(move |pane, _: &ClickEvent, _, cx| {
            pane.activate_side(side, cx);
            pane.delete_selected(cx);
        })),
    );
    if compact_layout {
        if can_upload {
            actions = actions.child(toolbar_divider(
                format!("download-divider-{side}"),
                divider_height,
                theme,
            ));
            actions = actions.child(
                toolbar_icon_button(
                    icon_button(
                        format!("files-download-{side}"),
                        IconName::ArrowDown,
                        locale::text("下载所选项目", "Download selected items"),
                        transfer_submission_busy || !has_remote_selection,
                    ),
                    button_size,
                    transfer_submission_busy || !has_remote_selection,
                )
                .debug_selector(move || format!("files-download-{side}"))
                .on_click(cx.listener(move |pane, _: &ClickEvent, _, cx| {
                    pane.activate_side(side, cx);
                    pane.prompt_download(cx);
                })),
            );
        }
    } else {
        let copy_label = if !copy_target_available {
            locale::text("对侧目录尚未就绪", "The opposite directory is not ready")
        } else if let Some(reason) = copy_target_rejection {
            drop_rejection_message(reason).into()
        } else if has_transferable_selection {
            if side == 0 {
                locale::text("复制到右侧", "Copy to right panel")
            } else {
                locale::text("复制到左侧", "Copy to left panel")
            }
        } else {
            locale::text("请先选择要复制的项目", "Select an item to copy")
        };
        let copy_disabled = !copy_target_available
            || copy_target_rejection.is_some()
            || !has_transferable_selection
            || transfer_submission_busy;
        actions = actions.child(toolbar_divider(
            format!("transfer-divider-{side}"),
            divider_height,
            theme,
        ));
        actions = actions.child(
            toolbar_icon_button(
                icon_button(
                    format!("files-copy-to-other-{side}"),
                    if side == 0 {
                        IconName::ArrowRight
                    } else {
                        IconName::ArrowLeft
                    },
                    if transfer_submission_busy {
                        locale::text("正在准备传输…", "Preparing transfer…")
                    } else {
                        copy_label
                    },
                    copy_disabled,
                ),
                button_size,
                copy_disabled,
            )
            .debug_selector(move || format!("files-copy-to-other-{side}"))
            .on_click(cx.listener(move |pane, _: &ClickEvent, _, cx| {
                pane.activate_side(side, cx);
                pane.transfer_selected(cx);
            })),
        );
    }
    // 右侧统计使用可压缩文本而非胶囊：目录比例与已选数量分区，
    // 计数增长只挤占自身左侧的空白，视图切换与「更多」菜单保持原位。
    let summary_gap = theme.metrics.gap / 2.;
    let count_summary = div()
        .id(format!("files-toolbar-count-{side}"))
        .debug_selector(move || format!("files-toolbar-count-{side}"))
        .flex_shrink_1()
        .min_w_0()
        .flex()
        .items_center()
        .justify_end()
        .gap(summary_gap)
        .text_size(theme.text_xs)
        .text_color(theme.muted)
        .whitespace_nowrap()
        .overflow_hidden()
        .aria_label(count_tooltip.clone())
        .child(
            div()
                .id(format!("files-toolbar-visible-count-{side}"))
                .min_w_0()
                .flex_shrink_1()
                .overflow_hidden()
                .whitespace_nowrap()
                .text_ellipsis()
                .tooltip(move |window, cx| Tooltip::new(count_tooltip.clone()).build(window, cx))
                .child(count_label),
        )
        .when_some(selection_label, |summary, label| {
            summary.child(
                div()
                    .id(format!("files-toolbar-selection-{side}"))
                    .debug_selector(move || format!("files-toolbar-selection-{side}"))
                    .flex_shrink_0()
                    .whitespace_nowrap()
                    .text_color(theme.accent)
                    .child(label),
            )
        });

    actions
        .child(
            div()
                .flex_1()
                .min_w(button_size * 2. + theme.metrics.gap / 2.)
                .flex()
                .items_center()
                .justify_end()
                .gap(summary_gap)
                .child(count_summary)
                .child(
                    div()
                        .flex()
                        .flex_shrink_0()
                        .items_center()
                        .gap(theme.metrics.gap / 4.)
                        .child(view_switcher)
                        .child(more),
                ),
        )
        .into_any_element()
}

/// 上传菜单行使用共享字体和行高，同时沿用 PopupMenu 的点击、键盘和焦点行为。
///
/// @author kongweiguang
fn upload_menu_item(
    id: String,
    icon: AssetIconName,
    label: SharedString,
    theme: ThemeTokens,
    on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> PopupMenuItem {
    let accessible_label = label.clone();
    PopupMenuItem::element(move |_, _| {
        div()
            .id(id.clone())
            .w_full()
            .h(theme.metrics.row_height)
            .flex()
            .flex_row()
            .items_center()
            .gap(theme.metrics.gap)
            .rounded(theme.control_radius)
            .text_size(theme.text_sm)
            .line_height(relative(1.25))
            .text_color(theme.foreground)
            .aria_label(accessible_label.clone())
            .child(
                Icon::new(icon)
                    .size(theme.metrics.icon_size)
                    .text_color(theme.file_upload_menu_icon()),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .text_ellipsis()
                    .child(label.clone()),
            )
    })
    .on_click(on_click)
}

/// 表头与目录行共享固定元数据宽度与左缘导线；标题行透出浏览器根表面，避免遮住宿主材质。
/// 紧凑右栏与中央传输台统一展示本机时区与跨年年份格式，消除两处 SFTP 浏览的时间口径割裂。
///
/// @author kongweiguang
fn render_table_heading(
    side: usize,
    sort: FileSort,
    theme: ThemeTokens,
    columns: FileTableColumns,
    sortable: bool,
    cx: &mut Context<FilesPane>,
) -> impl IntoElement {
    let name_label: AnyElement = if sortable {
        sortable_heading(
            SortableHeadingView {
                side,
                column: FileSortColumn::Name,
                label: locale::text("名称", "Name"),
                sort,
                width: None,
                right_aligned: false,
                theme,
            },
            cx,
        )
        .into_any_element()
    } else {
        div()
            .flex()
            .items_center()
            .child(locale::text("名称", "Name"))
            .into_any_element()
    };
    let name_heading = div()
        .flex_1()
        .min_w_0()
        .flex()
        .items_center()
        .child(name_label);
    let mut heading = div()
        .w_full()
        .h(toolbar_button_size(theme))
        .flex_shrink_0()
        .px(theme.metrics.panel_padding)
        .flex()
        .items_center()
        .gap(theme.metrics.gap)
        .border_b_1()
        .border_color(theme.border)
        .text_size(theme.text_xs)
        .text_color(theme.subtle)
        .child(div().w(entry_checkbox_width(theme)).flex_shrink_0())
        .child(div().w(theme.metrics.icon_size).flex_shrink_0())
        .child(name_heading);
    if columns.permissions {
        heading = heading.child(
            div()
                .w(px(COL_PERMISSIONS_WIDTH))
                .flex_shrink_0()
                .text_right()
                .text_size(theme.text_xs)
                .child(locale::text("权限", "Permissions")),
        );
    }
    if columns.size {
        heading = heading.child(sortable_heading(
            SortableHeadingView {
                side,
                column: FileSortColumn::Size,
                label: locale::text("大小", "Size"),
                sort,
                width: Some(px(COL_SIZE_WIDTH)),
                right_aligned: true,
                theme,
            },
            cx,
        ));
    }
    if columns.modified {
        heading = heading.child(sortable_heading(
            SortableHeadingView {
                side,
                column: FileSortColumn::Modified,
                label: locale::text("时间", "Time"),
                sort,
                width: Some(px(COL_MODIFIED_WIDTH)),
                right_aligned: true,
                theme,
            },
            cx,
        ));
    }
    heading
}

/// 可排序表头提供鼠标与键盘入口，并用方向符号说明当前顺序；悬停叠层不覆盖阅读底色。
/// 左对齐表头通过负左外距抵消悬停内距，保证表头文字与下方文件名共享同一左缘导线。
///
/// @author kongweiguang
fn sortable_heading(view: SortableHeadingView, cx: &mut Context<FilesPane>) -> impl IntoElement {
    let SortableHeadingView {
        side,
        column,
        label,
        sort,
        width,
        right_aligned,
        theme,
    } = view;
    let label_text = label.to_string();
    let displayed = if sort.column == column {
        format!("{} {}", label_text, if sort.descending { "↓" } else { "↑" })
    } else {
        label_text.clone()
    };
    let accessible = locale::text(
        format!("按{label_text}排序"),
        format!("Sort by {label_text}"),
    );
    let hover_pad = theme.metrics.gap / 2.;
    div()
        .id(format!("files-sort-{side}-{:?}", column))
        .when(width.is_none(), |this| this.flex_1().min_w_0())
        .when_some(width, |this, width| this.w(width).flex_shrink_0())
        .flex()
        .items_center()
        .when(right_aligned, |this| this.justify_end())
        .when(!right_aligned, |this| this.ml(-hover_pad))
        .px(hover_pad)
        .rounded(theme.radius_sm)
        .cursor_pointer()
        .role(gpui_kit::Role::Button)
        .tab_index(0)
        .aria_label(accessible)
        .aria_keyshortcuts("Enter Space")
        .text_color(theme.subtle)
        .hover(|style| style.bg(theme.surface_hover()).text_color(theme.foreground))
        .on_key_down(cx.listener(move |pane, event: &KeyDownEvent, _, cx| {
            if matches!(
                event.keystroke.key.to_ascii_lowercase().as_str(),
                "enter" | "space" | " "
            ) {
                pane.toggle_sort(side, column, cx);
                cx.stop_propagation();
            }
        }))
        .on_click(cx.listener(move |pane, _: &ClickEvent, _, cx| {
            pane.toggle_sort(side, column, cx);
        }))
        .child(displayed)
}

/// 文件与树行共用一套状态投影：未选行透明、悬停使用轻叠层，已选行不被悬停降级。
///
/// @author kongweiguang
pub(super) fn file_entry_surface(
    theme: ThemeTokens,
    selected: bool,
    hovered: bool,
) -> gpui_kit::Hsla {
    if selected {
        theme.surface_selected()
    } else if hovered {
        theme.surface_hover()
    } else {
        theme.panel.opacity(0.)
    }
}

/// 元数据列挤压文件名时保留完整名称提示；紧凑行跟随 main 的本机时间，中央工作区继续显示 UTC。
/// 行基态透出父层，悬停与选择使用独立叠层且选择优先，避免多选反馈被指针状态覆盖。
/// 实际行与虚拟列表共用同一密度行高，防止滚动几何错位；右键仅保留直接作用于文件的常用命令。
///
/// @author kongweiguang
fn render_entry(view: FileEntryRowView, cx: &mut Context<FilesPane>) -> AnyElement {
    let FileEntryRowView {
        side,
        index,
        entry,
        selected,
        keyboard_active,
        ordered_names,
        columns,
        compact_layout,
        row_height,
        show_hidden_files,
        theme,
        source_directory,
        source_generation,
        selected_drag_entries,
    } = view;
    let kind_icon = match entry.kind {
        FileEntryKind::Directory => IconName::FolderOpen,
        FileEntryKind::File => IconName::FileText,
        FileEntryKind::Symlink => IconName::ExternalLink,
        FileEntryKind::Other => IconName::File,
    };
    let accessible_kind = match entry.kind {
        FileEntryKind::Directory => locale::text("文件夹", "folder"),
        FileEntryKind::File => locale::text("文件", "file"),
        FileEntryKind::Symlink => locale::text("符号链接", "symbolic link"),
        FileEntryKind::Other => locale::text("特殊项目", "special item"),
    };
    let size = super::format_size(entry.size);
    let supports_posix_mode =
        crate::features::files::permissions::supports_posix_mode_endpoint(&entry.endpoint);
    let mode = if supports_posix_mode {
        entry
            .permissions
            .map(|mode| super::super::permissions::format_posix_mode(entry.kind, mode))
            .unwrap_or_else(|| "—".to_owned())
    } else {
        "—".to_owned()
    };
    let mode_tooltip = (!supports_posix_mode).then(|| {
        locale::text(
            "Windows ACL（不支持 POSIX 权限编辑）",
            "Windows ACL (POSIX permissions not supported)",
        )
    });
    let modified = format_file_modified(&entry);
    let modified_tooltip = format_file_modified_tooltip(&entry);
    let name = entry.name.clone();
    let name_tooltip = name.clone();
    let context_entity = cx.entity().clone();
    let context_snapshot = FileMenuSnapshot {
        side,
        generation: source_generation,
        directory: source_directory.clone(),
        show_hidden: show_hidden_files,
        target: FileMenuTarget::List {
            entry: entry.clone(),
            selected: Arc::clone(&selected_drag_entries),
            row_selected: selected,
            ordered_names: Arc::clone(&ordered_names),
        },
    };
    let accessible_name = format!("{}, {}", entry.name, accessible_kind);
    let row_selector = format!("files-row-{side}-{name}");
    let row_debug_selector = if compact_layout {
        row_selector.clone()
    } else {
        format!("central-files-row-{side}-{name}")
    };
    let mono_font_family = cx.theme().mono_font_family.clone();
    let click_entry = entry.clone();
    let toggle_entry = entry.clone();
    let double_click_entry = entry.clone();
    let click_names = Arc::clone(&ordered_names);
    let click_directory = source_directory.clone();
    let click_generation = source_generation;
    let mut row = div()
        .id(row_selector)
        .debug_selector(move || row_debug_selector.clone())
        .w_full()
        .h(px(row_height))
        .flex_shrink_0()
        .px(theme.metrics.panel_padding)
        .flex()
        .items_center()
        .gap(theme.metrics.gap)
        .border_b_1()
        .border_color(if keyboard_active {
            theme.accent
        } else {
            theme.border
        })
        .bg(file_entry_surface(theme, selected, false))
        .hover(|style| style.bg(file_entry_surface(theme, selected, true)))
        .cursor_pointer()
        .role(gpui_kit::Role::ListItem)
        .aria_label(accessible_name)
        .aria_selected(selected)
        .aria_keyshortcuts("Enter Space Shift+Space Control+Space")
        .on_click(cx.listener(move |pane, event: &ClickEvent, window, cx| {
            if !pane.browser_action_snapshot_is_current(side, click_generation, &click_directory) {
                return;
            }
            let modifiers = event.modifiers();
            let gesture = if modifiers.shift && modifiers.secondary(cx) {
                super::super::selection::SelectionGesture::AddRange
            } else if modifiers.shift {
                super::super::selection::SelectionGesture::Extend
            } else if modifiers.secondary(cx) {
                super::super::selection::SelectionGesture::Toggle
            } else {
                super::super::selection::SelectionGesture::Replace
            };
            pane.select_entry(
                side,
                click_entry.clone(),
                gesture,
                click_names.as_slice(),
                cx,
            );
            pane.focus_browser_list(side, window, cx);
            if event.click_count() > 1 {
                pane.open_entry(side, double_click_entry.clone(), cx);
            }
        }))
        .child({
            let toggle_names = Arc::clone(&ordered_names);
            let toggle_directory = source_directory.clone();
            let toggle_generation = source_generation;
            // 复选框必须只切换本行；整行 Replace 手势会把用户的多选静默清空。
            div()
                .id(format!("files-entry-toggle-{name}"))
                .w(entry_checkbox_width(theme))
                .h_full()
                .flex_shrink_0()
                .flex()
                .items_center()
                .justify_center()
                .cursor_pointer()
                .text_size(theme.text_xs)
                .text_color(if selected { theme.accent } else { theme.subtle })
                .child(if selected {
                    IconName::Check
                } else {
                    IconName::Square
                })
                .on_click(cx.listener(move |pane, _: &ClickEvent, window, cx| {
                    cx.stop_propagation();
                    if !pane.browser_action_snapshot_is_current(
                        side,
                        toggle_generation,
                        &toggle_directory,
                    ) {
                        return;
                    }
                    pane.select_entry(
                        side,
                        toggle_entry.clone(),
                        super::super::selection::SelectionGesture::Toggle,
                        toggle_names.as_slice(),
                        cx,
                    );
                    pane.focus_browser_list(side, window, cx);
                }))
        })
        .child(
            div()
                .w(theme.metrics.icon_size)
                .flex_shrink_0()
                .flex()
                .items_center()
                .justify_center()
                .text_color(theme.accent)
                .child(kind_icon),
        )
        .child(
            div()
                .id(format!("files-entry-name-{name}"))
                .flex_1()
                .min_w_0()
                .overflow_hidden()
                .text_size(theme.text_body)
                .font_weight(gpui_kit::FontWeight::MEDIUM)
                .text_color(theme.foreground)
                .whitespace_nowrap()
                .text_ellipsis()
                .tooltip(move |window, cx| Tooltip::new(name_tooltip.clone()).build(window, cx))
                .child(name),
        );
    if keyboard_active {
        row = row.aria_active_descendant();
    }
    if matches!(entry.kind, FileEntryKind::File | FileEntryKind::Directory) {
        let drag_payload = if selected {
            FileTransferDrag::new(
                cx.entity_id().as_u64(),
                side,
                source_directory,
                source_generation,
                Arc::clone(&selected_drag_entries),
                0,
            )
        } else {
            FileTransferDrag::single(
                cx.entity_id().as_u64(),
                side,
                source_directory,
                source_generation,
                entry,
            )
        };
        row = row.on_drag(drag_payload, move |payload, cursor_offset, _, app| {
            let count = payload.selected_count();
            app.new(move |_| FileDragPreview::new(count, cursor_offset, theme))
        });
        #[cfg(target_os = "windows")]
        {
            let drag_entity = cx.entity().clone();
            row = row.external_drag_payload(move |drag: &FileTransferDrag, _, app| {
                drag_entity.update(app, |pane, cx| pane.external_drag_payload(drag, cx))
            });
        }
    }
    if columns.permissions {
        let mut cell = div()
            .id(format!("files-permissions-{side}-{index}"))
            .w(px(COL_PERMISSIONS_WIDTH))
            .flex_shrink_0()
            .text_right()
            .text_size(theme.text_xs)
            .text_color(theme.subtle)
            .font_family(mono_font_family.clone())
            .child(mode);
        if let Some(tooltip) = mode_tooltip {
            cell = cell.tooltip(move |window, cx| Tooltip::new(tooltip.clone()).build(window, cx));
        }
        row = row.child(cell);
    }
    if columns.size {
        row = row.child(
            div()
                .w(px(COL_SIZE_WIDTH))
                .flex_shrink_0()
                .text_right()
                .text_size(theme.text_xs)
                .font_family(mono_font_family.clone())
                .text_color(theme.subtle)
                .child(size),
        );
    }
    if columns.modified {
        row = row.child(
            div()
                .id(format!("files-modified-{side}-{index}"))
                .w(px(COL_MODIFIED_WIDTH))
                .flex_shrink_0()
                .overflow_hidden()
                .text_right()
                .text_size(theme.text_xs)
                .font_family(mono_font_family)
                .text_color(theme.subtle)
                .whitespace_nowrap()
                .text_ellipsis()
                .tooltip(move |window, cx| Tooltip::new(modified_tooltip.clone()).build(window, cx))
                .child(modified),
        );
    }
    row.context_menu(move |menu, _, app| {
        build_file_context_menu(
            menu,
            theme,
            context_entity.clone(),
            context_snapshot.clone(),
            app,
        )
    })
    .into_any_element()
}

/// Local/SFTP 使用 Unix 纳秒，容器 stat 使用整秒；按端点单位解码并拒绝非法日历值。
///
/// @author kongweiguang
fn file_modified_timestamp(entry: &FileEntry) -> Option<DateTime<Utc>> {
    entry
        .modified
        .as_deref()
        .and_then(|value| value.parse::<i128>().ok())
        .and_then(|value| {
            let (seconds, nanos) = if matches!(&entry.endpoint, FileEndpoint::Container { .. }) {
                (value, 0)
            } else {
                (
                    value.div_euclid(1_000_000_000),
                    u32::try_from(value.rem_euclid(1_000_000_000)).ok()?,
                )
            };
            DateTime::<Utc>::from_timestamp(i64::try_from(seconds).ok()?, nanos)
        })
        .filter(|timestamp| (1..=9999).contains(&timestamp.year()))
}

/// 右栏与传输台统一按本机时区展示：当年省略年份，往年显示完整年月日，避免跨年文件丢年份。
///
/// @author kongweiguang
fn format_file_modified(entry: &FileEntry) -> String {
    file_modified_timestamp(entry)
        .map(|timestamp| {
            let local = timestamp.with_timezone(&Local);
            if local.year() == Local::now().year() {
                local.format("%m-%d %H:%M").to_string()
            } else {
                local.format("%Y-%m-%d").to_string()
            }
        })
        .unwrap_or_else(|| "—".to_owned())
}

/// 悬浮详情在右栏与传输台统一展示完整本地时间（年-月-日 时:分）。
///
/// @author kongweiguang
fn format_file_modified_tooltip(entry: &FileEntry) -> String {
    file_modified_timestamp(entry)
        .map(|timestamp| {
            timestamp
                .with_timezone(&Local)
                .format("%Y-%m-%d %H:%M")
                .to_string()
        })
        .unwrap_or_else(|| locale::text("修改时间不可用", "Modified time unavailable").to_string())
}

/// 空目录的新建入口保留图标与对象文字，去掉与按钮文案重复的次级小字说明。
///
/// @author kongweiguang
pub(super) fn render_empty_directory(
    side: usize,
    hidden_only: bool,
    theme: ThemeTokens,
    cx: &mut Context<FilesPane>,
) -> impl IntoElement {
    div()
        .flex_1()
        .w_full()
        .flex()
        .flex_col()
        .items_center()
        .justify_center()
        .gap(theme.metrics.gap)
        .px(theme.metrics.panel_padding)
        .text_color(theme.subtle)
        .child(
            Icon::new(IconName::FolderOpen)
                .size(theme.metrics.icon_size)
                .text_color(theme.muted),
        )
        .child(
            div()
                .text_size(theme.text_sm)
                .font_weight(gpui_kit::FontWeight::MEDIUM)
                .text_color(theme.foreground)
                .child(if hidden_only {
                    locale::text("仅包含隐藏项目", "Only hidden items")
                } else {
                    locale::text("此目录为空", "This directory is empty")
                }),
        )
        .child(if hidden_only {
            Button::new(format!("files-empty-show-hidden-{side}"))
                .compact()
                .ghost()
                .label(locale::text("显示隐藏项目", "Show hidden items"))
                .on_click(cx.listener(|pane, _: &ClickEvent, _, cx| pane.toggle_hidden_files(cx)))
        } else {
            Button::new(format!("files-empty-create-{side}"))
                .compact()
                .ghost()
                .icon(IconName::Plus)
                .label(locale::text("新建文件夹", "New folder"))
                .tooltip(locale::text(
                    "在当前目录新建文件夹",
                    "Create a folder in this directory",
                ))
                .on_click(cx.listener(move |pane, _: &ClickEvent, window, cx| {
                    pane.activate_side(side, cx);
                    pane.prepare_create_directory(window, cx);
                }))
        })
}

/// 未读取状态不伪装为空目录，提示用户从路径栏刷新重试。
/// 说明与恢复动作同属一张居中状态卡，使用共享图标尺寸与面板留白，避免散落固定像素块。
///
/// @author kongweiguang
pub(super) fn render_directory_state(
    icon: IconName,
    title: gpui_kit::SharedString,
    detail: gpui_kit::SharedString,
    accent_icon: bool,
    action: Option<AnyElement>,
    theme: ThemeTokens,
) -> impl IntoElement {
    div()
        .flex_1()
        .w_full()
        .flex()
        .flex_col()
        .items_center()
        .justify_center()
        .gap(theme.metrics.gap)
        .px(theme.metrics.panel_padding)
        .text_color(theme.subtle)
        .child(
            Icon::new(icon)
                .size(theme.metrics.icon_size)
                .text_color(if accent_icon {
                    theme.accent
                } else {
                    theme.muted
                }),
        )
        .child(
            div()
                .text_size(theme.text_sm)
                .font_weight(gpui_kit::FontWeight::MEDIUM)
                .text_color(theme.foreground)
                .child(title),
        )
        .child(
            div()
                .w_full()
                .min_w_0()
                .text_center()
                .text_size(theme.text_xs)
                .text_color(theme.subtle)
                .child(detail),
        )
        .when_some(action, |state, action| {
            state.child(div().pt(theme.metrics.gap / 2.).child(action))
        })
}

/// 目录类型在前、同类按大小写无关名称排序，列表结构不受远端返回顺序影响。
///
/// @author kongweiguang
pub(in crate::features::files) fn entry_sort_key(entry: &FileEntry) -> u8 {
    match entry.kind {
        FileEntryKind::Directory => 0,
        FileEntryKind::File => 1,
        FileEntryKind::Symlink => 2,
        FileEntryKind::Other => 3,
    }
}

/// 文件类型仍分组优先，选中列只决定组内顺序；缺失元数据按 Option 稳定排列。
///
/// @author kongweiguang
pub(in crate::features::files) fn compare_entries(
    left: &FileEntry,
    right: &FileEntry,
    sort: FileSort,
) -> Ordering {
    let kind_order = entry_sort_key(left).cmp(&entry_sort_key(right));
    if kind_order != Ordering::Equal {
        return kind_order;
    }
    let primary = match sort.column {
        FileSortColumn::Name => left.name.to_lowercase().cmp(&right.name.to_lowercase()),
        FileSortColumn::Size => left.size.cmp(&right.size),
        FileSortColumn::Modified => {
            let left_modified = left
                .modified
                .as_deref()
                .and_then(|value| value.parse::<i128>().ok());
            let right_modified = right
                .modified
                .as_deref()
                .and_then(|value| value.parse::<i128>().ok());
            left_modified.cmp(&right_modified)
        }
    };
    let primary = if sort.descending {
        primary.reverse()
    } else {
        primary
    };
    primary
        .then_with(|| left.name.to_lowercase().cmp(&right.name.to_lowercase()))
        .then_with(|| left.name.cmp(&right.name))
}

/// 把 endpoint 的路径部分单独展示，连接身份由面板标题负责表达。
///
/// @author kongweiguang
pub(in crate::features::files) fn endpoint_path(endpoint: &FileEndpoint) -> String {
    match endpoint {
        FileEndpoint::Local { path } => path.to_string_lossy().into_owned(),
        FileEndpoint::Remote { path, .. } | FileEndpoint::Container { path, .. } => {
            path.as_str().to_owned()
        }
    }
}

/// 根据当前端点解析路径草稿；相对路径相对于当前目录，身份始终沿用原 endpoint。
///
/// @author kongweiguang
pub(in crate::features::files) fn endpoint_for_path(
    endpoint: &FileEndpoint,
    draft: &str,
) -> AppResult<FileEndpoint> {
    let draft = draft.trim();
    if draft.is_empty() {
        return Err(AppError::invalid("文件路径不能为空"));
    }
    match endpoint {
        FileEndpoint::Local { path } => {
            let target = PathBuf::from(draft);
            let target = if target.is_absolute() {
                target
            } else {
                path.join(target)
            };
            Ok(FileEndpoint::Local { path: target })
        }
        FileEndpoint::Remote { host_id, path } => {
            let target = resolve_remote_path(path.as_str(), draft, false)?;
            Ok(FileEndpoint::Remote {
                host_id: host_id.clone(),
                path: target,
            })
        }
        FileEndpoint::Container {
            host_id,
            runtime,
            container_id,
            path,
        } => {
            let target = resolve_remote_path(path.as_str(), draft, true)?;
            Ok(FileEndpoint::Container {
                host_id: host_id.clone(),
                runtime: *runtime,
                container_id: container_id.clone(),
                path: target,
            })
        }
    }
}

/// 远端相对路径以当前目录为基准归一化，容器路径额外拒绝越过容器根目录。
///
/// @author kongweiguang
fn resolve_remote_path(base: &str, draft: &str, container: bool) -> AppResult<RemotePath> {
    let combined = if draft.starts_with('/') || base == "." || base.is_empty() {
        draft.to_owned()
    } else {
        format!("{}/{}", base.trim_end_matches('/'), draft)
    };
    let parsed = if container {
        RemotePath::parse_container(&combined)
    } else {
        normalize_remote_path(&combined)
    };
    parsed.map_err(|_| AppError::invalid("远端路径格式无效或越过根目录"))
}

/// 归一化 POSIX SFTP 路径段，使路径跳转与目录项导航保持相同的父子语义。
///
/// @author kongweiguang
fn normalize_remote_path(value: &str) -> Result<RemotePath, kerminal_domain::files::FilePathError> {
    if value.is_empty() || value.chars().any(char::is_control) {
        return RemotePath::parse(value);
    }
    let absolute = value.starts_with('/');
    let mut segments = Vec::<&str>::new();
    for segment in value.split('/') {
        match segment {
            "" | "." => {}
            ".." if segments.last().is_some_and(|last| *last != "..") => {
                segments.pop();
            }
            ".." if absolute => {}
            value => segments.push(value),
        }
    }
    let joined = segments.join("/");
    let normalized = if absolute {
        if joined.is_empty() {
            "/".to_owned()
        } else {
            format!("/{joined}")
        }
    } else if joined.is_empty() {
        ".".to_owned()
    } else {
        joined
    };
    RemotePath::parse(&normalized)
}

/// 隐藏项优先遵循 FileService 属性；旧端点回传缺少该位时仍将 POSIX 点文件识别为隐藏。
///
/// @author kongweiguang
pub(in crate::features::files) fn is_hidden_entry(entry: &FileEntry) -> bool {
    entry.is_hidden || entry.name.starts_with('.')
}

#[cfg(test)]
#[path = "../../../../tests/unit/files_browser_projection.rs"]
mod tests;

#[cfg(test)]
#[path = "../../../../tests/unit/files_browser_metadata.rs"]
mod metadata_tests;

#[cfg(test)]
#[path = "../../../../tests/unit/files_context_menu_regressions.rs"]
mod context_menu_regression_tests;
