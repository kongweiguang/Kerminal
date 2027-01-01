//! The file editor interface is designed for easy access and manipulation by users.
//!
//! @author kongweiguang

use std::collections::{BTreeMap, BTreeSet};

use gpui_kit::{
    AnyElement, ClickEvent, Context, Entity, Focusable as _, IntoElement, Render, ScrollHandle,
    StatefulInteractiveElement as _, Window,
    base::Selectable as _,
    component::{
        Disableable as _, IconName,
        button::{Button, ButtonVariants as _},
        input::{Editor, Input},
        menu::ContextMenuExt as _,
        tooltip::Tooltip,
    },
    div,
    prelude::*,
    px,
};
use kerminal_core::model::files::FileEndpoint;
use kerminal_core::model::files::editor::{EditorPhase, SaveResolution};

use crate::theme::ThemeTokens;
use crate::ui_button::icon_button;

use super::context_menu::{editor_context_menu, editor_tab_context_menu};
use super::search_model::EditorSearchOption;
use super::workspace::{FileEditorWorkspace, endpoint_title};
use crate::features::files::FileTargetNameState;

/// The save button displays the required state snapshot in this frame, to avoid scattered drawing parameters that could lead to asynchronous saveback fields.
///
/// @author kongweiguang
struct SaveToolbarState {
    label: String,
    can_save: bool,
    saving: bool,
    reading: bool,
    cancel_requested: bool,
    endpoint: Option<kerminal_core::model::files::FileEndpoint>,
}

/// The target name is only added when the path alone cannot distinguish between different labels. The complete and stable ID remains in the details section as well as in the accessible labels.
///
/// @author kongweiguang
fn disambiguated_tab_titles_with_names(
    tabs: &[(&FileEndpoint, &str)],
    target_names: &FileTargetNameState,
) -> Vec<String> {
    let mut titles = tabs
        .iter()
        .map(|(_, title)| (*title).to_owned())
        .collect::<Vec<_>>();
    let mut groups = BTreeMap::<String, Vec<usize>>::new();
    let path_displays = tabs
        .iter()
        .map(|(endpoint, _)| endpoint_path_display(endpoint))
        .collect::<Vec<_>>();

    for (index, (endpoint, _)) in tabs.iter().enumerate() {
        groups
            .entry(endpoint_title(endpoint))
            .or_default()
            .push(index);
    }

    for (basename, indices) in groups.into_iter().filter(|(_, indices)| indices.len() > 1) {
        let maximum_depth = indices
            .iter()
            .map(|index| path_displays[*index].components.len())
            .max()
            .unwrap_or(1);
        let unique_suffixes = (2..=maximum_depth)
            .map(|depth| {
                indices
                    .iter()
                    .map(|index| path_displays[*index].tail(depth))
                    .collect::<Vec<_>>()
            })
            .find(|suffixes| suffixes.iter().collect::<BTreeSet<_>>().len() == suffixes.len())
            .unwrap_or_else(|| {
                indices
                    .iter()
                    .map(|index| {
                        format!(
                            "{} · {}",
                            path_displays[*index].full_path,
                            endpoint_source_identity(tabs[*index].0, target_names)
                        )
                    })
                    .collect()
            });

        for (index, suffix) in indices.into_iter().zip(unique_suffixes) {
            titles[index] = if tabs[index].1 == basename {
                suffix
            } else {
                format!("{} · {suffix}", titles[index])
            };
        }
    }

    titles
}

/// Extract path segments based on local platform rules or remote POSIX rules. Do not let the remote paths be resolved by the host system.
///
/// @author kongweiguang
fn endpoint_path_display(endpoint: &FileEndpoint) -> EndpointPathDisplay {
    match endpoint {
        FileEndpoint::Local { path } => EndpointPathDisplay {
            components: path
                .iter()
                .map(|component| component.to_string_lossy().into_owned())
                .collect(),
            full_path: path.display().to_string(),
            separator: std::path::MAIN_SEPARATOR,
        },
        FileEndpoint::Remote { path, .. } | FileEndpoint::Container { path, .. } => {
            EndpointPathDisplay {
                components: path
                    .as_str()
                    .split('/')
                    .filter(|component| !component.is_empty())
                    .map(str::to_owned)
                    .collect(),
                full_path: path.as_str().to_owned(),
                separator: '/',
            }
        }
    }
}

/// It is preferred to use relatively short paths at the end of the path. Only when other paths still conflict with each other, the original full path will be returned.
///
/// @author kongweiguang
struct EndpointPathDisplay {
    components: Vec<String>,
    full_path: String,
    separator: char,
}

impl EndpointPathDisplay {
    /// Keep the Windows drive letter, root path, and remote POSIX root path intact. This prevents the need for manual guessing of the target root directory.
    ///
    /// @author kongweiguang
    fn tail(&self, depth: usize) -> String {
        if self.components.is_empty() || depth >= self.components.len() {
            return self.full_path.clone();
        }

        self.components[self.components.len() - depth..].join(&self.separator.to_string())
    }
}

