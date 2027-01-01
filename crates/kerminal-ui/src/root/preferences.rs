//! RootView 消费设置快照并把持久化偏好投影为工作台运行态。
//!
//! @author kongweiguang

use gpui_kit::{Context, Window};
use kerminal_application::{
    AppResult,
    platform::DesktopNotificationService,
    preferences::{
        InterfaceDensity, InterfaceLanguage, SettingsSnapshot, TerminalColorScheme, ThemeMode,
        settings::DesktopNotificationSettings,
    },
};
use kerminal_domain::preferences::ConfigurationMode;

use super::RootView;
use crate::{
    terminal_background::TerminalBackgroundSettings,
    terminal_interaction::TerminalInteractionPolicy,
    terminal_metrics::TerminalMetrics,
    theme::{
        ActiveInterfaceDensity, BackgroundMaterialSettings, ThemeTokens, apply_app_theme,
        sync_native_window_appearance,
    },
};

/// 从完整设置快照派生当前工作台使用的有限运行态字段，避免 UI 事件各自解释配置语义。
struct RuntimePreferences {
    theme_mode: ThemeMode,
    interface_language: InterfaceLanguage,
    terminal_color_scheme: TerminalColorScheme,
    terminal_metrics: TerminalMetrics,
    terminal_scrollback: usize,
    cursor_blink_enabled: bool,
}

/// 主工作区的间距和条高由一份密度投影驱动，Root 不自行解释持久化枚举。
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct InterfaceDensityMetrics {
    pub(crate) item_gap: f32,
    pub(crate) sidebar_padding: f32,
    pub(crate) item_padding_x: f32,
    pub(crate) item_padding_y: f32,
    pub(crate) tab_bar_height: f32,
    pub(crate) status_bar_height: f32,
    pub(crate) tool_rail_padding_y: f32,
    pub(crate) terminal_content_inset: f32,
}

impl InterfaceDensityMetrics {
    /// 终端与群发栏共用较小的外围缩进，增加可用网格并保持单 pane、分屏的边缘对齐。
    /// 其它间距和条高仍随密度单调变化，避免紧凑终端连带压缩导航与设置控件。
    /// @author kongweiguang
    pub(crate) fn from_density(density: InterfaceDensity) -> Self {
        match density {
            InterfaceDensity::Compact => Self {
                item_gap: 8.0,
                sidebar_padding: 12.0,
                item_padding_x: 8.0,
                item_padding_y: 5.0,
                tab_bar_height: 34.0,
                status_bar_height: 24.0,
                tool_rail_padding_y: 8.0,
                terminal_content_inset: 4.0,
            },
            InterfaceDensity::Comfortable => Self {
                item_gap: 12.0,
                sidebar_padding: 16.0,
                item_padding_x: 12.0,
                item_padding_y: 8.0,
                tab_bar_height: 38.0,
                status_bar_height: 26.0,
                tool_rail_padding_y: 12.0,
                terminal_content_inset: 6.0,
            },
            InterfaceDensity::Spacious => Self {
                item_gap: 16.0,
                sidebar_padding: 20.0,
                item_padding_x: 16.0,
                item_padding_y: 10.0,
                tab_bar_height: 46.0,
                status_bar_height: 32.0,
                tool_rail_padding_y: 16.0,
                terminal_content_inset: 8.0,
            },
        }
    }
}

impl RuntimePreferences {
    /// 只投影已有 Root 消费者的字段，并用窗口文本系统的安装清单解析终端字体。
    ///
    /// @author kongweiguang
    fn from_snapshot(snapshot: &SettingsSnapshot, installed_font_families: &[String]) -> Self {
        Self {
            theme_mode: snapshot.theme_mode,
            interface_language: snapshot.interface_language,
            terminal_color_scheme: snapshot.terminal.color_scheme,
            terminal_metrics: TerminalMetrics::from_settings(
                &snapshot.terminal,
                installed_font_families,
            ),
            terminal_scrollback: usize::try_from(snapshot.terminal.scrollback).unwrap_or(5_000),
            cursor_blink_enabled: snapshot.terminal.cursor_blink,
        }
    }
}

