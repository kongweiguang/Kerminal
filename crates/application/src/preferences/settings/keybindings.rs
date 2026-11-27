//! 快捷键持久模型与兼容默认动作目录。
//!
//! @author kongweiguang

use serde::{Deserialize, Serialize};

/// 快捷键行的 UI 投影；保存只修改同 action 的绑定字段，保留扩展元数据。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct KeybindingPreference {
    pub action: String,
    pub label: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub binding: String,
    #[serde(default)]
    pub windows_binding: String,
    #[serde(default)]
    pub mac_binding: String,
    /// Linux 专用绑定；缺失时保留旧版非 macOS 的 Windows 字段回退语义。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub linux_binding: Option<String>,
    pub scope: KeybindingScope,
    pub editable: bool,
}

/// 快捷键作用范围，值兼容旧版 keybindings 数组。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum KeybindingScope {
    Global,
    Terminal,
    Workspace,
}

/// 保留既有 action ID 和跨平台键位契约，标签切换名称覆盖工作区所有类型；用户自定义绑定仍由配置读取覆盖。
///
/// @author kongweiguang
pub(super) fn default_keybindings() -> Vec<KeybindingPreference> {
    let mut defaults = [
        (
            "settings.open",
            "打开设置",
            "Ctrl+Alt+S",
            "Ctrl+Alt+S",
            "Cmd+,",
            KeybindingScope::Global,
        ),
        (
            "settings.keybindings",
            "查看快捷键与动作",
            "Ctrl+Shift+A",
            "Ctrl+Shift+A",
            "Cmd+Shift+A",
            KeybindingScope::Global,
        ),
        (
            "terminal.focus",
            "回到终端",
            "Alt+F12",
            "Alt+F12",
            "Option+F12",
            KeybindingScope::Global,
        ),
        (
            "terminal.search",
            "搜索终端",
            "Ctrl+F",
            "Ctrl+F",
            "Cmd+F",
            KeybindingScope::Terminal,
        ),
        (
            "workspace.newWindow",
            "新建窗口",
            "Ctrl+Shift+N",
            "Ctrl+Shift+N",
            "Cmd+Shift+N",
            KeybindingScope::Global,
        ),
        (
            "terminal.detachTabToNewWindow",
            "移动终端标签到其他窗口",
            "Ctrl+Alt+Shift+D",
            "Ctrl+Alt+Shift+D",
            "Cmd+Option+Shift+D",
            KeybindingScope::Workspace,
        ),
        (
            "terminal.newTab",
            "新建本地终端",
            "Ctrl+Shift+T",
            "Ctrl+Shift+T",
            "Cmd+Shift+T",
            KeybindingScope::Workspace,
        ),
        (
            "terminal.closeTab",
            "关闭当前终端 tab",
            "Ctrl+F4",
            "Ctrl+F4",
            "Cmd+W",
            KeybindingScope::Workspace,
        ),
        (
            "terminal.closePane",
            "关闭当前分屏",
            "Ctrl+Shift+W",
            "Ctrl+Shift+W",
            "Cmd+Shift+W",
            KeybindingScope::Terminal,
        ),
        (
            "terminal.splitHorizontal",
            "左右分屏",
            "Ctrl+Alt+Right",
            "Ctrl+Alt+Right",
            "Ctrl+Option+Right",
            KeybindingScope::Workspace,
        ),
        (
            "terminal.splitVertical",
            "上下分屏",
            "Ctrl+Alt+Down",
            "Ctrl+Alt+Down",
            "Ctrl+Option+Down",
            KeybindingScope::Workspace,
        ),
        (
            "terminal.previousTab",
            "上一个标签",
            "Alt+Left",
            "Alt+Left",
            "Cmd+Shift+[",
            KeybindingScope::Workspace,
        ),
        (
            "terminal.nextTab",
            "下一个标签",
            "Alt+Right",
            "Alt+Right",
            "Cmd+Shift+]",
            KeybindingScope::Workspace,
        ),
        (
            "workspace.quickOpen",
            "快速打开",
            "Ctrl+P",
            "Ctrl+P",
            "Cmd+P",
            KeybindingScope::Workspace,
        ),
        (
            "workspace.commandPalette",
            "命令面板",
            "Ctrl+Shift+P",
            "Ctrl+Shift+P",
            "Cmd+Shift+P",
            KeybindingScope::Workspace,
        ),
        (
            "tool.agentLauncher",
            "打开 Agent Launcher",
            "Alt+2",
            "Alt+2",
            "Cmd+2",
            KeybindingScope::Global,
        ),
        (
            "tool.system",
            "打开系统信息",
            "Alt+3",
            "Alt+3",
            "Cmd+3",
            KeybindingScope::Global,
        ),
        (
            "tool.sftp",
            "打开 SFTP",
            "Alt+4",
            "Alt+4",
            "Cmd+4",
            KeybindingScope::Global,
        ),
        (
            "tool.ports",
            "打开端口转发",
            "Alt+5",
            "Alt+5",
            "Cmd+5",
            KeybindingScope::Global,
        ),
        (
            "tool.snippets",
            "打开脚本片段",
            "Alt+6",
            "Alt+6",
            "Cmd+6",
            KeybindingScope::Global,
        ),
        (
            "tool.logs",
            "打开日志",
            "Alt+7",
            "Alt+7",
            "Cmd+7",
            KeybindingScope::Global,
        ),
        (
            "terminal.jumpPreviousPrompt",
            "跳到上一个提示符",
            "Ctrl+Shift+Up",
            "Ctrl+Shift+Up",
            "Cmd+Shift+Up",
            KeybindingScope::Terminal,
        ),
        (
            "terminal.jumpNextPrompt",
            "跳到下一个提示符",
            "Ctrl+Shift+Down",
            "Ctrl+Shift+Down",
            "Cmd+Shift+Down",
            KeybindingScope::Terminal,
        ),
        (
            "terminal.duplicateTab",
            "复制当前终端标签",
            "Ctrl+Shift+D",
            "Ctrl+Shift+D",
            "Cmd+Shift+D",
            KeybindingScope::Workspace,
        ),
        (
            "terminal.copyLastCommandOutput",
            "复制上一条命令输出",
            "Ctrl+Shift+Y",
            "Ctrl+Shift+Y",
            "Cmd+Shift+Y",
            KeybindingScope::Terminal,
        ),
        (
            "terminal.toggleCopyMode",
            "切换 Vi 复制模式",
            "Ctrl+Shift+M",
            "Ctrl+Shift+M",
            "Cmd+Shift+M",
            KeybindingScope::Terminal,
        ),
        (
            "terminal.quickSelect",
            "快速选择终端内容",
            "Ctrl+Shift+Space",
            "Ctrl+Shift+Space",
            "Cmd+Shift+Space",
            KeybindingScope::Terminal,
        ),
        (
            "terminal.toggleSessionLog",
            "开始或停止终端录制",
            "Ctrl+Shift+R",
            "Ctrl+Shift+R",
            "Cmd+Shift+R",
            KeybindingScope::Terminal,
        ),
        (
            "terminal.toggleBroadcast",
            "切换分屏同步输入",
            "Ctrl+Shift+B",
            "Ctrl+Shift+B",
            "Cmd+Shift+B",
            KeybindingScope::Terminal,
        ),
        (
            "terminal.zoomIn",
            "放大终端字号",
            "Ctrl+=",
            "Ctrl+=",
            "Cmd+=",
            KeybindingScope::Terminal,
        ),
        (
            "terminal.zoomOut",
            "缩小终端字号",
            "Ctrl+-",
            "Ctrl+-",
            "Cmd+-",
            KeybindingScope::Terminal,
        ),
        (
            "terminal.zoomReset",
            "还原终端字号",
            "Ctrl+0",
            "Ctrl+0",
            "Cmd+0",
            KeybindingScope::Terminal,
        ),
        (
            "terminal.focusPaneUp",
            "聚焦上方分屏",
            "Alt+Shift+Up",
            "Alt+Shift+Up",
            "Ctrl+Option+Shift+Up",
            KeybindingScope::Terminal,
        ),
        (
            "terminal.focusPaneDown",
            "聚焦下方分屏",
            "Alt+Shift+Down",
            "Alt+Shift+Down",
            "Ctrl+Option+Shift+Down",
            KeybindingScope::Terminal,
        ),
        (
            "terminal.focusPaneLeft",
            "聚焦左侧分屏",
            "Alt+Shift+Left",
            "Alt+Shift+Left",
            "Ctrl+Option+Shift+Left",
            KeybindingScope::Terminal,
        ),
        (
            "terminal.focusPaneRight",
            "聚焦右侧分屏",
            "Alt+Shift+Right",
            "Alt+Shift+Right",
            "Ctrl+Option+Shift+Right",
            KeybindingScope::Terminal,
        ),
        (
            "terminal.togglePaneZoom",
            "放大或还原分屏",
            "Ctrl+Shift+Enter",
            "Ctrl+Shift+Enter",
            "Cmd+Shift+Enter",
            KeybindingScope::Terminal,
        ),
        (
            "terminal.resizePaneUp",
            "向上调整分屏",
            "Ctrl+Alt+Shift+Up",
            "Ctrl+Alt+Shift+Up",
            "Ctrl+Cmd+Option+Shift+Up",
            KeybindingScope::Terminal,
        ),
        (
            "terminal.resizePaneDown",
            "向下调整分屏",
            "Ctrl+Alt+Shift+Down",
            "Ctrl+Alt+Shift+Down",
            "Ctrl+Cmd+Option+Shift+Down",
            KeybindingScope::Terminal,
        ),
        (
            "terminal.resizePaneLeft",
            "向左调整分屏",
            "Ctrl+Alt+Shift+Left",
            "Ctrl+Alt+Shift+Left",
            "Ctrl+Cmd+Option+Shift+Left",
            KeybindingScope::Terminal,
        ),
        (
            "terminal.resizePaneRight",
            "向右调整分屏",
            "Ctrl+Alt+Shift+Right",
            "Ctrl+Alt+Shift+Right",
            "Ctrl+Cmd+Option+Shift+Right",
            KeybindingScope::Terminal,
        ),
        (
            "terminal.selectTab1",
            "选择第 1 个标签",
            "Ctrl+Alt+1",
            "Ctrl+Alt+1",
            "Cmd+Option+1",
            KeybindingScope::Workspace,
        ),
        (
            "terminal.selectTab2",
            "选择第 2 个标签",
            "Ctrl+Alt+2",
            "Ctrl+Alt+2",
            "Cmd+Option+2",
            KeybindingScope::Workspace,
        ),
        (
            "terminal.selectTab3",
            "选择第 3 个标签",
            "Ctrl+Alt+3",
            "Ctrl+Alt+3",
            "Cmd+Option+3",
            KeybindingScope::Workspace,
        ),
        (
            "terminal.selectTab4",
            "选择第 4 个标签",
            "Ctrl+Alt+4",
            "Ctrl+Alt+4",
            "Cmd+Option+4",
            KeybindingScope::Workspace,
        ),
        (
            "terminal.selectTab5",
            "选择第 5 个标签",
            "Ctrl+Alt+5",
            "Ctrl+Alt+5",
            "Cmd+Option+5",
            KeybindingScope::Workspace,
        ),
        (
            "terminal.selectTab6",
            "选择第 6 个标签",
            "Ctrl+Alt+6",
            "Ctrl+Alt+6",
            "Cmd+Option+6",
            KeybindingScope::Workspace,
        ),
        (
            "terminal.selectTab7",
            "选择第 7 个标签",
            "Ctrl+Alt+7",
            "Ctrl+Alt+7",
            "Cmd+Option+7",
            KeybindingScope::Workspace,
        ),
        (
            "terminal.selectTab8",
            "选择第 8 个标签",
            "Ctrl+Alt+8",
            "Ctrl+Alt+8",
            "Cmd+Option+8",
            KeybindingScope::Workspace,
        ),
        (
            "terminal.selectTab9",
            "选择第 9 个标签",
            "Ctrl+Alt+9",
            "Ctrl+Alt+9",
            "Cmd+Option+9",
            KeybindingScope::Workspace,
        ),
        (
            "tool.tmux",
            "打开 tmux",
            "Alt+8",
            "Alt+8",
            "Cmd+8",
            KeybindingScope::Global,
        ),
        (
            "tool.containers",
            "打开容器",
            "Alt+9",
            "Alt+9",
            "Cmd+9",
            KeybindingScope::Global,
        ),
        (
            "application.quit",
            "退出 Kerminal",
            "Ctrl+Shift+Q",
            "Ctrl+Shift+Q",
            "Cmd+Q",
            KeybindingScope::Global,
        ),
    ]
    .into_iter()
    .map(
        |(action, label, binding, windows_binding, mac_binding, scope)| KeybindingPreference {
            action: action.to_owned(),
            label: label.to_owned(),
            description: String::new(),
            binding: binding.to_owned(),
            windows_binding: windows_binding.to_owned(),
            mac_binding: mac_binding.to_owned(),
            linux_binding: None,
            scope,
            editable: true,
        },
    )
    .collect::<Vec<_>>();
    defaults.push(default_terminal_paste_keybinding());
    defaults
}

/// 为系统剪贴板粘贴提供单一终端动作，并让平台默认值由各自绑定字段表达。
///
/// @author kongweiguang
pub(super) fn default_terminal_paste_keybinding() -> KeybindingPreference {
    KeybindingPreference {
        action: "terminal.paste".to_owned(),
        label: "粘贴到终端".to_owned(),
        description: String::new(),
        // 通用字段保持空值，确保平台字段显式清空时不会偷偷恢复另一平台的按键。
        binding: String::new(),
        windows_binding: "Ctrl+V".to_owned(),
        mac_binding: "Cmd+V".to_owned(),
        linux_binding: Some("Ctrl+Shift+V".to_owned()),
        scope: KeybindingScope::Terminal,
        editable: true,
    }
}
