//! 工作台启动自愈提示：以可关闭浮层说明隔离、独立目录或备份重启结果。
//!
//! 提示只消费应用层摘要并通过宿主回调打开备份目录，不直接访问文件系统或启动进程。
//!
//! @author kongweiguang

use gpui_kit::{
    AnyElement, ClickEvent, ClipboardItem, Context, Window,
    assets::IconName,
    component::{
        ActiveTheme as _, FocusableExt as _,
        button::{Button, ButtonVariants as _},
        tooltip::Tooltip,
    },
    div,
    prelude::*,
    px, rems,
};
use kerminal_application::data_migration::StartupRecoverySummary;

use super::RootView;
use crate::{
    locale::text,
    recovery::{
        StartupRecoveryBackupTarget, StartupRecoveryDirectoryHandler, WorkbenchRecoveryNotice,
        workbench_notice,
    },
    theme::ThemeTokens,
};

impl RootView {
    /// 注入启动自愈摘要；空摘要不占工作台提示位，摘要变化会重新允许用户查看。
    ///
    /// @author kongweiguang
    pub fn set_startup_recovery_summary(
        &mut self,
        summary: Option<StartupRecoverySummary>,
        cx: &mut Context<Self>,
    ) {
        let summary = summary.filter(|summary| !summary.is_empty());
        if self.startup_recovery_summary == summary {
            return;
        }
        self.startup_recovery_summary = summary;
        self.startup_recovery_notice_dismissed = false;
        self.startup_recovery_open_error = None;
        self.startup_recovery_backup_display_path = None;
        cx.notify();
    }

    /// 注入打开恢复/备份目录的桌面宿主回调；缺失时提示仍可见但会说明无法打开目录。
    ///
    /// @author kongweiguang
    pub fn set_startup_recovery_directory_handler(
        &mut self,
        handler: Option<StartupRecoveryDirectoryHandler>,
        cx: &mut Context<Self>,
    ) {
        self.startup_recovery_directory_handler = handler;
        cx.notify();
    }

    /// 桌面启动协调器一次性设置摘要与打开目录回调，避免新增 RootViewEvent 破坏既有宿主匹配。
    ///
    /// @author kongweiguang
    pub fn set_startup_recovery_notice(
        &mut self,
        summary: Option<StartupRecoverySummary>,
        on_open_backup_dir: Option<StartupRecoveryDirectoryHandler>,
        cx: &mut Context<Self>,
    ) {
        self.startup_recovery_directory_handler = on_open_backup_dir;
        let summary = summary.filter(|summary| !summary.is_empty());
        if self.startup_recovery_summary != summary {
            self.startup_recovery_summary = summary;
            self.startup_recovery_notice_dismissed = false;
            self.startup_recovery_open_error = None;
            self.startup_recovery_backup_display_path = None;
        }
        cx.notify();
    }

    /// 记录桌面后台打开目录的结果；失败时保留可读原因，成功或重试时可传 `None` 清除。
    ///
    /// @author kongweiguang
    pub fn report_startup_recovery_open_error(
        &mut self,
        error: Option<String>,
        cx: &mut Context<Self>,
    ) {
        self.startup_recovery_open_error = error
            .map(|message| message.trim().to_owned())
            .filter(|message| !message.is_empty());
        cx.notify();
    }

    /// 注入桌面已解析的备份目录路径；未注入时复制按钮诚实回退到摘要中的相对路径或目录名。
    ///
    /// @author kongweiguang
    pub fn set_startup_recovery_backup_display_path(
        &mut self,
        path: Option<String>,
        cx: &mut Context<Self>,
    ) {
        self.startup_recovery_backup_display_path = path
            .map(|path| path.trim().to_owned())
            .filter(|path| !path.is_empty());
        cx.notify();
    }

    /// 把打开备份目录请求交还桌面宿主；没有回调时给出诚实的手动路径，不假装已打开。
    ///
    /// @author kongweiguang
    fn open_startup_recovery_backup_directory(
        &mut self,
        target: StartupRecoveryBackupTarget,
        cx: &mut Context<Self>,
    ) {
        let handler = self.startup_recovery_directory_handler.clone();
        if let Some(handler) = handler {
            self.startup_recovery_open_error = None;
            handler(target);
        } else {
            self.startup_recovery_open_error = Some(
                text(
                    "当前宿主无法打开备份目录，请使用下方复制路径手动前往。",
                    "This host can't open the backup folder. Use Copy path below to open it manually.",
                )
                .to_string(),
            );
        }
        cx.notify();
    }
}

