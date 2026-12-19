//! 原生启动恢复窗口；在日志、设置与普通运行态服务之前独立渲染。
//!
//! 视图只消费应用层纯展示输入并发出用户意图，不直接访问文件系统、进程或迁移仓储。
//!
//! @author kongweiguang

use std::time::Duration;

use gpui_kit::{
    AnyElement, ClickEvent, ClipboardItem, Context, EventEmitter, FocusHandle, IntoElement,
    KeyDownEvent, Render, SharedString, Subscription, Window,
    assets::IconName,
    component::{
        Disableable as _, FocusableExt as _, Icon, Theme as KitTheme,
        button::{Button, ButtonVariants as _},
        tooltip::Tooltip,
    },
    div,
    prelude::*,
    px, rems,
};
use kerminal_application::{
    data_migration::{DataMigrationInspection, RecoveryAction},
    preferences::{AppColorScheme, InterfaceLanguage, ThemeMode},
};

use crate::{
    locale::{apply_interface_language, text},
    theme::{ThemeTokens, apply_app_theme},
};

mod presentation;

pub(crate) use presentation::{RecoveryHeadline, RecoveryTone};

/// 启动恢复时数据目录的真实变更状态；文案必须跟随状态，不能把部分变更说成完全未修改。
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub enum StartupRecoveryDataState {
    /// 尚未移动、覆盖或初始化任何原始数据。
    #[default]
    Untouched,
    /// 自动恢复或事务已产生部分变更，可能已有文件移入恢复目录。
    PartialMutation { backup_location: Option<String> },
    /// 原目录已整体移到同级备份目录，但后续初始化尚未完成。
    PreviousRootBackedUp { backup_directory_name: String },
}

/// 恢复窗口展示所需的纯展示输入，不包含文件系统句柄或内部路径变更计划。
#[derive(Clone, Debug, Default)]
pub struct StartupRecoveryPresentation {
    /// 面向用户的数据目录展示文本，例如 `~/.kerminal`。
    pub data_root_display: String,
    /// 预检结果；预检自身失败时为 `None`，由 `headline_error` 提供人话原因。
    pub inspection: Option<DataMigrationInspection>,
    /// 预检失败时的可读原因，例如目录被占用或读取失败。
    pub headline_error: Option<String>,
    /// 已脱敏、可复制与滚动查看的诊断 JSON。
    pub diagnostic_json: String,
    /// 仅当数据根归属已确认时才允许“备份并全新启动”。
    pub allow_backup_and_initialize: bool,
    /// 数据目录的真实变更状态；默认 `Untouched` 只用于确实尚未变更的场景。
    pub data_state: StartupRecoveryDataState,
    /// 宿主是否允许用户显式选择独立数据目录；为 true 时始终提供该安全出口。
    pub allow_isolated_workspace: bool,
    /// 启动前已读取的主题偏好；缺失时跟随系统，避免恢复窗口读取设置文件。
    pub preferred_theme_mode: Option<ThemeMode>,
    /// 启动前已读取的语言偏好；缺失时跟随系统语言。
    pub preferred_language: Option<InterfaceLanguage>,
}

impl StartupRecoveryPresentation {
    /// 沿用既有五个必需输入构造展示 DTO，新字段使用安全默认值，便于宿主逐步接线。
    ///
    /// @author kongweiguang
    pub fn new(
        data_root_display: impl Into<String>,
        inspection: Option<DataMigrationInspection>,
        headline_error: Option<String>,
        diagnostic_json: impl Into<String>,
        allow_backup_and_initialize: bool,
    ) -> Self {
        Self {
            data_root_display: data_root_display.into(),
            inspection,
            headline_error,
            diagnostic_json: diagnostic_json.into(),
            allow_backup_and_initialize,
            ..Default::default()
        }
    }
}

/// 恢复操作在途状态；非空闲时禁用重入并在对应按钮上显示加载指示器。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum StartupRecoveryBusyState {
    #[default]
    Idle,
    Retrying,
    Resuming,
    OpeningIsolated,
    BackingUpAndInitializing,
}

/// 恢复窗口向桌面协调器发出的用户意图；窗口不自行关闭进程或改写磁盘。
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum StartupRecoveryEvent {
    ActionRequested(RecoveryAction),
    OpenDirectoryRequested,
}

/// 宿主注入的内联反馈；错误与确认共用固定高度槽位，避免出现/消失挤动布局。
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum StartupRecoveryFeedback {
    Error(String),
    Info(String),
}

impl StartupRecoveryFeedback {
    /// 以可读失败原因构造内联反馈。
    ///
    /// @author kongweiguang
    pub fn error(message: impl Into<String>) -> Self {
        Self::Error(message.into())
    }

    /// 以非阻塞确认信息构造内联反馈。
    ///
    /// @author kongweiguang
    pub fn info(message: impl Into<String>) -> Self {
        Self::Info(message.into())
    }
}

