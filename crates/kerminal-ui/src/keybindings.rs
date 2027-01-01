//! Compile the persistent shortcut keys into a GPUI keymap, and provide a hot-replaceable typed dispatch snapshot.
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

/// In the GPUI view tree, there are context markers that need to be recognized by shortcut keys.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeybindingContext {
    /// The application root context is used to store global shortcuts.
    App,
    /// The workspace context, which holds the terminal tab and layout shortcuts.
    Workspace,
    /// Terminal context, carrying the current terminal or split pane shortcuts.
    Terminal,
    /// Editable text control context; used to block application shortcuts.
    TextInput,
}

impl KeybindingContext {
    /// Returns the stable identifier used by the GPUI context predicate.
    pub const fn as_gpui_identifier(self) -> &'static str {
        match self {
            Self::App => "KerminalApp",
            Self::Workspace => "KerminalWorkspace",
            Self::Terminal => "KerminalTerminal",
            Self::TextInput => "KerminalTextInput",
        }
    }
}

/// Kerminal currently supports the following built-in shortcut actions. For actions that are not known, they are simply kept in the configuration file of the DTO, thereby facilitating diagnostic purposes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum KeybindingAction {
    /// Open the settings panel.
    SettingsOpen,
    /// Open the shortcut key settings page.
    SettingsKeybindings,
    /// Focus on the terminal workspace.
    TerminalFocus,
    /// Search for the visible output and scrollback messages from the current terminal.
    TerminalSearch,
    /// Clear the current terminal’s screen and history buffer.
    TerminalClearScrollback,
    /// Input the system clipboard text through the paste channel of the fixed terminal session.
    TerminalPaste,
    /// Create a new terminal tab.
    TerminalNewTab,
    /// Transfer the current terminal’s tab to another window.
    TerminalDetachTabToNewWindow,
    /// Close the current terminal tab.
    TerminalCloseTab,
    /// Close the current terminal pane.
    TerminalClosePane,
    /// Create a split pane on the left and right sides.
    TerminalSplitHorizontal,
    /// Create a split pane with separate sections above and below.
    TerminalSplitVertical,
    /// Switch to a valid tab in the workspace, while retaining the existing configuration action IDs.
    TerminalPreviousTab,
    /// Switch to the next available tab in the workspace, while retaining the existing configuration action IDs.
    TerminalNextTab,
    /// Jump to the prompt of the previous shell in the same terminal.
    TerminalJumpPreviousPrompt,
    /// Jump to the next shell prompt on the same terminal.
    TerminalJumpNextPrompt,
    /// Use the current connection target to create a separate terminal label.
    TerminalDuplicateTab,
    /// Copy the output of the most recent complete command.
    TerminalCopyLastCommandOutput,
    /// Switches the current terminal to Vi copy mode.
    TerminalToggleCopyMode,
    /// Select the desired entity from the visible terminal text and copy it.
    TerminalQuickSelect,
    /// Query and switch between the text of the current terminal, or play back recorded content.
    TerminalToggleSessionLog,
    /// Switch to the synchronized input of the selected split pane in the current tab.
    TerminalToggleBroadcast,
    /// The font size of the terminal has been temporarily adjusted, but the settings of the file remain unchanged.
    TerminalZoomIn,
    /// Please reduce the font size of the terminal temporarily.
    TerminalZoomOut,
    /// Restored the terminal font size to its default value.
    TerminalZoomReset,
    /// Focus on the upper split pane.
    TerminalFocusPaneUp,
    /// Focus on the split pane below.
    TerminalFocusPaneDown,
    /// Focus on the left split pane.
    TerminalFocusPaneLeft,
    /// Focus on the right split pane.
    TerminalFocusPaneRight,
    /// Temporarily zoom in or restore the current split pane.
    TerminalTogglePaneZoom,
    /// Adjust the split pane upwards.
    TerminalResizePaneUp,
    /// Adjust the split pane downward.
    TerminalResizePaneDown,
    /// Adjust the split pane to the left.
    TerminalResizePaneLeft,
    /// Adjust the split pane to the right.
    TerminalResizePaneRight,
    /// Select the first tag.
    TerminalSelectTab1,
    /// Select the second tag.
    TerminalSelectTab2,
    /// Select the 3rd tag.
    TerminalSelectTab3,
    /// Select the 4th tag.
    TerminalSelectTab4,
    /// Select the 5th tag.
    TerminalSelectTab5,
    /// Select the 6th tag.
    TerminalSelectTab6,
    /// Select the 7th tag.
    TerminalSelectTab7,
    /// Select the 8th tag.
    TerminalSelectTab8,
    /// Select the 9th tag.
    TerminalSelectTab9,
    /// Open tmux.
    ToolTmux,
    /// Open the container.
    ToolContainers,
    /// Open the Agent Launcher.
    ToolAgentLauncher,
    /// Open the System Information tool.
    ToolSystem,
    /// Open the SFTP tool.
    ToolSftp,
    /// Open the port forwarding tool.
    ToolPorts,
    /// Open the Script Fragment tool.
    ToolSnippets,
    /// Open the log analysis tool.
    ToolLogs,
    /// Create a new window for independent operation.
    WorkspaceNewWindow,
    /// Find tags, files, hosts, and commands based on the current workspace status.
    WorkspaceQuickOpen,
    /// The built-in action panel that allows for search operations is now available.
    WorkspaceCommandPalette,
    /// Exits the application after requesting to close the gate through the Root.
    ApplicationQuit,
}

