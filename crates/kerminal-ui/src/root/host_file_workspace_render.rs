//! The host uniformly draws the file context lines and unique internal tags; directories and editor text retain their respective entities.
//!
//! @author kongweiguang

use std::collections::{BTreeSet, HashMap};

use super::*;
use crate::theme::ThemeTokens;
use gpui_kit::component::{
    IconName, Selectable as _,
    button::{Button, ButtonVariants as _},
    menu::ContextMenuExt as _,
};
use gpui_kit::{AnyElement, ClickEvent, IntoElement, div, prelude::*, px};

/// For documents with the same name, this frame will reuse the same group. However, the shortest unique suffix will still be determined based on the complete set of names. The backslash at the end of the name does not serve as a separator.
/// @author kongweiguang
fn host_document_label(
    item: &FileWorkspaceItem,
    paths_by_title: &HashMap<&str, Vec<&str>>,
    local: bool,
) -> String {
    let FileWorkspaceItem::Document { title, path, .. } = item else {
        return item.path().to_owned();
    };
    let paths = paths_by_title
        .get(title.as_str())
        .map(Vec::as_slice)
        .unwrap_or_default();
    if paths.len() <= 1 {
        return title.clone();
    }
    let parts = |path: &str| {
        if local {
            std::path::Path::new(path)
                .iter()
                .map(|part| part.to_string_lossy().into_owned())
                .collect::<Vec<_>>()
        } else {
            path.split('/')
                .filter(|part| !part.is_empty())
                .map(str::to_owned)
                .collect::<Vec<_>>()
        }
    };
    let separator = if local {
        std::path::MAIN_SEPARATOR_STR
    } else {
        "/"
    };
    let components = paths.iter().map(|path| parts(path)).collect::<Vec<_>>();
    let current = parts(path);
    for depth in 2..=components.iter().map(Vec::len).max().unwrap_or(1) {
        let suffixes = components
            .iter()
            .map(|parts| parts[parts.len().saturating_sub(depth)..].join(separator))
            .collect::<BTreeSet<_>>();
        if suffixes.len() == paths.len() {
            return format!(
                "{title} · {}",
                current[current.len().saturating_sub(depth)..].join(separator)
            );
        }
    }
    format!("{title} · {path}")
}