/// 独立启动恢复视图；可独立于普通工作台、日志和设置服务创建。
pub struct StartupRecoveryView {
    presentation: StartupRecoveryPresentation,
    busy: StartupRecoveryBusyState,
    inline_feedback: Option<StartupRecoveryFeedback>,
    details_expanded: bool,
    backup_confirmation_open: bool,
    copied: bool,
    copied_revision: u64,
    focus_handle: FocusHandle,
    primary_focus_handle: FocusHandle,
    backup_cancel_focus: FocusHandle,
    /// 次级页脚中的备份按钮独立持有焦点，取消确认时可精确回到触发按钮。
    backup_trigger_focus_handle: FocusHandle,
    /// 记录本次确认确实由主按钮还是次级按钮打开，避免取消后焦点跳到无关控件。
    backup_confirmation_trigger: Option<FocusHandle>,
    _appearance_subscription: Subscription,
}

impl StartupRecoveryView {
    /// 创建独立恢复视图；优先使用宿主已读取的偏好，缺失时才回退系统外观与语言。
    ///
    /// @author kongweiguang
    pub fn new(
        presentation: StartupRecoveryPresentation,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        if cx.try_global::<KitTheme>().is_none() {
            crate::init(cx);
        }
        let theme_mode = presentation
            .preferred_theme_mode
            .unwrap_or(ThemeMode::System);
        let language = presentation
            .preferred_language
            .unwrap_or(InterfaceLanguage::System);
        apply_interface_language(language, &startup_system_locale());
        apply_app_theme(
            theme_mode,
            AppColorScheme::Kerminal,
            window.appearance(),
            cx,
        );
        let appearance_subscription = cx.observe_window_appearance(window, move |_, window, cx| {
            apply_app_theme(
                theme_mode,
                AppColorScheme::Kerminal,
                window.appearance(),
                cx,
            );
            cx.notify();
        });
        let focus_handle = cx.focus_handle();
        let primary_focus_handle = cx.focus_handle().tab_stop(true);
        let backup_cancel_focus = cx.focus_handle().tab_stop(true);
        let backup_trigger_focus_handle = cx.focus_handle().tab_stop(true);
        let view_entity = cx.entity();
        window.on_window_should_close(cx, move |_window, app| {
            view_entity.update(app, |view, cx| {
                view.request_exit_from_window(cx);
            });
            false
        });
        window.focus(&primary_focus_handle, cx);
        Self {
            presentation,
            busy: StartupRecoveryBusyState::Idle,
            inline_feedback: None,
            details_expanded: false,
            backup_confirmation_open: false,
            copied: false,
            copied_revision: 0,
            focus_handle,
            primary_focus_handle,
            backup_cancel_focus,
            backup_trigger_focus_handle,
            backup_confirmation_trigger: None,
            _appearance_subscription: appearance_subscription,
        }
    }

    /// 用最新预检结果刷新窗口；旧确认步骤立即作废，避免对已变化的目录提交备份。
    ///
    /// @author kongweiguang
    pub fn update_presentation(
        &mut self,
        presentation: StartupRecoveryPresentation,
        cx: &mut Context<Self>,
    ) {
        let changed = self.presentation.data_root_display != presentation.data_root_display
            || self.presentation.inspection != presentation.inspection
            || self.presentation.headline_error != presentation.headline_error
            || self.presentation.diagnostic_json != presentation.diagnostic_json
            || self.presentation.allow_backup_and_initialize
                != presentation.allow_backup_and_initialize
            || self.presentation.data_state != presentation.data_state
            || self.presentation.allow_isolated_workspace != presentation.allow_isolated_workspace;
        self.presentation = presentation;
        self.backup_confirmation_open = false;
        self.backup_confirmation_trigger = None;
        if changed {
            self.copied = false;
            self.copied_revision = self.copied_revision.wrapping_add(1).max(1);
        }
        cx.notify();
    }

    /// 同步宿主侧操作进度；进入或切换忙态时收起旧确认与旧错误，空闲后由宿主显式反馈结果。
    ///
    /// @author kongweiguang
    pub fn set_busy(&mut self, busy: StartupRecoveryBusyState, cx: &mut Context<Self>) {
        let changed = self.busy != busy;
        self.busy = busy;
        if busy != StartupRecoveryBusyState::Idle {
            self.backup_confirmation_open = false;
            self.backup_confirmation_trigger = None;
            if changed {
                self.inline_feedback = None;
            }
        }
        cx.notify();
    }

    /// 设置宿主级内联反馈，例如重试失败原因或备份前校验错误。
    ///
    /// @author kongweiguang
    pub fn set_inline_feedback(
        &mut self,
        feedback: Option<StartupRecoveryFeedback>,
        cx: &mut Context<Self>,
    ) {
        self.inline_feedback = feedback;
        cx.notify();
    }

