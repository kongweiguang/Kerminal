//! 将持久化快捷键编译为 GPUI keymap，并提供可热替换的 typed dispatch 快照。
//!
//! @author kongweiguang

use std::{
    collections::{BTreeMap, HashSet},
    rc::Rc,
};

use gpui_kit::{
    DummyKeyboardMapper, KeyBinding, KeyBindingContextPredicate, KeyContext, Keymap, Keystroke,
};
use kerminal_application::preferences::{KeybindingPreference, KeybindingScope, SettingsSnapshot};

/// GPUI 视图树中快捷键需要识别的上下文标记。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeybindingContext {
    /// 应用根上下文，承载全局快捷键。
    App,
    /// 工作区上下文，承载终端 Tab 和布局快捷键。
    Workspace,
    /// 终端上下文，承载当前终端或分屏快捷键。
    Terminal,
    /// 可编辑文本控件上下文，用于屏蔽应用快捷键。
    TextInput,
}

impl KeybindingContext {
    /// 返回 GPUI context predicate 使用的稳定标识符。
    pub const fn as_gpui_identifier(self) -> &'static str {
        match self {
            Self::App => "KerminalApp",
            Self::Workspace => "KerminalWorkspace",
            Self::Terminal => "KerminalTerminal",
            Self::TextInput => "KerminalTextInput",
        }
    }
}

/// Kerminal 当前支持的内置快捷键动作；未知 action 只保留在配置 DTO 并产生诊断。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum KeybindingAction {
    /// 打开设置面板。
    SettingsOpen,
    /// 打开快捷键设置页。
    SettingsKeybindings,
    /// 聚焦终端工作区。
    TerminalFocus,
    /// 搜索当前终端的可见输出与 scrollback。
    TerminalSearch,
    /// 清空当前终端的屏幕与历史缓冲区。
    TerminalClearScrollback,
    /// 将系统剪贴板文本经固定终端会话的粘贴通道输入。
    TerminalPaste,
    /// 新建终端 Tab。
    TerminalNewTab,
    /// 将当前终端标签转移到另一个窗口。
    TerminalDetachTabToNewWindow,
    /// 关闭当前终端 Tab。
    TerminalCloseTab,
    /// 关闭当前终端 Pane。
    TerminalClosePane,
    /// 创建左右分屏。
    TerminalSplitHorizontal,
    /// 创建上下分屏。
    TerminalSplitVertical,
    /// 切换到工作区上一个可激活 Tab，保留既有配置动作 ID。
    TerminalPreviousTab,
    /// 切换到工作区下一个可激活 Tab，保留既有配置动作 ID。
    TerminalNextTab,
    /// 跳到同一终端的上一个 Shell 提示符。
    TerminalJumpPreviousPrompt,
    /// 跳到同一终端的下一个 Shell 提示符。
    TerminalJumpNextPrompt,
    /// 使用当前连接目标创建独立终端标签。
    TerminalDuplicateTab,
    /// 复制最近完整命令的输出。
    TerminalCopyLastCommandOutput,
    /// 切换当前终端的 Vi 复制模式。
    TerminalToggleCopyMode,
    /// 从可见终端文本选择实体并复制。
    TerminalQuickSelect,
    /// 查询并切换当前终端的文本或回放录制。
    TerminalToggleSessionLog,
    /// 切换当前标签所选分屏的同步输入。
    TerminalToggleBroadcast,
    /// 临时调整终端字号，设置文件不变。
    TerminalZoomIn,
    /// 临时缩小终端字号。
    TerminalZoomOut,
    /// 恢复设置中的终端字号。
    TerminalZoomReset,
    /// 聚焦上方分屏。
    TerminalFocusPaneUp,
    /// 聚焦下方分屏。
    TerminalFocusPaneDown,
    /// 聚焦左侧分屏。
    TerminalFocusPaneLeft,
    /// 聚焦右侧分屏。
    TerminalFocusPaneRight,
    /// 临时放大或还原当前分屏。
    TerminalTogglePaneZoom,
    /// 向上调整分屏。
    TerminalResizePaneUp,
    /// 向下调整分屏。
    TerminalResizePaneDown,
    /// 向左调整分屏。
    TerminalResizePaneLeft,
    /// 向右调整分屏。
    TerminalResizePaneRight,
    /// 选择第 1 个标签。
    TerminalSelectTab1,
    /// 选择第 2 个标签。
    TerminalSelectTab2,
    /// 选择第 3 个标签。
    TerminalSelectTab3,
    /// 选择第 4 个标签。
    TerminalSelectTab4,
    /// 选择第 5 个标签。
    TerminalSelectTab5,
    /// 选择第 6 个标签。
    TerminalSelectTab6,
    /// 选择第 7 个标签。
    TerminalSelectTab7,
    /// 选择第 8 个标签。
    TerminalSelectTab8,
    /// 选择第 9 个标签。
    TerminalSelectTab9,
    /// 打开 tmux。
    ToolTmux,
    /// 打开容器。
    ToolContainers,
    /// 打开 Agent Launcher。
    ToolAgentLauncher,
    /// 打开系统信息工具。
    ToolSystem,
    /// 打开 SFTP 工具。
    ToolSftp,
    /// 打开端口转发工具。
    ToolPorts,
    /// 打开脚本片段工具。
    ToolSnippets,
    /// 打开日志工具。
    ToolLogs,
    /// 新建独立运行态窗口。
    WorkspaceNewWindow,
    /// 按当前工作区状态查找标签、文件、主机和命令。
    WorkspaceQuickOpen,
    /// 打开可搜索的内置动作面板。
    WorkspaceCommandPalette,
    /// 经 Root 的关闭门禁请求退出应用。
    ApplicationQuit,
}

