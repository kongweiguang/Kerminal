//! Native node layout, interaction projection and collection pagination routing.
//!
//! @author kongweiguang

use super::{
    collections::NativeCollection,
    inputs::{FieldControl, SelectSource},
    renderer::{
        CollectionEvent, CollectionQuery, NativeCollectionConfig, NativeRenderer, OpenStatus,
        collection_cache_key,
    },
    runtime::RuntimeRequest,
    state::{BindingPath, PageTicket},
};
use gpui_kit::{
    AnyElement, AppContext as _, Bounds, Context, IntoElement, PathPromptOptions, Pixels, Role,
    Styled, Window,
    assets::IconName,
    base::{Disableable as _, StyledExt as _},
    black, canvas,
    component::{
        ActiveTheme as _, Icon, Sizable as _,
        button::{Button as KitButton, ButtonVariants as _},
        checkbox::Checkbox as KitCheckbox,
        clipboard::Clipboard as KitClipboard,
        group_box::{GroupBox, GroupBoxVariants as _},
        input::{Editor, Input, InputContentType, Textarea},
        menu::{DropdownMenu as _, PopupMenuItem},
        progress::Progress as KitProgress,
        resizable::{ResizableState, h_resizable, resizable_panel},
        scroll::ScrollableElement as _,
        switch::Switch as KitSwitch,
        tab::{Tab, TabBar},
        tooltip::Tooltip,
    },
    container_query, div, fill, point,
    prelude::*,
    px, rems, size, white,
};
use kerminal_application::external_contributions::PreparedPlugin;
use kerminal_plugin_protocol::{
    native::{
        Appearance, ButtonVariant, Gap, NativeNode, NativeNodeKind, PickerMode, QR_QUIET_ZONE,
        Tone, validate_qr_matrix,
    },
    runtime::ViewFetchResult,
};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    time::{Duration, Instant},
};

impl NativeRenderer {
    /// Fixed-node entities share their lifetime with static views; collection events only convey business intent.
    pub(super) fn prepare_collections(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let root = self.projection.view().root.clone();
        self.prepare_node_collections(&root, "root".into(), window, cx);
    }

    /// RPC uses raw node IDs; inline collections may use static tree paths as local entity keys.
    fn prepare_node_collections(
        &mut self,
        node: &NativeNode,
        path: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        use NativeNodeKind::*;
        match &node.kind {
            Split { children, .. } => {
                self.split_states
                    .insert(path.clone(), cx.new(|_| ResizableState::default()));
                for (index, child) in children.iter().enumerate() {
                    self.prepare_node_collections(child, format!("{path}.{index}"), window, cx);
                }
            }
            Stack { children, .. }
            | Row { children, .. }
            | Section { children, .. }
            | Toolbar { children, .. } => {
                for (index, child) in children.iter().enumerate() {
                    self.prepare_node_collections(child, format!("{path}.{index}"), window, cx);
                }
            }
            Scroll { child, .. } => {
                self.prepare_node_collections(child, format!("{path}.0"), window, cx)
            }
            Tabs { tabs, .. } => {
                for (index, tab) in tabs.iter().enumerate() {
                    self.prepare_node_collections(
                        &tab.content,
                        format!("{path}.{index}"),
                        window,
                        cx,
                    );
                }
            }
            List { .. } if has_appearance(node, Appearance::FlatCopyList) => {}
            List { .. } | Table { .. } | Tree { .. } => {
                let key = node.id.clone().unwrap_or(path);
                let translations = self
                    .prepared
                    .localizations
                    .get(&self.locale)
                    .cloned()
                    .or_else(|| self.prepared.localizations.get("en").cloned())
                    .unwrap_or_default();
                let config = NativeCollectionConfig {
                    node_key: key.clone(),
                    node: node.clone(),
                    data: self.projection.state().data().clone(),
                    translations,
                };
                let collection = cx.new(|cx| NativeCollection::new(config, window, cx));
                let subscription =
                    cx.subscribe(&collection, |renderer, _, event: &CollectionEvent, cx| {
                        renderer.collection_event(event.clone(), cx)
                    });
                self.subscriptions.push(subscription);
                self.collections.insert(key, collection);
            }
            _ => {}
        }
    }

    /// Inline collections update from the same draft snapshot, so paginated collections never lose scrolling or already displayed rows because of it.
    pub(super) fn sync_collections(&mut self, cx: &mut Context<Self>) {
        let data = self.projection.state().data().clone();
        for collection in self.collections.values() {
            collection.update(cx, |collection, cx| collection.apply_data(data.clone(), cx));
        }
    }

    /// Merges visible ranges and lets ViewState deduplicate, avoiding layout repaints issuing duplicate pagination RPCs.
    fn collection_event(&mut self, event: CollectionEvent, cx: &mut Context<Self>) {
        match event {
            CollectionEvent::Visible { node, range, query } => {
                self.queue_collection(node, range, query, cx)
            }
            CollectionEvent::Sort { node, sort } => self.queue_collection(
                node,
                0..40,
                CollectionQuery {
                    parent_key: None,
                    sort: Some(sort),
                },
                cx,
            ),
            CollectionEvent::Toggle { .. } => {}
            CollectionEvent::Activate {
                node,
                action,
                item_key,
            } => self.action(node, action, Some(item_key), cx),
        }
    }

    /// Query keys include parent node and ordering; the actual RPC always carries the raw node ID declared by the protocol.
    fn queue_collection(
        &mut self,
        node: String,
        range: std::ops::Range<usize>,
        query: CollectionQuery,
        cx: &mut Context<Self>,
    ) {
        let key = collection_cache_key(&node, &query);
        if self.projection.state_mut().queue_page(&key, range).is_err() {
            return;
        }
        self.collection_queries.insert(key.clone(), (node, query));
        self.flush_collection(&key, cx);
    }

    /// First-screen requests are enqueued while the view is open; sent together once the open receipt arrives, so the first frame request is never lost.
    pub(super) fn flush_collections(&mut self, cx: &mut Context<Self>) {
        let keys = self.collection_queries.keys().cloned().collect::<Vec<_>>();
        for key in keys {
            self.flush_collection(&key, cx);
        }
    }

    /// RPCs pin the instance and process generation at issuance; late replies must not overwrite collections reopened afterwards.
    fn flush_collection(&mut self, key: &str, cx: &mut Context<Self>) {
        if !matches!(self.status, OpenStatus::Ready) {
            return;
        }
        let Some((node, query)) = self.collection_queries.get(key).cloned() else {
            return;
        };
        let Ok(tickets) = self.projection.state_mut().take_page_requests(key) else {
            return;
        };
        for ticket in tickets {
            let range = ticket.range();
            let request = RuntimeRequest {
                identity: self.identity.clone(),
                process_generation: self.process_generation,
                method: "view.fetch".into(),
                params: json!({"node":node,"range":[range.start,range.end],"parent_key":query.parent_key,"sort":query.sort}),
                deadline: Instant::now() + Duration::from_secs(30),
                cancellation: self.operation_cancellation.child_token(),
            };
            let runtime = self.runtime.clone();
            let executor = self.executor.clone();
            let expected = self.process_generation;
            let node = node.clone();
            let query = query.clone();
            cx.spawn(async move |this, cx| {
                let result = executor
                    .run_cancellable(request.cancellation.clone(), move |token| async move {
                        runtime
                            .request(RuntimeRequest {
                                cancellation: token,
                                ..request
                            })
                            .await
                    })
                    .await;
                let _ = this.update(cx, |renderer, cx| {
                    renderer.finish_collection(node, query, ticket, expected, result, cx)
                });
            })
            .detach();
        }
    }

    /// Display rows are replaced only once the current range has fully arrived; errors keep the old page and expose a retry entry.
    fn finish_collection(
        &mut self,
        node: String,
        query: CollectionQuery,
        ticket: PageTicket,
        expected: Option<u64>,
        result: kerminal_application::AppResult<super::runtime::RuntimeReply>,
        cx: &mut Context<Self>,
    ) {
        if self.process_generation != expected {
            return;
        }
        let result = result.and_then(|reply| {
            if Some(reply.process_generation) != expected {
                return Err(kerminal_application::AppError::conflict(
                    "插件进程代次已改变",
                ));
            }
            let page: ViewFetchResult = serde_json::from_value(reply.value)
                .map_err(|_| kerminal_application::AppError::invalid("插件分页返回无效"))?;
            let total = usize::try_from(page.total)
                .map_err(|_| kerminal_application::AppError::invalid("插件分页总数无效"))?;
            Ok((total, page.rows))
        });
        match result {
            Ok((total, rows)) => {
                if self
                    .projection
                    .state_mut()
                    .finish_page(&ticket, total, rows)
                    .is_err()
                {
                    return;
                }
                let rows = self.projection.state().page_rows(ticket.node()).to_vec();
                if let Some(total) = self.projection.state().page_total(ticket.node())
                    && let Some(collection) = self.collections.get(&node)
                {
                    collection.update(cx, |collection, cx| {
                        collection.apply_page(&query, &rows, total, cx)
                    });
                }
            }
            Err(error) => {
                let _ = self.projection.state_mut().fail_page(&ticket);
                if let Some(collection) = self.collections.get(&node) {
                    collection.update(cx, |collection, cx| {
                        collection.apply_error(error.public_message(), cx)
                    });
                }
            }
        }
    }

