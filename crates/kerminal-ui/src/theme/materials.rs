//! 应用色板与背景设置的幂等材料投影。
//!
//! @author kongweiguang

use gpui_kit::{Global, Hsla, WindowBackgroundAppearance};
use kerminal_application::preferences::{SettingsSnapshot, WindowBackdrop};

use super::ThemeTokens;

/// 只保存可重算的原始外观系数，避免跨窗口或主题切换时累乘已投影颜色。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct BackgroundMaterialSettings {
    pub(super) background_enabled: bool,
    pub(super) image_path_configured: bool,
    pub(super) background_opacity: u8,
    pub(super) window_opacity: u8,
    pub(super) window_backdrop: WindowBackdrop,
}

impl Global for BackgroundMaterialSettings {}

impl BackgroundMaterialSettings {
    /// 从完整设置快照提取投影所需布尔值、百分比与窗口材质，不把本机路径放入全局状态。
    ///
    /// @author kongweiguang
    pub(crate) fn from_snapshot(snapshot: &SettingsSnapshot) -> Self {
        Self {
            background_enabled: snapshot.background_enabled,
            image_path_configured: !snapshot.background_image_path.trim().is_empty(),
            background_opacity: snapshot.background_opacity.min(100),
            window_opacity: snapshot.window_opacity.clamp(35, 100),
            window_backdrop: snapshot.window_backdrop,
        }
    }
}

impl Default for BackgroundMaterialSettings {
    /// 在首次读取配置前使用完整不透明、无壁纸的稳定默认值。
    ///
    /// @author kongweiguang
    fn default() -> Self {
        Self {
            background_enabled: false,
            image_path_configured: false,
            background_opacity: 100,
            window_opacity: 100,
            window_backdrop: WindowBackdrop::default(),
        }
    }
}

/// 由不透明主题色板和原始设置即时计算的表面材料；文本与交互色不参与透明混合。
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct BackgroundMaterials {
    pub(crate) root_base: Hsla,
    pub(crate) shell: Hsla,
    pub(crate) chrome: Hsla,
    pub(crate) workspace: Hsla,
    pub(crate) panel: Hsla,
    pub(crate) terminal_body_opacity: f32,
    pub(crate) terminal_header: Hsla,
    pub(crate) image_visible: bool,
    pub(crate) image_opacity: f32,
    pub(crate) image_veil: f32,
    /// 仅当窗口整体不透明（`window_opacity == 100`）时为 true，不依赖壁纸加载状态。
    pub(crate) compositing_is_opaque: bool,
    /// 提交给 GPUI 平台窗口的合成外观；不透明窗口固定为 `Opaque`，透明窗口按用户设置投影为模糊或纯透明。
    pub(crate) window_background: WindowBackgroundAppearance,
}

/// 按窗口不透明度与背景效果投影平台窗口合成外观；`>= 100%` 始终使用原生 `Opaque`。
///
/// @author kongweiguang
pub(crate) fn project_window_background(
    window_opacity: u8,
    window_backdrop: WindowBackdrop,
) -> WindowBackgroundAppearance {
    if window_opacity.clamp(35, 100) >= 100 {
        WindowBackgroundAppearance::Opaque
    } else {
        match window_backdrop {
            WindowBackdrop::Blurred => WindowBackgroundAppearance::Blurred,
            WindowBackdrop::Transparent => WindowBackgroundAppearance::Transparent,
        }
    }
}

/// 供桌面宿主在创建主/副窗口前按同一规则推导初始平台合成表面，避免先按 `Transparent` 创建再翻转造成的首帧闪烁。
///
/// @author kongweiguang
pub fn window_background_for_settings(
    settings: Option<&SettingsSnapshot>,
) -> WindowBackgroundAppearance {
    let Some(settings) = settings else {
        return WindowBackgroundAppearance::Opaque;
    };
    project_window_background(settings.window_opacity, settings.window_backdrop)
}

