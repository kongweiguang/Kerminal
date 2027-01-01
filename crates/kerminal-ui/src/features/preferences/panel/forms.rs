//! Native single-line/multiline input construction and configuration snapshot echoing.
//!
//! @author kongweiguang

use gpui_kit::{
    AppContext as _, Context, Entity, SharedString, Subscription, Window,
    component::input::{InputEvent, InputState, TextareaState},
};

use super::{
    AgentLauncherInputs, AgentLauncherTextField, PreferencesPanel, ProfileInputs, ProfileTextField,
    SettingsInputs, SettingsTextField,
};

/// A settings text field builds native GPUI Kit input state and subscribes to value changes.
fn create_settings_input(
    placeholder: SharedString,
    field: SettingsTextField,
    window: &mut Window,
    cx: &mut Context<PreferencesPanel>,
) -> (Entity<InputState>, Subscription) {
    let input = cx.new(|cx| InputState::new(window, cx).placeholder(placeholder));
    let subscription = cx.subscribe(&input, move |panel, input, event: &InputEvent, cx| {
        if matches!(event, InputEvent::Change) {
            let value = input.read(cx).value().to_string();
            panel.update_settings_text(field, value, cx);
        }
    });
    (input, subscription)
}

/// Profile text input subscriptions only update the typed draft; no file or process I/O is performed.
fn create_profile_input(
    placeholder: SharedString,
    field: ProfileTextField,
    window: &mut Window,
    cx: &mut Context<PreferencesPanel>,
) -> (Entity<InputState>, Subscription) {
    let input = cx.new(|cx| InputState::new(window, cx).placeholder(placeholder));
    let subscription = cx.subscribe(&input, move |panel, input, event: &InputEvent, cx| {
        if matches!(event, InputEvent::Change) {
            let value = input.read(cx).value().to_string();
            panel.update_profile_text(field, value, cx);
        }
    });
    (input, subscription)
}

/// Multiline arguments and environment variables reuse the GPUI Kit Textarea, avoiding flattening line separators into a non-editable single-line text.
fn create_profile_textarea(
    placeholder: SharedString,
    field: ProfileTextField,
    window: &mut Window,
    cx: &mut Context<PreferencesPanel>,
) -> (Entity<TextareaState>, Subscription) {
    let input = cx.new(|cx| {
        TextareaState::new(window, cx)
            .placeholder(placeholder)
            .auto_grow(2, 6)
    });
    let subscription = cx.subscribe(&input, move |panel, input, event: &InputEvent, cx| {
        if matches!(event, InputEvent::Change) {
            let value = input.read(cx).value().to_string();
            panel.update_profile_text(field, value, cx);
        }
    });
    (input, subscription)
}

/// New Agent Launcher definitions only collect plain configuration text; concrete command security constraints are documented before saving.
fn create_agent_launcher_input(
    placeholder: SharedString,
    field: AgentLauncherTextField,
    window: &mut Window,
    cx: &mut Context<PreferencesPanel>,
) -> (Entity<InputState>, Subscription) {
    let input = cx.new(|cx| InputState::new(window, cx).placeholder(placeholder));
    let subscription = cx.subscribe(&input, move |panel, input, event: &InputEvent, cx| {
        if matches!(event, InputEvent::Change) {
            panel.update_custom_agent_text(field, input.read(cx).value().to_string(), cx);
        }
    });
    (input, subscription)
}

/// Only change the placeholder copy of existing inputs, keeping their values, selection ranges, and focus identities unchanged.
///
/// @author kongweiguang
fn refresh_input_placeholder(
    input: &Entity<InputState>,
    placeholder: SharedString,
    window: &mut Window,
    cx: &mut Context<PreferencesPanel>,
) {
    input.update(cx, |input, cx| {
        input.set_placeholder(placeholder, window, cx)
    });
}

/// Multiline and single-line fields are updated separately, avoiding rebuilding the textarea scroll/selection state when switching languages.
///
/// @author kongweiguang
fn refresh_textarea_placeholder(
    input: &Entity<TextareaState>,
    placeholder: SharedString,
    window: &mut Window,
    cx: &mut Context<PreferencesPanel>,
) {
    input.update(cx, |input, cx| {
        input.set_placeholder(placeholder, window, cx)
    });
}