impl KeybindingAction {
    /// 返回由 Root 实际分发的完整 action 集，供命令面板复用而不维护第二份动作目录。
    pub const ALL: [Self; 55] = [
        Self::SettingsOpen,
        Self::SettingsKeybindings,
        Self::TerminalFocus,
        Self::TerminalSearch,
        Self::TerminalClearScrollback,
        Self::TerminalPaste,
        Self::TerminalNewTab,
        Self::TerminalDetachTabToNewWindow,
        Self::TerminalCloseTab,
        Self::TerminalClosePane,
        Self::TerminalSplitHorizontal,
        Self::TerminalSplitVertical,
        Self::TerminalPreviousTab,
        Self::TerminalNextTab,
        Self::TerminalJumpPreviousPrompt,
        Self::TerminalJumpNextPrompt,
        Self::TerminalDuplicateTab,
        Self::TerminalCopyLastCommandOutput,
        Self::TerminalToggleCopyMode,
        Self::TerminalQuickSelect,
        Self::TerminalToggleSessionLog,
        Self::TerminalToggleBroadcast,
        Self::TerminalZoomIn,
        Self::TerminalZoomOut,
        Self::TerminalZoomReset,
        Self::TerminalFocusPaneUp,
        Self::TerminalFocusPaneDown,
        Self::TerminalFocusPaneLeft,
        Self::TerminalFocusPaneRight,
        Self::TerminalTogglePaneZoom,
        Self::TerminalResizePaneUp,
        Self::TerminalResizePaneDown,
        Self::TerminalResizePaneLeft,
        Self::TerminalResizePaneRight,
        Self::TerminalSelectTab1,
        Self::TerminalSelectTab2,
        Self::TerminalSelectTab3,
        Self::TerminalSelectTab4,
        Self::TerminalSelectTab5,
        Self::TerminalSelectTab6,
        Self::TerminalSelectTab7,
        Self::TerminalSelectTab8,
        Self::TerminalSelectTab9,
        Self::ToolTmux,
        Self::ToolContainers,
        Self::ToolAgentLauncher,
        Self::ToolSystem,
        Self::ToolSftp,
        Self::ToolPorts,
        Self::ToolSnippets,
        Self::ToolLogs,
        Self::WorkspaceNewWindow,
        Self::WorkspaceQuickOpen,
        Self::WorkspaceCommandPalette,
        Self::ApplicationQuit,
    ];