    /// 当前展示输入的只读访问器，供宿主核对迟到回执与窗口状态。
    ///
    /// @author kongweiguang
    pub fn presentation(&self) -> &StartupRecoveryPresentation {
        &self.presentation
    }

    /// 当前忙态只读访问器；空闲才允许派发新的恢复动作。
    ///
    /// @author kongweiguang
    pub fn busy_state(&self) -> StartupRecoveryBusyState {
        self.busy
    }

    /// 当前内联反馈只读访问器。
    ///
    /// @author kongweiguang
    pub fn inline_feedback(&self) -> Option<&StartupRecoveryFeedback> {
        self.inline_feedback.as_ref()
    }

    /// 技术详情是否展开；默认折叠以保持首屏安静。
    ///
    /// @author kongweiguang
    pub fn is_details_expanded(&self) -> bool {
        self.details_expanded
    }

    /// 备份确认条是否展开；用于宿主或测试确认两步门禁状态。
    ///
    /// @author kongweiguang
    pub fn is_backup_confirmation_open(&self) -> bool {
        self.backup_confirmation_open
    }

    /// 从窗口关闭按钮或系统关闭事件发起退出；操作在途时忽略，防止中断写事务。
    ///
    /// @author kongweiguang
    fn request_exit_from_window(&mut self, cx: &mut Context<Self>) {
        if self.busy != StartupRecoveryBusyState::Idle {
            return;
        }
        cx.emit(StartupRecoveryEvent::ActionRequested(RecoveryAction::Exit));
    }

    /// 统一处理主按钮与次级按钮；备份动作只打开内联确认，不直接发出写请求。
    ///
    /// @author kongweiguang
    fn request_action(
        &mut self,
        action: RecoveryAction,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.busy != StartupRecoveryBusyState::Idle {
            return;
        }
        match action {
            RecoveryAction::CopyDiagnostics => self.copy_diagnostics(cx),
            RecoveryAction::OpenDataDirectory => {
                cx.emit(StartupRecoveryEvent::OpenDirectoryRequested);
            }
            RecoveryAction::BackupAndInitialize => {
                if !self.presentation.allow_backup_and_initialize {
                    return;
                }
                let trigger = if presentation::primary_action(&self.presentation)
                    == RecoveryAction::BackupAndInitialize
                {
                    self.primary_focus_handle.clone()
                } else {
                    self.backup_trigger_focus_handle.clone()
                };
                self.backup_confirmation_trigger = Some(trigger);
                self.backup_confirmation_open = true;
                self.inline_feedback = None;
                window.focus(&self.backup_cancel_focus, cx);
                cx.notify();
            }
            RecoveryAction::Exit => {
                cx.emit(StartupRecoveryEvent::ActionRequested(RecoveryAction::Exit));
            }
            RecoveryAction::OpenIsolatedWorkspace => {
                if !self.presentation.allow_isolated_workspace {
                    return;
                }
                cx.emit(StartupRecoveryEvent::ActionRequested(action));
            }
            RecoveryAction::Retry | RecoveryAction::ResumeTransaction => {
                cx.emit(StartupRecoveryEvent::ActionRequested(action));
            }
        }
    }

    /// 确认备份并全新启动；关闭确认条后才把明确意图交给桌面协调器执行。
    ///
    /// @author kongweiguang
    fn confirm_backup_and_initialize(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.busy != StartupRecoveryBusyState::Idle
            || !self.backup_confirmation_open
            || !self.presentation.allow_backup_and_initialize
        {
            return;
        }
        self.backup_confirmation_open = false;
        self.backup_confirmation_trigger = None;
        window.focus(&self.primary_focus_handle, cx);
        cx.emit(StartupRecoveryEvent::ActionRequested(
            RecoveryAction::BackupAndInitialize,
        ));
        cx.notify();
    }

    /// 取消内联确认并回到触发前的键盘位置，不产生任何文件变更意图。
    ///
    /// @author kongweiguang
    fn cancel_backup_confirmation(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.backup_confirmation_open {
            return;
        }
        self.backup_confirmation_open = false;
        let trigger = self.backup_confirmation_trigger.take();
        if let Some(trigger) = trigger {
            window.focus(&trigger, cx);
        } else {
            window.focus(&self.focus_handle, cx);
        }
        cx.notify();
    }