/// 布局快照只改变工作台几何；完整比较其它字段，避免漏掉与布局同时到达的业务设置。
///
/// @author kongweiguang
pub(super) fn workbench_layout_only_update(
    previous: Option<&SettingsSnapshot>,
    next: &SettingsSnapshot,
) -> bool {
    let Some(previous) = previous else {
        return false;
    };
    let mut comparable = previous.clone();
    comparable.workbench_layout = next.workbench_layout.clone();
    comparable == *next
}

/// 仅外观色板、背景图或窗口透明材质变化时走轻量呈现通道，
/// 避免拖动透明度滑块或切换模糊材质时反复枚举系统字体、触发 PTY resize 或重置命令建议。
/// 比较完整快照确保未来新增设置默认仍走完整投影，不因遗漏字段静默跳过业务更新。
///
/// @author kongweiguang
pub(super) fn appearance_only_update(
    previous: Option<&SettingsSnapshot>,
    next: &SettingsSnapshot,
) -> bool {
    let Some(previous) = previous else {
        return false;
    };
    let mut comparable = previous.clone();
    comparable.app_color_scheme = next.app_color_scheme;
    comparable.background_enabled = next.background_enabled;
    comparable.background_fit = next.background_fit;
    comparable.background_image_path = next.background_image_path.clone();
    comparable.background_opacity = next.background_opacity;
    comparable.window_opacity = next.window_opacity;
    comparable.window_backdrop = next.window_backdrop;
    comparable == *next
}

/// 仅切换后台自动检查更新开关时只更新主窗口更新调度器，不触发字体重枚举、终端重排或色盘重算。
///
/// @author kongweiguang
pub(super) fn auto_check_updates_only_update(
    previous: Option<&SettingsSnapshot>,
    next: &SettingsSnapshot,
) -> bool {
    let Some(previous) = previous else {
        return false;
    };
    let mut comparable = previous.clone();
    comparable.auto_check_updates = next.auto_check_updates;
    comparable == *next
}

/// 将持久化 `autoCheckUpdates` 同步给主窗口 `UpdatesPanel`；只读恢复态与副窗口保持关闭避免重复后台轮询。
///
/// @author kongweiguang
pub(super) fn sync_update_auto_check(
    root: &RootView,
    snapshot: &SettingsSnapshot,
    cx: &mut Context<RootView>,
) {
    let enabled = root.window_role == super::WindowRole::Primary
        && root.services.preferences.recovery_state().mode == ConfigurationMode::ReadWrite
        && snapshot.auto_check_updates;
    root.updates_panel.update(cx, |panel, cx| {
        panel.set_auto_check_enabled(enabled, cx);
    });
}

/// 仅改变纯交互/标签行为开关时只同步快照与标签栏状态，避免重新枚举字体、触发 PTY resize 或重推终端色盘。
/// 比较完整快照确保伴随其它字段同时变化（如外部合并或主题变更）时仍走完整投影。
///
/// @author kongweiguang
pub(super) fn terminal_interaction_only_update(
    previous: Option<&SettingsSnapshot>,
    next: &SettingsSnapshot,
) -> bool {
    let Some(previous) = previous else {
        return false;
    };
    let mut comparable = previous.clone();
    comparable.terminal.confirm_close_tab = next.terminal.confirm_close_tab;
    comparable.terminal.show_tab_numbers = next.terminal.show_tab_numbers;
    comparable.terminal.selection_copy = next.terminal.selection_copy;
    comparable.terminal.confirm_multiline_paste = next.terminal.confirm_multiline_paste;
    comparable == *next
}