impl PreferencesPanel {
    /// Update cached settings, shortcut, and form input placeholders in place, without rebuilding state or changing user input/focus.
    ///
    /// @author kongweiguang
    pub(super) fn refresh_locale_placeholders(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let settings_inputs = [
            (
                &self.settings_inputs.font_family,
                crate::locale::text("终端字体", "Terminal font"),
            ),
            (
                &self.settings_inputs.font_fallbacks,
                crate::locale::text("备用字体，逗号分隔", "Fallback fonts, comma separated"),
            ),
            (
                &self.settings_inputs.minimum_contrast,
                crate::locale::text("最小对比度 1.0–21.0", "Minimum contrast 1.0–21.0"),
            ),
            (
                &self.settings_inputs.background_command_notify_seconds,
                crate::locale::text("通知阈值（秒）", "Notification threshold (seconds)"),
            ),
            (
                &self.settings_inputs.font_size,
                crate::locale::text("字号 10–24", "Font size 10–24"),
            ),
            (
                &self.settings_inputs.line_height,
                crate::locale::text("行高 1.0–1.8", "Line height 1.0–1.8"),
            ),
            (
                &self.settings_inputs.scrollback,
                crate::locale::text("滚屏行数 1000–50000", "Scrollback lines 1,000–50,000"),
            ),
            (
                &self.settings_inputs.background_path,
                background_path_placeholder(),
            ),
            (
                &self.settings_inputs.background_opacity,
                crate::locale::text("背景透明度 0–100", "Image opacity 0–100"),
            ),
            (
                &self.settings_inputs.window_opacity,
                crate::locale::text("窗口透明度 35–100", "Window opacity 35–100"),
            ),
            (
                &self.settings_inputs.sftp_global_transfers,
                crate::locale::text("SFTP 全局并发", "SFTP global concurrency"),
            ),
            (
                &self.settings_inputs.sftp_host_transfers,
                crate::locale::text("SFTP 单主机并发", "SFTP per-host concurrency"),
            ),
            (
                &self.settings_inputs.sftp_pipeline_depth,
                crate::locale::text("SFTP pipeline 深度", "SFTP pipeline depth"),
            ),
            (
                &self.settings_inputs.sftp_packet_bytes,
                crate::locale::text("SFTP 包大小", "SFTP packet size"),
            ),
            (
                &self.settings_inputs.sftp_idle_timeout,
                crate::locale::text("SFTP 空闲超时", "SFTP idle timeout"),
            ),
            (
                &self.settings_inputs.notification_min_duration,
                crate::locale::text("通知最小时长", "Notification minimum duration"),
            ),
            (
                &self.settings_inputs.notification_throttle,
                crate::locale::text("通知节流间隔", "Notification throttle interval"),
            ),
        ];
        for (input, placeholder) in settings_inputs {
            refresh_input_placeholder(input, placeholder, window, cx);
        }

        let profile_inputs = [
            (
                &self.profile_inputs.name,
                crate::locale::text("Profile 名称", "Profile name"),
            ),
            (
                &self.profile_inputs.shell,
                crate::locale::text("Shell 程序路径", "Shell executable"),
            ),
            (
                &self.profile_inputs.working_directory,
                crate::locale::text("工作目录（可选）", "Working directory (optional)"),
            ),
        ];
        for (input, placeholder) in profile_inputs {
            refresh_input_placeholder(input, placeholder, window, cx);
        }
        refresh_textarea_placeholder(
            &self.profile_inputs.arguments,
            crate::locale::text("启动参数：每行一个参数", "Arguments: one per line"),
            window,
            cx,
        );
        refresh_textarea_placeholder(
            &self.profile_inputs.environment,
            crate::locale::text(
                "环境变量：每行 KEY=VALUE",
                "Environment: one KEY=VALUE per line",
            ),
            window,
            cx,
        );

        refresh_input_placeholder(
            &self.agent_launcher_inputs.name,
            crate::locale::text("自定义 Agent 名称", "Custom Agent name"),
            window,
            cx,
        );
        refresh_input_placeholder(
            &self.agent_launcher_inputs.command,
            crate::locale::text(
                "启动命令（不要填写密钥）",
                "Launch command (do not enter secrets)",
            ),
            window,
            cx,
        );

        // The extensions page is created lazily when entering its category; when already created sync the search placeholder, otherwise the first build reads the new language.
        self.extensions.refresh_locale(window, cx);
    }
}

