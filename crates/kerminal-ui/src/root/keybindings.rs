//! Root 快捷键上下文投影；按焦点边界复用统一 GPUI keymap resolver。
//!
//! @author kongweiguang

use std::{
    collections::HashMap,
    time::{Duration, Instant},
};

use gpui_kit::{KeyContext, Keystroke};
use kerminal_application::preferences::KeybindingPreference;

use super::plugin_commands::{
    PluginCommand, PluginCommandAction, PluginCommandId, PluginShortcutIssue,
};
use crate::keybindings::{
    CompiledKeybindings, KeybindingAction, KeybindingContext, KeybindingPlatform,
};

const KEY_SEQUENCE_TIMEOUT: Duration = Duration::from_millis(1_000);

/// Root 当前焦点的快捷键作用范围；编辑器和弹层由自己的控件处理按键。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum KeybindingFocusScope {
    /// 应用级面板或导航焦点。
    App,
    /// 工作区焦点，可执行工作区级快捷键。
    Workspace,
    /// 终端画布焦点，可执行终端及上层快捷键。
    Terminal,
    /// RDP 已捕获输入时，所有按键均交给远端处理。
    #[allow(dead_code)] // Stage 3B 接入远端画布焦点后构造。
    RdpCaptured,
    /// 原生编辑器焦点，避免应用快捷键截获编辑和输入法按键。
    Editor,
    /// 编辑器内仅解析退出和打开设置动作，其他全局动作不进入该作用域。
    EditorGlobal,
    /// 模态弹层焦点，完全交由弹层自身的键位语义处理。
    Modal,
}

/// 一次 Root 快捷键解析结果；只有 Action 和 Pending 会拦截当前按键。
#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) enum KeybindingDispatch {
    /// 当前按键不属于快捷键，必须继续交给终端或焦点控件。
    Unhandled,
    /// 当前按键是有效 chord 前缀，或已消费按键的重复事件。
    Pending,
    /// 找到已知的业务动作，由 Root 调用对应的原生用例入口。
    Action(KeybindingAction),
    /// 插件动作仍由 Root 捕获触发时的目标，不在 keymap 中保存可变工作区状态。
    Plugin(PluginCommandId),
}

/// 保存当前设置编译出的不可变 keymap 与短暂 chord 前缀。
pub(super) struct RootKeybindingRuntime {
    compiled: CompiledKeybindings,
    editor_global_runtime: Option<Box<RootKeybindingRuntime>>,
    pending_strokes: Vec<Keystroke>,
    pending_scope: Option<KeybindingFocusScope>,
    pending_since: Option<Instant>,
    terminal_shortcut_keys: HashMap<String, TerminalShortcutKind>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum TerminalShortcutKind {
    SingleAction,
    ViewportScroll,
}

impl Default for RootKeybindingRuntime {
    /// 启动时先安装空 keymap，等待 PreferencesService 的首份快照后再启用用户绑定。
    ///
    /// @author kongweiguang
    fn default() -> Self {
        Self {
            compiled: CompiledKeybindings::compile(&[], KeybindingPlatform::current()),
            editor_global_runtime: None,
            pending_strokes: Vec::new(),
            pending_scope: None,
            pending_since: None,
            terminal_shortcut_keys: HashMap::new(),
        }
    }
}

impl RootKeybindingRuntime {
    /// 与当前内置绑定一起检查冲突，再安装到同一表；文本编辑专用表始终不接收插件动作。
    pub(super) fn install_plugin_commands(
        &mut self,
        commands: &[PluginCommand],
    ) -> Vec<PluginShortcutIssue> {
        let reserved = self
            .compiled
            .keymap()
            .bindings()
            .cloned()
            .collect::<Vec<_>>();
        let (bindings, issues) =
            super::plugin_commands::plugin_shortcut_bindings(commands, &reserved);
        self.compiled.extend_bindings(bindings);
        self.clear_pending();
        issues
    }

    /// 同一 GPUI keymap 已应用 context predicate；此处只提取插件身份，调用方共享既有输入门禁。
    fn plugin_command_for_sequence(
        &self,
        sequence: &[Keystroke],
        contexts: &[KeyContext],
    ) -> Option<PluginCommandId> {
        let (matched, _) = self
            .compiled
            .keymap()
            .bindings_for_input(sequence, contexts);
        matched
            .first()?
            .action()
            .as_any()
            .downcast_ref::<PluginCommandAction>()
            .map(|action| action.id.clone())
    }