    /// 写入系统剪贴板并显示短暂确认；分代计时器防止迟到关闭清掉新的复制结果。
    ///
    /// @author kongweiguang
    fn copy_diagnostics(&mut self, cx: &mut Context<Self>) {
        if self.presentation.diagnostic_json.trim().is_empty() {
            return;
        }
        cx.write_to_clipboard(ClipboardItem::new_string(
            self.presentation.diagnostic_json.clone(),
        ));
        self.copied = true;
        self.copied_revision = self.copied_revision.wrapping_add(1).max(1);
        let revision = self.copied_revision;
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(Duration::from_secs(2)).await;
            let _ = this.update(cx, |view, cx| {
                if view.copied_revision == revision && view.copied {
                    view.copied = false;
                    cx.notify();
                }
            });
        })
        .detach();
        cx.notify();
    }

    /// 绘制原生标题栏；Windows 使用与工作台一致的系统按钮命中区，其余平台沿用 Kit TitleBar。
    ///
    /// @author kongweiguang
    fn render_title_bar(
        &self,
        theme: &ThemeTokens,
        window: &Window,
        _cx: &mut Context<Self>,
    ) -> AnyElement {
        let title_content = div()
            .flex_1()
            .min_w(px(0.))
            .h_full()
            .px_3()
            .flex()
            .items_center()
            .gap_2()
            .text_color(theme.foreground)
            .child("Kerminal")
            .child(
                div()
                    .text_size(theme.text_xs)
                    .text_color(theme.muted)
                    .child(text("数据恢复", "Data recovery")),
            )
            .into_any_element();
        #[cfg(target_os = "windows")]
        {
            crate::root::windows_title_bar::windows_workbench_title_bar(
                title_content,
                None,
                theme.materials.chrome,
                *theme,
                window,
            )
        }
        #[cfg(not(target_os = "windows"))]
        {
            let _ = window;
            let view = _cx.entity();
            gpui_kit::component::TitleBar::new()
                .h(px(36.))
                .bg(theme.materials.chrome)
                .border_b_1()
                .border_color(theme.border)
                .on_close_window(move |_: &ClickEvent, _window, app| {
                    view.update(app, |view, cx| view.request_exit_from_window(cx));
                })
                .child(title_content)
                .into_any_element()
        }
    }

    /// 标题区只呈现人话说明与原始文件保留声明，不把内部错误码放进主标题。
    ///
    /// @author kongweiguang
    fn render_header(&self, theme: &ThemeTokens, headline: &RecoveryHeadline) -> AnyElement {
        let tone_color = match headline.tone {
            RecoveryTone::Error => theme.error,
            RecoveryTone::Warning => theme.warning,
            RecoveryTone::Accent => theme.accent,
        };
        div()
            .id("startup-recovery-header")
            .w_full()
            .min_w(px(0.))
            .flex()
            .flex_col()
            .gap(theme.metrics.gap)
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(theme.metrics.gap)
                    .child(
                        Icon::new(presentation::tone_icon(headline.tone))
                            .size(theme.text_title)
                            .text_color(tone_color),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(0.))
                            .text_size(theme.text_title)
                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                            .text_color(theme.foreground)
                            .child(headline.title.clone()),
                    ),
            )
            .child(
                div()
                    .w_full()
                    .min_w(px(0.))
                    .flex()
                    .flex_col()
                    .gap(rems(0.25))
                    .text_size(theme.text_sm)
                    .child(
                        div()
                            .text_color(theme.foreground)
                            .child(headline.body.clone()),
                    )
                    .child(
                        div()
                            .text_color(theme.muted)
                            .child(headline.reassurance.clone()),
                    ),
            )
            .into_any_element()
    }

    /// 摘要区使用单一弱表面承载目录与状态，路径等宽截断并保留完整 tooltip。
    ///
    /// @author kongweiguang
    fn render_summary(&self, theme: &ThemeTokens, mono_font: &SharedString) -> AnyElement {
        let data_root = {
            let trimmed = self.presentation.data_root_display.trim();
            if trimmed.is_empty() {
                text("未知数据目录", "Unknown data folder")
            } else {
                SharedString::from(trimmed.to_owned())
            }
        };
        let data_root_tooltip = data_root.clone();
        let status = presentation::status_summary(&self.presentation);
        let key_width = rems(7.);
        div()
            .id("startup-recovery-summary")
            .w_full()
            .min_w(px(0.))
            .flex()
            .flex_col()
            .gap(theme.metrics.gap)
            .p(theme.metrics.panel_padding)
            .rounded(theme.radius)
            .bg(theme.muted_surface())
            .child(
                div()
                    .w_full()
                    .flex()
                    .items_start()
                    .gap(theme.metrics.gap)
                    .child(
                        div()
                            .w(key_width)
                            .flex_shrink_0()
                            .text_size(theme.text_xs)
                            .text_color(theme.muted)
                            .child(text("数据目录", "Data folder")),
                    )
                    .child(
                        div()
                            .id("startup-recovery-data-root")
                            .flex_1()
                            .min_w(px(0.))
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .text_ellipsis()
                            .font_family(mono_font.clone())
                            .text_size(theme.text_xs)
                            .text_color(theme.foreground)
                            .tooltip(move |window, cx| {
                                Tooltip::new(data_root_tooltip.clone()).build(window, cx)
                            })
                            .child(data_root),
                    ),
            )
            .child(
                div()
                    .w_full()
                    .flex()
                    .items_start()
                    .gap(theme.metrics.gap)
                    .child(
                        div()
                            .w(key_width)
                            .flex_shrink_0()
                            .text_size(theme.text_xs)
                            .text_color(theme.muted)
                            .child(text("当前状态", "Current status")),
                    )
                    .child(
                        div()
                            .id("startup-recovery-status")
                            .flex_1()
                            .min_w(px(0.))
                            .text_size(theme.text_sm)
                            .text_color(theme.foreground)
                            .child(status),
                    ),
            )
            .into_any_element()
    }

    /// 工具动作行保持轻量；复制确认占用固定宽度槽位，不因出现或消失挤动按钮。
    ///
    /// @author kongweiguang
    fn render_utility_row(&self, theme: &ThemeTokens, cx: &mut Context<Self>) -> AnyElement {
        let open_label = text("打开数据目录", "Open data folder");
        let copy_label = text("复制诊断信息", "Copy diagnostics");
        let can_copy = !self.presentation.diagnostic_json.trim().is_empty();
        let copy_confirmation = if self.copied {
            text("已复制", "Copied")
        } else {
            SharedString::from("")
        };
        div()
            .id("startup-recovery-utility-row")
            .w_full()
            .min_w(px(0.))
            .flex()
            .flex_wrap()
            .items_center()
            .gap(theme.metrics.gap)
            .child(
                Button::new("startup-recovery-open-directory")
                    .compact()
                    .ghost()
                    .icon(IconName::FolderOpen)
                    .label(open_label.clone())
                    .accessibility_label(open_label)
                    .disabled(self.busy != StartupRecoveryBusyState::Idle)
                    .tab_stop(true)
                    .focus_ring(true)
                    .on_click(cx.listener(|view, _: &ClickEvent, window, cx| {
                        view.request_action(RecoveryAction::OpenDataDirectory, window, cx);
                    })),
            )
            .child(
                Button::new("startup-recovery-copy-diagnostics")
                    .compact()
                    .ghost()
                    .icon(IconName::Copy)
                    .label(copy_label.clone())
                    .accessibility_label(copy_label)
                    .disabled(!can_copy)
                    .tab_stop(true)
                    .focus_ring(true)
                    .on_click(cx.listener(|view, _: &ClickEvent, _window, cx| {
                        view.copy_diagnostics(cx);
                    })),
            )
            .child(div().flex_1().min_w(px(0.)))
            .child(
                div()
                    .id("startup-recovery-copy-confirmation")
                    .min_w(rems(4.5))
                    .flex()
                    .justify_end()
                    .text_size(theme.text_xs)
                    .text_color(theme.success)
                    .child(copy_confirmation),
            )
            .into_any_element()
    }

    /// 技术详情默认折叠；展开后结构化问题列表与有界诊断块独立滚动，不把整窗撑出视口。
    ///
    /// @author kongweiguang
    fn render_details(
        &self,
        theme: &ThemeTokens,
        mono_font: &SharedString,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let toggle_label = text("技术诊断", "Technical diagnostics");
        let toggle_icon = if self.details_expanded {
            IconName::ChevronDown
        } else {
            IconName::ChevronRight
        };
        let mut column = div()
            .id("startup-recovery-details-section")
            .w_full()
            .min_w(px(0.))
            .flex()
            .flex_col()
            .gap(theme.metrics.gap)
            .child(
                Button::new("startup-recovery-details-toggle")
                    .compact()
                    .ghost()
                    .icon(toggle_icon)
                    .label(toggle_label.clone())
                    .accessibility_label(toggle_label)
                    .aria_expanded(self.details_expanded)
                    .tab_stop(true)
                    .focus_ring(true)
                    .on_click(cx.listener(|view, _: &ClickEvent, _window, cx| {
                        view.details_expanded = !view.details_expanded;
                        cx.notify();
                    })),
            );
        if !self.details_expanded {
            return column.into_any_element();
        }

        let rows = self
            .presentation
            .inspection
            .as_ref()
            .map(presentation::issue_rows)
            .unwrap_or_default();
        let mut details = div()
            .id("startup-recovery-details")
            .w_full()
            .min_w(px(0.))
            .flex()
            .flex_col()
            .gap(theme.metrics.gap)
            .p(theme.metrics.panel_padding)
            .rounded(theme.radius)
            .bg(theme.muted_surface());
        if let Some(summary) = self
            .presentation
            .inspection
            .as_ref()
            .map(presentation::technical_summary)
        {
            details = details.child(
                div()
                    .id("startup-recovery-technical-summary")
                    .debug_selector(|| "startup-recovery-technical-summary".to_owned())
                    .w_full()
                    .min_w(px(0.))
                    .text_size(theme.text_xs)
                    .text_color(theme.muted)
                    .child(summary),
            );
        }
        if rows.is_empty() {
            details = details.child(
                div()
                    .text_size(theme.text_xs)
                    .text_color(theme.muted)
                    .child(text(
                        "没有更多诊断条目。",
                        "No additional diagnostic entries.",
                    )),
            );
        } else {
            for (index, row) in rows.into_iter().enumerate() {
                let presentation::RecoveryIssueRow {
                    subsystem,
                    description,
                    relative_path,
                } = row;
                let path_tooltip = relative_path.clone();
                details = details.child(
                    div()
                        .id(format!("startup-recovery-issue-{index}"))
                        .w_full()
                        .min_w(px(0.))
                        .flex()
                        .flex_col()
                        .gap(rems(0.25))
                        .child(
                            div()
                                .text_size(theme.text_xs)
                                .text_color(theme.muted)
                                .child(subsystem),
                        )
                        .child(
                            div()
                                .text_size(theme.text_sm)
                                .text_color(theme.foreground)
                                .child(description),
                        )
                        .when_some(relative_path, |row_element, path| {
                            row_element.child(
                                div()
                                    .id(format!("startup-recovery-issue-path-{index}"))
                                    .w_full()
                                    .min_w(px(0.))
                                    .overflow_hidden()
                                    .whitespace_nowrap()
                                    .text_ellipsis()
                                    .font_family(mono_font.clone())
                                    .text_size(theme.text_xs)
                                    .text_color(theme.muted)
                                    .when_some(path_tooltip, |element, tooltip| {
                                        element.tooltip(move |window, cx| {
                                            Tooltip::new(tooltip.clone()).build(window, cx)
                                        })
                                    })
                                    .child(path),
                            )
                        }),
                );
            }
        }

        let diagnostic = if self.presentation.diagnostic_json.trim().is_empty() {
            text("暂无诊断信息。", "No diagnostic details available.")
        } else {
            SharedString::from(self.presentation.diagnostic_json.clone())
        };
        let diagnostic_lines = diagnostic
            .split('\n')
            .map(|line| {
                let display = if line.is_empty() { " " } else { line };
                div()
                    .whitespace_normal()
                    .child(SharedString::from(display.to_owned()))
            })
            .collect::<Vec<_>>();
        details = details.child(
            div()
                .w_full()
                .min_w(px(0.))
                .flex()
                .flex_col()
                .gap(theme.metrics.gap)
                .child(
                    div()
                        .text_size(theme.text_xs)
                        .text_color(theme.muted)
                        .child(text("诊断信息", "Diagnostic details")),
                )
                .child(
                    div()
                        .id("startup-recovery-diagnostic")
                        .debug_selector(|| "startup-recovery-diagnostic".to_owned())
                        .w_full()
                        .min_w(px(0.))
                        .max_h(rems(12.))
                        .overflow_y_scroll()
                        .p(theme.metrics.gap)
                        .rounded(theme.radius_sm)
                        .bg(theme.code_surface())
                        .font_family(mono_font.clone())
                        .text_size(theme.text_xs)
                        .text_color(theme.foreground)
                        .flex()
                        .flex_col()
                        .children(diagnostic_lines),
                ),
        );
        column = column.child(details);
        column.into_any_element()
    }

    /// 宿主反馈保留固定高度槽位，长错误在内部滚动，绝不挤动居中的底部动作区。
    ///
    /// @author kongweiguang
    fn render_feedback(&self, theme: &ThemeTokens) -> AnyElement {
        let feedback = match self.inline_feedback.as_ref() {
            Some(StartupRecoveryFeedback::Error(message)) => Some((message.clone(), theme.error)),
            Some(StartupRecoveryFeedback::Info(message)) => Some((message.clone(), theme.success)),
            None => None,
        };
        let feedback_height = theme.metrics.control_height + theme.metrics.gap;
        let mut slot = div()
            .id("startup-recovery-feedback-slot")
            .debug_selector(|| "startup-recovery-feedback-slot".to_owned())
            .w_full()
            .min_w(px(0.))
            .h(feedback_height)
            .max_h(feedback_height)
            .overflow_y_scroll()
            .flex()
            .flex_col()
            .items_start();
        if let Some((message, color)) = feedback {
            slot = slot.child(
                div()
                    .w_full()
                    .min_w(px(0.))
                    .whitespace_normal()
                    .text_size(theme.text_xs)
                    .text_color(color)
                    .child(SharedString::from(message)),
            );
        }
        slot.into_any_element()
    }

    /// 内联确认条解释“移动原目录而非删除”的真实后果，取消与确认均保持键盘可达。
    ///
    /// @author kongweiguang
    fn render_confirmation(&self, theme: &ThemeTokens, cx: &mut Context<Self>) -> AnyElement {
        let cancel_label = text("取消", "Cancel");
        let confirm_label = text("确认备份并启动", "Back up and start fresh");
        div()
            .id("startup-recovery-backup-confirmation")
            .w_full()
            .min_w(px(0.))
            .flex()
            .flex_col()
            .gap(theme.metrics.gap)
            .p(theme.metrics.panel_padding)
            .rounded(theme.radius)
            .border_1()
            .border_color(theme.warning.opacity(0.35))
            .bg(theme.muted_surface())
            .child(
                div()
                    .text_size(theme.text_sm)
                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                    .text_color(theme.foreground)
                    .child(text(
                        "确认备份并全新启动？",
                        "Back up and start fresh?",
                    )),
            )
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(rems(0.25))
                    .text_size(theme.text_xs)
                    .text_color(theme.muted)
                    .child(text(
                        "原目录将被完整移动到同级时间戳备份目录，不会删除任何原始文件。",
                        "The original folder will be moved intact to a timestamped backup folder next to it. No original files will be deleted.",
                    ))
                    .child(text(
                        "随后将在原位置初始化干净的配置，并立即打开 Kerminal。",
                        "A clean configuration will then be initialized in the original location and Kerminal will open immediately.",
                    )),
            )
            .child(
                crate::ui_surface::dialog_actions(*theme)
                    .w_full()
                    .child(
                        Button::new("startup-recovery-backup-cancel")
                            .outline()
                            .label(cancel_label.clone())
                            .accessibility_label(cancel_label)
                            .track_focus(&self.backup_cancel_focus)
                            .tab_stop(true)
                            .focus_ring(true)
                            .on_click(cx.listener(|view, _: &ClickEvent, window, cx| {
                                view.cancel_backup_confirmation(window, cx);
                            })),
                    )
                    .child(
                        Button::new("startup-recovery-backup-confirm")
                            .primary()
                            .label(confirm_label.clone())
                            .accessibility_label(confirm_label)
                            .tab_stop(true)
                            .focus_ring(true)
                            .disabled(self.busy != StartupRecoveryBusyState::Idle)
                            .on_click(cx.listener(|view, _: &ClickEvent, window, cx| {
                                view.confirm_backup_and_initialize(window, cx);
                            })),
                    ),
            )
            .into_any_element()
    }

    /// 动作按钮共用同一图标槽位与加载规则；主按钮使用真实默认提交语义，其余保持安静。
    ///
    /// @author kongweiguang
    fn render_action_button(
        &self,
        action: RecoveryAction,
        primary: bool,
        actions_disabled: bool,
        cx: &mut Context<Self>,
    ) -> Button {
        let label = presentation::action_label(action);
        let is_loading = self.busy != StartupRecoveryBusyState::Idle
            && self.busy == presentation::busy_state_for_action(action);
        let disabled = actions_disabled && !is_loading;
        let button = Button::new(action_button_id(action))
            .icon(presentation::action_icon(action))
            .label(label.clone())
            .accessibility_label(label)
            .tab_stop(true)
            .focus_ring(true)
            .loading(is_loading)
            .disabled(disabled)
            .on_click(cx.listener(move |view, _: &ClickEvent, window, cx| {
                view.request_action(action, window, cx);
            }));
        match (primary, action) {
            (true, _) => button.primary().track_focus(&self.primary_focus_handle),
            (false, RecoveryAction::BackupAndInitialize) => button
                .outline()
                .track_focus(&self.backup_trigger_focus_handle),
            (false, RecoveryAction::Exit) => button.ghost(),
            (false, _) => button.outline(),
        }
    }

    /// 底部动作区保持“左侧次级、右侧唯一主提交”，窄窗自动换行且不隐藏恢复路径。
    ///
    /// @author kongweiguang
    fn render_footer(
        &self,
        theme: &ThemeTokens,
        primary: RecoveryAction,
        secondary: &[RecoveryAction],
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let actions_disabled =
            self.busy != StartupRecoveryBusyState::Idle || self.backup_confirmation_open;
        let mut secondary_group = div()
            .flex()
            .flex_wrap()
            .items_center()
            .gap(theme.metrics.gap);
        for action in secondary {
            secondary_group = secondary_group.child(self.render_action_button(
                *action,
                false,
                actions_disabled,
                cx,
            ));
        }
        div()
            .id("startup-recovery-footer")
            .debug_selector(|| "startup-recovery-footer".to_owned())
            .w_full()
            .min_w(px(0.))
            .flex()
            .flex_wrap()
            .items_center()
            .justify_between()
            .gap(theme.metrics.gap)
            .pt(theme.metrics.section_gap)
            .border_t_1()
            .border_color(theme.border)
            .child(secondary_group)
            .child(div().flex_shrink_0().child(self.render_action_button(
                primary,
                true,
                actions_disabled,
                cx,
            )))
            .into_any_element()
    }
}