impl BackgroundMaterials {
    /// 从不透明基色一次性派生 root、工作区、导航与终端表面，重复保存结果保持幂等。
    ///
    /// 无壁纸时遵循单一表面归属原则：
    /// - 100% 不透明窗口保持各区域原始色板实色（alpha = 1.0），不冲淡主题色；
    /// - 透明窗口将 `root_base` 与嵌入式 `shell` 置为全透明，由顶级外壳区域与终端各自承担唯一一层
    ///   `window_opacity`，避免多层同色叠加导致透明度失真或浅色底色洗白深色终端。
    ///
    /// @author kongweiguang
    pub(super) fn project(theme: &ThemeTokens, settings: BackgroundMaterialSettings) -> Self {
        let clamped_window_opacity = settings.window_opacity.clamp(35, 100);
        let window_opacity = f32::from(clamped_window_opacity) / 100.0;
        let compositing_is_opaque = clamped_window_opacity >= 100;
        let window_background =
            project_window_background(clamped_window_opacity, settings.window_backdrop);
        let image_strength = if settings.background_enabled && settings.image_path_configured {
            f32::from(settings.background_opacity.min(100)) / 100.0
        } else {
            0.0
        };
        let image_visible = image_strength > 0.0;

        if !image_visible {
            if compositing_is_opaque {
                return Self {
                    root_base: theme.background,
                    shell: theme.background,
                    chrome: theme.sidebar,
                    workspace: theme.background,
                    panel: theme.panel,
                    terminal_body_opacity: 1.0,
                    terminal_header: theme.terminal_background,
                    image_visible: false,
                    image_opacity: 0.0,
                    image_veil: 0.0,
                    compositing_is_opaque: true,
                    window_background,
                };
            }

            let header_opacity = (window_opacity + 0.04).min(1.0);
            return Self {
                // 透明窗口下由标题栏、侧栏、中央工作区与终端各自绘制唯一一层表面，
                // 不在底层 root_base 与嵌入式 shell 重复叠加，确保滑块百分比与真实透视一致。
                root_base: theme.background.opacity(0.0),
                shell: theme.background.opacity(0.0),
                chrome: theme.sidebar.opacity(window_opacity),
                workspace: theme.background.opacity(window_opacity),
                panel: theme.panel.opacity(window_opacity),
                terminal_body_opacity: window_opacity,
                terminal_header: theme.terminal_background.opacity(header_opacity),
                image_visible: false,
                image_opacity: 0.0,
                image_veil: 0.0,
                compositing_is_opaque: false,
                window_background,
            };
        }

        let transparency_depth = 1.0 - window_opacity;
        let (min_chrome, base_veil) = if theme.dark {
            (0.36, 0.30)
        } else {
            (0.40, 0.42)
        };
        let chrome_opacity = clamp_alpha(
            (if theme.dark { 0.62 } else { 0.66 })
                - transparency_depth * 0.06
                - image_strength * 0.26,
            min_chrome,
            0.82,
        );
        let workspace_opacity = clamp_alpha(0.12 - image_strength * 0.10, 0.035, 0.12);
        let terminal_surface_opacity = clamp_alpha(0.14 - image_strength * 0.12, 0.04, 0.84);
        let terminal_header_opacity = clamp_alpha(0.28 - image_strength * 0.08, 0.20, 0.28);
        let image_veil =
            clamp_alpha(1.0 - image_strength * (1.0 - base_veil), base_veil, 1.0) * window_opacity;
        let root_base = theme.background.opacity(window_opacity);
        let workspace = theme.background.opacity(window_opacity * workspace_opacity);

        Self {
            root_base,
            // 壁纸模式下嵌入式容器复用外层工作区表面，避免多层重复盖暗壁纸。
            shell: theme.background.opacity(0.0),
            chrome: theme.sidebar.opacity(window_opacity * chrome_opacity),
            workspace,
            panel: theme.panel.opacity(window_opacity * chrome_opacity),
            terminal_body_opacity: window_opacity * terminal_surface_opacity,
            terminal_header: theme
                .terminal_background
                .opacity(window_opacity * terminal_header_opacity),
            image_visible: true,
            // 图片透明度随窗口透明度同步缩放，使开启壁纸后调低窗口透明度仍能自然透出桌面。
            image_opacity: window_opacity,
            image_veil,
            compositing_is_opaque,
            window_background,
        }
    }
}

/// 把表面透明度公式的结果限幅，保护百分比边界与主题切换输入。
///
/// @author kongweiguang
fn clamp_alpha(value: f32, min: f32, max: f32) -> f32 {
    value.clamp(min, max)
}