/// For complete target information, as well as names that are easy to understand, we provide stable host or container identities. Authentication configuration is not displayed here.
///
/// @author kongweiguang
fn endpoint_target_label(endpoint: &FileEndpoint, target_names: &FileTargetNameState) -> String {
    target_names.endpoint_detail(endpoint)
}

/// In the editor, the connection name and file name are displayed first. The full identity and path
/// information are reserved for use in tooltips and accessibility descriptions. Only the prefix
/// indicating that this is an SSH connection is removed. Users will still see the connection as it
/// was originally named after saving the configuration.
///
/// @author kongweiguang
fn editor_visible_context_label(endpoint: &FileEndpoint, compact_target_label: &str) -> String {
    let target = match endpoint {
        FileEndpoint::Remote { .. } => compact_target_label
            .strip_prefix("SSH · ")
            .filter(|name| !name.is_empty())
            .unwrap_or(compact_target_label),
        _ => compact_target_label,
    };
    let path_display = endpoint_path_display(endpoint);
    let basename = path_display
        .components
        .last()
        .cloned()
        .unwrap_or(path_display.full_path);

    if target.is_empty() {
        basename
    } else if basename.is_empty() {
        target.to_owned()
    } else {
        format!("{target} · {basename}")
    }
}

/// The target identities are only added between files that have exactly the same path endings. This prevents short tags from revealing connection details.
///
/// @author kongweiguang
fn endpoint_source_identity(endpoint: &FileEndpoint, target_names: &FileTargetNameState) -> String {
    target_names.display(endpoint).detail
}

impl Render for FileEditorWorkspace {
    /// The shell remains opaque, and the text content as well as protected sections are not saved. The restoration prompt uses a single state source, and the narrow panel must also retain its entire interface layout.
    ///
    /// @author kongweiguang
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = ThemeTokens::current(window, cx);
        let desired_styles = super::search::SearchDecorationStyles::from_theme(theme);
        if self.search_decoration_styles != desired_styles {
            // Do not update child entities directly within the render() method. Changes to themes are deferred through weak references, allowing for more efficient synchronization of decorations.
            let weak = cx.entity().downgrade();
            cx.defer(move |cx| {
                let _ = weak.update(cx, |workspace, cx| {
                    workspace.update_search_decoration_theme(theme, cx);
                });
            });
        }
        if !self.embedded_navigation {
            schedule_active_tab_reveal_probe(
                window,
                cx.entity().clone(),
                self.tabs_scroll_handle.clone(),
            );
        }
        let tab_inputs = self
            .tabs()
            .iter()
            .map(|tab| (&tab.endpoint, tab.title.as_str()))
            .collect::<Vec<_>>();
        let tab_titles = disambiguated_tab_titles_with_names(&tab_inputs, &self.target_names);
        let tabs = self
            .tabs()
            .iter()
            .enumerate()
            .map(|(index, tab)| {
                let endpoint = tab.endpoint.clone();
                let active = self.active_endpoint() == Some(&tab.endpoint);
                let close_endpoint = endpoint.clone();
                let action_endpoint = endpoint.clone();
                let load_generation = tab.load_generation;
                let tab_workspace = cx.entity().clone();
                let tab_title = tab_titles
                    .get(index)
                    .cloned()
                    .unwrap_or_else(|| tab.title.clone());
                let display_title = if tab.dirty {
                    format!("● {tab_title}")
                } else {
                    tab_title
                };
                let target_label = endpoint_target_label(&tab.endpoint, &self.target_names);
                let tooltip_title = format!("{display_title}\n{target_label}");
                let accessibility_label = crate::locale::text(
                    format!("打开文件 {}，{}", display_title, target_label),
                    format!("Open file {}, {}", display_title, target_label),
                );
                let close_label = crate::locale::text(
                    format!("关闭文件 {}，{}", display_title, target_label),
                    format!("Close file {}, {}", display_title, target_label),
                );
                div()
                    .id(format!("file-editor-tab-{index}"))
                    .debug_selector(move || format!("rr-file-editor-tab-{index}"))
                    .h_full()
                    .max_w(px(240.))
                    .flex_shrink_0()
                    .px_2()
                    .flex()
                    .items_center()
                    .gap_2()
                    .rounded_t_md()
                    .bg(if active {
                        theme.background
                    } else {
                        theme.panel
                    })
                    .text_color(if active {
                        theme.foreground
                    } else {
                        theme.muted
                    })
                    .cursor_pointer()
                    .aria_label(accessibility_label)
                    .on_click(cx.listener(move |workspace, _: &ClickEvent, _, cx| {
                        workspace.activate(endpoint.clone(), cx);
                    }))
                    .context_menu(move |menu, _, _| {
                        editor_tab_context_menu(
                            menu,
                            theme,
                            tab_workspace.clone(),
                            action_endpoint.clone(),
                            load_generation,
                        )
                    })
                    .child(
                        div()
                            .id(format!("file-editor-tab-title-{index}"))
                            .flex_1()
                            .min_w_0()
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .text_ellipsis()
                            .tooltip(move |window, cx| {
                                Tooltip::new(tooltip_title.clone()).build(window, cx)
                            })
                            .child(display_title),
                    )
                    .child(
                        icon_button(
                            format!("file-editor-close-{index}"),
                            IconName::Close,
                            close_label.clone(),
                        )
                        .tooltip(close_label)
                        .on_click(cx.listener(
                            move |workspace, _: &ClickEvent, _, cx| {
                                // Closing is an independent action; the cancel button should not activate the closed tags without prior confirmation of saving.
                                cx.stop_propagation();
                                workspace.request_close(close_endpoint.clone(), cx);
                            },
                        )),
                    )
            })
            .collect::<Vec<_>>();