    /// Settings 变化时整体替换解析快照，并为文本编辑焦点单独编译最小全局动作白名单。
    ///
    /// @author kongweiguang
    pub(super) fn update(&mut self, preferences: &[KeybindingPreference]) {
        self.clear_terminal_shortcut_keys();
        self.compiled = CompiledKeybindings::compile(preferences, KeybindingPlatform::current());
        let editor_preferences = preferences
            .iter()
            .filter(|preference| {
                [
                    KeybindingAction::ApplicationQuit,
                    KeybindingAction::SettingsOpen,
                ]
                .iter()
                .any(|action| preference.action == action.id())
            })
            .cloned()
            .collect::<Vec<_>>();
        let editor_global_runtime = Self {
            compiled: CompiledKeybindings::compile(
                &editor_preferences,
                KeybindingPlatform::current(),
            ),
            ..Self::default()
        };
        self.editor_global_runtime = Some(Box::new(editor_global_runtime));
        self.clear_pending();
    }

    /// 用 GPUI keymap 解析焦点明确的按键；IME 组合状态始终由真实预编辑状态门禁处理。
    /// Tab/Enter 的原生事件没有可打印字符，交由 GPUI 的非打印键分类处理，不伪造文本标记。
    /// @author kongweiguang
    pub(super) fn dispatch(
        &mut self,
        keystroke: &Keystroke,
        scope: KeybindingFocusScope,
        ime_composing: bool,
        text_input_focused: bool,
        repeated: bool,
    ) -> KeybindingDispatch {
        let Some(contexts) = context_stack(scope) else {
            self.clear_pending();
            return KeybindingDispatch::Unhandled;
        };
        if ime_composing
            || text_input_focused
            || repeated
            || keystroke.is_ime_in_progress()
            || is_plain_text_stroke(keystroke)
        {
            self.clear_pending();
            return KeybindingDispatch::Unhandled;
        }

        let now = Instant::now();
        let sequence_expired = self
            .pending_since
            .is_some_and(|started| now.duration_since(started) > KEY_SEQUENCE_TIMEOUT);
        if sequence_expired || self.pending_scope.is_some_and(|pending| pending != scope) {
            self.clear_pending();
        }

        let mut sequence = self.pending_strokes.clone();
        sequence.push(keystroke.clone());
        let resolution = self.compiled.resolve(
            &sequence,
            &contexts,
            ime_composing,
            text_input_focused,
            repeated,
        );
        if let Some(action) = resolution.action {
            self.clear_pending();
            return KeybindingDispatch::Action(action);
        }
        if let Some(id) = self.plugin_command_for_sequence(&sequence, &contexts) {
            self.clear_pending();
            return KeybindingDispatch::Plugin(id);
        }
        if resolution.pending {
            self.pending_strokes = sequence;
            self.pending_scope = Some(scope);
            self.pending_since = Some(now);
            return KeybindingDispatch::Pending;
        }

        // 上一 stroke 已作为 chord 前缀被消费；失败的当前 stroke 仍可独立匹配或进入终端。
        if !self.pending_strokes.is_empty() {
            self.clear_pending();
            let resolution = self.compiled.resolve(
                std::slice::from_ref(keystroke),
                &contexts,
                ime_composing,
                text_input_focused,
                repeated,
            );
            if let Some(action) = resolution.action {
                return KeybindingDispatch::Action(action);
            }
            if let Some(id) =
                self.plugin_command_for_sequence(std::slice::from_ref(keystroke), &contexts)
            {
                return KeybindingDispatch::Plugin(id);
            }
            if resolution.pending {
                self.pending_strokes.push(keystroke.clone());
                self.pending_scope = Some(scope);
                self.pending_since = Some(now);
                return KeybindingDispatch::Pending;
            }
        } else {
            self.clear_pending();
        }
        KeybindingDispatch::Unhandled
    }

    /// 在文本编辑焦点中只解析允许的两个全局动作，并沿用统一 chord、IME、字符输入和重复键门禁。
    ///
    /// @author kongweiguang
    pub(super) fn dispatch_editor_shortcut(
        &mut self,
        keystroke: &Keystroke,
        ime_composing: bool,
        prefer_character_input: bool,
        repeated: bool,
    ) -> KeybindingDispatch {
        let Some(runtime) = self.editor_global_runtime.as_mut() else {
            return KeybindingDispatch::Unhandled;
        };
        if prefer_character_input {
            runtime.clear_pending();
            return KeybindingDispatch::Unhandled;
        }
        runtime.dispatch(
            keystroke,
            KeybindingFocusScope::EditorGlobal,
            ime_composing,
            false,
            repeated,
        )
    }

    /// 焦点或设置上下文改变时清除两份解析器的 chord，避免跨焦点拼接按键。
    ///
    /// @author kongweiguang
    pub(super) fn clear_pending(&mut self) {
        self.pending_strokes.clear();
        self.pending_scope = None;
        self.pending_since = None;
        if let Some(editor_global_runtime) = self.editor_global_runtime.as_mut() {
            editor_global_runtime.clear_pending();
        }
    }

    /// 仅记录已经被终端快捷键真正消费的物理主键，重复事件不能再次执行动作或泄漏到 PTY。
    ///
    /// @author kongweiguang
    pub(super) fn remember_terminal_shortcut_key(&mut self, keystroke: &Keystroke) {
        if !keystroke.key.is_empty() {
            self.terminal_shortcut_keys.insert(
                keystroke.key.to_ascii_lowercase(),
                TerminalShortcutKind::SingleAction,
            );
        }
    }