    /// 将冻结的配置 action ID 映射为可安全分发的内置动作。
    ///
    /// @author kongweiguang
    pub fn from_id(id: &str) -> Option<Self> {
        match id {
            "application.quit" => Some(Self::ApplicationQuit),
            "settings.open" => Some(Self::SettingsOpen),
            "settings.keybindings" => Some(Self::SettingsKeybindings),
            "terminal.focus" => Some(Self::TerminalFocus),
            "terminal.search" => Some(Self::TerminalSearch),
            "terminal.clearScrollback" => Some(Self::TerminalClearScrollback),
            "terminal.paste" => Some(Self::TerminalPaste),
            "terminal.newTab" => Some(Self::TerminalNewTab),
            "terminal.detachTabToNewWindow" => Some(Self::TerminalDetachTabToNewWindow),
            "terminal.closeTab" => Some(Self::TerminalCloseTab),
            "terminal.closePane" => Some(Self::TerminalClosePane),
            "terminal.splitHorizontal" => Some(Self::TerminalSplitHorizontal),
            "terminal.splitVertical" => Some(Self::TerminalSplitVertical),
            "terminal.previousTab" => Some(Self::TerminalPreviousTab),
            "terminal.nextTab" => Some(Self::TerminalNextTab),
            "terminal.jumpPreviousPrompt" => Some(Self::TerminalJumpPreviousPrompt),
            "terminal.jumpNextPrompt" => Some(Self::TerminalJumpNextPrompt),
            "terminal.duplicateTab" => Some(Self::TerminalDuplicateTab),
            "terminal.copyLastCommandOutput" => Some(Self::TerminalCopyLastCommandOutput),
            "terminal.toggleCopyMode" => Some(Self::TerminalToggleCopyMode),
            "terminal.quickSelect" => Some(Self::TerminalQuickSelect),
            "terminal.toggleSessionLog" => Some(Self::TerminalToggleSessionLog),
            "terminal.toggleBroadcast" => Some(Self::TerminalToggleBroadcast),
            "terminal.zoomIn" => Some(Self::TerminalZoomIn),
            "terminal.zoomOut" => Some(Self::TerminalZoomOut),
            "terminal.zoomReset" => Some(Self::TerminalZoomReset),
            "terminal.focusPaneUp" => Some(Self::TerminalFocusPaneUp),
            "terminal.focusPaneDown" => Some(Self::TerminalFocusPaneDown),
            "terminal.focusPaneLeft" => Some(Self::TerminalFocusPaneLeft),
            "terminal.focusPaneRight" => Some(Self::TerminalFocusPaneRight),
            "terminal.togglePaneZoom" => Some(Self::TerminalTogglePaneZoom),
            "terminal.resizePaneUp" => Some(Self::TerminalResizePaneUp),
            "terminal.resizePaneDown" => Some(Self::TerminalResizePaneDown),
            "terminal.resizePaneLeft" => Some(Self::TerminalResizePaneLeft),
            "terminal.resizePaneRight" => Some(Self::TerminalResizePaneRight),
            "terminal.selectTab1" => Some(Self::TerminalSelectTab1),
            "terminal.selectTab2" => Some(Self::TerminalSelectTab2),
            "terminal.selectTab3" => Some(Self::TerminalSelectTab3),
            "terminal.selectTab4" => Some(Self::TerminalSelectTab4),
            "terminal.selectTab5" => Some(Self::TerminalSelectTab5),
            "terminal.selectTab6" => Some(Self::TerminalSelectTab6),
            "terminal.selectTab7" => Some(Self::TerminalSelectTab7),
            "terminal.selectTab8" => Some(Self::TerminalSelectTab8),
            "terminal.selectTab9" => Some(Self::TerminalSelectTab9),
            "tool.tmux" => Some(Self::ToolTmux),
            "tool.containers" => Some(Self::ToolContainers),
            "tool.agentLauncher" => Some(Self::ToolAgentLauncher),
            "tool.system" => Some(Self::ToolSystem),
            "tool.sftp" => Some(Self::ToolSftp),
            "tool.ports" => Some(Self::ToolPorts),
            "tool.snippets" => Some(Self::ToolSnippets),
            "tool.logs" => Some(Self::ToolLogs),
            "workspace.newWindow" => Some(Self::WorkspaceNewWindow),
            "workspace.quickOpen" => Some(Self::WorkspaceQuickOpen),
            "workspace.commandPalette" => Some(Self::WorkspaceCommandPalette),
            _ => None,
        }
    }