        let active = self.active_tab().map(|tab| {
            (
                tab.endpoint.clone(),
                tab.error.clone(),
                tab.session
                    .as_ref()
                    .map(|session| (session.phase(), session.is_truncated(), tab.is_readonly())),
                tab.loading,
                tab.dirty,
                tab.save_operation
                    .as_ref()
                    .is_some_and(|operation| operation.cancel_requested()),
            )
        });
        let mut content = div()
            .id("file-editor-workspace")
            .size_full()
            .flex()
            .flex_col()
            .overflow_hidden()
            .bg(theme.materials.shell)
            .text_color(theme.foreground);
        // When embedding the host, both the file context lines and the tags are rendered by the
        // host. The editor's own rendering should not output the toolbar again, otherwise, there
        // will be two save entries in the same frame, competing for space between the tags.
        if !self.embedded_navigation {
            content = content
                .child(self.render_toolbar(self.save_toolbar_state(), theme, cx))
                .child(
                    div()
                        .id("file-editor-tabs-scroll")
                        .h(px(38.))
                        .w_full()
                        .flex()
                        .items_center()
                        .gap_1()
                        .px_2()
                        .bg(theme.panel)
                        .overflow_x_scroll()
                        .track_scroll(&self.tabs_scroll_handle)
                        .children(tabs),
                );
        }

        // The queried text can be retained across different files. However, if no editor has been created yet, there are no valid targets to operate on, so the “Invalid Input” and “Replace” buttons will not be displayed.
        if self.search_visible() && self.active_tab().is_some_and(|tab| tab.editor.is_some()) {
            content = content.child(self.render_search_bar(theme, cx));
        }

        if let Some((endpoint, error, session_state, _loading, _dirty, _cancel_requested)) = active
        {
            let has_recovery_banner = session_state.is_some_and(|(phase, _, _)| {
                matches!(phase, EditorPhase::Conflict | EditorPhase::OutcomeUnknown)
            });
            if let Some(message) = error.filter(|_| !has_recovery_banner) {
                content = content.child(self.render_error_banner(
                    endpoint.clone(),
                    message,
                    session_state.is_none(),
                    theme,
                    cx,
                ));
            }
            if let Some((phase, truncated, readonly)) = session_state {
                if truncated {
                    content = content.child(
                        div()
                            .w_full()
                            .px_3()
                            .py_2()
                            .bg(theme.panel)
                            .text_color(theme.muted)
                            .child(crate::locale::text(
                                "文件超过 10 MiB，当前内容不完整且只读；请通过外部文件工具处理完整文件。",
                                "The file exceeds 10 MiB. This incomplete view is read-only; use a file tool to handle the full file.",
                            )),
                    );
                } else if readonly {
                    content = content.child(
                        div()
                            .w_full()
                            .px_3()
                            .py_2()
                            .bg(theme.panel)
                            .text_color(theme.muted)
                            .child(crate::locale::text(
                                "当前文件以只读方式打开；仍可选择和复制内容。",
                                "This file is open read-only. You can still select and copy its contents.",
                            )),
                    );
                }
                if phase == EditorPhase::Conflict {
                    content = content.child(self.render_conflict_banner(endpoint, theme, cx));
                } else if phase == EditorPhase::OutcomeUnknown {
                    content = content.child(self.render_unknown_result_banner(endpoint, theme, cx));
                }
            }
        }

        content = content.child(self.render_editor_body(theme, cx));
        if let Some(status) = self.status() {
            content = content.child(
                div()
                    .w_full()
                    .h(px(28.))
                    .px(theme.metrics.panel_padding)
                    .flex()
                    .items_center()
                    .bg(theme.panel)
                    .text_size(theme.text_xs)
                    .text_color(theme.muted)
                    .child(status.to_owned()),
            );
        }
        content
    }
}

#[cfg(test)]
#[path = "../../../tests/unit/editor_tab_labels.rs"]
mod tab_label_tests;