impl EventEmitter<StartupRecoveryEvent> for StartupRecoveryView {}

impl Render for StartupRecoveryView {
    /// 根视图只组合标题栏、居中滚动内容列与固定底部动作；首帧不读取设置或运行态服务。
    ///
    /// @author kongweiguang
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = ThemeTokens::current(window, cx);
        let ui_font_family = cx.read_global::<KitTheme, _>(|theme, _| theme.font_family.clone());
        let mono_font = cx.read_global::<KitTheme, _>(|theme, _| theme.mono_font_family.clone());
        let headline = presentation::headline(&self.presentation);
        let primary = presentation::primary_action(&self.presentation);
        let secondary = presentation::secondary_actions(&self.presentation, primary);
        let title_bar = self.render_title_bar(&theme, window, cx);

        let content = div()
            .id("startup-recovery-content-column")
            .w_full()
            .max_w(rems(34.))
            .min_w(px(0.))
            .flex()
            .flex_col()
            .gap(theme.metrics.section_gap)
            .child(self.render_header(&theme, &headline))
            .child(self.render_summary(&theme, &mono_font))
            .child(self.render_utility_row(&theme, cx))
            .child(self.render_details(&theme, &mono_font, cx))
            .child(self.render_feedback(&theme))
            .when(self.backup_confirmation_open, |column| {
                column.child(self.render_confirmation(&theme, cx))
            })
            .child(self.render_footer(&theme, primary, &secondary, cx));