impl KeybindingAction {
    /// Returns the complete set of actions actually distributed by Root. This set of actions can be reused in the command panel, without the need to maintain a separate second directory for actions.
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

    /// Map the frozen configuration action IDs to secure, deployable built-in actions.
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

    /// Returns the action ID that matches the configuration file used in v0.3.45.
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

    /// Determine whether this action requires the binding of the terminal session captured during
    /// opening in the command panel. The disabled state of the command panel shares the same
    /// definition source as the Root action routing, to avoid discrepancies in the lists at both
    /// places.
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

/// The platform fields clearly distinguish between three types of desktops. At the same time, the fallback rules for cases where the old configuration does not include a Linux field are still retained.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeybindingPlatform {
    /// A field dedicated to binding with Windows systems.
    Windows,
    /// It is a field specifically for Linux; old entries will still be set to the Windows field.
    Linux,
    /// Coverage fields specific to macOS.
    Mac,
}

impl KeybindingPlatform {
    /// Select the appropriate platform based on the compilation targets. Old configurations can still be handled by `effective_binding`.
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

    /// The mapping to the target platform for GPUI 0.3.14 is listed here, allowing for the compilation and use of cross-platform shortcuts without relying on `App`.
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

/// Diagnostic types that are visible during the shortcut key loading process.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeybindingDiagnosticKind {
    /// The configuration includes actions that are not performed by the current application.
    UnknownAction,
    /// The GPUI parser has rejected the key expressions specified in the configuration.
    InvalidBinding,
    /// The same key sequence appears repeatedly within the overlapping range.
    Conflict,
}

/// The security diagnostics associated with a single configuration item do not include any text related to keyboard events or other sensitive data.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeybindingDiagnostic {
    /// Diagnosis category.
    pub kind: KeybindingDiagnosticKind,
    /// In the configuration, the action ID should be entered. If the ID is unknown, leave it as it is for display purposes.
    pub action: String,
    /// The text that is selected for binding through the platform.
    pub binding: String,
    /// The second action ID indicated by the conflict diagnosis.
    pub conflicts_with: Option<String>,
    /// A brief description of the settings interface.
    pub message: String,
}

/// Whether there are any additional key sequences that can be used to match the Kerminal action targeted by GPUI.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct KeybindingResolution {
    /// The action to be performed currently. This field is empty when there is no matching result, the text field is not focused, or the IME is not in use.
    pub action: Option<KeybindingAction>,
    /// The current key represents a prefix of the valid key combination sequence. GPUI still needs to wait for the next key input.
    pub pending: bool,
}

/// The GPUI action markers have been unified. Specific business actions are handled by immutable typed enum fields, which are distributed to the Root component.
#[derive(Debug, Clone, PartialEq, gpui_kit::Action)]
#[action(name = "kerminal.shortcut", no_json, no_register)]
pub struct KerminalShortcutAction {
    /// Business actions that have passed the analysis of the built-in action ID in the allowlist.
    pub action: KeybindingAction,
}