/// In the next frame after the layout is completed, the actual tag width is detected. A request for sub-item revelation is only sent when there are changes to the selected items or when the viewport becomes narrower.
///
/// @author kongweiguang
fn schedule_active_tab_reveal_probe(
    window: &mut Window,
    workspace_entity: Entity<FileEditorWorkspace>,
    scroll_handle: ScrollHandle,
) {
    window.on_next_frame(move |window, app| {
        let viewport_width = scroll_handle.bounds().size.width.as_f32();
        if viewport_width <= 0.0 {
            return;
        }

        let mut width_changed = false;
        workspace_entity.update(app, |workspace, cx| {
            let previous_width = workspace.last_tabs_viewport_width;
            let width_shrank = previous_width.is_some_and(|previous| viewport_width < previous);
            let viewport_changed =
                previous_width.is_some_and(|previous| (viewport_width - previous).abs() > 0.25);
            if previous_width.is_none() || viewport_changed {
                workspace.last_tabs_viewport_width = Some(viewport_width);
            }

            let active_endpoint = workspace.active_endpoint.clone();
            let active_index = active_endpoint.as_ref().and_then(|endpoint| {
                workspace
                    .tabs
                    .iter()
                    .position(|tab| &tab.endpoint == endpoint)
            });
            let active = active_endpoint.zip(active_index);
            let Some((endpoint, index)) = active else {
                workspace.last_tabs_auto_revealed = None;
                width_changed = viewport_changed;
                return;
            };

            let active_changed = workspace.last_tabs_auto_revealed.as_ref().is_none_or(
                |(previous_endpoint, previous_index)| {
                    previous_endpoint != &endpoint || *previous_index != index
                },
            );
            if (active_changed || width_shrank) && !tab_is_fully_visible(&scroll_handle, index) {
                scroll_handle.scroll_to_item(index);
                cx.notify();
            }
            workspace.last_tabs_auto_revealed = Some((endpoint, index));
            width_changed = viewport_changed;
        });

        if width_changed {
            schedule_active_tab_reveal_probe(window, workspace_entity, scroll_handle);
        }
    });
}

/// Ensure that the active label is completely within the viewport, based on the content offset specified by GPUI. This prevents changes in the user’s scrolling position when the label is already visible.
///
/// @author kongweiguang
fn tab_is_fully_visible(scroll_handle: &ScrollHandle, index: usize) -> bool {
    let viewport = scroll_handle.bounds();
    let offset = scroll_handle.offset().x;
    scroll_handle.bounds_for_item(index).is_some_and(|tab| {
        tab.left() + offset >= viewport.left() && tab.right() + offset <= viewport.right()
    })
}

impl FileEditorWorkspace {
    /// The availability of the save button, its description, and its status in transit can only be
    /// determined once from the active document session. The host shares this snapshot between the
    /// context row and the independent editing page, to avoid different saving semantics for the
    /// same document at two different entry points.
    ///
    /// @author kongweiguang
    fn save_toolbar_state(&self) -> SaveToolbarState {
        let active = self.active_tab().map(|tab| {
            (
                tab.session
                    .as_ref()
                    .map(|session| (session.phase(), session.is_truncated(), tab.is_readonly())),
                tab.loading,
                tab.dirty,
                tab.save_operation
                    .as_ref()
                    .is_some_and(|operation| operation.cancel_requested()),
            )
        });
        let can_save = active.as_ref().is_some_and(|(session, loading, dirty, _)| {
            *dirty
                && !*loading
                && session.is_some_and(|(phase, _, readonly)| {
                    !readonly
                        && phase != EditorPhase::Saving
                        && phase != EditorPhase::Conflict
                        && phase != EditorPhase::OutcomeUnknown
                })
        });
        let save_label = active
            .as_ref()
            .and_then(|(session, _, _, _)| *session)
            .map(|(phase, _, _)| match phase {
                EditorPhase::Saving => crate::locale::text("保存中…", "Saving…").to_string(),
                EditorPhase::Conflict => {
                    crate::locale::text("保存冲突", "Save conflict").to_string()
                }
                EditorPhase::OutcomeUnknown => {
                    crate::locale::text("结果待确认", "Result unknown").to_string()
                }
                EditorPhase::Failed => crate::locale::text("重试保存", "Retry save").to_string(),
                EditorPhase::Ready => crate::locale::text("保存", "Save").to_string(),
            })
            .unwrap_or_else(|| crate::locale::text("保存", "Save").to_string());
        let saving = active
            .as_ref()
            .and_then(|(session, _, _, _)| *session)
            .is_some_and(|(phase, _, _)| phase == EditorPhase::Saving);
        let reading = active.as_ref().is_some_and(|(_, loading, _, _)| *loading);
        let cancel_requested = active
            .as_ref()
            .is_some_and(|(_, _, _, requested)| *requested);
        let endpoint = self.active_tab().map(|tab| tab.endpoint.clone());

        SaveToolbarState {
            label: save_label,
            can_save,
            saving,
            reading,
            cancel_requested,
            endpoint,
        }
    }

    /// The host needs to draw the file context lines above the document tag, but the saved
    /// semantics still belong to the editor. In embedding mode, the host calls this entry to reuse
    /// a unique toolbar, so the editor no longer has to redraw it itself.
    ///
    /// @author kongweiguang
    pub(crate) fn render_context_toolbar(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = ThemeTokens::current(window, cx);
        self.render_toolbar(self.save_toolbar_state(), theme, cx)
            .into_any_element()
    }