    /// 返回与 v0.3.45 配置文件一致的 action ID。
    ///
    /// @author kongweiguang
    pub const fn id(self) -> &'static str {
        match self {
            Self::ApplicationQuit => "application.quit",
            Self::SettingsOpen => "settings.open",
            Self::SettingsKeybindings => "settings.keybindings",
            Self::TerminalFocus => "terminal.focus",
            Self::TerminalSearch => "terminal.search",
            Self::TerminalClearScrollback => "terminal.clearScrollback",
            Self::TerminalPaste => "terminal.paste",
            Self::TerminalNewTab => "terminal.newTab",
            Self::TerminalDetachTabToNewWindow => "terminal.detachTabToNewWindow",
            Self::TerminalCloseTab => "terminal.closeTab",
            Self::TerminalClosePane => "terminal.closePane",
            Self::TerminalSplitHorizontal => "terminal.splitHorizontal",
            Self::TerminalSplitVertical => "terminal.splitVertical",
            Self::TerminalPreviousTab => "terminal.previousTab",
            Self::TerminalNextTab => "terminal.nextTab",
            Self::TerminalJumpPreviousPrompt => "terminal.jumpPreviousPrompt",
            Self::TerminalJumpNextPrompt => "terminal.jumpNextPrompt",
            Self::TerminalDuplicateTab => "terminal.duplicateTab",
            Self::TerminalCopyLastCommandOutput => "terminal.copyLastCommandOutput",
            Self::TerminalToggleCopyMode => "terminal.toggleCopyMode",
            Self::TerminalQuickSelect => "terminal.quickSelect",
            Self::TerminalToggleSessionLog => "terminal.toggleSessionLog",
            Self::TerminalToggleBroadcast => "terminal.toggleBroadcast",
            Self::TerminalZoomIn => "terminal.zoomIn",
            Self::TerminalZoomOut => "terminal.zoomOut",
            Self::TerminalZoomReset => "terminal.zoomReset",
            Self::TerminalFocusPaneUp => "terminal.focusPaneUp",
            Self::TerminalFocusPaneDown => "terminal.focusPaneDown",
            Self::TerminalFocusPaneLeft => "terminal.focusPaneLeft",
            Self::TerminalFocusPaneRight => "terminal.focusPaneRight",
            Self::TerminalTogglePaneZoom => "terminal.togglePaneZoom",
            Self::TerminalResizePaneUp => "terminal.resizePaneUp",
            Self::TerminalResizePaneDown => "terminal.resizePaneDown",
            Self::TerminalResizePaneLeft => "terminal.resizePaneLeft",
            Self::TerminalResizePaneRight => "terminal.resizePaneRight",
            Self::TerminalSelectTab1 => "terminal.selectTab1",
            Self::TerminalSelectTab2 => "terminal.selectTab2",
            Self::TerminalSelectTab3 => "terminal.selectTab3",
            Self::TerminalSelectTab4 => "terminal.selectTab4",
            Self::TerminalSelectTab5 => "terminal.selectTab5",
            Self::TerminalSelectTab6 => "terminal.selectTab6",
            Self::TerminalSelectTab7 => "terminal.selectTab7",
            Self::TerminalSelectTab8 => "terminal.selectTab8",
            Self::TerminalSelectTab9 => "terminal.selectTab9",
            Self::ToolTmux => "tool.tmux",
            Self::ToolContainers => "tool.containers",
            Self::ToolAgentLauncher => "tool.agentLauncher",
            Self::ToolSystem => "tool.system",
            Self::ToolSftp => "tool.sftp",
            Self::ToolPorts => "tool.ports",
            Self::ToolSnippets => "tool.snippets",
            Self::ToolLogs => "tool.logs",
            Self::WorkspaceNewWindow => "workspace.newWindow",
            Self::WorkspaceQuickOpen => "workspace.quickOpen",
            Self::WorkspaceCommandPalette => "workspace.commandPalette",
        }
    }

    /// 判定该动作在命令面板中是否必须具备打开时捕获的终端会话绑定。
    /// 命令面板的禁用态展示与 Root 动作路由共用同一定义源，避免两处名单漂移。
    ///
    /// @author kongweiguang
    pub const fn requires_terminal_binding(self) -> bool {
        matches!(
            self,
            Self::TerminalSearch
                | Self::TerminalClearScrollback
                | Self::TerminalPaste
                | Self::TerminalDetachTabToNewWindow
                | Self::TerminalJumpPreviousPrompt
                | Self::TerminalJumpNextPrompt
                | Self::TerminalDuplicateTab
                | Self::TerminalCopyLastCommandOutput
                | Self::TerminalQuickSelect
                | Self::TerminalToggleCopyMode
                | Self::TerminalToggleSessionLog
                | Self::TerminalToggleBroadcast
                | Self::TerminalTogglePaneZoom
                | Self::TerminalFocusPaneUp
                | Self::TerminalFocusPaneDown
                | Self::TerminalFocusPaneLeft
                | Self::TerminalFocusPaneRight
                | Self::TerminalResizePaneUp
                | Self::TerminalResizePaneDown
                | Self::TerminalResizePaneLeft
                | Self::TerminalResizePaneRight
        )
    }
}

