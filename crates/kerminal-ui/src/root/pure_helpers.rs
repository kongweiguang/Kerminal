//! Root 工作台共用的无状态纯函数辅助集，收敛按键映射、布局测量、恢复路径脱敏与焦点来源判定。
//!
//! @author kongweiguang

use gpui_kit::{AnyElement, FocusHandle, Hsla, IntoElement, SharedString, Window, div, prelude::*};
use kerminal_application::sessions::UiInputProjection;
use kerminal_domain::{
    preferences::{ConfigurationMode, ConfigurationRecoveryState},
    sessions::{SessionOwner, TerminalSize},
};
use kerminal_terminal::input::{InputModifiers, KeyPhase, TerminalInputEvent, TerminalKey};

use super::{
    RECOVERY_BANNER_HEADER_HEIGHT, RECOVERY_ISSUE_ROW_HEIGHT, SIDEBAR_WIDTH, STATUS_BAR_HEIGHT,
    TAB_BAR_HEIGHT, TOOL_RAIL_WIDTH,
    pane_input::{PaneTerminalInputEvent, PaneTextOrigin},
};
use crate::terminal_metrics::TerminalMetrics;

/// 空工作区只说明当前没有可用资源，不伪造 renderer 或绑定到旧 SessionId。
///
/// @author kongweiguang
pub(super) fn empty_workbench_slot(
    message: &'static str,
    english_message: &'static str,
    color: Hsla,
) -> AnyElement {
    div()
        .size_full()
        .flex()
        .items_center()
        .justify_center()
        .p_4()
        .text_color(color)
        .child(crate::locale::text(message, english_message))
        .into_any_element()
}

/// 把 GPUI 修饰键统一映射到终端协议，不让 engine 依赖窗口框架类型。
///
/// @author kongweiguang
pub(super) fn input_modifiers(modifiers: gpui_kit::Modifiers) -> InputModifiers {
    InputModifiers {
        shift: modifiers.shift,
        alt: modifiers.alt,
        control: modifiers.control,
        super_key: modifiers.platform,
    }
}

/// 用同一键身份处理按下和释放，避免字母 `f` 被吞掉或将未知系统键伪装成字符。
///
/// @author kongweiguang
pub(super) fn terminal_key(key: &str) -> Option<TerminalKey> {
    let normalized = key.to_ascii_lowercase();
    Some(match normalized.as_str() {
        "enter" | "return" => TerminalKey::Enter,
        "tab" => TerminalKey::Tab,
        "backtab" => TerminalKey::BackTab,
        "backspace" => TerminalKey::Backspace,
        "escape" | "esc" => TerminalKey::Escape,
        "up" | "arrowup" => TerminalKey::Up,
        "down" | "arrowdown" => TerminalKey::Down,
        "left" | "arrowleft" => TerminalKey::Left,
        "right" | "arrowright" => TerminalKey::Right,
        "home" => TerminalKey::Home,
        "end" => TerminalKey::End,
        "insert" => TerminalKey::Insert,
        "delete" => TerminalKey::Delete,
        "pageup" => TerminalKey::PageUp,
        "pagedown" => TerminalKey::PageDown,
        "space" => TerminalKey::Character(' '),
        name if name.len() > 1 && name.starts_with('f') => {
            let number = name[1..].parse().ok()?;
            if !(1..=35).contains(&number) {
                return None;
            }
            TerminalKey::Function(number)
        }
        _ => {
            let mut characters = normalized.chars();
            let character = characters.next()?;
            if characters.next().is_some() {
                return None;
            }
            TerminalKey::Character(character)
        }
    })
}

/// 仅把 UI 能按事件安全追踪的普通编辑标为 Tracked；粘贴、IME、修饰键和交互控制使正文投影失效。
///
/// @author kongweiguang
pub(super) fn tracked_projection_for_input(
    owner: &SessionOwner,
    event: &PaneTerminalInputEvent,
) -> UiInputProjection {
    if !matches!(owner, SessionOwner::Ui { .. }) {
        return UiInputProjection::Invalidates;
    }
    let tracked = match (&event.event, event.text_origin) {
        (TerminalInputEvent::Text(_), Some(PaneTextOrigin::Plain)) => true,
        (TerminalInputEvent::KeyWithText { event, .. }, None) => {
            event.phase == KeyPhase::Release
                || (!event.modifiers.control && !event.modifiers.alt && !event.modifiers.super_key)
        }
        (TerminalInputEvent::Key(key), None) => {
            key.phase == KeyPhase::Release
                || (key.modifiers == InputModifiers::default()
                    && matches!(
                        key.key,
                        TerminalKey::Backspace
                            | TerminalKey::Delete
                            | TerminalKey::Left
                            | TerminalKey::Right
                            | TerminalKey::Home
                            | TerminalKey::End
                    ))
        }
        _ => false,
    };
    if tracked {
        UiInputProjection::Tracked
    } else {
        UiInputProjection::Invalidates
    }
}