    /// Determines whether a node should currently participate in rendering; besides the explicit `visible` binding,
    /// a `Notice` whose text resolves to empty is also skipped, avoiding empty placeholder banners or extra spacing.
    ///
    /// @author kongweiguang
    pub(super) fn is_node_visible(&self, node: &NativeNode) -> bool {
        if !self.projection.is_visible(node) {
            return false;
        }
        if let NativeNodeKind::Notice { text, .. } = &node.kind
            && node.visible.is_none()
            && self.projection.text(text).trim().is_empty()
        {
            return false;
        }
        // Badges with empty text never render empty capsule placeholders, avoiding blank gray boxes when the plugin is not yet initialized or has no status label.
        if let NativeNodeKind::Badge { text, .. } = &node.kind
            && self.projection.text(text).trim().is_empty()
        {
            return false;
        }
        true
    }

    /// Node positions follow the frozen tree's indices, so conditional hiding never changes other controls' identity or drafts.
    /// Layout only uses the host theme and known styles; plugin text is never interpreted as HTML. Hidden nodes do not participate in visible-item layout ordering.
    ///
    /// The major branches are split into independent helper functions, both to keep single-function scope small and to avoid overly deep stack frames when recursively rendering nodes in debug mode.
    ///
    /// @author kongweiguang
    pub(super) fn render_node(
        &mut self,
        node: &NativeNode,
        path: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        if !self.is_node_visible(node) {
            return div().into_any_element();
        }
        use NativeNodeKind::*;
        match &node.kind {
            Split { children, .. } => self.render_split_node(children, &path, window, cx),
            Stack { children, .. }
            | Section { children, .. }
            | Row { children, .. }
            | Toolbar { children, .. } => {
                self.render_container_node(node, children, &path, window, cx)
            }
            Scroll { child, .. } => self.render_scroll_node(node, child, &path, window, cx),
            Tabs { tabs, .. } => self.render_tabs_node(tabs, &path, window, cx),
            Text { text, tone, .. } => {
                let theme = crate::theme::ThemeTokens::current(window, cx).for_workbench();
                let color = tone_foreground(tone.unwrap_or(Tone::Default), theme);
                apply_text_appearance(
                    div().min_w_0().text_color(color).whitespace_normal(),
                    node,
                    cx,
                )
                .child(self.projection.text(text))
                .into_any_element()
            }
            Badge { text, tone, .. } => self.render_badge_node(node, text, *tone, window, cx),
            Notice { text, tone, .. } => self.render_notice_node(node, text, *tone, window, cx),
            KeyValue {
                label,
                value,
                copyable,
                monospace,
                tone,
                ..
            } => self.render_key_value(
                &path,
                label,
                value,
                copyable.unwrap_or(false),
                monospace.unwrap_or(false),
                tone.unwrap_or(Tone::Default),
                window,
                cx,
            ),
            Markdown { text, .. } => super::markdown::render_markdown(
                format!("external-markdown-{path}"),
                self.projection.text(text),
            ),
            Icon { icon, .. } => match resolve_icon(&self.prepared, icon) {
                Some(icon) => icon.into_any_element(),
                None => div()
                    .text_color(cx.theme().danger)
                    .child(format!(
                        "{}: {icon}",
                        crate::locale::text("图标不可用", "Icon unavailable")
                    ))
                    .into_any_element(),
            },
            Code { .. } => self
                .code_blocks
                .get(&path)
                .map(|(state, _)| {
                    Editor::new(state)
                        .readonly(true)
                        .aria_label(crate::locale::text("代码", "Code"))
                        .w_full()
                        .h(px(160.))
                        .into_any_element()
                })
                .unwrap_or_else(|| {
                    div()
                        .text_color(cx.theme().danger)
                        .child(crate::locale::text(
                            "代码视图不可用",
                            "Code view unavailable",
                        ))
                        .into_any_element()
                }),
            Progress { value, max, .. } => self.render_progress_node(&path, value, *max),
            Qrcode { matrix, label, .. } => {
                self.render_qrcode_node(&path, matrix, label.as_deref(), window, cx)
            }
            Empty {
                title,
                icon,
                description,
                ..
            } => div()
                .flex()
                .flex_col()
                .gap_1()
                .when_some(
                    icon.as_deref()
                        .and_then(|name| resolve_icon(&self.prepared, name)),
                    |d, icon| d.child(icon),
                )
                .child(self.projection.text(title))
                .when_some(description.as_ref(), |d, text| {
                    d.child(self.projection.text(text))
                })
                .into_any_element(),
            Input { bind, label, .. }
            | Textarea { bind, label, .. }
            | Number { bind, label, .. }
            | Select { bind, label, .. }
            | Path { bind, label, .. }
            | Secret { bind, label, .. } => {
                self.render_field(&path, bind, label.as_deref(), node, window, cx)
            }
            Switch { bind, label, .. } | Checkbox { bind, label, .. } => self.render_toggle_node(
                &path,
                bind,
                label.as_deref(),
                matches!(&node.kind, Switch { .. }),
                window,
                cx,
            ),
            Button {
                action,
                label,
                icon,
                variant,
                busy,
                requires_text,
                ..
            } => self.render_button_node(
                node,
                &path,
                action,
                label.as_deref(),
                icon.as_deref(),
                *variant,
                busy.as_deref(),
                requires_text.as_deref(),
                cx,
            ),
            Menu { items, .. } => self.render_menu_node(&path, items, window, cx),
            List {
                key,
                title,
                subtitle,
                items,
                on_activate,
                selected_binding,
                copied_binding,
                row_action,
                ..
            } if has_appearance(node, Appearance::FlatCopyList) => self.render_flat_copy_list(
                &path,
                node.id.as_deref(),
                key,
                title,
                subtitle.as_deref(),
                items.as_deref(),
                on_activate.as_deref(),
                selected_binding.as_deref(),
                copied_binding.as_deref(),
                row_action.as_deref(),
                window,
                cx,
            ),
            List { .. } | Table { .. } | Tree { .. } => self
                .collections
                .get(node.id.as_deref().unwrap_or(&path))
                .map(|collection| {
                    div()
                        .min_h(px(120.))
                        .flex_1()
                        .child(collection.clone())
                        .into_any_element()
                })
                .unwrap_or_else(|| div().into_any_element()),
            Form { schema, bind, .. } => {
                self.render_form_node(&path, schema, bind.as_deref(), window, cx)
            }
        }
    }

    /// Renders split container children, keeping the existing ratio state handle.
    ///
    /// @author kongweiguang
    #[inline(never)]
    fn render_split_node(
        &mut self,
        children: &[NativeNode],
        path: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let mut group = h_resizable(format!("external-split-{path}"));
        if let Some(state) = self.split_states.get(path) {
            group = group.with_state(state);
        }
        for (index, child) in children.iter().enumerate() {
            let content = self.render_node(child, format!("{path}.{index}"), window, cx);
            group = group.child(
                resizable_panel().child(
                    div()
                        .size_full()
                        .min_w_0()
                        .min_h_0()
                        .flex()
                        .flex_col()
                        .overflow_hidden()
                        .child(content),
                ),
            );
        }
        group.into_any_element()
    }

    /// Renders stack, group, row or toolbar layout containers, isolating the stack frame of a single layout arm.
    ///
    /// @author kongweiguang
    #[inline(never)]
    fn render_container_node(
        &mut self,
        node: &NativeNode,
        children: &[NativeNode],
        path: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        use NativeNodeKind::*;
        let horizontal = matches!(&node.kind, Row { .. } | Toolbar { .. });
        let header = horizontal && has_appearance(node, Appearance::Header);
        let stretch_first =
            matches!(&node.kind, Row { .. }) && has_appearance(node, Appearance::StretchFirst);
        let between = matches!(&node.kind, Row { .. }) && has_appearance(node, Appearance::Between);
        let gap = match &node.kind {
            Stack { gap, .. } | Section { gap, .. } | Row { gap, .. } | Toolbar { gap, .. } => *gap,
            _ => None,
        };
        let align_bottom = stretch_first
            && children
                .iter()
                .find(|child| self.is_node_visible(child))
                .is_some_and(|child| self.node_has_field_label(child));
        // A group's appearance is decided by the node's own declaration, not by "whether a title was declared":
        // untitled groups must still render as cards, otherwise plugins could not group by spacing alone without occupying the title slot.
        let grouped =
            matches!(&node.kind, Section { .. }) && has_appearance(node, Appearance::Grouped);
        // If a vertical non-card container contains viewport-filling subtrees like Scroll/Split/virtual lists, it must pass down
        // `flex_1().min_h_0().overflow_hidden()`, preventing the outer `body` from clipping content directly and making scrolling impossible.
        let fills_viewport = !horizontal
            && !grouped
            && children
                .iter()
                .any(|child| self.is_node_visible(child) && self.node_fills_viewport(child));
        let mut box_ = div()
            .flex()
            .when(!horizontal, |d| d.flex_col())
            .when(fills_viewport, |d| d.flex_1().min_h_0().overflow_hidden())
            .when(horizontal && !align_bottom, |d| d.items_center())
            .when(horizontal && align_bottom, |d| d.items_end())
            .when(between, |d| d.justify_between())
            .when(header, |d| d.flex_wrap())
            .min_w_0()
            .w_full();
        box_ = match gap.unwrap_or(Gap::Md) {
            Gap::Sm => box_.gap_1(),
            Gap::Md => box_.gap_2(),
            Gap::Lg => box_.gap_4(),
        };
        let section_title = match &node.kind {
            Section { title, .. } => Some(self.projection.text(title)),
            _ => None,
        };
        if let Some(title) = section_title.as_ref().filter(|_| !grouped) {
            box_ = box_.child(div().font_medium().child(title.clone()));
        }
        let mut visible_index = 0;
        for (index, child) in children.iter().enumerate() {
            if !self.is_node_visible(child) {
                continue;
            }
            let content = self.render_node(child, format!("{path}.{index}"), window, cx);
            box_ = if stretch_first && visible_index == 0 {
                box_.child(div().flex_1().min_w_0().child(content))
            } else if stretch_first {
                box_.child(div().flex_shrink_0().child(content))
            } else if header && index == 0 {
                // The title takes remaining space first; narrow panels wrap actions onto a new line, avoiding clipping titles or buttons.
                box_.child(div().flex_1().min_w(rems(7.)).max_w_full().child(content))
            } else {
                box_.child(content)
            };
            visible_index += 1;
        }
        if grouped {
            match section_title {
                Some(title) if !title.trim().is_empty() => GroupBox::new()
                    .id(format!("external-group-{path}"))
                    .fill()
                    .title(div().text_sm().font_medium().child(title))
                    .child(box_)
                    .into_any_element(),
                // When the title is empty or missing, the GroupBox empty title slot is no longer emitted,
                // keeping only the rounded card body so inner controls own all the whitespace themselves.
                _ => {
                    let theme = crate::theme::ThemeTokens::current(window, cx).for_workbench();
                    div()
                        .w_full()
                        .p_4()
                        .rounded(theme.radius_panel)
                        .bg(cx.theme().group_box)
                        .border_1()
                        .border_color(cx.theme().border)
                        .child(box_)
                        .into_any_element()
                }
            }
        } else {
            box_.into_any_element()
        }
    }