/// Profile 保存回执仅刷新现有目录实体；已运行的 Tab、pane 和 session 保留原绑定。
///
/// @author kongweiguang
pub(super) fn refresh_profile_directory(root: &mut RootView, cx: &mut Context<RootView>) {
    if let Some(navigation) = root.host_navigation.clone() {
        navigation.update(cx, |navigation, cx| navigation.reload(cx));
    }
    if let Some(connections) = root.connections_panel.clone() {
        connections.update(cx, |connections, cx| connections.reload_local_hosts(cx));
    }
}

/// 设置预览和保存回声共用当前恢复门禁；无效策略时关闭通知，避免恢复态重新启用旧值。
///
/// @author kongweiguang
fn apply_notification_settings(
    notifications: &DesktopNotificationService,
    snapshot: &SettingsSnapshot,
    mode: ConfigurationMode,
) -> AppResult<()> {
    let terminal_result = match mode {
        ConfigurationMode::ReadWrite => notifications.update_terminal_settings(&snapshot.terminal),
        ConfigurationMode::ReadOnlyRecovery => notifications.clear_terminal_settings(),
    };
    let desktop_settings = if mode == ConfigurationMode::ReadWrite && terminal_result.is_ok() {
        snapshot.desktop_notifications
    } else {
        DesktopNotificationSettings::default()
    };
    let desktop_result = notifications.update_settings(desktop_settings);
    terminal_result.and(desktop_result)
}

/// 同一快照统一驱动主题、密度和运行态；保存回声不重复提交终端操作，呈现状态不持有事务。
///
/// @author kongweiguang
pub(super) fn apply_snapshot(
    root: &mut RootView,
    mut snapshot: SettingsSnapshot,
    window: &mut Window,
    cx: &mut Context<RootView>,
) {
    // 若切回跟随系统主题，先解除平台外观覆盖，再通过 App 层同步读取真实系统明暗，
    // 避免 macOS 的 `NSWindow.effectiveAppearance` 在同一帧尚未刷新而沿用旧覆盖值。
    let resolved_appearance = if snapshot.theme_mode == ThemeMode::System {
        sync_native_window_appearance(ThemeMode::System, cx);
        cx.window_appearance()
    } else {
        window.appearance()
    };
    crate::features::preferences::legacy_terminal_theme::resolve_legacy_terminal_theme(
        &mut snapshot,
        resolved_appearance,
        cx,
    );
    let appearance_only = appearance_only_update(root.settings_snapshot.as_ref(), &snapshot);
    let runtime = if appearance_only {
        None
    } else {
        let installed_font_families = window.text_system().all_font_names();
        Some(RuntimePreferences::from_snapshot(
            &snapshot,
            &installed_font_families,
        ))
    };
    if let Some(runtime) = runtime.as_ref() {
        root.theme_mode = runtime.theme_mode;
        root.terminal_color_scheme = runtime.terminal_color_scheme;
        root.terminal_metrics = runtime.terminal_metrics.clone();
        root.terminal_scrollback = runtime.terminal_scrollback;
        root.cursor_blink_enabled = runtime.cursor_blink_enabled;
        if let Some(notifications) = &root.services.notifications
            && let Err(error) = apply_notification_settings(
                notifications,
                &snapshot,
                root.services.preferences.recovery_state().mode,
            )
        {
            root.status = Some(error.public_message().into());
        }
        if let Some(navigation) = root.host_navigation.as_ref() {
            navigation.update(cx, |navigation, cx| {
                navigation.set_interface_density(snapshot.interface_density, cx);
            });
        }
        for files in root.files_pane.iter().chain(root.sftp_panel.iter()) {
            files.update(cx, |files, cx| {
                files.set_interface_density(snapshot.interface_density, cx);
            });
        }
        for files in root.workspace_files.files_panes() {
            files.update(cx, |files, cx| {
                files.set_interface_density(snapshot.interface_density, cx);
            });
        }
    }
    root.settings_snapshot = Some(snapshot.clone());
    sync_update_auto_check(root, &snapshot, cx);
    root.window_appearance = resolved_appearance;
    cx.set_global(BackgroundMaterialSettings::from_snapshot(&snapshot));
    cx.set_global(ActiveInterfaceDensity(snapshot.interface_density));
    apply_app_theme(
        root.theme_mode,
        snapshot.app_color_scheme,
        root.window_appearance,
        cx,
    );
    apply_window_background_appearance(window, ThemeTokens::current(window, cx).materials);
    if let Some(runtime) = runtime {
        let previous_locale = crate::locale::current_language();
        let applied_locale = crate::locale::apply_interface_language(
            runtime.interface_language,
            root.services.system_locale.as_deref().unwrap_or("en-US"),
        );
        if previous_locale != applied_locale {
            refresh_cached_locales(root, window, cx);
        }
        refresh_keyword_rules(root, window, cx);
        root.resize_active_terminal(window, cx);
        root.queue_terminal_palette_update(cx);
    }
    cx.refresh_windows();
    cx.notify();
}