    /// 单独保留滚动归属，避免已改绑的 Shift+PageUp 长按后又执行默认滚动动作。
    ///
    /// @author kongweiguang
    pub(super) fn remember_terminal_scroll_key(&mut self, keystroke: &Keystroke) {
        self.terminal_shortcut_keys.insert(
            keystroke.key.to_ascii_lowercase(),
            TerminalShortcutKind::ViewportScroll,
        );
    }

    /// 只有按下时确实归属视口的键才允许在重复时继续滚动。
    ///
    /// @author kongweiguang
    pub(super) fn is_terminal_scroll_key(&self, keystroke: &Keystroke) -> bool {
        self.terminal_shortcut_keys
            .get(&keystroke.key.to_ascii_lowercase())
            == Some(&TerminalShortcutKind::ViewportScroll)
    }

    /// 比较物理主键而非修饰键快照，处理用户先松开 Ctrl/Shift 后主键仍在重复的情况。
    ///
    /// @author kongweiguang
    pub(super) fn is_terminal_shortcut_repeat(&self, keystroke: &Keystroke) -> bool {
        self.terminal_shortcut_keys
            .contains_key(&keystroke.key.to_ascii_lowercase())
    }

    /// keyup 清除对应身份并告诉调用方吞掉该释放事件，避免 Kitty 接收没有 press 的 release。
    ///
    /// @author kongweiguang
    pub(super) fn release_terminal_shortcut_key(&mut self, keystroke: &Keystroke) -> bool {
        self.terminal_shortcut_keys
            .remove(&keystroke.key.to_ascii_lowercase())
            .is_some()
    }

    /// 焦点、输入法与配置变化后不能把旧 pane 的按键身份用于新目标。
    ///
    /// @author kongweiguang
    pub(super) fn clear_terminal_shortcut_keys(&mut self) {
        self.terminal_shortcut_keys.clear();
    }

    /// 读取指定动作在当前平台的单键 GPUI 快捷键表达，供 macOS 原生菜单栏同步绑定。
    ///
    /// @author kongweiguang
    pub(super) fn single_stroke_binding(&self, action: KeybindingAction) -> Option<String> {
        self.compiled
            .single_stroke_binding(action, KeybindingPlatform::current())
    }
}

/// 纯 Shift 仍会产生文本，因此不能让单字符快捷键截获大小写输入或启动不可见 chord。
fn is_plain_text_stroke(keystroke: &Keystroke) -> bool {
    let modifiers = &keystroke.modifiers;
    !modifiers.control
        && !modifiers.alt
        && !modifiers.platform
        && !modifiers.function
        && keystroke.key.chars().count() == 1
}

/// 将 Root 识别出的焦点映射为与已编译快捷键 predicate 一致的 GPUI context stack。
///
/// `None` 表示当前按键必须留给模态控件或已捕获输入的远端桌面；编辑器则保留上下文供观察，同时以
/// `KerminalTextInput` 明确屏蔽 Kerminal 全局快捷键。实际 IME、重复按键与 Keystroke
/// 解析仍由 `CompiledKeybindings::resolve` 统一判断，避免出现第二套解析规则。
///
/// @author kongweiguang
pub(super) fn context_stack(scope: KeybindingFocusScope) -> Option<Vec<KeyContext>> {
    let os = KeybindingPlatform::current().operating_system();
    let mut app = KeyContext::new_with_defaults(os);
    app.add(KeybindingContext::App.as_gpui_identifier());

    match scope {
        KeybindingFocusScope::App => Some(vec![app]),
        KeybindingFocusScope::Workspace => {
            let mut workspace = KeyContext::new_with_defaults(os);
            workspace.add(KeybindingContext::Workspace.as_gpui_identifier());
            Some(vec![app, workspace])
        }
        KeybindingFocusScope::Terminal => {
            let mut workspace = KeyContext::new_with_defaults(os);
            workspace.add(KeybindingContext::Workspace.as_gpui_identifier());
            let mut terminal = KeyContext::new_with_defaults(os);
            terminal.add(KeybindingContext::Terminal.as_gpui_identifier());
            Some(vec![app, workspace, terminal])
        }
        KeybindingFocusScope::Editor => {
            let mut workspace = KeyContext::new_with_defaults(os);
            workspace.add(KeybindingContext::Workspace.as_gpui_identifier());
            let mut editor = KeyContext::new_with_defaults(os);
            editor.add(KeybindingContext::TextInput.as_gpui_identifier());
            Some(vec![app, workspace, editor])
        }
        KeybindingFocusScope::EditorGlobal => Some(vec![app]),
        KeybindingFocusScope::Modal | KeybindingFocusScope::RdpCaptured => None,
    }
}

#[cfg(test)]
#[path = "../../tests/unit/root_keybindings.rs"]
mod tests;