/// 平台字段明确区分三类桌面，同时保留旧配置未提供 Linux 字段时的回退规则。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeybindingPlatform {
    /// Windows 专用绑定字段。
    Windows,
    /// Linux 专用绑定字段；旧条目仍回退到 Windows 字段。
    Linux,
    /// macOS 专用覆盖字段。
    Mac,
}

impl KeybindingPlatform {
    /// 根据编译目标选择有效平台字段，旧配置兼容由 `effective_binding` 集中处理。
    ///
    /// @author kongweiguang
    pub const fn current() -> Self {
        #[cfg(target_os = "windows")]
        {
            Self::Windows
        }
        #[cfg(target_os = "macos")]
        {
            Self::Mac
        }
        #[cfg(not(any(target_os = "windows", target_os = "macos")))]
        {
            Self::Linux
        }
    }

    /// 映射到 GPUI 0.3.14 的目标平台枚举，便于脱离 `App` 编译与展示跨平台快捷键。
    ///
    /// @author kongweiguang
    pub const fn operating_system(self) -> gpui_kit::OperatingSystem {
        match self {
            Self::Windows => gpui_kit::OperatingSystem::Windows,
            Self::Linux => gpui_kit::OperatingSystem::Linux,
            Self::Mac => gpui_kit::OperatingSystem::Mac,
        }
    }
}

/// 快捷键加载过程中的可见诊断类型。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeybindingDiagnosticKind {
    /// 配置包含当前应用不执行的未知 action。
    UnknownAction,
    /// GPUI parser 拒绝了配置中的按键表达式。
    InvalidBinding,
    /// 相同按键序列在重叠作用范围中重复出现。
    Conflict,
}

/// 单条配置绑定的安全诊断，不包含键盘事件正文或其它敏感数据。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeybindingDiagnostic {
    /// 诊断类别。
    pub kind: KeybindingDiagnosticKind,
    /// 配置里的 action ID，未知 ID 原样保留以便显示。
    pub action: String,
    /// 经平台选择后的绑定文本。
    pub binding: String,
    /// 冲突诊断指向的另一 action ID。
    pub conflicts_with: Option<String>,
    /// 面向设置 UI 的简短说明。
    pub message: String,
}

/// GPUI 命中的 Kerminal 动作及是否仍有更长按键序列可以匹配。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct KeybindingResolution {
    /// 当前输入应派发的动作；无匹配、文本焦点或 IME 输入时为空。
    pub action: Option<KeybindingAction>,
    /// 当前按键是有效组合序列的前缀，GPUI 仍需等待后续按键。
    pub pending: bool,
}

/// 统一 GPUI action marker；具体业务动作以不可变 typed enum 字段交给 Root 分发。
#[derive(Debug, Clone, PartialEq, gpui_kit::Action)]
#[action(name = "kerminal.shortcut", no_json, no_register)]
pub struct KerminalShortcutAction {
    /// 已通过内置 action ID 白名单解析的业务动作。
    pub action: KeybindingAction,
}

/// 一次完整解析后的 keymap；UI 可整体替换快照以实现设置热更新。
pub struct CompiledKeybindings {
    keymap: Keymap,
    diagnostics: Vec<KeybindingDiagnostic>,
}

impl CompiledKeybindings {
    /// Root 在同一解析表追加已验证的插件动作，保留统一焦点、IME 和组合键门禁。
    pub(crate) fn keymap(&self) -> &Keymap {
        &self.keymap
    }

    /// 追加动作前由窗口检查与用户绑定的冲突；不注册到抢先于终端输入的全局 keymap。
    pub(crate) fn extend_bindings(&mut self, bindings: Vec<KeyBinding>) {
        self.keymap.add_bindings(bindings);
    }