    /// Renders a scrollable viewport container: isolates scroll handles per view instance and node path, and uniformly mounts native scrollbars.
    ///
    /// @author kongweiguang
    #[inline(never)]
    fn render_scroll_node(
        &mut self,
        node: &NativeNode,
        child: &NativeNode,
        path: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let content = self.render_node(child, format!("{path}.0"), window, cx);
        let scroll_id = format!("external-scroll-{}-{path}", self.identity.instance);
        div()
            .flex_1()
            .min_h_0()
            .w_full()
            .overflow_y_scrollbar()
            .id(scroll_id)
            .child(if has_appearance(node, Appearance::Inset) {
                // The scrollbar hugs the panel edge; content is width-limited, avoiding forms and buttons drifting too far apart when the right panel widens.
                div()
                    .w_full()
                    .flex()
                    .justify_center()
                    .px_4()
                    .py_4()
                    .child(div().w_full().min_w_0().max_w(rems(36.)).child(content))
                    .into_any_element()
            } else {
                content
            })
            .into_any_element()
    }

    /// Renders the tab bar and the content of the currently active tab.
    ///
    /// @author kongweiguang
    #[inline(never)]
    fn render_tabs_node(
        &mut self,
        tabs: &[kerminal_plugin_protocol::native::TabPane],
        path: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = crate::theme::ThemeTokens::current(window, cx).for_workbench();
        let selected = self
            .active_tabs
            .get(path)
            .cloned()
            .or_else(|| tabs.first().map(|tab| tab.id.clone()))
            .unwrap_or_default();
        let selected_index = tabs.iter().position(|tab| tab.id == selected).unwrap_or(0);
        let tab_ids: Vec<String> = tabs.iter().map(|tab| tab.id.clone()).collect();
        let path_for_click = path.to_owned();
        let renderer_entity = cx.entity().clone();
        let mut bar = TabBar::new(format!("external-tabs-{path}"))
            .underline()
            .small()
            .selected_index(selected_index)
            .on_click(move |index, _, app| {
                if let Some(tab_id) = tab_ids.get(*index).cloned() {
                    renderer_entity.update(app, |renderer, cx| {
                        renderer.active_tabs.insert(path_for_click.clone(), tab_id);
                        cx.notify();
                    });
                }
            });
        for tab in tabs {
            let label = self.projection.text(&tab.title);
            bar = bar.child(Tab::new().aria_label(label.clone()).label(label));
        }
        let active_tab = tabs.iter().enumerate().find(|(_, tab)| tab.id == selected);
        let fills_viewport = active_tab
            .as_ref()
            .is_some_and(|(_, tab)| self.node_fills_viewport(&tab.content));
        let mut content = div()
            .w_full()
            .min_w_0()
            .flex()
            .flex_col()
            .when(fills_viewport, |d| d.flex_1().min_h_0().overflow_hidden())
            .gap(theme.metrics.gap)
            .child(
                div()
                    .w_full()
                    .flex_shrink_0()
                    .border_b_1()
                    .border_color(theme.border)
                    .child(bar),
            );
        if let Some((index, tab)) = active_tab {
            content = content.child(self.render_node(
                &tab.content,
                format!("{path}.{index}"),
                window,
                cx,
            ));
        }
        content.into_any_element()
    }

    /// Renders a semantic status badge.
    ///
    /// @author kongweiguang
    #[inline(never)]
    fn render_badge_node(
        &self,
        node: &NativeNode,
        text: &str,
        tone: Option<Tone>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = crate::theme::ThemeTokens::current(window, cx).for_workbench();
        let (fg, bg, border, _) = tone_surface(tone.unwrap_or(Tone::Default), theme);
        apply_text_appearance(
            div()
                .self_start()
                .flex_shrink_0()
                .max_w_full()
                .flex()
                .items_center()
                .px_2()
                .py(px(2.))
                .rounded_full()
                .border_1()
                .border_color(border)
                .bg(bg)
                .text_size(theme.text_xs)
                .font_medium()
                .text_color(fg),
            node,
            cx,
        )
        .child(self.projection.text(text))
        .into_any_element()
    }

    /// Renders a semantic notice bar.
    ///
    /// @author kongweiguang
    #[inline(never)]
    fn render_notice_node(
        &self,
        node: &NativeNode,
        text: &str,
        tone: Option<Tone>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = crate::theme::ThemeTokens::current(window, cx).for_workbench();
        let (fg, bg, border, icon) = tone_surface(tone.unwrap_or(Tone::Default), theme);
        let resolved = self.projection.text(text);
        div()
            .w_full()
            .min_w_0()
            .px(theme.metrics.panel_padding)
            .py(theme.metrics.gap)
            .rounded(theme.control_radius)
            .border_1()
            .border_color(border)
            .bg(bg)
            .flex()
            .items_start()
            .gap(theme.metrics.gap)
            .child(
                Icon::new(icon)
                    .small()
                    .text_color(fg)
                    .mt(px(2.))
                    .flex_shrink_0(),
            )
            .child(
                apply_text_appearance(
                    div()
                        .min_w_0()
                        .flex_1()
                        .text_size(theme.text_sm)
                        .text_color(fg)
                        .whitespace_normal(),
                    node,
                    cx,
                )
                .child(resolved),
            )
            .into_any_element()
    }

    /// Renders a progress bar node.
    ///
    /// @author kongweiguang
    #[inline(never)]
    fn render_progress_node(&self, path: &str, value: &Value, max: Option<f64>) -> AnyElement {
        let value = match value {
            Value::String(value) if value.starts_with('$') => {
                self.field_value(value).and_then(Value::as_f64)
            }
            _ => value.as_f64(),
        }
        .unwrap_or(0.0);
        let max = max.unwrap_or(1.0).max(f64::EPSILON);
        let percent = (value / max).clamp(0.0, 1.0) * 100.0;
        div()
            .flex()
            .items_center()
            .gap_2()
            .w_full()
            .child(
                KitProgress::new(format!("external-progress-{path}"))
                    .value(percent as f32)
                    .accessibility_label(crate::locale::text("进度", "Progress"))
                    .flex_1(),
            )
            .child(format!("{percent:.0}%"))
            .into_any_element()
    }

