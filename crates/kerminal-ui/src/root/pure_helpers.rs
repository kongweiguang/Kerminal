//! The Root workstation shares a stateless pure function auxiliary set, which includes key mapping convergence, layout measurement, recovery path masking, and focus source determination.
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

/// An empty workspace only indicates that there are no available resources currently. It does not create a renderer or bind to an old SessionId.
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

/// Map all GPUI modifier keys to corresponding terminal protocols. This ensures that the engine doesn’t rely on window framework types for functionality.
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

/// Use the same key for both pressing and releasing actions. This prevents the character `f` from being ignored, or any unknown system keys from being treated as regular characters.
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

/// Only those ordinary editing tools for which the UI allows safe tracking based on events will be marked as “Tracked”. Actions such as pasting, using IME, using modifier keys, and performing interactive controls will cause the text to become ineffective for projection.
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

/// The vertical space occupied by the read-only recovery interface is deducted from the PTY grid, thereby avoiding discrepancies between the number of rows displayed in the window and its actual size.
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

/// Only accepts ordinary relative path components. Preventing any accidental exposure of the configuration root or path escape contents is essential.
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

/// In recovery mode, all security diagnostic results are displayed. Additionally, sufficient space is reserved for the number of lines of text that can be displayed on the terminal.
///
/// @author kongweiguang
pub(super) fn recovery_banner_height(state: &ConfigurationRecoveryState) -> f32 {
    if state.mode != ConfigurationMode::ReadOnlyRecovery {
        return 0.0;
    }
    RECOVERY_BANNER_HEADER_HEIGHT + RECOVERY_ISSUE_ROW_HEIGHT * state.issues.len() as f32
}

/// The focus of the retry mechanism for failed operations originates from keyboard clicks, which
/// carry precise control points and require rechecking. However, when the mouse is involved in the
/// retry process, there is no focus associated with any resources. Both sources must pass through a
/// variable window entry point. The latter captures the current focus on its own when the pointer
/// is activated, preventing the loss of focus due to the absence of a window resource entry point.
///
/// @author kongweiguang
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum CloseRetryFocusSource {
    Keyboard,
    Pointer,
}

/// Only the focus of the pass-through control from the keyboard is visible; the Pointer explicitly
/// indicates that it is captured by a window with an entry point. The return value does not carry
/// any information about the window, to avoid the caller mistakenly assuming that selecting the
/// source can be used as a basis for accessing backend entries.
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

/// The workspace is only used for reading operations that require user intervention. Successful
/// loading is the norm, and the editing space should not be overused for this purpose. Invalid
/// data, data from future versions, and errors during reading still need to retain the prompt
/// indicating that the data has not been modified. This should not be confused with silent rules
/// for successful operations.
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