    /// When the directory activity and document tags still exist, a line of text with the same
    /// specifications as the editor toolbar is used to display the host and directory. This setting
    /// does not affect the directory; therefore, only path descriptions are retained. Using the
    /// same height ensures that the tags do not jump when switching between directories and
    /// documents.
    ///
    /// @author kongweiguang
    pub(crate) fn render_directory_context(
        &self,
        endpoint: &FileEndpoint,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = ThemeTokens::current(window, cx);
        let target = self.target_names.display(endpoint);
        let path_label = editor_visible_context_label(endpoint, &target.compact);
        let tooltip_label = endpoint_target_label(endpoint, &self.target_names);
        div()
            .id("file-editor-directory-context")
            .debug_selector(|| "host-file-directory-context".into())
            .w_full()
            .h(theme.metrics.toolbar_height)
            .px_3()
            .flex()
            .items_center()
            .gap_2()
            .bg(theme.materials.chrome)
            .child(
                div()
                    .id("file-editor-directory-path-label")
                    .flex_1()
                    .min_w_0()
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .text_ellipsis()
                    .text_size(theme.text_xs)
                    .text_color(theme.muted)
                    .aria_label(tooltip_label.clone())
                    .tooltip(move |window, cx| {
                        Tooltip::new(tooltip_label.clone()).build(window, cx)
                    })
                    .child(path_label),
            )
            .into_any_element()
    }

    /// The top section uses Chrome-based materials, and the path can be reduced accordingly. The button for accepting the positioning is properly placed, without any additional steps required.
    ///
    /// @author kongweiguang
    fn render_toolbar(
        &mut self,
        save: SaveToolbarState,
        theme: ThemeTokens,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let SaveToolbarState {
            label: save_label,
            can_save,
            saving,
            reading,
            cancel_requested,
            endpoint: save_endpoint,
        } = save;
        let save_button = if saving {
            if let Some(endpoint) = save_endpoint {
                Button::new("file-editor-cancel-save")
                    .compact()
                    .flex_shrink_0()
                    .label(if cancel_requested {
                        crate::locale::text("等待保存结果…", "Waiting for save result…")
                    } else {
                        crate::locale::text("取消保存", "Cancel save")
                    })
                    .disabled(cancel_requested)
                    .on_click(cx.listener(move |workspace, _: &ClickEvent, _, cx| {
                        workspace.request_save_cancellation(&endpoint, cx);
                    }))
            } else {
                Button::new("file-editor-save")
                    .compact()
                    .primary()
                    .flex_shrink_0()
                    .label(save_label)
                    .disabled(true)
            }
        } else if reading {
            // The reading process continues to use the same toolbar operations. During reloading, no additional prompt lines are inserted, thereby avoiding interference with the existing text.
            Button::new("file-editor-cancel-load")
                .debug_selector(|| "file-editor-cancel-load".into())
                .compact()
                .flex_shrink_0()
                .icon(IconName::Close)
                .label(crate::locale::text("取消读取", "Cancel read"))
                .disabled(save_endpoint.is_none())
                .tooltip(crate::locale::text(
                    "正在读取；取消会保留当前正文。",
                    "Reading the file. Cancelling keeps the current contents.",
                ))
                .on_click(cx.listener(move |workspace, _: &ClickEvent, _, cx| {
                    if let Some(endpoint) = save_endpoint.as_ref() {
                        workspace.cancel_load(endpoint.clone(), cx);
                    }
                }))
        } else {
            Button::new("file-editor-save")
                .debug_selector(|| "rr-file-editor-save".to_owned())
                .compact()
                .primary()
                .flex_shrink_0()
                .label(save_label)
                .disabled(!can_save)
                .on_click(cx.listener(|workspace, _: &ClickEvent, _, cx| {
                    workspace.save_active(SaveResolution::CompareRevision, false, false, cx);
                }))
        };
        let (path_label, target_accessibility_label) = self
            .active_tab()
            .map(|tab| {
                let compact_target_label = self.target_names.display(&tab.endpoint).compact;
                (
                    editor_visible_context_label(&tab.endpoint, &compact_target_label),
                    endpoint_target_label(&tab.endpoint, &self.target_names),
                )
            })
            .unwrap_or_else(|| {
                let placeholder =
                    crate::locale::text("选择文件开始编辑", "Open a file to start editing")
                        .to_string();
                (placeholder.clone(), placeholder)
            });
        let tooltip_label = target_accessibility_label.clone();
        div()
            .w_full()
            .h(theme.metrics.toolbar_height)
            .px_3()
            .flex()
            .items_center()
            .gap_2()
            .bg(theme.materials.chrome)
            .child(
                div()
                    .id("file-editor-path-label")
                    .flex_1()
                    .min_w_0()
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .text_ellipsis()
                    .text_size(theme.text_xs)
                    .text_color(theme.muted)
                    .aria_label(target_accessibility_label)
                    .tooltip(move |window, cx| Tooltip::new(tooltip_label.clone()).build(window, cx))
                    .child(path_label),
            )
            .child(save_button)
            .when(saving && cancel_requested, |toolbar| {
                toolbar.child(
                    div()
                        .text_size(theme.text_xs)
                        .text_color(theme.muted)
                        .child(crate::locale::text(
                            "取消请求已发送；系统仍等待文件操作的真实结果。",
                            "Cancellation was requested; the app is waiting for the file operation's actual result.",
                        )),
                )
            })
    }