    /// Renders an integer-scaled QR code node plus the fallback hint for insufficient space.
    ///
    /// @author kongweiguang
    #[inline(never)]
    fn render_qrcode_node(
        &self,
        path: &str,
        matrix: &str,
        label: Option<&str>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = crate::theme::ThemeTokens::current(window, cx).for_workbench();
        let label_text = label.map(|label| self.projection.text(label));
        let accessibility = label_text
            .clone()
            .unwrap_or_else(|| crate::locale::text("二维码", "QR code").to_string());
        let matrix = self
            .field_value(matrix)
            .and_then(Value::as_str)
            .unwrap_or_default();
        if validate_qr_matrix(matrix).is_err() {
            return div()
                .text_size(theme.text_sm)
                .text_color(theme.error)
                .child(crate::locale::text(
                    "二维码数据无效",
                    "Invalid QR code data",
                ))
                .into_any_element();
        }
        // The plate edge length is computed as "module count including quiet zone x ~5px", then clamped to the sidebar's available width; this is only a layout cap.
        // The actual module size is floored to device pixels and centered at paint time; leftover whitespace counts as extra quiet zone
        // and never weakens scan contrast, so we do not scale up to non-integer device pixels just to fill the space.
        let total = matrix.lines().count() + QR_QUIET_ZONE * 2;
        let plate = (total as f32 * 5.0).clamp(145.0, 280.0);
        let matrix = matrix.to_owned();
        let mut card = div()
            .flex()
            .flex_col()
            .w_full()
            .py_2()
            .items_center()
            .gap_2()
            .id(format!("external-qrcode-{path}"))
            .role(gpui_kit::Role::Image)
            .aria_label(accessibility)
            .child(
                // The outer 1px hairline border and padding are independent of the QR canvas, preventing white edges from blending into the background
                // on light cards, while never occupying any paint pixel of the inner `plate`, so `qr_layout` judgment stays unchanged.
                // No white background is pre-painted on the outer container: `paint_qr` alone paints white for the actual QR module area,
                // so when space is insufficient and error text is shown, no hollow white square remains.
                div()
                    .max_w_full()
                    .p(px(1.0))
                    .rounded(theme.control_radius)
                    .border_1()
                    .border_color(theme.border)
                    .overflow_hidden()
                    .child(
                        // The plate only reserves space and the square aspect ratio; the white background is painted by canvas only within the validated
                        // QR area, so when the QR cannot be drawn there is no white square that looks like an empty code.
                        // Uses a definite edge length as the baseline instead of percentage width: percentages resolve to auto inside auto-width parents,
                        // and then the child 100% height also becomes 0, silently hiding the QR code. A definite width can still shrink in flex
                        // layouts, max_w_full further clamps to the parent width, and the square aspect ratio makes height follow.
                        // No border is drawn: a 1px border would consume the content box, and a QR exactly wide enough would be misjudged as not fitting.
                        div()
                            .w(px(plate))
                            .max_w_full()
                            .aspect_square()
                            .overflow_hidden()
                            .child(
                                // The real available width is only known after layout completes: when it does not fit, show a visible failure state
                                // instead of letting modules round to 0 and silently painting a blank or truncated code.
                                // Container queries only provide sizes, so bounds are constructed with a zero origin here solely for feasibility judgment;
                                // the real origin is given by GPUI inside the paint callback and validated again.
                                container_query(move |area, window, cx| {
                                    let theme = crate::theme::ThemeTokens::current(window, cx)
                                        .for_workbench();
                                    let probe = Bounds::new(point(px(0.0), px(0.0)), area);
                                    let scale = window.scale_factor();
                                    if qr_layout(&matrix, probe, scale).is_none() {
                                        return div()
                                            .size_full()
                                            .p(theme.metrics.gap)
                                            .bg(theme.error.opacity(0.08))
                                            .flex()
                                            .flex_col()
                                            .items_center()
                                            .justify_center()
                                            .gap(theme.metrics.gap / 2.)
                                            .text_size(theme.text_sm)
                                            .text_color(theme.error)
                                            .text_center()
                                            .child(
                                                Icon::new(IconName::CircleAlert)
                                                    .small()
                                                    .text_color(theme.error),
                                            )
                                            .child(crate::locale::text(
                                                "空间不足，无法显示二维码",
                                                "Not enough space to show the QR code",
                                            ))
                                            .into_any_element();
                                    }
                                    // The white background is painted by paint_qr itself, covering only the actual QR area including the quiet zone,
                                    // neither filling extra whitespace nor relying on the style background, avoiding hollow white blocks.
                                    canvas(
                                        |_, _, _| (),
                                        move |bounds, _, window, _| {
                                            paint_qr(&matrix, bounds, window)
                                        },
                                    )
                                    .size_full()
                                    .into_any_element()
                                }),
                            ),
                    ),
            );
        if let Some(label) = label_text {
            card = card.child(
                div()
                    .text_sm()
                    .text_color(cx.theme().muted_foreground)
                    .child(label),
            );
        }
        card.into_any_element()
    }

    /// Renders toggle switch or checkbox nodes plus remote-change hints.
    ///
    /// @author kongweiguang
    #[inline(never)]
    fn render_toggle_node(
        &mut self,
        path: &str,
        bind: &str,
        label: Option<&str>,
        is_switch: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = crate::theme::ThemeTokens::current(window, cx).for_workbench();
        let checked = self
            .field_value(bind)
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let label = label.map(|s| self.projection.text(s)).unwrap_or_default();
        let bind_for_change = bind.to_owned();
        let control = if is_switch {
            KitSwitch::new(format!("external-{path}"))
                .label(label)
                .checked(checked)
                .on_change(cx.listener(move |renderer, checked: &bool, _, cx| {
                    renderer.edit_field(&bind_for_change, Value::Bool(*checked), cx)
                }))
                .into_any_element()
        } else {
            KitCheckbox::new(format!("external-{path}"))
                .label(label)
                .checked(checked)
                .on_change(cx.listener(move |renderer, checked: &bool, _, cx| {
                    renderer.edit_field(&bind_for_change, Value::Bool(*checked), cx)
                }))
                .into_any_element()
        };
        if let Some(notice) = self.render_new_value_notice(path, bind, theme, cx) {
            div()
                .flex()
                .flex_col()
                .gap_1()
                .w_full()
                .child(control)
                .child(notice)
                .into_any_element()
        } else {
            control
        }
    }

    /// Renders action-triggering buttons plus disabled/loading states.
    ///
    /// @author kongweiguang
    #[inline(never)]
    #[allow(clippy::too_many_arguments)]
    fn render_button_node(
        &self,
        node: &NativeNode,
        path: &str,
        action: &str,
        label: Option<&str>,
        icon: Option<&str>,
        variant: Option<ButtonVariant>,
        busy: Option<&str>,
        requires_text: Option<&str>,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let key = node.id.clone().unwrap_or_else(|| path.to_owned());
        let action_owned = action.to_owned();
        // Immediate-update entry for editable drafts; the Sidecar still handles actual directory and address validation.
        let missing_text = requires_text
            .and_then(|binding| binding.strip_prefix('$'))
            .is_some_and(|binding| {
                self.is_stale_runtime_binding(binding)
                    || self
                        .field_value(binding)
                        .and_then(Value::as_str)
                        .is_none_or(str::is_empty)
            });
        let busy = busy
            .and_then(|path| self.field_value(path))
            .and_then(Value::as_bool)
            .unwrap_or(false)
            || self.projection.state().is_action_busy(&key);
        let resolved_icon = icon.and_then(|name| resolve_icon(&self.prepared, name));
        let label = label.map(|label| self.projection.text(label));
        let fallback = if resolved_icon.is_none() && label.is_none() {
            Some(icon.unwrap_or(action).to_owned())
        } else {
            None
        };
        let accessibility = label
            .clone()
            .or(fallback.clone())
            .unwrap_or_else(|| action.to_owned());
        let button = KitButton::new(format!("external-button-{path}"))
            .accessibility_label(accessibility)
            .when_some(label.or(fallback), |button, label| button.label(label))
            .when_some(resolved_icon, |button, icon| button.icon(icon))
            .loading(busy)
            .disabled(
                busy || missing_text
                    || !self.field_errors.is_empty()
                    || self.secret_write_pending()
                    || !matches!(self.status, OpenStatus::Ready),
            )
            .on_click(cx.listener(move |renderer, _, _, cx| {
                renderer.action(key.clone(), action_owned.clone(), None, cx)
            }));
        match variant.unwrap_or(ButtonVariant::Secondary) {
            ButtonVariant::Primary => button.primary(),
            ButtonVariant::Secondary => button.secondary(),
            ButtonVariant::Ghost => button.ghost(),
            ButtonVariant::Danger => button.danger(),
        }
        .into_any_element()
    }

    /// Renders dropdown menu action buttons.
    ///
    /// @author kongweiguang
    #[inline(never)]
    fn render_menu_node(
        &self,
        path: &str,
        items: &[kerminal_plugin_protocol::native::MenuItem],
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let entries = items
            .iter()
            .enumerate()
            .map(|(index, item)| {
                (
                    format!("{path}.{index}"),
                    self.projection.text(&item.label),
                    item.action.clone(),
                    item.danger.unwrap_or(false),
                )
            })
            .collect::<Vec<_>>();
        let renderer = cx.entity().clone();
        let theme = crate::theme::ThemeTokens::current(window, cx).for_workbench();
        KitButton::new(format!("external-menu-{path}"))
            .label(crate::locale::text("更多", "More"))
            .icon(gpui_kit::assets::IconName::Ellipsis)
            .ghost()
            .disabled(
                !matches!(self.status, OpenStatus::Ready)
                    || !self.field_errors.is_empty()
                    || self.secret_write_pending(),
            )
            .dropdown_menu(move |menu, _, _| {
                let mut menu = crate::ui_popup::dropdown_menu(menu, theme);
                for (key, label, action, danger) in &entries {
                    let renderer = renderer.clone();
                    let key = key.clone();
                    let action = action.clone();
                    let mut entry = PopupMenuItem::new(label.clone()).on_click(move |_, _, app| {
                        renderer.update(app, |renderer, cx| {
                            renderer.action(key.clone(), action.clone(), None, cx)
                        });
                    });
                    if *danger {
                        entry = entry.danger();
                    }
                    menu = menu.item(entry);
                }
                menu
            })
            .into_any_element()
    }