/// 只刷新 Root 已持有实体中的本地化缓存，不创建懒加载面板或覆盖用户输入状态。
///
/// @author kongweiguang
fn refresh_cached_locales(root: &mut RootView, window: &mut Window, cx: &mut Context<RootView>) {
    root.preferences_panel
        .update(cx, |panel, cx| panel.refresh_locale(window, cx));

    for files in root.files_pane.iter().chain(root.sftp_panel.iter()) {
        files.update(cx, |panel, cx| panel.refresh_locale(window, cx));
    }
    for files in root.workspace_files.files_panes() {
        files.update(cx, |panel, cx| panel.refresh_locale(window, cx));
    }
    if let Some(editor) = root.file_editor_workspace.clone() {
        editor.update(cx, |workspace, cx| workspace.refresh_locale(window, cx));
    }
    if let Some(commands) = root.commands_view.clone() {
        commands.update(cx, |view, cx| view.refresh_locale(window, cx));
    }
    if let Some(logs) = root.logs_view.clone() {
        logs.update(cx, |view, cx| view.refresh_locale(window, cx));
    }
    if let Some(connections) = root.connections_panel.clone() {
        connections.update(cx, |panel, cx| panel.refresh_locale(window, cx));
    }
    if let Some(navigation) = root.host_navigation.clone() {
        navigation.update(cx, |panel, cx| panel.refresh_locale(window, cx));
    }
    if let Some(agents) = root.agents_panel.clone() {
        agents.update(cx, |panel, cx| panel.refresh_locale(window, cx));
    }

    let operations = root
        .tool_rail_operations_views
        .values()
        .cloned()
        .chain(root.operations_view.clone())
        .collect::<Vec<_>>();
    for view in operations {
        view.update(cx, |panel, cx| panel.refresh_locale(window, cx));
    }

    let terminal_tools = root
        .workspace_tools
        .values()
        .cloned()
        .chain(root.agent_terminal_tools.clone())
        .collect::<Vec<_>>();
    for view in terminal_tools {
        view.update(cx, |panel, cx| panel.refresh_locale(window, cx));
    }
}

/// 按当前主题材料投影更新原生窗口合成表面（不透明 / 透明 / 系统模糊）；
/// 仅在目标外观确实变化时才调用平台层，避免拖动透明度滑块或修改无关设置时反复冲击 DWM/SWCA/AppKit。
///
/// @author kongweiguang
pub(super) fn apply_window_background_appearance(
    window: &mut Window,
    materials: crate::theme::BackgroundMaterials,
) {
    if window.background_appearance() != materials.window_background {
        window.set_background_appearance(materials.window_background);
    }
}