impl RootView {
    /// Stable binding of item IDs; selecting a background color to cover the entire item, ensuring that the close button remains distinct and can be used independently.
    /// @author kongweiguang
    pub(in crate::root) fn render_host_file_workspace(
        &mut self,
        tab: &WorkspaceSessionTab,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let WorkspaceSessionTab::FileWorkspace { id, state, .. } = tab else {
            return div().into_any_element();
        };
        let theme = ThemeTokens::current(window, cx);
        let projection = self
            .file_editor_workspace
            .as_ref()
            .map(|editor| editor.read(cx).workspace_projection());
        let effective_active = state.active_item_id.as_ref().or_else(|| {
            state
                .items
                .iter()
                .find(|item| matches!(item, FileWorkspaceItem::Directory { .. }))
                .map(FileWorkspaceItem::id)
        });
        // The generation-based judgment is only applicable to the display of this frame. The verification of complete endpoints and generation levels still relies on the original running state.
        let mut paths_by_title = HashMap::<&str, Vec<&str>>::new();
        for item in &state.items {
            if let FileWorkspaceItem::Document { title, path, .. } = item {
                paths_by_title
                    .entry(title.as_str())
                    .or_default()
                    .push(path.as_str());
            }
        }
        let local = matches!(
            self.workspace_files.host_workspace_anchor(id),
            Some(FileEndpoint::Local { .. })
        );
        // The intermediate tags are used solely for storing documents. Directory browsing functions are located in the file panel on the right side. This prevents the occurrence of SFTP directory items within the file tags.
        let buttons = state
            .items
            .iter()
            .filter_map(|item| {
                let FileWorkspaceItem::Document { .. } = item else {
                    return None;
                };
                let item_id = item.id().clone();
                let owner = id.clone();
                let close_owner = owner.clone();
                let close_id = item_id.clone();
                let activate_selector = format!("host-file-item-{}", item_id.as_str());
                let close_selector = format!("host-file-close-{}", item_id.as_str());
                let selected = effective_active == Some(&item_id);
                let dirty = self
                    .workspace_files
                    .host_document_endpoint(id, item.id())
                    .is_some_and(|endpoint| {
                        projection.as_ref().is_some_and(|projection| {
                            projection
                                .tabs
                                .iter()
                                .any(|tab| tab.endpoint == endpoint && tab.dirty)
                        })
                    });
                let name = host_document_label(item, &paths_by_title, local);
                // The dirty marker must be placed at the beginning. Otherwise, when long titles are truncated by ellipses, those markers will disappear without being saved.
                let label = if dirty {
                    format!("● {name}")
                } else {
                    name.clone()
                };
                let close_label = format!("{}{}", crate::locale::text("关闭 ", "Close "), name);
                let tooltip = item.path().to_owned();
                let menu_target = self.file_editor_workspace.as_ref().and_then(|editor| {
                    let endpoint = self.workspace_files.host_document_endpoint(id, item.id())?;
                    let generation = editor.read(cx).load_generation_for(&endpoint)?;
                    Some((editor.clone(), endpoint, generation))
                });
                let tab = div()
                    .id(format!("file-workspace-item-{}", item_id.as_str()))
                    .h_full()
                    .flex()
                    .items_center()
                    .flex_shrink_0()
                    .max_w(window.rem_size() * 16.)
                    .overflow_hidden()
                    .bg(if selected {
                        theme.selected
                    } else {
                        theme.panel
                    })
                    .child(
                        Button::new(format!("file-workspace-activate-{}", item_id.as_str()))
                            .debug_selector(move || activate_selector.clone())
                            .flex_1()
                            .min_w(px(0.))
                            .compact()
                            .ghost()
                            .selected(selected)
                            .toggled(selected)
                            .icon(IconName::FileText)
                            .label(label)
                            .tooltip(tooltip)
                            .on_click(cx.listener(move |root, _: &ClickEvent, window, cx| {
                                root.activate_host_file_item(&owner, &item_id, window, cx);
                            })),
                    )
                    .child(
                        Button::new(format!("file-workspace-close-{}", close_id.as_str()))
                            .debug_selector(move || close_selector.clone())
                            .flex_shrink_0()
                            .compact()
                            .ghost()
                            .icon(IconName::Close)
                            .accessibility_label(close_label.clone())
                            .tooltip(close_label)
                            .on_click(cx.listener(move |root, _: &ClickEvent, window, cx| {
                                cx.stop_propagation();
                                root.close_host_file_item(&close_owner, &close_id, window, cx);
                            })),
                    );
                Some(if let Some((editor, endpoint, generation)) = menu_target {
                    tab.context_menu(move |menu, _, _| {
                        crate::features::editor::editor_tab_context_menu(
                            menu,
                            theme,
                            editor.clone(),
                            endpoint.clone(),
                            generation,
                        )
                    })
                    .into_any_element()
                } else {
                    tab.into_any_element()
                })
            })
            .collect::<Vec<_>>();
        let active_directory = effective_active.and_then(|active| {
            self.workspace_files
                .directories
                .get(&(id.clone(), active.clone()))
                .map(|(pane, _)| pane.clone())
        });
        // The host is the only one who draws: first switch to embedding mode, then assemble the
        // context lines and text in the same frame state, to avoid having the editor and the host
        // draw their own toolbars separately.
        if let Some(editor) = self.file_editor_workspace.clone()
            && !editor.read(cx).is_embedded_navigation()
        {
            editor.update(cx, |editor, cx| editor.set_embedded_navigation(true, cx));
        }
        // Active documents are counted only once, based on the submitted status. The context lines and main text share the same conclusions, thereby avoiding discrepancies due to multiple judgments in the same frame.
        let active_document = self.workspace_files.host_active_document(id);
        // The file placeholder always appears above the document tag: when a document is being
        // edited, the save toolbar of the editor is reused. When a directory is being managed, a
        // placeholder of the same size is used for the host/directory description. If there is no
        // document tag for the directory, this line will not be displayed, to avoid creating an
        // extra placeholder without any content.
        let context_toolbar = match self.file_editor_workspace.clone() {
            Some(editor) if active_document.is_some() => {
                Some(editor.update(cx, |editor, cx| editor.render_context_toolbar(window, cx)))
            }
            Some(editor) if !buttons.is_empty() => self
                .workspace_files
                .host_active_directory_endpoint(id)
                .map(|endpoint| {
                    editor.update(cx, |editor, cx| {
                        editor.render_directory_context(&endpoint, window, cx)
                    })
                }),
            _ => None,
        };
        let body = if let Some(pane) = active_directory {
            pane.into_any_element()
        } else if active_document.is_some() {
            self.file_editor_workspace
                .clone()
                .map(|editor| editor.into_any_element())
                .unwrap_or_else(|| {
                    div()
                        .child(crate::locale::text(
                            "文件编辑服务不可用",
                            "The file editor is unavailable",
                        ))
                        .into_any_element()
                })
        } else {
            let retry_id = id.clone();
            let message = match self.workspace_files.restore_state(id) {
                Some(WorkspaceFileRestoreState::Failed { message, .. }) => message.clone(),
                _ => crate::locale::text(
                    "目录尚未就绪，请重试。",
                    "The directory is unavailable. Try again.",
                ),
            };
            div()
                .size_full()
                .flex()
                .flex_col()
                .items_center()
                .justify_center()
                .gap_2()
                .child(message)
                .child(
                    Button::new("file-workspace-retry")
                        .label(crate::locale::text("重试", "Retry"))
                        .on_click(cx.listener(move |root, _: &ClickEvent, window, cx| {
                            root.retry_workspace_file_tab(&retry_id, window, cx);
                            root.activate_host_file_workspace(&retry_id, window, cx);
                        })),
                )
                .into_any_element()
        };
        // The context lines are located at the top, followed by the document tags. At the bottom is the main text content. The table of contents does not belong within the tag area.
        let tab_strip = if buttons.is_empty() {
            None
        } else {
            Some(
                div()
                    .h(theme.metrics.toolbar_height)
                    .w_full()
                    .flex()
                    .items_center()
                    .flex_shrink_0()
                    .bg(theme.panel)
                    .border_b_1()
                    .border_color(theme.border)
                    .child(
                        div()
                            .id(format!("host-file-items-{}", id.as_str()))
                            .debug_selector(|| "host-file-tab-strip".into())
                            .flex_1()
                            .min_w(px(0.))
                            .h_full()
                            .flex()
                            .gap(px(2.))
                            .overflow_x_scroll()
                            .when_some(
                                self.workspace_files
                                    .host_tab_scroll_handles
                                    .get(id)
                                    .cloned(),
                                |view, handle| view.track_scroll(&handle),
                            )
                            .children(buttons),
                    ),
            )
        };
        div()
            .id(format!("host-file-workspace-{}", id.as_str()))
            .size_full()
            .flex()
            .flex_col()
            .overflow_hidden()
            .bg(theme.materials.shell)
            .text_color(theme.foreground)
            .when_some(context_toolbar, |view, toolbar| view.child(toolbar))
            .when_some(tab_strip, |view, strip| view.child(strip))
            .child(div().flex_1().min_h(px(0.)).min_w(px(0.)).child(body))
            .into_any_element()
    }
}
