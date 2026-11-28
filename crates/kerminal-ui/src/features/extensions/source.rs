//! 扩展商店来源地址编辑弹层与来源切换状态机。
//!
//! 来源修改需经设置草稿 CAS 与权威回读确认，页面层负责输入隔离、防重入与切换后
//! 旧目录缓存/选择状态的整体失效。
//!
//! @author kongweiguang

use super::{ExtensionsEvent, ExtensionsPage};
use crate::theme::ThemeTokens;
use gpui_kit::{
    Context, Focusable as _, FontWeight, InteractiveElement as _, ParentElement as _, Styled as _,
    Window,
    component::{
        Disableable as _, WindowExt as _,
        button::{Button, ButtonVariants as _},
        input::Input,
    },
    div,
    prelude::FluentBuilder as _,
    px, rems,
};
use kerminal_application::extensions::DEFAULT_PLUGIN_CATALOG_URL;

impl ExtensionsPage {
    /// 页头“商店来源…”入口：先按当前生效来源回填输入，再延迟打开窗口级弹层。
    ///
    /// @author kongweiguang
    pub(super) fn open_source_editor(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.busy
            || self.writing
            || self.source_saving
            || self.inspecting
            || self.batch.is_some()
            || self.dialog_open
            || self.confirmation.is_some()
            || self.source_dialog_open
        {
            return;
        }
        let current = self.service.source_url();
        let value = if current == DEFAULT_PLUGIN_CATALOG_URL {
            String::new()
        } else {
            current
        };
        self.source_input.update(cx, |input, cx| {
            input.set_value(value, window, cx);
        });
        if self.source_error_unseen {
            self.source_error_unseen = false;
        } else {
            self.source_error = None;
        }
        self.source_pending = None;
        self.source_dialog_open = true;
        self.source_dialog_generation = self.source_dialog_generation.wrapping_add(1);
        let generation = self.source_dialog_generation;
        let owner = cx.entity().downgrade();
        let window_handle = self.window_handle;
        cx.defer(move |app| {
            let _ = window_handle.update(app, |_, window, app| {
                if let Some(page) = owner.upgrade() {
                    page.update(app, |page, cx| {
                        if page.source_dialog_open && page.source_dialog_generation == generation {
                            page.present_source_dialog(window, cx);
                        }
                    });
                }
            });
        });
        cx.notify();
    }