    /// 使用 GPUI parser 构造当前平台的单一绑定快照，并统一校验冲突。
    ///
    /// @author kongweiguang
    pub fn compile(preferences: &[KeybindingPreference], platform: KeybindingPlatform) -> Self {
        let mut bindings = Vec::new();
        let mut diagnostics = Vec::new();
        let mut parsed: Vec<(String, String, KeybindingScope, String)> = Vec::new();

        for preference in preferences {
            let selected = effective_binding(preference, platform);
            let Some(action) = KeybindingAction::from_id(&preference.action) else {
                diagnostics.push(KeybindingDiagnostic {
                    kind: KeybindingDiagnosticKind::UnknownAction,
                    action: preference.action.clone(),
                    binding: selected.to_owned(),
                    conflicts_with: None,
                    message: "未知快捷键动作已保留，但不会执行。".to_owned(),
                });
                continue;
            };
            if selected.trim().is_empty() {
                continue;
            }

            let normalized = normalize_legacy_binding(selected);
            let predicate =
                match KeyBindingContextPredicate::parse(context_predicate(preference.scope)) {
                    Ok(predicate) => Rc::new(predicate),
                    Err(error) => {
                        diagnostics.push(KeybindingDiagnostic {
                            kind: KeybindingDiagnosticKind::InvalidBinding,
                            action: preference.action.clone(),
                            binding: selected.to_owned(),
                            conflicts_with: None,
                            message: format!("快捷键作用范围无效：{error}"),
                        });
                        continue;
                    }
                };
            let os = platform.operating_system();
            let binding = match KeyBinding::load_with_os(
                &normalized,
                Box::new(KerminalShortcutAction { action }),
                Some(predicate),
                false,
                None,
                &DummyKeyboardMapper,
                os,
            ) {
                Ok(binding) => binding,
                Err(error) => {
                    diagnostics.push(KeybindingDiagnostic {
                        kind: KeybindingDiagnosticKind::InvalidBinding,
                        action: preference.action.clone(),
                        binding: selected.to_owned(),
                        conflicts_with: None,
                        message: format!("快捷键格式无法解析：{error}"),
                    });
                    continue;
                }
            };
            let canonical = binding
                .keystrokes()
                .iter()
                .map(|stroke| stroke.unparse(os))
                .collect::<Vec<_>>()
                .join(" ");

            for (previous_action, previous_binding, previous_scope, previous_sequence) in &parsed {
                if sequences_overlap(previous_sequence, &canonical)
                    && scopes_overlap(*previous_scope, preference.scope)
                {
                    diagnostics.push(KeybindingDiagnostic {
                        kind: KeybindingDiagnosticKind::Conflict,
                        action: preference.action.clone(),
                        binding: selected.to_owned(),
                        conflicts_with: Some(previous_action.clone()),
                        message: format!(
                            "与动作 {previous_action} 的绑定 {previous_binding} 重叠或构成组合键前缀。"
                        ),
                    });
                }
            }

            parsed.push((
                preference.action.clone(),
                selected.to_owned(),
                preference.scope,
                canonical,
            ));
            bindings.push(binding);
        }

        Self {
            keymap: Keymap::new(bindings),
            diagnostics,
        }
    }

    /// 返回当前快照的未知动作、解析失败和冲突诊断。
    pub fn diagnostics(&self) -> &[KeybindingDiagnostic] {
        &self.diagnostics
    }

    /// 返回指定动作当前的单键 GPUI 快捷键表达（未绑定或多键序列返回 `None`），
    /// 供 macOS 原生菜单栏同步真实快捷键提示与无窗口回退绑定。
    ///
    /// @author kongweiguang
    pub fn single_stroke_binding(
        &self,
        action: KeybindingAction,
        platform: KeybindingPlatform,
    ) -> Option<String> {
        let os = platform.operating_system();
        self.keymap
            .bindings_for_action(&KerminalShortcutAction { action })
            .find_map(|binding| {
                let strokes = binding.keystrokes();
                (strokes.len() == 1).then(|| strokes[0].unparse(os))
            })
    }