    /// Renders inline or declarative form nodes.
    ///
    /// @author kongweiguang
    #[inline(never)]
    fn render_form_node(
        &mut self,
        path: &str,
        schema: &str,
        bind: Option<&str>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        if let Some((expected, form)) = &self.embedded_form
            && schema == expected
            && bind.is_none()
        {
            return div().child(form.clone()).into_any_element();
        }
        match self.forms.get(path) {
            Some(Ok(form)) => {
                let root = form.root.clone();
                self.render_node(&root, format!("{path}.form"), window, cx)
            }
            Some(Err(error)) => div()
                .text_color(cx.theme().danger)
                .child(error.clone())
                .into_any_element(),
            None => div()
                .text_color(cx.theme().danger)
                .child(crate::locale::text("表单不可用", "Form unavailable"))
                .into_any_element(),
        }
    }

    /// Renders structured key-value pairs as semantically aligned rows, providing native clipboard copy entries where needed.
    ///
    /// Colors, font sizes and spacing uniformly come from `ThemeTokens` and `UiMetrics`; overlong values truncate to one line with a
    /// tooltip, avoiding long host addresses or identifiers in narrow columns pushing the label column width.
    /// @author kongweiguang
    #[allow(clippy::too_many_arguments)]
    fn render_key_value(
        &self,
        path: &str,
        label: &str,
        value: &str,
        copyable: bool,
        monospace: bool,
        tone: Tone,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = crate::theme::ThemeTokens::current(window, cx).for_workbench();
        let label_text = self.projection.text(label);
        let value_text = self.projection.text(value);
        let value_color = match tone {
            Tone::Default => theme.foreground,
            Tone::Muted => theme.muted,
            Tone::Success => theme.success,
            Tone::Warning => theme.warning,
            Tone::Danger => theme.error,
        };
        let mut value_box = div()
            .id(format!("external-kv-value-{path}"))
            .min_w_0()
            .child(
                div()
                    .min_w_0()
                    .truncate()
                    .text_size(theme.text_sm)
                    .text_color(value_color)
                    .when(monospace, |d| {
                        d.font_family(cx.theme().mono_font_family.clone())
                    })
                    .child(value_text.clone()),
            );
        if !value_text.is_empty() {
            let tooltip_text = value_text.clone();
            value_box = value_box
                .tooltip(move |window, cx| Tooltip::new(tooltip_text.clone()).build(window, cx));
        }
        let mut trailing = div()
            .flex()
            .items_center()
            .justify_end()
            .gap(theme.metrics.gap / 2.)
            .min_w_0()
            .flex_1()
            .child(value_box);
        if copyable && !value_text.is_empty() {
            let copy_label =
                crate::locale::text(format!("复制 {label_text}"), format!("Copy {label_text}"));
            trailing = trailing.child(
                div().flex_shrink_0().child(
                    KitClipboard::new(format!("external-kv-copy-{path}"))
                        .value(value_text)
                        .xsmall()
                        .accessibility_label(copy_label.clone())
                        .tooltip(copy_label),
                ),
            );
        }
        div()
            .id(format!("external-kv-{path}"))
            .w_full()
            .min_w_0()
            .flex()
            .items_center()
            .justify_between()
            .gap(theme.metrics.gap)
            .py_1()
            .child(
                div()
                    .id(format!("external-kv-label-{path}"))
                    .flex_shrink_0()
                    .max_w(rems(8.5))
                    .truncate()
                    .text_size(theme.text_sm)
                    .text_color(theme.field_label)
                    .when(!label_text.is_empty(), |d| {
                        let tip = label_text.clone();
                        d.tooltip(move |window, cx| Tooltip::new(tip.clone()).build(window, cx))
                    })
                    .child(label_text),
            )
            .child(trailing)
            .into_any_element()
    }

    /// Renders small inline collections as a compact tiled list of "left group label + equal-width address + end-of-row copy icon".
    ///
    /// For scenarios like multi-NIC addresses or port endpoints that need quick scanning and single-click copying: no fixed-height
    /// virtual-list box, content expands naturally; same-group labels show only once on the first row, keeping the desktop reference spec's
    /// two-column alignment. Clicking the row triggers `on_activate` (e.g. toggling the QR code); clicking the end-of-row icon button
    /// directly triggers `row_action` with the `item_key` (e.g. copying that row's link).
    ///
    /// @author kongweiguang
    #[allow(clippy::too_many_arguments)]
    fn render_flat_copy_list(
        &self,
        path: &str,
        node_id: Option<&str>,
        key_field: &str,
        title_field: &str,
        subtitle_field: Option<&str>,
        items_binding: Option<&str>,
        on_activate: Option<&str>,
        selected_binding: Option<&str>,
        copied_binding: Option<&str>,
        row_action: Option<&str>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        const MAX_FLAT_COPY_ITEMS: usize = 64;
        let rows = items_binding
            .and_then(|binding| self.field_value(binding))
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        if rows.is_empty() {
            return div().into_any_element();
        }
        let theme = crate::theme::ThemeTokens::current(window, cx).for_workbench();
        let mono_font = cx.theme().mono_font_family.clone();
        let selected = selected_binding
            .and_then(|binding| self.field_value(binding))
            .and_then(Value::as_str)
            .map(str::to_owned);
        let copied = copied_binding
            .and_then(|binding| self.field_value(binding))
            .and_then(Value::as_str)
            .map(str::to_owned);
        let row_action = row_action
            .filter(|action| !action.trim().is_empty())
            .map(str::to_owned);
        let disabled = !matches!(self.status, OpenStatus::Ready)
            || !self.field_errors.is_empty()
            || self.secret_write_pending();
        let has_groups = subtitle_field.is_some_and(|field| {
            rows.iter().take(MAX_FLAT_COPY_ITEMS).any(|row| {
                row.get(field)
                    .and_then(Value::as_str)
                    .is_some_and(|v| !v.is_empty())
            })
        });
        let node_key = node_id.unwrap_or(path).to_owned();
        let mut list = div().w_full().flex().flex_col().gap_1();
        let mut last_group: Option<String> = None;

        for (index, row) in rows.iter().take(MAX_FLAT_COPY_ITEMS).enumerate() {
            let Some(item_key) = row
                .get(key_field)
                .and_then(Value::as_str)
                .filter(|value| !value.is_empty())
                .map(str::to_owned)
            else {
                continue;
            };
            let title_text = row
                .get(title_field)
                .and_then(Value::as_str)
                .map(str::to_owned)
                .unwrap_or_else(|| item_key.clone());
            let group_text = subtitle_field
                .and_then(|field| row.get(field))
                .and_then(Value::as_str)
                .map(str::to_owned)
                .unwrap_or_default();
            let hint_text = row
                .get("hint")
                .and_then(Value::as_str)
                .filter(|value| !value.trim().is_empty())
                .map(str::to_owned);
            let group_changed = last_group.as_deref() != Some(group_text.as_str());
            let is_subsequent_group = last_group.is_some() && group_changed;
            let visible_group = if group_changed {
                last_group = Some(group_text.clone());
                group_text
            } else {
                String::new()
            };
            let is_selected = selected.as_deref() == Some(item_key.as_str());
            let is_copied = copied.as_deref() == Some(item_key.as_str());

            let tooltip_text = hint_text.unwrap_or_else(|| title_text.clone());
            // The address body click area and the end-of-row copy button stay strict siblings; the KitButton is never nested inside
            // the Role::Button container, avoiding illegal nested interactive elements and event-bubbling races; keyboard activation reuses
            // GPUI's built-in Enter/Space support for tab_index(0) + on_click, instead of hand-writing on_key_down
            // which would double-fire on a single keypress.
            let mut select_area = div()
                .id(format!("external-flat-row-{path}-{index}"))
                .flex_1()
                .min_w_0()
                .px_2()
                .py_1()
                .rounded(theme.control_radius)
                .when(!tooltip_text.is_empty(), |d| {
                    d.tooltip(move |window, cx| {
                        Tooltip::new(tooltip_text.clone()).build(window, cx)
                    })
                })
                .child(
                    div()
                        .w_full()
                        .min_w_0()
                        .truncate()
                        .font_family(mono_font.clone())
                        .text_xs()
                        .text_color(theme.foreground)
                        .child(title_text.clone()),
                );

            if let Some(action) = on_activate {
                let accessible = if is_selected {
                    crate::locale::text(
                        format!("{title_text}，已选择"),
                        format!("{title_text}, selected"),
                    )
                } else {
                    title_text.clone().into()
                };
                select_area = select_area
                    .role(Role::Button)
                    .aria_label(accessible)
                    .aria_keyshortcuts("Enter Space");
                if !disabled {
                    let activate_key = format!("{node_key}.select.{index}");
                    let activate_action = action.to_owned();
                    let activate_item = item_key.clone();
                    select_area = select_area
                        .tab_index(0)
                        .cursor_pointer()
                        .on_click(cx.listener(move |renderer, _, _, cx| {
                            renderer.action(
                                activate_key.clone(),
                                activate_action.clone(),
                                Some(activate_item.clone()),
                                cx,
                            );
                        }));
                }
            }

            let mut item_surface = div()
                .flex_1()
                .min_w_0()
                .flex()
                .items_center()
                .justify_between()
                .gap_1()
                .rounded(theme.control_radius)
                .when(is_selected, |d| d.bg(theme.surface_selected()))
                .when(!is_selected, |d| {
                    d.hover(|style| style.bg(theme.surface_hover()))
                })
                .when(row_action.is_some(), |d| d.pr_1())
                .child(select_area);

            if let Some(action) = row_action.clone() {
                let copy_key = format!("{node_key}.copy.{index}");
                let copy_busy = self.projection.state().is_action_busy(&copy_key);
                let copy_item = item_key.clone();
                let tooltip = if is_copied {
                    crate::locale::text("已复制", "Copied")
                } else {
                    crate::locale::text(format!("复制 {title_text}"), format!("Copy {title_text}"))
                };
                let icon = if is_copied {
                    Icon::new(IconName::Check).text_color(theme.success)
                } else {
                    Icon::new(IconName::Copy).text_color(theme.muted)
                };
                item_surface = item_surface.child(
                    KitButton::new(format!("external-flat-copy-{path}-{index}"))
                        .compact()
                        .ghost()
                        .xsmall()
                        .flex_shrink_0()
                        .icon(icon)
                        .accessibility_label(tooltip.clone())
                        .tooltip(tooltip)
                        .loading(copy_busy)
                        .disabled(disabled || copy_busy)
                        .on_click(cx.listener(move |renderer, _, _, cx| {
                            renderer.action(
                                copy_key.clone(),
                                action.clone(),
                                Some(copy_item.clone()),
                                cx,
                            );
                        })),
                );
            }

            let mut line = div()
                .w_full()
                .flex()
                .items_center()
                .gap_2()
                .when(is_subsequent_group, |d| d.pt_1());
            if has_groups {
                let group_tip = visible_group.clone();
                line = line.child(
                    div()
                        .id(format!("external-flat-group-{path}-{index}"))
                        .w(rems(4.5))
                        .flex_shrink_0()
                        .text_xs()
                        .text_color(theme.muted)
                        .truncate()
                        .when(!group_tip.is_empty(), |d| {
                            d.tooltip(move |window, cx| {
                                Tooltip::new(group_tip.clone()).build(window, cx)
                            })
                        })
                        .child(visible_group),
                );
            }
            list = list.child(line.child(item_surface));
        }

        list.into_any_element()
    }

