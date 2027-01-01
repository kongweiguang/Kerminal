//! Keep the tmux shortcut settings secure, and ensure that the payload and old toolbar functions remain intact.
//!
//! @author kongweiguang

use super::{commands, shortcuts};
use crate::features::operations::TmuxQuickrefKind;

/// This command reference covers commonly used older versions of commands. The copied content consists of readable command texts, rather than arbitrary script inputs.
///
/// @author kongweiguang
#[test]
fn quickref_commands_are_fixed_and_readable() {
    let items = commands();

    assert_eq!(items.len(), 10);
    assert_eq!(items.len() + shortcuts().len(), 20);
    assert!(
        items
            .iter()
            .all(|item| item.kind == TmuxQuickrefKind::Command)
    );
    assert!(items.iter().all(|item| !item.payload.is_empty()));
    assert!(
        items
            .iter()
            .all(|item| !item.payload.chars().any(char::is_control))
    );
}

/// For tmux, keyboard shortcuts are used to send payloads. The prefix and control bytes remain intact, while the labels are still human-readable.
#[test]
fn quickref_shortcuts_preserve_tmux_prefix_bytes() {
    let items = shortcuts();

    assert_eq!(items.len(), 10);
    assert!(
        items
            .iter()
            .all(|item| item.kind == TmuxQuickrefKind::Shortcut)
    );
    assert!(items.iter().all(|item| item.payload.starts_with('\u{2}')));
    assert!(
        items
            .iter()
            .all(|item| !item.display.chars().any(char::is_control))
    );
}

/// The Chinese descriptions and order of these fixed-speed items are the same as those in the main toolbar. This ensures that both sets of panel descriptions remain consistent over time.
///
/// @author kongweiguang
#[test]
fn quickref_labels_match_main_tool_panel_order() {
    assert_eq!(
        commands()
            .iter()
            .map(|item| item.label_zh)
            .collect::<Vec<_>>(),
        vec![
            "列出所有会话",
            "新建名为 work 的会话",
            "连接到 work 会话",
            "命令方式退出当前连接",
            "在 tmux 内切换会话",
            "新建名为 logs 的窗口",
            "左右分屏",
            "上下分屏",
            "查看 work 会话窗口",
            "重新加载 tmux 配置",
        ]
    );
    assert_eq!(
        shortcuts()
            .iter()
            .map(|item| item.label_zh)
            .collect::<Vec<_>>(),
        vec![
            "快捷键退出当前 tmux 连接",
            "新建窗口",
            "切到下一个窗口",
            "切到上一个窗口",
            "左右分屏",
            "上下分屏",
            "切换到下一个分屏",
            "关闭当前分屏，tmux 会确认",
            "进入复制模式",
            "查看 tmux 快捷键列表",
        ]
    );
}

/// Commands containing placeholder names such as `work`/`logs` are marked as templates and cannot be executed directly from the remote side with a single click.
///
/// @author kongweiguang
#[test]
fn quickref_placeholder_commands_are_marked_template_only() {
    let template_displays = commands()
        .iter()
        .filter(|item| item.template_only)
        .map(|item| item.display)
        .collect::<Vec<_>>();
    assert_eq!(
        template_displays,
        vec![
            "tmux new -s work",
            "tmux attach -t work",
            "tmux switch-client -t work",
            "tmux new-window -n logs",
            "tmux list-windows -t work",
        ]
    );
    assert!(
        commands()
            .iter()
            .filter(|item| !item.template_only)
            .all(|item| !item.display.contains("work") && !item.display.contains("logs"))
    );
    assert!(shortcuts().iter().all(|item| !item.template_only));
}