    /// 通过 GPUI Keymap 解析当前输入；焦点、重复和 IME 门禁优先于动作匹配。
    pub fn resolve(
        &self,
        input: &[Keystroke],
        context_stack: &[KeyContext],
        ime_composing: bool,
        text_input_focused: bool,
        repeated: bool,
    ) -> KeybindingResolution {
        if ime_composing
            || text_input_focused
            || repeated
            || context_stack
                .iter()
                .any(|context| context.contains(KeybindingContext::TextInput.as_gpui_identifier()))
            || input.iter().any(Keystroke::is_ime_in_progress)
        {
            return KeybindingResolution::default();
        }

        let (matched, pending) = self.keymap.bindings_for_input(input, context_stack);
        let action = matched.first().and_then(|binding| {
            binding
                .action()
                .as_any()
                .downcast_ref::<KerminalShortcutAction>()
                .map(|shortcut| shortcut.action)
        });

        KeybindingResolution { action, pending }
    }
}

/// 完整绑定与其前缀不能在同一作用域共存，否则较长组合永远到不了解析终态。
///
/// @author kongweiguang
fn sequences_overlap(left: &str, right: &str) -> bool {
    left == right
        || left
            .strip_prefix(right)
            .is_some_and(|suffix| suffix.starts_with(' '))
        || right
            .strip_prefix(left)
            .is_some_and(|suffix| suffix.starts_with(' '))
}

/// 保持旧 Windows/macOS 空 override 回退规则；Linux 的 Some 空串是显式关闭值。
///
/// @author kongweiguang
fn effective_binding(preference: &KeybindingPreference, platform: KeybindingPlatform) -> &str {
    let override_binding = match platform {
        KeybindingPlatform::Windows => &preference.windows_binding,
        KeybindingPlatform::Linux => {
            if let Some(linux_binding) = preference.linux_binding.as_deref() {
                return linux_binding;
            }
            &preference.windows_binding
        }
        KeybindingPlatform::Mac => &preference.mac_binding,
    };
    if override_binding.trim().is_empty() {
        &preference.binding
    } else {
        override_binding
    }
}