/// 把只读恢复提示占用的垂直空间从 PTY 网格中扣除，避免窗口显示行数与真实尺寸错位。
///
/// @author kongweiguang
pub(super) fn terminal_size_for_window(
    window: &mut Window,
    reserved_height: f32,
    metrics: &TerminalMetrics,
) -> TerminalSize {
    let cell_width = metrics.cell_width(window).as_f32();
    let bounds = window.bounds();
    let content_width =
        (bounds.size.width.as_f32() - SIDEBAR_WIDTH - TOOL_RAIL_WIDTH - metrics.inset * 2.0)
            .max(cell_width);
    let content_height = (bounds.size.height.as_f32()
        - TAB_BAR_HEIGHT
        - STATUS_BAR_HEIGHT
        - metrics.inset * 2.0
        - reserved_height)
        .max(metrics.line_height);
    let columns = (content_width / cell_width)
        .floor()
        .clamp(1.0, f32::from(u16::MAX)) as u16;
    let rows = (content_height / metrics.line_height)
        .floor()
        .clamp(1.0, f32::from(u16::MAX)) as u16;
    TerminalSize::new(
        columns,
        rows,
        content_width.min(f32::from(u16::MAX)) as u16,
        content_height.min(f32::from(u16::MAX)) as u16,
    )
    .unwrap_or_default()
}

/// 只接收普通相对路径组件，阻止恢复提示意外暴露配置根或路径逃逸内容。
///
/// @author kongweiguang
pub(super) fn safe_relative_configuration_path(value: &str) -> String {
    let components = value.split(['/', '\\']).collect::<Vec<_>>();
    if value.is_empty()
        || value.starts_with('/')
        || value.starts_with('\\')
        || value.contains(':')
        || components.is_empty()
        || components.iter().any(|component| {
            component.is_empty()
                || matches!(*component, "." | "..")
                || component.chars().any(char::is_control)
        })
    {
        return "（无效相对路径）".to_owned();
    }

    components.join("/")
}

/// 恢复模式固定展示所有安全诊断，并据此为终端行数预留同等空间。
///
/// @author kongweiguang
pub(super) fn recovery_banner_height(state: &ConfigurationRecoveryState) -> f32 {
    if state.mode != ConfigurationMode::ReadOnlyRecovery {
        return 0.0;
    }
    RECOVERY_BANNER_HEADER_HEIGHT + RECOVERY_ISSUE_ROW_HEIGHT * state.issues.len() as f32
}

/// 失败关闭重试的焦点票据来源：键盘 click 携带精确控件焦点并需要再次核对；
/// 鼠标与占位重试没有票据。两种来源都必须走可变 Window 入口，后者在 Pointer 时
/// 自行捕获当前幸存焦点，不能退回无窗口资源入口而静默丢失交接。
///
/// @author kongweiguang
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum CloseRetryFocusSource {
    Keyboard,
    Pointer,
}

/// 只有键盘来源透传控件焦点；Pointer 显式表示由带窗口入口捕获。
/// 返回值不承载 Window，避免调用方误把来源选择当成可使用后台入口的依据。
///
/// @author kongweiguang
pub(crate) fn close_retry_focus_source(
    keyboard_close_focus: Option<&FocusHandle>,
) -> CloseRetryFocusSource {
    if keyboard_close_focus.is_some() {
        CloseRetryFocusSource::Keyboard
    } else {
        CloseRetryFocusSource::Pointer
    }
}

/// 仅对需要用户处理的读取状态占用工作区区域；成功加载是常态，不应长期挤压编辑空间。
/// 无效、未来版本和读取错误仍需保留原数据未修改的提示，不能与成功静默规则混为一谈。
///
/// @author kongweiguang
pub(super) fn workspace_session_notice(
    state: Option<&kerminal_application::workspace::WorkspaceSessionLoad>,
    error: Option<&str>,
) -> Option<SharedString> {
    use kerminal_application::workspace::{WorkspaceSessionInvalidReason, WorkspaceSessionLoad};

    if let Some(error) = error {
        return Some(format!("工作区读取失败，原数据未修改：{error}").into());
    }
    match state? {
        WorkspaceSessionLoad::Missing => None,
        WorkspaceSessionLoad::Loaded { .. } => None,
        WorkspaceSessionLoad::Invalid { reason } => {
            let reason = match reason {
                WorkspaceSessionInvalidReason::MalformedJson => "JSON 格式错误",
                WorkspaceSessionInvalidReason::InvalidRoot => "根结构无效",
                WorkspaceSessionInvalidReason::InvalidSchema => "必需字段或布局无效",
                WorkspaceSessionInvalidReason::CredentialMaterial => "包含禁止保存的凭据正文",
            };
            Some(format!("工作区文件无效（{reason}）；原数据未修改。").into())
        }
        WorkspaceSessionLoad::Unsupported { version } => {
            Some(format!("当前版本不支持工作区版本 v{version}；原数据未修改。").into())
        }
    }
}
