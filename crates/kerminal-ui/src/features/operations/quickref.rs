//! Security check items in the tmux toolbar; text and the payload sent to the target pane are stored separately.
//!
//! @author kongweiguang

use super::TmuxQuickrefKind;

/// A fixed reference content that can be copied or sent. Shell fragments provided by users are not
/// accepted. Commands containing example placeholder names such as `work`/`logs` are marked as
/// `template_only`. They cannot be executed with a single click, to prevent users from accidentally
/// creating invalid sessions or causing errors.
///
/// @author kongweiguang
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct TmuxQuickrefItem {
    pub(super) label_zh: &'static str,
    pub(super) label_en: &'static str,
    pub(super) display: &'static str,
    pub(super) payload: &'static str,
    pub(super) kind: TmuxQuickrefKind,
    pub(super) template_only: bool,
}

const COMMANDS: [TmuxQuickrefItem; 10] = [
    TmuxQuickrefItem {
        label_zh: "列出所有会话",
        label_en: "List sessions",
        display: "tmux ls",
        payload: "tmux ls",
        kind: TmuxQuickrefKind::Command,
        template_only: false,
    },
    TmuxQuickrefItem {
        label_zh: "新建名为 work 的会话",
        label_en: "Create work session",
        display: "tmux new -s work",
        payload: "tmux new -s work",
        kind: TmuxQuickrefKind::Command,
        template_only: true,
    },
    TmuxQuickrefItem {
        label_zh: "连接到 work 会话",
        label_en: "Attach to work",
        display: "tmux attach -t work",
        payload: "tmux attach -t work",
        kind: TmuxQuickrefKind::Command,
        template_only: true,
    },
    TmuxQuickrefItem {
        label_zh: "命令方式退出当前连接",
        label_en: "Detach client",
        display: "tmux detach-client",
        payload: "tmux detach-client",
        kind: TmuxQuickrefKind::Command,
        template_only: false,
    },
    TmuxQuickrefItem {
        label_zh: "在 tmux 内切换会话",
        label_en: "Switch session",
        display: "tmux switch-client -t work",
        payload: "tmux switch-client -t work",
        kind: TmuxQuickrefKind::Command,
        template_only: true,
    },
    TmuxQuickrefItem {
        label_zh: "新建名为 logs 的窗口",
        label_en: "Create logs window",
        display: "tmux new-window -n logs",
        payload: "tmux new-window -n logs",
        kind: TmuxQuickrefKind::Command,
        template_only: true,
    },
    TmuxQuickrefItem {
        label_zh: "左右分屏",
        label_en: "Split left/right",
        display: "tmux split-window -h",
        payload: "tmux split-window -h",
        kind: TmuxQuickrefKind::Command,
        template_only: false,
    },
    TmuxQuickrefItem {
        label_zh: "上下分屏",
        label_en: "Split top/bottom",
        display: "tmux split-window -v",
        payload: "tmux split-window -v",
        kind: TmuxQuickrefKind::Command,
        template_only: false,
    },
    TmuxQuickrefItem {
        label_zh: "查看 work 会话窗口",
        label_en: "List work windows",
        display: "tmux list-windows -t work",
        payload: "tmux list-windows -t work",
        kind: TmuxQuickrefKind::Command,
        template_only: true,
    },
    TmuxQuickrefItem {
        label_zh: "重新加载 tmux 配置",
        label_en: "Reload tmux config",
        display: "tmux source-file ~/.tmux.conf",
        payload: "tmux source-file ~/.tmux.conf",
        kind: TmuxQuickrefKind::Command,
        template_only: false,
    },
];

const SHORTCUTS: [TmuxQuickrefItem; 10] = [
    TmuxQuickrefItem {
        label_zh: "快捷键退出当前 tmux 连接",
        label_en: "Detach client",
        display: "Ctrl-b d",
        payload: "\u{2}d",
        kind: TmuxQuickrefKind::Shortcut,
        template_only: false,
    },
    TmuxQuickrefItem {
        label_zh: "新建窗口",
        label_en: "New window",
        display: "Ctrl-b c",
        payload: "\u{2}c",
        kind: TmuxQuickrefKind::Shortcut,
        template_only: false,
    },
    TmuxQuickrefItem {
        label_zh: "切到下一个窗口",
        label_en: "Next window",
        display: "Ctrl-b n",
        payload: "\u{2}n",
        kind: TmuxQuickrefKind::Shortcut,
        template_only: false,
    },
    TmuxQuickrefItem {
        label_zh: "切到上一个窗口",
        label_en: "Previous window",
        display: "Ctrl-b p",
        payload: "\u{2}p",
        kind: TmuxQuickrefKind::Shortcut,
        template_only: false,
    },
    TmuxQuickrefItem {
        label_zh: "左右分屏",
        label_en: "Split left/right",
        display: "Ctrl-b %",
        payload: "\u{2}%",
        kind: TmuxQuickrefKind::Shortcut,
        template_only: false,
    },
    TmuxQuickrefItem {
        label_zh: "上下分屏",
        label_en: "Split top/bottom",
        display: "Ctrl-b \"",
        payload: "\u{2}\"",
        kind: TmuxQuickrefKind::Shortcut,
        template_only: false,
    },
    TmuxQuickrefItem {
        label_zh: "切换到下一个分屏",
        label_en: "Next pane",
        display: "Ctrl-b o",
        payload: "\u{2}o",
        kind: TmuxQuickrefKind::Shortcut,
        template_only: false,
    },
    TmuxQuickrefItem {
        label_zh: "关闭当前分屏，tmux 会确认",
        label_en: "Close pane (prompts)",
        display: "Ctrl-b x",
        payload: "\u{2}x",
        kind: TmuxQuickrefKind::Shortcut,
        template_only: false,
    },
    TmuxQuickrefItem {
        label_zh: "进入复制模式",
        label_en: "Copy mode",
        display: "Ctrl-b [",
        payload: "\u{2}[",
        kind: TmuxQuickrefKind::Shortcut,
        template_only: false,
    },
    TmuxQuickrefItem {
        label_zh: "查看 tmux 快捷键列表",
        label_en: "List key bindings",
        display: "Ctrl-b ?",
        payload: "\u{2}?",
        kind: TmuxQuickrefKind::Shortcut,
        template_only: false,
    },
];

/// Returns the common commands provided by the older toolbar interface. The list remains unchanged, and no commands are executed.
///
/// @author kongweiguang
pub(super) const fn commands() -> &'static [TmuxQuickrefItem] {
    &COMMANDS
}

/// Returns the list of fixed shortcut keys, consisting of control characters and keys, used by tmux under its default prefix.
///
/// @author kongweiguang
pub(super) const fn shortcuts() -> &'static [TmuxQuickrefItem] {
    &SHORTCUTS
}

#[cfg(test)]
#[path = "../../../tests/unit/operations_quickref.rs"]
mod tests;