    /// When a background patch updates a field conflicting with the local draft, offers "accept remote" and "ignore" actions beside the field, eliminating dead-end hints.
    ///
    /// @author kongweiguang
    fn render_new_value_notice(
        &self,
        node_path: &str,
        bind: &str,
        theme: crate::theme::ThemeTokens,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let parsed = BindingPath::parse(bind).ok()?;
        if !self.projection.state().has_new_value(&parsed) {
            return None;
        }
        let accept_bind = bind.to_owned();
        let dismiss_bind = bind.to_owned();
        Some(
            div()
                .w_full()
                .flex()
                .flex_wrap()
                .items_center()
                .gap(theme.metrics.gap / 2.)
                .child(
                    div()
                        .text_size(theme.text_xs)
                        .text_color(theme.warning)
                        .child(crate::locale::text("有新值", "New value available")),
                )
                .child(
                    KitButton::new(format!("external-accept-remote-{node_path}"))
                        .xsmall()
                        .ghost()
                        .label(crate::locale::text("采纳远端", "Use remote"))
                        .on_click(cx.listener(move |renderer, _, window, cx| {
                            renderer.accept_remote_field(&accept_bind, window, cx);
                        })),
                )
                .child(
                    KitButton::new(format!("external-dismiss-new-{node_path}"))
                        .xsmall()
                        .ghost()
                        .label(crate::locale::text("忽略", "Dismiss"))
                        .on_click(cx.listener(move |renderer, _, _, cx| {
                            renderer.dismiss_new_value_field(&dismiss_bind, cx);
                        })),
                )
                .into_any_element(),
        )
    }

    /// The visual label and the input's accessible name share copy; the path picker button never competes with long paths for width.
    ///
    /// Secret inputs uniformly enable mask toggling and password semantics like settings/host forms; empty values disable saving and concise feedback is provided on success.
    ///
    /// @author kongweiguang
    fn render_field(
        &self,
        path: &str,
        bind: &str,
        label: Option<&str>,
        node: &NativeNode,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = crate::theme::ThemeTokens::current(window, cx).for_workbench();
        let mut field = div().flex().flex_col().gap_1().w_full().min_w_0();
        let label = label.map(|text| self.projection.text(text));
        if let Some(label) = &label {
            field = field.child(div().text_sm().font_semibold().child(label.clone()));
        }
        if let Some(control) = self.fields.get(path) {
            field = match control {
                FieldControl::Input {
                    state,
                    secret,
                    secret_write,
                    ..
                } => {
                    let mut row = div().flex().items_center().gap_2().child(
                        Input::new(state)
                            .flex_1()
                            .min_w_0()
                            .when(*secret, |input| {
                                input.mask_toggle().content_type(InputContentType::Password)
                            })
                            .when_some(label.clone(), |input, label| input.aria_label(label)),
                    );
                    if *secret {
                        let pending = secret_write
                            .as_ref()
                            .is_some_and(|write| write.is_pending());
                        let empty = state.read(cx).value().is_empty();
                        let ready = matches!(self.status, OpenStatus::Ready);
                        let path = path.to_owned();
                        row = row.child(
                            KitButton::new(format!("external-secret-{path}"))
                                .label(crate::locale::text("保存", "Save"))
                                .loading(pending)
                                .disabled(pending || empty || !ready)
                                .on_click(cx.listener(move |renderer, _, _, cx| {
                                    renderer.save_secret(&path, cx)
                                })),
                        );
                    }
                    if let NativeNodeKind::Path { mode, .. } = &node.kind {
                        let bind = bind.to_owned();
                        let mode = *mode;
                        row = row.child(
                            KitButton::new(format!("external-path-{path}"))
                                .label(crate::locale::text("选择…", "Browse…"))
                                .flex_shrink_0()
                                .on_click(cx.listener(move |renderer, _, _, cx| {
                                    renderer.choose_path(bind.clone(), mode, cx)
                                })),
                        );
                    }
                    let mut field = field.child(row);
                    if *secret && secret_write.as_ref().is_some_and(|write| write.is_saved()) {
                        field = field.child(
                            div()
                                .flex()
                                .items_center()
                                .gap_1()
                                .text_size(theme.text_xs)
                                .text_color(theme.settings_saved_foreground())
                                .child(
                                    Icon::new(IconName::Check)
                                        .xsmall()
                                        .text_color(theme.settings_saved_foreground()),
                                )
                                .child(crate::locale::text("已保存", "Saved")),
                        );
                    }
                    field
                }
                FieldControl::Textarea { state, .. } => field.child(Textarea::new(state).w_full()),
                FieldControl::Select {
                    state, searchable, ..
                } => {
                    // Name and current value are declared separately, so acceptance probes can locate controls by localized field labels
                    // without guessing pixel coordinates; ordinary input nodes upgraded to dropdowns keep their original placeholder.
                    let select = crate::ui_popup::searchable_select(state, *searchable)
                        .when_some(label.clone(), |select, label| {
                            select.accessibility_label(label)
                        });
                    let select = match &node.kind {
                        NativeNodeKind::Input {
                            placeholder: Some(placeholder),
                            ..
                        } => select.placeholder(self.projection.text(placeholder)),
                        _ => select,
                    };
                    field.child(select)
                }
            };
            if matches!(
                control,
                FieldControl::Select {
                    source: SelectSource::Runtime { stale: true, .. },
                    ..
                }
            ) {
                // Patches may remove a value the user has already selected; keep the draft and prompt re-selection. Action snapshots
                // project that binding as null, buttons explicitly declaring the dependency are disabled, other actions are unaffected.
                field = field.child(div().text_sm().text_color(cx.theme().danger).child(
                    crate::locale::text(
                        "所选选项已不可用，请重新选择",
                        "The selected option is no longer available; choose another",
                    ),
                ));
            }
        }
        if let Some(notice) = self.render_new_value_notice(path, bind, theme, cx) {
            field = field.child(notice);
        }
        if let Some(error) = self.field_errors.get(bind) {
            field = field.child(
                div()
                    .text_sm()
                    .text_color(cx.theme().danger)
                    .child(error.clone()),
            );
        }
        #[cfg(feature = "right-rail-acceptance")]
        {
            field
                .id(format!("external-field-{path}"))
                .into_any_element()
        }
        #[cfg(not(feature = "right-rail-acceptance"))]
        {
            field.into_any_element()
        }
    }

    /// The native file picker only opens on user click; cancellation never changes the existing draft.
    /// @author kongweiguang
    fn choose_path(&mut self, bind: String, mode: Option<PickerMode>, cx: &mut Context<Self>) {
        match path_prompt_options(mode.unwrap_or(PickerMode::Open)) {
            None => {
                let selected = cx.prompt_for_new_path(std::path::Path::new("."), None);
                cx.spawn(async move |this, cx| match selected.await {
                    Ok(Ok(Some(path))) => {
                        let _ = this.update_in(cx, |renderer, window, cx| {
                            renderer.apply_selected_path(&bind, path, window, cx)
                        });
                    }
                    Ok(Err(_)) => {
                        let _ = this
                            .update_in(cx, |renderer, _, cx| renderer.report_picker_failure(cx));
                    }
                    // User cancellation or a released window: neither writes back, the draft stays as-is.
                    _ => {}
                })
                .detach();
            }
            Some(options) => {
                let selected = cx.prompt_for_paths(options);
                cx.spawn(async move |this, cx| match selected.await {
                    Ok(Ok(Some(paths))) => {
                        if let Some(path) = paths.into_iter().next() {
                            let _ = this.update_in(cx, |renderer, window, cx| {
                                renderer.apply_selected_path(&bind, path, window, cx)
                            });
                        }
                    }
                    Ok(Err(_)) => {
                        let _ = this
                            .update_in(cx, |renderer, _, cx| renderer.report_picker_failure(cx));
                    }
                    // Cancellation is not a failure: the draft is not overwritten and no extra popup is shown.
                    _ => {}
                })
                .detach();
            }
        }
    }