/// 把旧版加号分隔符与修饰键别名转换成 GPUI 格式，再交 GPUI parser 校验完整按键语法。
pub(crate) fn normalize_legacy_binding(binding: &str) -> String {
    binding
        .split_whitespace()
        .map(|stroke| {
            stroke
                .split('+')
                .map(str::trim)
                .filter(|component| !component.is_empty())
                .map(normalize_component)
                .collect::<Vec<_>>()
                .join("-")
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// 仅规范历史 modifier/key 命名差异，不自行解析 GPUI 按键或组合语法。
fn normalize_component(component: &str) -> String {
    match component.to_ascii_lowercase().as_str() {
        "control" => "ctrl".to_owned(),
        "option" => "alt".to_owned(),
        "command" | "meta" => "cmd".to_owned(),
        "windows" => "win".to_owned(),
        key if key.starts_with("arrow") => key.trim_start_matches("arrow").to_owned(),
        key if key.starts_with("digit") && key.len() == 6 => key[5..].to_owned(),
        key if key.starts_with("key") && key.len() == 4 => key[3..].to_owned(),
        key => key.to_owned(),
    }
}

/// 把旧版三种作用范围映射到有明确层级的 GPUI context predicate。
fn context_predicate(scope: KeybindingScope) -> &'static str {
    match scope {
        KeybindingScope::Global => "KerminalApp && !KerminalTextInput",
        KeybindingScope::Workspace => "(KerminalApp > KerminalWorkspace) && !KerminalTextInput",
        KeybindingScope::Terminal => {
            "(KerminalApp > KerminalWorkspace > KerminalTerminal) && !KerminalTextInput"
        }
    }
}

/// 判断两个作用域是否可能同时出现在同一 GPUI context stack。
fn scopes_overlap(left: KeybindingScope, right: KeybindingScope) -> bool {
    matches!(
        (left, right),
        (KeybindingScope::Global, _)
            | (_, KeybindingScope::Global)
            | (KeybindingScope::Workspace, KeybindingScope::Workspace)
            | (KeybindingScope::Workspace, KeybindingScope::Terminal)
            | (KeybindingScope::Terminal, KeybindingScope::Workspace)
            | (KeybindingScope::Terminal, KeybindingScope::Terminal)
    )
}

/// 计算已知内置动作在指定平台上的 GPUI 规范按键序列；空绑定、未知动作或无效语法返回 None。
///
/// @author kongweiguang
fn canonical_binding_sequence(
    preference: &KeybindingPreference,
    platform: KeybindingPlatform,
) -> Option<String> {
    let _action = KeybindingAction::from_id(&preference.action)?;
    let selected = effective_binding(preference, platform);
    if selected.trim().is_empty() {
        return None;
    }
    let normalized = normalize_legacy_binding(selected);
    let os = platform.operating_system();
    let canonical = normalized
        .split_whitespace()
        .map(|source| Keystroke::parse_with_os(source, os).map(|stroke| stroke.unparse(os)))
        .collect::<Result<Vec<_>, _>>()
        .ok()?
        .join(" ");
    Some(canonical)
}

/// 在运行期为缺失的内置动作补齐默认快捷键，不改写用户磁盘配置。
///
/// 完整保留 `configured` 中的每一条记录（包括自定义键位、未知动作与显式清空禁用为 `""` 的条目）；
/// 仅对配置中尚未出现该 action 的内置默认项，在目标平台有效键位非空且与已有生效键位（及已并入默认项）
/// 无作用域/前缀冲突时才纳入返回列表，确保用户显式配置永远优先且不引入伪冲突。
///
/// @author kongweiguang
pub(crate) fn merge_runtime_default_keybindings(
    configured: &[KeybindingPreference],
    platform: KeybindingPlatform,
) -> Vec<KeybindingPreference> {
    let mut merged = configured.to_vec();
    let existing_actions = configured
        .iter()
        .map(|preference| preference.action.as_str())
        .collect::<HashSet<_>>();
    let mut active_bindings = configured
        .iter()
        .filter_map(|preference| {
            canonical_binding_sequence(preference, platform)
                .map(|sequence| (preference.scope, sequence))
        })
        .collect::<Vec<_>>();

    for default in SettingsSnapshot::default().keybindings {
        if existing_actions.contains(default.action.as_str()) {
            continue;
        }
        let Some(canonical) = canonical_binding_sequence(&default, platform) else {
            continue;
        };
        let conflicts = active_bindings
            .iter()
            .any(|(existing_scope, existing_sequence)| {
                sequences_overlap(existing_sequence, &canonical)
                    && scopes_overlap(*existing_scope, default.scope)
            });
        if conflicts {
            continue;
        }
        active_bindings.push((default.scope, canonical));
        merged.push(default);
    }

    merged
}

/// 计算当前平台运行期真正生效的内置动作快捷键展示映射，供命令面板与菜单复用。
///
/// 严格复用 `merge_runtime_default_keybindings`、`effective_binding` 与 `canonical_binding_sequence`：
/// 仅当某内置动作首次出现、语法有效且不与先前生效绑定冲突时，才收录去空白后的可读快捷键文本；
/// 显式清空禁用或被冲突跳过的动作均不返回，确保界面显示永远与实际运行态分发一致。
///
/// @author kongweiguang
pub(crate) fn effective_runtime_shortcuts(
    configured: &[KeybindingPreference],
    platform: KeybindingPlatform,
) -> BTreeMap<KeybindingAction, String> {
    let merged = merge_runtime_default_keybindings(configured, platform);
    let mut shortcuts = BTreeMap::new();
    let mut seen_actions = HashSet::new();
    let mut active_bindings: Vec<(KeybindingScope, String)> = Vec::new();

    for preference in &merged {
        let Some(action) = KeybindingAction::from_id(&preference.action) else {
            continue;
        };
        if !seen_actions.insert(action) {
            continue;
        }
        let Some(canonical) = canonical_binding_sequence(preference, platform) else {
            continue;
        };
        let conflicts = active_bindings
            .iter()
            .any(|(existing_scope, existing_sequence)| {
                sequences_overlap(existing_sequence, &canonical)
                    && scopes_overlap(*existing_scope, preference.scope)
            });
        if conflicts {
            continue;
        }
        active_bindings.push((preference.scope, canonical));
        let display = effective_binding(preference, platform).trim().to_owned();
        if !display.is_empty() {
            shortcuts.insert(action, display);
        }
    }

    shortcuts
}

/// 查询单个内置动作在当前平台运行期真正生效的可读快捷键文本；被禁用或冲突跳过时返回 `None`。
///
/// @author kongweiguang
pub(crate) fn effective_action_shortcut(
    configured: &[KeybindingPreference],
    action: KeybindingAction,
    platform: KeybindingPlatform,
) -> Option<String> {
    effective_runtime_shortcuts(configured, platform).remove(&action)
}

#[cfg(test)]
#[path = "../tests/unit/keybindings_wp3b.rs"]
mod wp3b_tests;