        let scroll_area = div()
            .id("startup-recovery-scroll")
            .debug_selector(|| "startup-recovery-scroll".to_owned())
            .flex_1()
            .min_h(px(0.))
            .w_full()
            .overflow_y_scroll()
            .child(
                div()
                    .id("startup-recovery-centered")
                    .w_full()
                    .min_h_full()
                    .flex()
                    .flex_col()
                    .items_center()
                    .justify_center()
                    .px(theme.metrics.dialog_padding)
                    .py(theme.metrics.section_gap)
                    .child(content),
            );

        div()
            .id("startup-recovery-view")
            .size_full()
            .track_focus(&self.focus_handle)
            .on_key_down(cx.listener(|view, event: &KeyDownEvent, window, cx| {
                if event.is_held || !event.keystroke.key.eq_ignore_ascii_case("escape") {
                    return;
                }
                if view.backup_confirmation_open {
                    view.cancel_backup_confirmation(window, cx);
                    window.prevent_default();
                    cx.stop_propagation();
                } else if view.details_expanded {
                    view.details_expanded = false;
                    cx.notify();
                    window.prevent_default();
                    cx.stop_propagation();
                }
            }))
            .flex()
            .flex_col()
            .overflow_hidden()
            .bg(theme.background)
            .text_color(theme.foreground)
            .font_family(ui_font_family)
            .text_size(theme.text_body)
            .child(title_bar)
            .child(scroll_area)
    }
}