    /// Picker failures must be visible; silently dropping them would make users believe the path was already chosen.
    /// @author kongweiguang
    fn report_picker_failure(&mut self, cx: &mut Context<Self>) {
        self.error = Some(
            crate::locale::text("无法打开路径选择器", "Cannot open the path picker").to_string(),
        );
        cx.notify();
    }

    /// The selection result must be encodable as a string; syncs all bound controls while preserving other field drafts.
    fn apply_selected_path(
        &mut self,
        bind: &str,
        path: std::path::PathBuf,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match path.to_str() {
            Some(value) => {
                self.edit_field(bind, Value::String(value.to_owned()), cx);
                self.sync_controls(window, cx);
            }
            None => {
                self.error = Some(
                    crate::locale::text("路径无法表示为文本", "Path cannot be represented as text")
                        .to_string(),
                );
                cx.notify();
            }
        }
    }
}

/// Maps semantic tones to theme foreground colors; kept as the single definition source shared by Text/Badge/Notice.
///
/// @author kongweiguang
fn tone_foreground(tone: Tone, theme: crate::theme::ThemeTokens) -> gpui_kit::Hsla {
    match tone {
        Tone::Default => theme.foreground,
        Tone::Muted => theme.muted,
        Tone::Success => theme.success,
        Tone::Warning => theme.warning,
        Tone::Danger => theme.error,
    }
}

/// Maps semantic tones to foreground color, low-opacity background, border and semantic icon.
///
/// @author kongweiguang
fn tone_surface(
    tone: Tone,
    theme: crate::theme::ThemeTokens,
) -> (
    gpui_kit::Hsla,
    gpui_kit::Hsla,
    gpui_kit::Hsla,
    gpui_kit::assets::IconName,
) {
    match tone {
        Tone::Default => (
            theme.foreground,
            theme.secondary,
            theme.border,
            IconName::Info,
        ),
        Tone::Muted => (
            theme.muted,
            theme.muted_surface(),
            theme.border,
            IconName::Info,
        ),
        Tone::Success => (
            theme.success,
            theme.success.opacity(0.10),
            theme.success.opacity(0.28),
            IconName::CircleCheck,
        ),
        Tone::Warning => (
            theme.warning,
            theme.warning.opacity(0.10),
            theme.warning.opacity(0.28),
            IconName::TriangleAlert,
        ),
        Tone::Danger => (
            theme.error,
            theme.error.opacity(0.10),
            theme.error.opacity(0.28),
            IconName::CircleAlert,
        ),
    }
}

/// Uniformly applies the node-declared typography appearance (Title/Label/Caption/Value/Mono) without overriding the node's declared `tone` foreground color.
///
/// @author kongweiguang
fn apply_text_appearance<E: Styled + gpui_kit::prelude::FluentBuilder>(
    element: E,
    node: &NativeNode,
    cx: &gpui_kit::App,
) -> E {
    element
        .when(has_appearance(node, Appearance::Title), |d| {
            d.text_xl().font_semibold()
        })
        .when(has_appearance(node, Appearance::Label), |d| {
            d.text_sm().font_semibold()
        })
        .when(has_appearance(node, Appearance::Caption), |d| {
            d.text_sm().whitespace_normal()
        })
        .when(has_appearance(node, Appearance::CenteredCaption), |d| {
            d.w_full().text_sm().text_center().whitespace_normal()
        })
        .when(has_appearance(node, Appearance::Value), |d| {
            d.text_sm().whitespace_normal()
        })
        .when(has_appearance(node, Appearance::Mono), |d| {
            d.font_family(cx.theme().mono_font_family.clone())
                .text_sm()
                .font_medium()
        })
}

/// Only recognizes host demo appearance declared in typed node fields; unstructured extension dictionaries are no longer parsed.
/// @author kongweiguang
fn has_appearance(node: &NativeNode, target: Appearance) -> bool {
    use NativeNodeKind::*;
    let appearance = match &node.kind {
        Scroll { appearance, .. }
        | Row { appearance, .. }
        | Toolbar { appearance, .. }
        | Section { appearance, .. }
        | Text { appearance, .. }
        | Badge { appearance, .. }
        | Notice { appearance, .. }
        | List { appearance, .. } => appearance,
        _ => return false,
    };
    *appearance == Some(target)
}

/// The sole mapping from open/save/directory-only modes to platform picker parameters; save goes through a separate new-path dialog.
///
/// Directory mode disables `files`: Windows decides folder selection solely by `directories`, Linux portals also pick directories
/// per the same field, so this layer is the sole boundary of directory semantics; existence, type and permission are validated
/// by the Sidecar or shared executor, never touching disk synchronously on the window thread.
/// @author kongweiguang
pub(super) fn path_prompt_options(mode: PickerMode) -> Option<PathPromptOptions> {
    match mode {
        PickerMode::Save => None,
        PickerMode::Open => Some(PathPromptOptions {
            files: true,
            directories: true,
            multiple: false,
            prompt: None,
        }),
        PickerMode::Directory => Some(PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: None,
        }),
    }
}

/// QR layout is decided once before painting: validate the square matrix first, then floor module size and origin to device pixels, avoiding high-DPI
/// scaling producing half-pixel gray seams; the quiet zone is supplied by the host, the plugin matrix itself contains no quiet zone.
///
/// Coordinate semantics are deliberately split into two sets: `is_dark` and `total_modules` use paint coordinates including the quiet zone, while matrix content
/// is only read after subtracting the quiet zone. The paint loop previously iterated quiet-zone-inclusive coordinates with the raw edge length,
/// dropping 4 modules on the right and bottom edges each and truncating the QR beyond recognition, so the two edge lengths are named separately here to prevent future mix-ups.
/// @author kongweiguang
pub(super) struct QrLayout<'a> {
    rows: Vec<&'a str>,
    module_px: f32,
    origin_x: f32,
    origin_y: f32,
}

/// A paint rectangle for a run of consecutive dark modules, in canvas absolute coordinates (already including the canvas origin); painting and tests
/// share the same geometry source, avoiding divergence between iteration range and quiet-zone offset ever again.
/// @author kongweiguang
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) struct QrRun {
    pub(super) x: f32,
    pub(super) y: f32,
    pub(super) width: f32,
}

impl<'a> QrLayout<'a> {
    /// Total paint modules including the quiet zone on all four sides; painting must cover this range, otherwise QR edges get clipped.
    /// @author kongweiguang
    pub(super) fn total_modules(&self) -> usize {
        self.rows.len() + QR_QUIET_ZONE * 2
    }

    /// Logical pixels per module; already floored to device pixels, so painting never straddles half-pixels.
    /// @author kongweiguang
    pub(super) fn module_px(&self) -> f32 {
        self.module_px
    }

    /// Quiet zone and out-of-range coordinates are uniformly treated as light, so the paint loop needs no extra edge branches.
    /// @author kongweiguang
    pub(super) fn is_dark(&self, column: usize, row: usize) -> bool {
        if column < QR_QUIET_ZONE || row < QR_QUIET_ZONE {
            return false;
        }
        self.rows
            .get(row - QR_QUIET_ZONE)
            .and_then(|line| line.as_bytes().get(column - QR_QUIET_ZONE))
            == Some(&b'1')
    }

    /// Merges consecutive dark modules per row and emits via callback, avoiding per-frame allocation of intermediate collections for up to 185 rows.
    ///
    /// Merging only pays off for solid dark areas: real QR codes often have full black rows/columns, so quad counts are far below module counts; but
    /// an alternating scatter matrix still degrades to roughly half the modules per row forming runs, totaling O(edge^2), about 17k quads per frame
    /// at version 40. This upper bound is known and not performance-validated, and must not be described as "row-order magnitude"; if measured frame
    /// times fall short, batch geometry per real GPUI APIs here (e.g. a single fill path) or cache geometry,
    /// rather than shrinking the paint range. Output coordinates are canvas-absolute; callers no longer add origins themselves.
    /// @author kongweiguang
    pub(super) fn for_each_run(&self, mut emit: impl FnMut(QrRun)) {
        let total = self.total_modules();
        for row in 0..total {
            let mut column = 0;
            while column < total {
                if !self.is_dark(column, row) {
                    column += 1;
                    continue;
                }
                let start = column;
                while column < total && self.is_dark(column, row) {
                    column += 1;
                }
                emit(QrRun {
                    x: self.origin_x + start as f32 * self.module_px,
                    y: self.origin_y + row as f32 * self.module_px,
                    width: (column - start) as f32 * self.module_px,
                });
            }
        }
    }
}

/// The test-only geometry reading entry lives in `tests/unit`: submodules can access parent module private fields,
/// and `src` only keeps the conditionally compiled submodule reference, avoiding exposing production APIs for tests.
#[cfg(test)]
#[path = "../../../tests/unit/plugins_external_layout_test_support.rs"]
mod test_support;