    /// The search bar allows for narrow-column formatting, with universal navigation icons that match those used in terminal searches. Options for replacement and search remain available, but only those that are semantically distinct should be used.
    fn render_search_bar(
        &mut self,
        theme: ThemeTokens,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let replace_disabled = !self.can_replace_match();
        let match_count = self
            .search_results
            .as_ref()
            .map_or(0, |results| results.total_matches());
        let has_matches = match_count > 0;
        let search_busy = self.search_activity != super::search::SearchActivity::Idle;
        let options = self.search_options;
        let replace_visible = self.replace_visible();
        let has_query = !self.search_query.is_empty();
        let search_has_error = self.search_error.is_some();
        let search_feedback_accessible_label = if self.search_activity
            == super::search::SearchActivity::Idle
            && has_query
            && has_matches
            && !search_has_error
        {
            let current = self.search_match_index.map_or(0, |index| index + 1);
            Some(crate::locale::text(
                format!("第 {current} 个，共 {match_count} 个匹配"),
                format!("Match {current} of {match_count}"),
            ))
        } else {
            None
        };
        let search_feedback = match self.search_activity {
            super::search::SearchActivity::Scanning => {
                Some(crate::locale::text("正在搜索…", "Searching…"))
            }
            super::search::SearchActivity::Locating => {
                Some(crate::locale::text("正在定位匹配…", "Locating match…"))
            }
            super::search::SearchActivity::Replacing => Some(crate::locale::text(
                "正在准备替换…",
                "Preparing replacement…",
            )),
            super::search::SearchActivity::Idle => {
                if let Some(error) = self.search_error.as_deref() {
                    Some(crate::locale::text(
                        format!("正则表达式无效：{error}"),
                        format!("Invalid regular expression: {error}"),
                    ))
                } else if has_query && !has_matches {
                    Some(crate::locale::text("未找到匹配", "No matches"))
                } else if has_query {
                    let current = self.search_match_index.map_or(0, |index| index + 1);
                    Some(crate::locale::text(
                        format!("{current}/{match_count}"),
                        format!("{current}/{match_count}"),
                    ))
                } else {
                    None
                }
            }
        };
        let replace_row = if replace_visible {
            Some(
                div()
                    .w_full()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap_1()
                    .child(Input::new(self.replace_input()).flex_1().min_w(px(96.)))
                    .child(
                        Button::new("file-editor-replace-current")
                            .compact()
                            .flex_shrink_0()
                            .label(crate::locale::text("替换", "Replace"))
                            .accessibility_label(crate::locale::text(
                                "替换当前匹配",
                                "Replace current match",
                            ))
                            .tooltip(crate::locale::text(
                                "替换当前匹配项",
                                "Replace the current match",
                            ))
                            .disabled(replace_disabled)
                            .on_click(cx.listener(|workspace, _: &ClickEvent, window, cx| {
                                let replacement = workspace
                                    .replace_input()
                                    .update(cx, |state, _| state.value().to_string());
                                workspace.replace_current(replacement, window, cx);
                            })),
                    )
                    .child(
                        Button::new("file-editor-replace-all")
                            .compact()
                            .flex_shrink_0()
                            .label(crate::locale::text("全部替换", "Replace all"))
                            .accessibility_label(crate::locale::text(
                                "替换全部匹配",
                                "Replace all matches",
                            ))
                            .tooltip(crate::locale::text("替换全部匹配项", "Replace every match"))
                            .disabled(replace_disabled)
                            .on_click(cx.listener(|workspace, _: &ClickEvent, window, cx| {
                                let replacement = workspace
                                    .replace_input()
                                    .update(cx, |state, _| state.value().to_string());
                                workspace.replace_all(replacement, window, cx);
                            })),
                    ),
            )
        } else {
            None
        };
        div()
            .w_full()
            .px_3()
            .py_1()
            .flex()
            .flex_col()
            .gap_1()
            .bg(theme.materials.chrome)
            .child(
                div()
                    .w_full()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap_1()
                    .child(Input::new(self.find_input()).flex_1().min_w(px(96.)))
                    .child(
                        icon_button(
                            "file-editor-previous-match",
                            IconName::ArrowUp,
                            crate::locale::text("上一个匹配", "Previous match"),
                        )
                        .tooltip(crate::locale::text("上一个匹配", "Previous match"))
                        .disabled(!has_matches || search_busy)
                        .on_click(cx.listener(
                            |workspace, _: &ClickEvent, _, cx| {
                                workspace.move_search(false, cx);
                            },
                        )),
                    )
                    .child(
                        icon_button(
                            "file-editor-next-match",
                            IconName::ArrowDown,
                            crate::locale::text("下一个匹配", "Next match"),
                        )
                        .tooltip(crate::locale::text("下一个匹配", "Next match"))
                        .disabled(!has_matches || search_busy)
                        .on_click(cx.listener(
                            |workspace, _: &ClickEvent, _, cx| {
                                workspace.move_search(true, cx);
                            },
                        )),
                    )
                    .child(
                        icon_button(
                            "file-editor-close-search",
                            IconName::Close,
                            crate::locale::text("关闭查找", "Close find"),
                        )
                        .tooltip(crate::locale::text("关闭查找", "Close find"))
                        .on_click(cx.listener(
                            |workspace, _: &ClickEvent, _, cx| {
                                workspace.close_search(cx);
                            },
                        )),
                    )
                    .child(
                        Button::new("file-editor-search-match-case")
                            .compact()
                            .flex_shrink_0()
                            .label(crate::locale::text("Aa", "Aa"))
                            .accessibility_label(crate::locale::text("区分大小写", "Match case"))
                            .selected(options.match_case)
                            .tooltip(crate::locale::text("区分大小写", "Match case"))
                            .on_click(cx.listener(|workspace, _: &ClickEvent, _, cx| {
                                workspace.toggle_search_option(EditorSearchOption::MatchCase, cx);
                            })),
                    )
                    .child(
                        Button::new("file-editor-search-whole-word")
                            .compact()
                            .flex_shrink_0()
                            .label(crate::locale::text("词", "Word"))
                            .accessibility_label(crate::locale::text(
                                "匹配完整单词",
                                "Match whole word",
                            ))
                            .selected(options.whole_word)
                            .tooltip(crate::locale::text("匹配完整单词", "Match whole word"))
                            .on_click(cx.listener(|workspace, _: &ClickEvent, _, cx| {
                                workspace.toggle_search_option(EditorSearchOption::WholeWord, cx);
                            })),
                    )
                    .child(
                        Button::new("file-editor-search-regex")
                            .compact()
                            .flex_shrink_0()
                            .label(".*")
                            .accessibility_label(crate::locale::text(
                                "使用正则表达式",
                                "Use regular expressions",
                            ))
                            .selected(options.regex)
                            .tooltip(crate::locale::text(
                                "使用正则表达式",
                                "Use regular expressions",
                            ))
                            .on_click(cx.listener(|workspace, _: &ClickEvent, _, cx| {
                                workspace.toggle_search_option(EditorSearchOption::Regex, cx);
                            })),
                    )
                    .when_some(search_feedback, |row, feedback| {
                        row.child(
                            div()
                                .id("file-editor-search-feedback")
                                .role(gpui_kit::Role::Status)
                                .when_some(search_feedback_accessible_label, |status, label| {
                                    status.aria_label(label)
                                })
                                .px_1()
                                .flex_shrink_0()
                                .text_xs()
                                .text_color(if search_has_error {
                                    theme.error
                                } else {
                                    theme.muted
                                })
                                .child(feedback),
                        )
                    }),
            )
            .when_some(replace_row, |panel, row| panel.child(row))
            .on_key_down(cx.listener(|workspace, event, window, cx| {
                workspace.handle_key_down(event, window, cx);
            }))
    }