/// 在现有工作台浮层槽位绘制自愈提示；绝对定位不挤动终端、侧栏或工具面板布局。
///
/// @author kongweiguang
pub(super) fn render_startup_recovery_notice(
    root: &RootView,
    theme: ThemeTokens,
    right_rail_width: f32,
    window: &Window,
    cx: &mut Context<RootView>,
) -> Option<AnyElement> {
    if root.startup_recovery_notice_dismissed {
        return None;
    }
    let summary = root.startup_recovery_summary.as_ref()?;
    let WorkbenchRecoveryNotice {
        lines,
        degraded,
        backup_name,
        backup_target,
    } = workbench_notice(summary);
    let panel_padding = theme.metrics.panel_padding.as_f32();
    let available_width =
        (window.viewport_size().width.as_f32() - right_rail_width - panel_padding * 2.0).max(1.0);
    let width = available_width.min(26.0 * window.rem_size().as_f32());

    let mut content = div().flex().flex_col().gap(rems(0.25)).min_w(px(0.));
    for line in lines {
        content = content.child(
            div()
                .text_size(theme.text_sm)
                .text_color(theme.foreground)
                .child(line),
        );
    }
    if let Some(degraded) = degraded {
        content = content.child(
            div()
                .text_size(theme.text_xs)
                .text_color(theme.muted)
                .child(degraded),
        );
    }
    if let Some(backup_name) = backup_name {
        let tooltip = backup_name.clone();
        content = content.child(
            div()
                .id("startup-recovery-notice-backup-name")
                .w_full()
                .min_w(px(0.))
                .overflow_hidden()
                .whitespace_nowrap()
                .text_ellipsis()
                .font_family(cx.theme().mono_font_family.clone())
                .text_size(theme.text_xs)
                .text_color(theme.muted)
                .tooltip(move |window, cx| Tooltip::new(tooltip.clone()).build(window, cx))
                .child(backup_name),
        );
    }

    let copy_path = root
        .startup_recovery_backup_display_path
        .clone()
        .or_else(|| {
            backup_target.as_ref().map(|target| match target {
                StartupRecoveryBackupTarget::RecoveryDirectory(path)
                | StartupRecoveryBackupTarget::PreviousRootBackup(path) => path.clone(),
            })
        });
    if let Some(error) = root.startup_recovery_open_error.as_deref() {
        content = content.child(
            div()
                .id("startup-recovery-notice-open-error")
                .debug_selector(|| "startup-recovery-notice-open-error".to_owned())
                .w_full()
                .min_w(px(0.))
                .max_h(rems(4.))
                .overflow_y_scroll()
                .whitespace_normal()
                .text_size(theme.text_xs)
                .text_color(theme.error)
                .child(text(
                    format!("打开备份目录失败：{error}"),
                    format!("Couldn't open backup folder: {error}"),
                )),
        );
    }

    let mut actions = div()
        .flex()
        .flex_wrap()
        .items_center()
        .gap(theme.metrics.gap);
    if root.startup_recovery_open_error.is_some()
        && let Some(path) = copy_path
    {
        let label = text("复制路径", "Copy path");
        actions = actions.child(
            Button::new("startup-recovery-notice-copy-path")
                .compact()
                .outline()
                .icon(IconName::Copy)
                .label(label.clone())
                .accessibility_label(label)
                .tab_stop(true)
                .focus_ring(true)
                .on_click(cx.listener(move |root, _: &ClickEvent, _window, cx| {
                    cx.write_to_clipboard(ClipboardItem::new_string(path.clone()));
                    // 相同文案再次复制也要重计提示代次，避免按钮看起来没有响应。
                    root.status = None;
                    root.status_toast_observed = None;
                    root.status_toast_revision = root.status_toast_revision.wrapping_add(1).max(1);
                    root.status = Some(text("已复制备份目录路径", "Backup folder path copied"));
                    cx.notify();
                })),
        );
    }
    if let Some(target) = backup_target {
        let label = text("打开备份目录", "Open backup folder");
        actions = actions.child(
            Button::new("startup-recovery-notice-open-directory")
                .compact()
                .outline()
                .icon(IconName::FolderOpen)
                .label(label.clone())
                .accessibility_label(label)
                .tab_stop(true)
                .focus_ring(true)
                .on_click(cx.listener(move |root, _: &ClickEvent, _window, cx| {
                    root.open_startup_recovery_backup_directory(target.clone(), cx);
                })),
        );
    }
    let dismiss_label = text("知道了", "Got it");
    actions = actions.child(
        Button::new("startup-recovery-notice-dismiss")
            .compact()
            .ghost()
            .label(dismiss_label.clone())
            .accessibility_label(dismiss_label)
            .tab_stop(true)
            .focus_ring(true)
            .on_click(cx.listener(|root, _: &ClickEvent, _window, cx| {
                root.startup_recovery_notice_dismissed = true;
                cx.notify();
            })),
    );

    let panel = div()
        .id("startup-recovery-notice")
        .debug_selector(|| "startup-recovery-notice".to_owned())
        .absolute()
        .top(theme.metrics.panel_padding)
        .right(px(right_rail_width + panel_padding))
        .w(px(width))
        .flex()
        .flex_col()
        .gap(theme.metrics.gap)
        .p(theme.metrics.panel_padding)
        .rounded(theme.radius)
        .border_1()
        .border_color(theme.border)
        .bg(theme.floating_surface)
        .shadow_md()
        .text_color(theme.foreground)
        .role(gpui_kit::Role::Status)
        .child(content)
        .child(actions);
    Some(crate::ui_backdrop::floating_surface(
        panel,
        theme,
        theme.radius,
    ))
}

#[cfg(test)]
#[path = "../../tests/unit/startup_recovery_notice.rs"]
mod tests;