/// Computes the drawable QR region; returns empty for invalid matrices, insufficient space or when strict device-pixel alignment is impossible.
///
/// The minimal paint unit is one device pixel: module width must be integer device pixels and the origin must land on integer device pixels,
/// otherwise centering and fractional offsets from non-integer DPR push module boundaries onto different rounding results, causing uneven widths
/// and half-pixel gray edges. Here we first take the theoretical max integer module by the shorter side, then compute an integer origin from the real canvas origin; only if it does not fit
/// do we retry with one module size smaller, so when the canvas origin is already aligned the maximum module is kept, and only "origin not on the device pixel grid
/// plus margin under one device pixel" sacrifices one level, never shrinking the code excessively just for alignment.
///
/// At the container-query stage only sizes are available, not the absolute origin, so feasibility is pre-judged with a zero origin. When modules are already down to 1 device pixel
/// there is no room to shrink further: if either axis has margin under 1 device pixel, once the canvas lands on a fractional origin the paint
/// has nowhere to land, leaving a blank canvas that still shows the label. Any such "pre-judgment passes but paint must fail" combination is uniformly treated as
/// insufficient space; in all other cases paint-time shrinking by at most one level guarantees success, never silently dropping the image or painting misaligned,
/// half-pixel or truncated codes as fake success.
/// @author kongweiguang
pub(super) fn qr_layout<'a>(
    matrix: &'a str,
    bounds: Bounds<Pixels>,
    scale: f32,
) -> Option<QrLayout<'a>> {
    validate_qr_matrix(matrix).ok()?;
    let rows = matrix.lines().collect::<Vec<_>>();
    let total = rows.len() + QR_QUIET_ZONE * 2;
    let scale = if scale.is_finite() && scale > 0.0 {
        scale
    } else {
        1.0
    };
    let origin_x = bounds.origin.x.as_f32() * scale;
    let origin_y = bounds.origin.y.as_f32() * scale;
    let width_dev = bounds.size.width.as_f32() * scale;
    let height_dev = bounds.size.height.as_f32() * scale;
    if !origin_x.is_finite()
        || !origin_y.is_finite()
        || !width_dev.is_finite()
        || !height_dev.is_finite()
    {
        return None;
    }
    let total_dev = total as f32;
    let mut device_module = (width_dev.min(height_dev) / total_dev).floor();
    if device_module < 1.0 {
        return None;
    }
    // When modules are already at the minimum of 1, the pre-judgment stage cannot see the real fractional origin: if either axis has margin under one device
    // pixel, paint time may have nowhere to land. Uses `<=` instead of float equality comparison, avoiding edge-case writing differences.
    if device_module <= 1.0 && (width_dev - total_dev < 1.0 || height_dev - total_dev < 1.0) {
        return None;
    }
    loop {
        let footprint = device_module * total_dev;
        if let (Some(x), Some(y)) = (
            aligned_origin(origin_x, width_dev - footprint),
            aligned_origin(origin_y, height_dev - footprint),
        ) {
            return Some(QrLayout {
                rows,
                module_px: device_module / scale,
                origin_x: x / scale,
                origin_y: y / scale,
            });
        }
        // After shrinking one level, each axis gains at least one full edge length (>= 29 device pixels) of margin, so an integer origin must exist;
        // the loop is kept only to avoid depending on that arithmetic upper bound; normally it falls back at most once.
        if device_module <= 1.0 {
            return None;
        }
        device_module -= 1.0;
    }
}

/// Within the device-pixel interval the canvas occupies, picks the integer device-pixel origin closest to centering.
///
/// The lower bound is ceiled to guarantee never crossing the canvas left/top edge, the upper bound floored to guarantee the right/bottom edges stay inside; an empty interval
/// means the current module width does not fit at the real origin, so `None` is returned for the caller to shrink the module, instead of falling back to fractional
/// origins that paint gray edges. The two axes are solved separately: on non-square canvases the shorter side decides module width, the longer side only affects that axis's
/// centering margin.
/// @author kongweiguang
fn aligned_origin(origin: f32, slack: f32) -> Option<f32> {
    let low = origin.ceil();
    let high = (origin + slack).floor();
    if !low.is_finite() || !high.is_finite() || low > high {
        return None;
    }
    Some((origin + slack * 0.5).round().clamp(low, high))
}

/// Paints only validated 0/1 square matrices: light base with dark modules guarantees scan contrast; modules come from plugin encoding, not host dependencies.
/// Revalidates inside the function instead of trusting the render branch, preventing arbitrary text from being interpreted as graphics when `qr_layout` is bypassed.
/// The white background covers only the actual QR rectangle including quiet zone, never leaving hollow white squares where space is insufficient or extra margins exist.
/// @author kongweiguang
fn paint_qr(matrix: &str, area: Bounds<Pixels>, window: &mut Window) {
    let Some(layout) = qr_layout(matrix, area, window.scale_factor()) else {
        return;
    };
    let side = px(layout.total_modules() as f32 * layout.module_px());
    let qr_bounds = Bounds::new(
        point(px(layout.origin_x), px(layout.origin_y)),
        size(side, side),
    );
    window.paint_quad(fill(qr_bounds, white()));
    // Consecutive dark modules merge into a single paint operation, reducing quad count; geometry is uniformly provided by QrLayout, and painting and
    // regression tests share the same coordinate source, avoiding divergence between iteration range and quiet-zone offset ever again.
    let module = px(layout.module_px());
    layout.for_each_run(|run| {
        // Paint runs are already canvas-absolute coordinates (including area.origin); the origin must not be added again here.
        let origin = point(px(run.x), px(run.y));
        window.paint_quad(fill(
            Bounds::new(origin, size(px(run.width), module)),
            black(),
        ));
    });
}

/// Records known built-in names and frozen in-package bytes separately, never handing plugin strings to arbitrary resource loaders.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum PluginIconSource<'a> {
    Builtin(gpui_kit::assets::IconName),
    Package(&'a [u8]),
}

/// Accepts only exact names of built-in assets or frozen SVG keys; external URLs and missing assets all fail.
pub(super) fn icon_source<'a>(
    resources: &'a BTreeMap<String, std::sync::Arc<[u8]>>,
    name: &str,
) -> Option<PluginIconSource<'a>> {
    match kerminal_plugin_protocol::classify_icon_reference(name).ok()? {
        kerminal_plugin_protocol::IconReference::PackagePath => {
            // Path semantics stay restricted to SVG: existing manifests and buttons/empty states only promise this single renderable format,
            // and other extensions, even when present in the package, must not be handed to GPUI's SVG loader.
            if !name.ends_with(".svg") {
                return None;
            }
            resources
                .get(name)
                .map(|bytes| PluginIconSource::Package(bytes.as_ref()))
        }
        kerminal_plugin_protocol::IconReference::Builtin => {
            super::super::icon_names::builtin_icon_name(name).map(PluginIconSource::Builtin)
        }
    }
}

/// The presentation layer only consumes in-memory confirmation results, never reading files or network from names passed by the plugin.
fn resolve_icon(prepared: &PreparedPlugin, name: &str) -> Option<Icon> {
    match icon_source(&prepared.resources, name)? {
        PluginIconSource::Builtin(icon) => Some(Icon::new(icon)),
        PluginIconSource::Package(bytes) => Some(Icon::default().data(bytes)),
    }
}

impl NativeRenderer {
    /// Determines whether a node carries a non-empty top field label after localized copy resolution, for `Row(stretch-first)` automatic bottom-edge alignment.
    ///
    /// @author kongweiguang
    fn node_has_field_label(&self, node: &NativeNode) -> bool {
        let label = match &node.kind {
            NativeNodeKind::Input { label, .. }
            | NativeNodeKind::Textarea { label, .. }
            | NativeNodeKind::Number { label, .. }
            | NativeNodeKind::Select { label, .. }
            | NativeNodeKind::Path { label, .. }
            | NativeNodeKind::Secret { label, .. } => label.as_deref(),
            _ => None,
        };
        label.is_some_and(|text| !self.projection.text(text).trim().is_empty())
    }

    /// Determines whether a node subtree needs to be constrained by the parent viewport height (e.g. Scroll, Split or virtual collections nested inside Stack/Tabs).
    ///
    /// Ordinary `Stack`/`Tabs` already wrapped by an outer `Scroll` return `false`, keeping natural content height from being squashed.
    ///
    /// @author kongweiguang
    fn node_fills_viewport(&self, node: &NativeNode) -> bool {
        if !self.is_node_visible(node) {
            return false;
        }
        match &node.kind {
            NativeNodeKind::Scroll { .. }
            | NativeNodeKind::Split { .. }
            | NativeNodeKind::Table { .. }
            | NativeNodeKind::Tree { .. } => true,
            NativeNodeKind::List { .. } => !has_appearance(node, Appearance::FlatCopyList),
            NativeNodeKind::Stack { children, .. } => {
                children.iter().any(|child| self.node_fills_viewport(child))
            }
            NativeNodeKind::Section { children, .. }
                if !has_appearance(node, Appearance::Grouped) =>
            {
                children.iter().any(|child| self.node_fills_viewport(child))
            }
            NativeNodeKind::Tabs { tabs, .. } => tabs
                .iter()
                .any(|tab| self.node_fills_viewport(&tab.content)),
            _ => false,
        }
    }
}