impl PreferencesPanel {
    /// Fixed settings controls map and destructure arrays to keep fields in one-to-one correspondence, avoiding startup panics from Vec order changes.
    pub(super) fn create_settings_inputs(
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> (SettingsInputs, Vec<Subscription>) {
        let fields = [
            (
                crate::locale::text("终端字体", "Terminal font"),
                SettingsTextField::FontFamily,
            ),
            (
                crate::locale::text("备用字体，逗号分隔", "Fallback fonts, comma separated"),
                SettingsTextField::FontFallbacks,
            ),
            (
                crate::locale::text("最小对比度 1.0–21.0", "Minimum contrast 1.0–21.0"),
                SettingsTextField::MinimumContrast,
            ),
            (
                crate::locale::text("通知阈值（秒）", "Notification threshold (seconds)"),
                SettingsTextField::BackgroundCommandNotifySeconds,
            ),
            (
                crate::locale::text("字号 10–24", "Font size 10–24"),
                SettingsTextField::FontSize,
            ),
            (
                crate::locale::text("行高 1.0–1.8", "Line height 1.0–1.8"),
                SettingsTextField::LineHeight,
            ),
            (
                crate::locale::text("滚屏行数 1000–50000", "Scrollback lines 1,000–50,000"),
                SettingsTextField::Scrollback,
            ),
            (
                background_path_placeholder(),
                SettingsTextField::BackgroundPath,
            ),
            (
                crate::locale::text("背景透明度 0–100", "Image opacity 0–100"),
                SettingsTextField::BackgroundOpacity,
            ),
            (
                crate::locale::text("窗口透明度 35–100", "Window opacity 35–100"),
                SettingsTextField::WindowOpacity,
            ),
            (
                crate::locale::text("SFTP 全局并发", "SFTP global concurrency"),
                SettingsTextField::SftpGlobalTransfers,
            ),
            (
                crate::locale::text("SFTP 单主机并发", "SFTP per-host concurrency"),
                SettingsTextField::SftpHostTransfers,
            ),
            (
                crate::locale::text("SFTP pipeline 深度", "SFTP pipeline depth"),
                SettingsTextField::SftpPipelineDepth,
            ),
            (
                crate::locale::text("SFTP 包大小", "SFTP packet size"),
                SettingsTextField::SftpPacketBytes,
            ),
            (
                crate::locale::text("SFTP 空闲超时", "SFTP idle timeout"),
                SettingsTextField::SftpIdleTimeout,
            ),
            (
                crate::locale::text("通知最小时长", "Notification minimum duration"),
                SettingsTextField::NotificationMinDuration,
            ),
            (
                crate::locale::text("通知节流间隔", "Notification throttle interval"),
                SettingsTextField::NotificationThrottle,
            ),
        ];
        let [
            (font_family, font_family_subscription),
            (font_fallbacks, font_fallbacks_subscription),
            (minimum_contrast, minimum_contrast_subscription),
            (background_command_notify_seconds, background_command_notify_seconds_subscription),
            (font_size, font_size_subscription),
            (line_height, line_height_subscription),
            (scrollback, scrollback_subscription),
            (background_path, background_path_subscription),
            (background_opacity, background_opacity_subscription),
            (window_opacity, window_opacity_subscription),
            (sftp_global_transfers, sftp_global_transfers_subscription),
            (sftp_host_transfers, sftp_host_transfers_subscription),
            (sftp_pipeline_depth, sftp_pipeline_depth_subscription),
            (sftp_packet_bytes, sftp_packet_bytes_subscription),
            (sftp_idle_timeout, sftp_idle_timeout_subscription),
            (notification_min_duration, notification_min_duration_subscription),
            (notification_throttle, notification_throttle_subscription),
        ] = fields
            .map(|(placeholder, field)| create_settings_input(placeholder, field, window, cx));
        let values = SettingsInputs {
            font_family,
            font_fallbacks,
            minimum_contrast,
            background_command_notify_seconds,
            font_size,
            line_height,
            scrollback,
            background_path,
            background_opacity,
            window_opacity,
            sftp_global_transfers,
            sftp_host_transfers,
            sftp_pipeline_depth,
            sftp_packet_bytes,
            sftp_idle_timeout,
            notification_min_duration,
            notification_throttle,
        };
        let subscriptions = vec![
            font_family_subscription,
            font_fallbacks_subscription,
            minimum_contrast_subscription,
            background_command_notify_seconds_subscription,
            font_size_subscription,
            line_height_subscription,
            scrollback_subscription,
            background_path_subscription,
            background_opacity_subscription,
            window_opacity_subscription,
            sftp_global_transfers_subscription,
            sftp_host_transfers_subscription,
            sftp_pipeline_depth_subscription,
            sftp_packet_bytes_subscription,
            sftp_idle_timeout_subscription,
            notification_min_duration_subscription,
            notification_throttle_subscription,
        ];
        (values, subscriptions)
    }

    /// Profile fields bind inputs and subscriptions through array destructuring, avoiding missing entities or runtime assertions after adding new fields.
    pub(super) fn create_profile_inputs(
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> (ProfileInputs, Vec<Subscription>) {
        let fields = [
            (
                crate::locale::text("Profile 名称", "Profile name"),
                ProfileTextField::Name,
            ),
            (
                crate::locale::text("Shell 程序路径", "Shell executable"),
                ProfileTextField::Shell,
            ),
            (
                crate::locale::text("工作目录（可选）", "Working directory (optional)"),
                ProfileTextField::WorkingDirectory,
            ),
        ];
        let [
            (name, name_subscription),
            (shell, shell_subscription),
            (working_directory, working_directory_subscription),
        ] = fields.map(|(placeholder, field)| create_profile_input(placeholder, field, window, cx));
        let (arguments, arguments_subscription) = create_profile_textarea(
            crate::locale::text("启动参数：每行一个参数", "Arguments: one per line"),
            ProfileTextField::Arguments,
            window,
            cx,
        );
        let (environment, environment_subscription) = create_profile_textarea(
            crate::locale::text(
                "环境变量：每行 KEY=VALUE",
                "Environment: one KEY=VALUE per line",
            ),
            ProfileTextField::Environment,
            window,
            cx,
        );
        let values = ProfileInputs {
            name,
            shell,
            working_directory,
            arguments,
            environment,
        };
        let subscriptions = vec![
            name_subscription,
            shell_subscription,
            working_directory_subscription,
            arguments_subscription,
            environment_subscription,
        ];
        (values, subscriptions)
    }

    /// The temporary new-entry box stays stable across the panel lifetime, avoiding rebuilding the native control every frame while typing.
    pub(super) fn create_agent_launcher_inputs(
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> (AgentLauncherInputs, Vec<Subscription>) {
        let (name, name_subscription) = create_agent_launcher_input(
            crate::locale::text("自定义 Agent 名称", "Custom agent name"),
            AgentLauncherTextField::Name,
            window,
            cx,
        );
        let (command, command_subscription) = create_agent_launcher_input(
            crate::locale::text(
                "启动命令（不要填写密钥）",
                "Launch command (do not enter secrets)",
            ),
            AgentLauncherTextField::Command,
            window,
            cx,
        );
        (
            AgentLauncherInputs { name, command },
            vec![name_subscription, command_subscription],
        )
    }
}

/// Sync a single input control's text while clearing undo and avoiding fabricated Change events.
pub(super) fn set_input(
    input: &Entity<InputState>,
    value: String,
    window: &mut Window,
    cx: &mut Context<PreferencesPanel>,
) {
    input.update(cx, |state, cx| state.set_value(value, window, cx));
}

/// Sync a multiline input's recovery value without triggering Change, ensuring file loads are not counted as user edits.
pub(super) fn set_textarea(
    input: &Entity<TextareaState>,
    value: String,
    window: &mut Window,
    cx: &mut Context<PreferencesPanel>,
) {
    input.update(cx, |state, cx| state.set_value(value, window, cx));
}

/// Return a background-image path example for the current OS, avoiding Windows drive-letter placeholders on macOS/Linux.
///
/// @author kongweiguang
fn background_path_placeholder() -> SharedString {
    #[cfg(windows)]
    {
        crate::locale::text(
            r"例如 C:\Users\name\Pictures\bg.png",
            r"For example C:\Users\name\Pictures\bg.png",
        )
    }
    #[cfg(not(windows))]
    {
        crate::locale::text("例如 ~/Pictures/bg.png", "For example ~/Pictures/bg.png")
    }
}