/// A complete keymap after parsing; the UI can be completely replaced with a snapshot to enable hot updating.
pub struct CompiledKeybindings {
    keymap: Keymap,
    diagnostics: Vec<KeybindingDiagnostic>,
}

impl CompiledKeybindings {
    /// Root adds the verified plugin actions to the same parsing table, maintaining unified focus, IME, and combination key settings for the gate.
    pub(crate) fn keymap(&self) -> &Keymap {
        &self.keymap
    }

    /// Before performing any additional actions, the system will check for conflicts with keys already bound to users. Additionally, global key mappings entered prior to terminal input will not be registered.
    pub(crate) fn extend_bindings(&mut self, bindings: Vec<KeyBinding>) {
        self.keymap.add_bindings(bindings);
    }

    /// Use the GPUI parser to create a single binding snapshot for the current platform, and perform unified verification to identify any conflicts.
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

    /// Return diagnostic information on unknown actions, parsing failures, and conflicts in the current snapshot.
    pub fn diagnostics(&self) -> &[KeybindingDiagnostic] {
        &self.diagnostics
    }

    /// Returns the current single-key GPUI shortcut expression for the specified action (return
    /// `None` if not bound or multiple-key sequences are used). This value is used to synchronize
    /// real shortcut prompts with the fallback behavior in macOS native menu bars.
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

    /// Parse the current input through GPUI Keymap; focus, repetition, and IME gate take precedence over action matching.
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

/// A fully bound prefix cannot coexist with a prefix that has a different scope. Otherwise, the longer combination will always result in an undefined final state.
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

/// Keep the old Windows/macOS empty override rules; the empty string in Linux's "Some" is an explicit off-value.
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

/// Convert the old version of the add-signature delimiter and modifier key aliases to the GPUI format, then have the GPUI parser verify the syntax of all keys.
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

/// It only deals with standardizing the naming conventions of modifiers/keys, without attempting to parse the syntax of GPUI buttons or combinations itself.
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

/// Map the three old versions of these functions to GPUI context predicates with clear hierarchical structures.
fn context_predicate(scope: KeybindingScope) -> &'static str {
    match scope {
        KeybindingScope::Global => "KerminalApp && !KerminalTextInput",
        KeybindingScope::Workspace => "(KerminalApp > KerminalWorkspace) && !KerminalTextInput",
        KeybindingScope::Terminal => {
            "(KerminalApp > KerminalWorkspace > KerminalTerminal) && !KerminalTextInput"
        }
    }
}

/// Determine whether two scopes can exist in the same GPUI context stack at the same time.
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

/// Calculates the GPUI specification key sequences for known actions on the specified platform. Returns None for empty bindings, unknown actions, or invalid syntax.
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

/// For built-in actions that are not available during the runtime period, default shortcut keys will be used as a workaround. There is no need to modify the user’s disk configuration.
///
/// All records in `configured` are retained intact, including custom keys, unknown actions, and
/// those explicitly cleared and marked as disabled in `""`. Only those default settings that do not
/// contain the specified action on the target platform will be included in the return list,
/// provided that the effective keys on the target platform are not empty, and there is no conflict
/// with any existing effective keys or default settings. This ensures that user-defined
/// configurations always take precedence, preventing any potential conflicts.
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

/// It calculates the actual effective shortcut keys for various built-in actions during the current platform’s operation, allowing for reuse in both the command panel and menu structures.
///
/// The shortcuts `merge_runtime_default_keybindings`, `effective_binding`, and
/// `canonical_binding_sequence` are strictly reused only when they are used for the first time,
/// their syntax is valid, and they do not conflict with any previously activated shortcuts. Any
/// actions that are disabled or skipped due to conflicts will not be included in the list of
/// available shortcuts. This ensures that the interface display always matches the actual behavior
/// during execution.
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

/// Queries the actual effective shortcut keys for each built-in action on the current platform. Returns `None` if the action is disabled or causes conflicts during execution.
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