    /// 使用窗口级 Kit Dialog 编辑目录地址；焦点、Escape 与 Enter 提交及状态重置均由页面闭环维护。
    ///
    /// @author kongweiguang
    fn present_source_dialog(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.active || !self.source_dialog_open {
            self.source_dialog_open = false;
            return;
        }
        let owner = cx.entity().downgrade();
        let input = self.source_input.clone();
        let cancel_owner = owner.clone();
        let save_owner = owner.clone();
        let restore_owner = owner.clone();
        let ok_owner = owner.clone();
        let esc_owner = owner.clone();
        let close_owner = owner.clone();
        window.open_dialog(cx, move |dialog, window, app| {
            let theme = ThemeTokens::current(window, app).for_settings();
            let rem = window.rem_size();
            let dialog_width = rems(30.).to_pixels(rem).min(
                (window.viewport_size().width - theme.metrics.dialog_padding * 2.)
                    .max(rems(17.5).to_pixels(rem)),
            );
            let (saving, error, current) = owner
                .upgrade()
                .map(|page| {
                    let page = page.read(app);
                    (
                        page.source_saving,
                        page.source_error.clone(),
                        page.service.source_url(),
                    )
                })
                .unwrap_or((false, None, String::new()));
            let cancel_owner = cancel_owner.clone();
            let save_owner = save_owner.clone();
            let restore_owner = restore_owner.clone();
            let ok_owner = ok_owner.clone();
            let esc_owner = esc_owner.clone();
            let close_owner = close_owner.clone();
            let input = input.clone();
            dialog
                .centered()
                .width(dialog_width)
                .bg(theme.panel)
                .close_button(false)
                .overlay_closable(false)
                .title(
                    div()
                        .text_size(theme.text_heading)
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(theme.foreground)
                        .child(crate::locale::text("商店来源", "Extension store source")),
                )
                .child(
                    div()
                        .w_full()
                        .min_w(px(0.))
                        .flex()
                        .flex_col()
                        .gap(theme.metrics.gap * 1.5)
                        .child(
                            div()
                                .text_size(theme.text_xs)
                                .text_color(theme.muted)
                                .child(crate::locale::text(
                                    "留空使用官方来源。支持 HTTP(S) 地址，可指向局域网或本机服务。",
                                    "Leave empty to use the official source. HTTP(S) URLs, including LAN or local services, are supported.",
                                )),
                        )
                        .child(
                            Input::new(&input)
                                .cleanable(true)
                                .disabled(saving)
                                .bg(theme.field_surface())
                                .border_color(theme.strong_border())
                                .rounded(theme.control_radius)
                                .w_full(),
                        )
                        .child(
                            div()
                                .w_full()
                                .min_w(px(0.))
                                .truncate()
                                .text_size(theme.text_xs)
                                .text_color(theme.muted)
                                .child(crate::locale::text(
                                    format!("当前来源 · {current}"),
                                    format!("Current source · {current}"),
                                )),
                        )
                        .when_some(error, |body, error| {
                            body.child(
                                div()
                                    .text_size(theme.text_xs)
                                    .text_color(theme.error)
                                    .child(error),
                            )
                        }),
                )
                .footer(
                    div()
                        .w_full()
                        .flex()
                        .flex_wrap()
                        .items_center()
                        .justify_between()
                        .gap(theme.metrics.gap)
                        .child(
                            Button::new("extensions-source-restore")
                                .ghost()
                                .label(crate::locale::text(
                                    "恢复官方默认",
                                    "Restore official default",
                                ))
                                .disabled(saving)
                                .debug_selector(|| "extensions-source-restore".into())
                                .on_click(move |_, window, app| {
                                    if let Some(page) = restore_owner.upgrade() {
                                        page.update(app, |page, cx| {
                                            page.source_input.update(cx, |input, cx| {
                                                input.set_value("", window, cx);
                                            });
                                            page.request_source_save(cx);
                                        });
                                    }
                                }),
                        )
                        .child(
                            crate::ui_surface::dialog_actions(theme)
                                .child(
                                    Button::new("extensions-source-cancel")
                                        .label(crate::locale::text("取消", "Cancel"))
                                        .disabled(saving)
                                        .debug_selector(|| "extensions-source-cancel".into())
                                        .on_click(move |_, window, app| {
                                            window.close_dialog(app);
                                            if let Some(page) = cancel_owner.upgrade() {
                                                page.update(app, |page, cx| {
                                                    page.clear_source_dialog(cx)
                                                });
                                            }
                                        }),
                                )
                                .child(
                                    Button::new("extensions-source-save")
                                        .primary()
                                        .label(if saving {
                                            crate::locale::text("保存中…", "Saving…")
                                        } else {
                                            crate::locale::text("保存", "Save")
                                        })
                                        .disabled(saving)
                                        .debug_selector(|| "extensions-source-save".into())
                                        .on_click(move |_, _, app| {
                                            if let Some(page) = save_owner.upgrade() {
                                                page.update(app, |page, cx| {
                                                    page.request_source_save(cx)
                                                });
                                            }
                                        }),
                                ),
                        ),
                )
                .on_ok(move |_, _, app| {
                    if let Some(page) = ok_owner.upgrade() {
                        page.update(app, |page, cx| page.request_source_save(cx));
                    }
                    // Enter 触发保存；保持弹层开启，等待设置回执成功后再关闭或展示错误。
                    false
                })
                .on_cancel(move |_, _, app| {
                    let saving = esc_owner
                        .upgrade()
                        .is_some_and(|page| page.read(app).source_saving);
                    if saving {
                        return false;
                    }
                    if let Some(page) = esc_owner.upgrade() {
                        page.update(app, |page, cx| page.clear_source_dialog(cx));
                    }
                    true
                })
                .on_close(move |_, _, app| {
                    if let Some(page) = close_owner.upgrade() {
                        page.update(app, |page, cx| page.clear_source_dialog(cx));
                    }
                })
        });
        let focus = self.source_input.read(cx).focus_handle(cx);
        window.focus(&focus, cx);
    }

    /// 提交来源保存：页面只做忙碌门禁和去空白，URL 校验与落盘交给设置面板。
    ///
    /// @author kongweiguang
    pub(super) fn request_source_save(&mut self, cx: &mut Context<Self>) {
        if self.source_saving
            || self.busy
            || self.writing
            || self.inspecting
            || self.batch.is_some()
        {
            return;
        }
        let url = self.source_input.read(cx).value().trim().to_owned();
        self.source_saving = true;
        self.source_error = None;
        self.source_error_unseen = false;
        self.source_pending = Some(url.clone());
        let owner = cx.entity().downgrade();
        cx.defer(move |app| {
            if let Some(page) = owner.upgrade() {
                page.update(app, |page, cx| {
                    if page.source_pending.as_deref() == Some(url.as_str()) {
                        cx.emit(ExtensionsEvent::CatalogSourceSaveRequested { url: url.clone() });
                    }
                });
            }
        });
        cx.notify();
    }