    /// Errors, conflicts, and unknown preservation results all use the same multi-line recovery banner design, ensuring that the operation interfaces remain accessible even in narrow panels.
    ///
    /// @author kongweiguang
    fn render_notice_banner(
        message: impl IntoElement,
        theme: ThemeTokens,
        actions: Vec<Button>,
    ) -> impl IntoElement {
        div()
            .w_full()
            .px(theme.metrics.panel_padding)
            .py(theme.metrics.gap)
            .flex()
            .flex_col()
            .items_start()
            .flex_shrink_0()
            .gap(theme.metrics.gap)
            .bg(theme.panel)
            .text_color(theme.error)
            .child(div().w_full().min_w_0().child(message))
            .child(
                div()
                    .w_full()
                    .flex()
                    .flex_wrap()
                    .gap(theme.metrics.gap)
                    .children(actions),
            )
    }

    /// The error message and operation buttons should be arranged in a way that allows for easy access to the retry/close button on narrow panels. This prevents long paths from blocking the recovery button.
    fn render_error_banner(
        &mut self,
        endpoint: FileEndpoint,
        message: String,
        can_retry: bool,
        theme: ThemeTokens,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let mut actions = Vec::with_capacity(2);
        if can_retry {
            let retry_endpoint = endpoint.clone();
            actions.push(
                Button::new("file-editor-retry-open")
                    .compact()
                    .flex_shrink_0()
                    .label(crate::locale::text("重试", "Retry"))
                    .on_click(cx.listener(move |workspace, _: &ClickEvent, _, cx| {
                        workspace.open_file(retry_endpoint.clone(), cx);
                    })),
            );
        }
        actions.push(
            Button::new("file-editor-close-failed")
                .compact()
                .flex_shrink_0()
                .label(crate::locale::text("关闭文件", "Close file"))
                .on_click(cx.listener(move |workspace, _: &ClickEvent, _, cx| {
                    workspace.request_close(endpoint.clone(), cx);
                })),
        );
        Self::render_notice_banner(message, theme, actions)
    }