/// 供多窗口实时预览时在非活动窗口对齐全局材质投影：稳态单窗口下直接短路零开销，
/// 仅当全局材质跨越 `Opaque / Blurred / Transparent` 边界而当前窗口尚未同步时延后一帧更新平台表面。
///
/// @author kongweiguang
pub(super) fn sync_window_background_appearance_deferred(
    window: &mut Window,
    materials: crate::theme::BackgroundMaterials,
    cx: &mut Context<RootView>,
) {
    let target = materials.window_background;
    if window.background_appearance() != target {
        window.defer(cx, move |window, _| {
            if window.background_appearance() != target {
                window.set_background_appearance(target);
            }
        });
    }
}

/// 让 Root 在布局时读取同一份密度指标；设置尚未加载时采用明确的紧凑缺省值。
pub(crate) fn interface_density_metrics(root: &RootView) -> InterfaceDensityMetrics {
    interface_density_metrics_from_snapshot(root.settings_snapshot.as_ref())
}

/// 懒加载和标签恢复使用当前确认的设置；没有快照时与产品缺省密度一致，不复用旧实体的展示值。
///
/// @author kongweiguang
pub(super) fn current_interface_density(root: &RootView) -> InterfaceDensity {
    root.settings_snapshot
        .as_ref()
        .map(|snapshot| snapshot.interface_density)
        .unwrap_or(InterfaceDensity::Compact)
}

/// 把持久化密度只映射到实际 spacing/height，不让页面或 panel 再维护另一套阈值。
fn interface_density_metrics_from_snapshot(
    snapshot: Option<&SettingsSnapshot>,
) -> InterfaceDensityMetrics {
    InterfaceDensityMetrics::from_density(
        snapshot
            .map(|settings| settings.interface_density)
            .unwrap_or_default(),
    )
}

/// 从 Root 保存的快照生成背景绘制设置；未完成首次读取时不猜测用户配置。
pub(super) fn background_settings(root: &RootView) -> Option<TerminalBackgroundSettings> {
    background_settings_from_snapshot(root.settings_snapshot.as_ref())
}

/// 从 Root 保存的快照生成按键与鼠标策略；加载前交由工作台既有默认行为处理。
pub(super) fn interaction_policy(root: &RootView) -> Option<TerminalInteractionPolicy> {
    interaction_policy_from_snapshot(root.settings_snapshot.as_ref())
}

/// 关键词只从已加载快照刷新各 pane；失败提示和旧规则保留由工具叶子统一负责。
///
/// @author kongweiguang
pub(super) fn refresh_keyword_rules(
    root: &mut RootView,
    window: &mut Window,
    cx: &mut Context<RootView>,
) {
    let Some(rules) = root
        .settings_snapshot
        .as_ref()
        .map(|snapshot| snapshot.terminal.keyword_highlights.clone())
    else {
        return;
    };
    let theme_mode = root.theme_mode;
    let appearance = window.appearance();
    let tools = root
        .workspace_tools
        .values()
        .cloned()
        .chain(root.agent_terminal_tools.clone())
        .collect::<Vec<_>>();
    for tools in tools {
        tools.update(cx, |tools, cx| {
            // The view presents a deduplicated safe error and retains its last valid matcher.
            let _ = tools.update_keyword_rules(rules.clone(), theme_mode, appearance, cx);
        });
    }
    root.sync_all_terminal_pane_views(cx);
}

/// 纯设置投影便于测试加载前的空态与图片参数一致性。
fn background_settings_from_snapshot(
    snapshot: Option<&SettingsSnapshot>,
) -> Option<TerminalBackgroundSettings> {
    snapshot.map(TerminalBackgroundSettings::from_snapshot)
}

/// 纯设置投影让 Root 与终端输入处理共用唯一交互策略映射。
fn interaction_policy_from_snapshot(
    snapshot: Option<&SettingsSnapshot>,
) -> Option<TerminalInteractionPolicy> {
    snapshot.map(TerminalInteractionPolicy::from_snapshot)
}

#[cfg(test)]
#[path = "../../tests/unit/root_preferences.rs"]
mod tests;