/// 动作按钮的稳定身份不随主/次位置变化而改变，避免焦点与元素状态在刷新后重建。
///
/// @author kongweiguang
fn action_button_id(action: RecoveryAction) -> &'static str {
    match action {
        RecoveryAction::Retry => "startup-recovery-action-retry",
        RecoveryAction::ResumeTransaction => "startup-recovery-action-resume",
        RecoveryAction::OpenIsolatedWorkspace => "startup-recovery-action-isolated",
        RecoveryAction::BackupAndInitialize => "startup-recovery-action-backup",
        RecoveryAction::OpenDataDirectory => "startup-recovery-action-open-directory",
        RecoveryAction::CopyDiagnostics => "startup-recovery-action-copy-diagnostics",
        RecoveryAction::Exit => "startup-recovery-action-exit",
    }
}

/// 恢复窗口创建前没有注入的系统语言来源；Windows 直接读取用户默认 BCP-47 locale，
/// 其余平台读取标准 locale 环境变量，最终回退到当前 Kit locale。
///
/// @author kongweiguang
fn startup_system_locale() -> String {
    #[cfg(target_os = "windows")]
    {
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn GetUserDefaultLocaleName(lp_locale_name: *mut u16, cch_locale_name: i32) -> i32;
        }
        let mut buffer = [0u16; 85];
        // SAFETY: 缓冲区长度固定为 Windows LOCALE_NAME_MAX_LENGTH，系统调用只写入该范围。
        let length = unsafe { GetUserDefaultLocaleName(buffer.as_mut_ptr(), buffer.len() as i32) };
        if length > 0 {
            let end = (length as usize).saturating_sub(1).min(buffer.len());
            let locale = String::from_utf16_lossy(&buffer[..end]);
            if !locale.trim().is_empty() {
                return locale;
            }
        }
    }
    #[cfg(not(target_os = "windows"))]
    {
        for key in ["LC_ALL", "LC_MESSAGES", "LANG"] {
            if let Ok(value) = std::env::var(key) {
                let trimmed = value.trim();
                if !trimmed.is_empty() {
                    return trimmed.to_owned();
                }
            }
        }
    }
    let current = gpui_kit::component::locale().to_string();
    if current.trim().is_empty() {
        "en-US".to_owned()
    } else {
        current
    }
}

#[cfg(test)]
#[path = "../../tests/unit/recovery_view.rs"]
mod tests;