    /// 关闭来源弹层：先作废未执行的打开回调，再延迟关闭窗口级 Dialog；
    /// 若弹层此前处于可见且非保存中态，同时清零已展示过的旧报错，避免重开残留。
    ///
    /// @author kongweiguang
    pub(super) fn close_source_dialog(&mut self, cx: &mut Context<Self>) {
        let was_open = self.source_dialog_open;
        self.source_dialog_open = false;
        self.source_dialog_generation = self.source_dialog_generation.wrapping_add(1);
        if was_open && !self.source_saving {
            self.source_error = None;
            self.source_error_unseen = false;
        }
        if was_open {
            let window_handle = self.window_handle;
            cx.defer(move |app| {
                let _ = window_handle.update(app, |_, window, cx| window.close_dialog(cx));
            });
        }
        cx.notify();
    }

    /// 按钮或 Escape 已由 Kit 关闭弹层，这里清理页面状态、旧报错并作废延迟打开。
    ///
    /// @author kongweiguang
    fn clear_source_dialog(&mut self, cx: &mut Context<Self>) {
        self.source_dialog_open = false;
        self.source_dialog_generation = self.source_dialog_generation.wrapping_add(1);
        self.source_error = None;
        self.source_error_unseen = false;
        cx.notify();
    }

    /// 设置保存成功且快照确实包含本次 URL 后才切换运行态来源。
    ///
    /// @author kongweiguang
    pub(crate) fn apply_catalog_source(&mut self, url: &str, cx: &mut Context<Self>) {
        if self.source_pending.as_deref() != Some(url) {
            return;
        }
        match self.service.set_source_url(url) {
            Ok(()) => {
                self.source_saving = false;
                self.source_pending = None;
                self.source_error = None;
                self.source_error_unseen = false;
                self.close_source_dialog(cx);
                self.invalidate_for_source_change(cx);
                if self.active {
                    self.refresh_catalog(false, cx);
                }
                cx.notify();
            }
            Err(error) => {
                self.source_saving = false;
                self.source_pending = None;
                self.source_error = Some(error.public_message().to_owned());
                self.source_error_unseen = !self.source_dialog_open;
                cx.notify();
            }
        }
    }

    /// 设置保存失败时保留弹层与输入，只显示原因；当前生效来源保持不变。
    /// 若失败回执到达时弹层已收起，标记为未读以防下次打开时被误清空。
    ///
    /// @author kongweiguang
    pub(crate) fn fail_catalog_source_save(&mut self, message: String, cx: &mut Context<Self>) {
        self.source_saving = false;
        self.source_pending = None;
        self.source_error = Some(message);
        self.source_error_unseen = !self.source_dialog_open;
        cx.notify();
    }

    /// 来源切换后旧目录及其派生状态全部属于旧来源，必须整体失效。
    ///
    /// @author kongweiguang
    fn invalidate_for_source_change(&mut self, cx: &mut Context<Self>) {
        if let Some(token) = self.catalog_cancel.take() {
            token.cancel();
        }
        self.catalog_generation = self.catalog_generation.wrapping_add(1);
        self.catalog = None;
        self.offline = false;
        self.catalog_error = None;
        self.source_error = None;
        self.source_error_unseen = false;
        self.refreshing = false;
        self.initial_catalog_loading = false;
        if let Some(token) = self.readme_cancel.take() {
            token.cancel();
        }
        self.readme_generation = self.readme_generation.wrapping_add(1);
        self.readme = None;
        self.readme_plugin = None;
        self.readme_error = None;
        self.readme_attempted = false;
        self.selected = None;
        self.filter.category = None;
        self.back_to_list = false;
        self.retry_operation = None;
        self.retry_batch = false;
        self.feedback_entry = None;
        self.status = None;
        self.status_is_warning = false;
        self.confirmation = None;
        self.dialog_open = false;
        self.dialog_generation = self.dialog_generation.wrapping_add(1);
        if !self.writing {
            self.busy = false;
        }
        cx.notify();
    }
}