    /// The conflict-related operations are separated into separate buttons, ensuring that both reloading and secondary confirmation processes can be performed within the narrow panel. The positioning mechanism still uses the real-time processor for accurate positioning.
    ///
    /// @author kongweiguang
    fn render_conflict_banner(
        &mut self,
        endpoint: FileEndpoint,
        theme: ThemeTokens,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let reload_endpoint = endpoint.clone();
        Self::render_notice_banner(
            crate::locale::text(
                "远端文件已变化；先重载远端版本，或确认覆盖远端内容。",
                "The remote file changed. Reload the latest version or explicitly confirm an overwrite.",
            ),
            theme,
            vec![
                Button::new("file-editor-reload-conflict")
                    .debug_selector(|| "rr-file-editor-reload-conflict".to_owned())
                    .compact()
                    .flex_shrink_0()
                    .label(crate::locale::text("重载远端", "Reload remote"))
                    .on_click(cx.listener(move |workspace, _: &ClickEvent, _, cx| {
                        workspace.request_reload(reload_endpoint.clone(), cx);
                    })),
                Button::new("file-editor-overwrite-conflict")
                    .compact()
                    .flex_shrink_0()
                    .label(crate::locale::text("确认覆盖…", "Confirm overwrite…"))
                    .on_click(cx.listener(move |workspace, _: &ClickEvent, _, cx| {
                        workspace.request_overwrite(endpoint.clone(), cx);
                    })),
            ],
        )
    }

    /// Unknown submissions only provide explicit read-back entries and corresponding instructions. This helps prevent situations where narrow panels hide important recovery operations or lead to unnecessary duplicate writes.
    fn render_unknown_result_banner(
        &mut self,
        endpoint: FileEndpoint,
        theme: ThemeTokens,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        Self::render_notice_banner(
            crate::locale::text(
                "保存结果尚未确认；重新读取可确认文件当前内容，期间不会自动重试保存。",
                "The save result is unconfirmed. Reload the file to check its current contents; saving will not be retried automatically.",
            ),
            theme,
            vec![
                Button::new("file-editor-readback-unknown-save")
                    .compact()
                    .flex_shrink_0()
                    .label(crate::locale::text("重新读取文件…", "Reload file…"))
                    .on_click(cx.listener(move |workspace, _: &ClickEvent, _, cx| {
                        workspace.request_reload(endpoint.clone(), cx);
                    })),
            ],
        )
    }

    /// During the confirmation period, the text is read-only and serves as the root focus before
    /// mounting. It does not change file permissions or the ability to edit after cancellation. The
    /// background color of the code is the same as that of the Kit line number slots, ensuring
    /// stable contrast between active lines and those that are hidden during horizontal scrolling.
    ///
    /// @author kongweiguang
    fn render_editor_body(&mut self, theme: ThemeTokens, cx: &mut Context<Self>) -> AnyElement {
        let Some(tab) = self.active_tab() else {
            return div()
                .id("file-editor-empty")
                .flex_1()
                .w_full()
                .flex()
                .items_center()
                .justify_center()
                .text_color(theme.muted)
                .child(crate::locale::text(
                    "在文件面板中打开一个文本文件",
                    "Open a text file from the file panel.",
                ))
                .into_any_element();
        };
        if let Some(editor) = &tab.editor {
            let readonly = self.confirmation().is_some() || tab.loading || tab.is_readonly();
            let endpoint = tab.endpoint.clone();
            let endpoint_for_key = endpoint.clone();
            let editor_focus = editor.read(cx).focus_handle(cx);
            let can_edit = !readonly
                && tab.session.as_ref().is_some_and(|session| {
                    !matches!(
                        session.phase(),
                        EditorPhase::Conflict | EditorPhase::OutcomeUnknown
                    )
                });
            let can_save = can_edit
                && tab.dirty
                && tab.session.as_ref().is_some_and(|session| {
                    matches!(session.phase(), EditorPhase::Ready | EditorPhase::Failed)
                });
            let workspace = cx.entity().clone();
            let pane = div()
                .id("file-editor-pane")
                .debug_selector(|| "file-editor-document".into())
                .flex_1()
                .w_full()
                .min_h_0()
                .flex()
                .flex_col()
                .bg(theme.code_surface())
                .on_key_down(cx.listener(move |workspace, event, window, cx| {
                    workspace.handle_key_down(event, window, cx);
                }))
                .child(
                    Editor::new(editor)
                        .h_full()
                        .w_full()
                        .text_size(theme.text_body)
                        .appearance(false)
                        .bordered(false)
                        .readonly(readonly)
                        .aria_label(crate::locale::text(
                            format!("编辑文件 {}", endpoint_title(&endpoint_for_key)),
                            format!("Edit file {}", endpoint_title(&endpoint_for_key)),
                        )),
                );
            return pane
                .context_menu(move |menu, _, _| {
                    editor_context_menu(
                        menu,
                        theme,
                        editor_focus.clone(),
                        workspace.clone(),
                        can_edit,
                        can_save,
                    )
                })
                .into_any_element();
        }

        let message = if tab.loading {
            crate::locale::text("正在读取文件…", "Reading file…").to_string()
        } else {
            crate::locale::text("无法打开文件", "Could not open file").to_string()
        };
        div()
            .id("file-editor-loading")
            .flex_1()
            .w_full()
            .flex()
            .items_center()
            .justify_center()
            .text_color(theme.muted)
            .child(message)
            .into_any_element()
    }
}
