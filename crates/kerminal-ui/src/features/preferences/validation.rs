//! The `typed` preference allows for immediate form validation of snapshots. It does not parse TOML or access the persistent port.
//!
//! @author kongweiguang

use std::collections::BTreeMap;

use gpui_kit::Keystroke;

use crate::keybindings::{
    CompiledKeybindings, KeybindingAction, KeybindingDiagnosticKind,
    KeybindingPlatform as RuntimeKeybindingPlatform,
};
use kerminal_application::preferences::{
    KeybindingPreference, KeybindingScope, ProfileDraft, SettingsSnapshot,
};

/// Shortcut keys for platform options; in Linux, the “Windows/Linux” field from the previous configuration is reused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyboardPlatform {
    /// Windows uses both a primary binding and an optional backup binding.
    Windows,
    /// In Linux, read the linux_binding independently, and use the fallback value for old entries.
    Linux,
    /// MacOS uses mac_binding.
    Mac,
}

/// preference verification questions that can be displayed next to the controls.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SettingsIssue {
    /// The issue category allows for the selection of fields related to the user interface, as well as determining the appropriate tone of communication.
    pub kind: SettingsIssueKind,
    /// Indicates the involved action; remains empty if there are any field errors.
    pub actions: Vec<String>,
    /// A brief explanation for the current interface language.
    pub message: String,
}

impl SettingsIssue {
    /// The combination of unknown actions and those that are prioritized for execution within the terminal only provides compatibility hints. It cannot be used to prevent the saving of other settings.
    ///
    /// @author kongweiguang
    pub const fn blocks_save(&self) -> bool {
        !matches!(
            self.kind,
            SettingsIssueKind::UnknownKeybindingAction
                | SettingsIssueKind::TerminalReservedKeybinding
        )
    }
}

/// Only those semantic classifications that need to be corrected by the user will be retained. Any errors related to the storage system will not be included in the form data.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SettingsIssueKind {
    /// The font name is empty or exceeds the limit of the current file contract.
    InvalidFontFamily,
    /// The font size is not within the allowed range.
    InvalidFontSize,
    /// The path of the background image exceeds the limitations set by the contract.
    InvalidBackgroundPath,
    /// The transparency of the background material exceeds the allowable range.
    InvalidWindowOpacity,
    /// The terminal row height is not within the allowed range.
    InvalidLineHeight,
    /// The scrollback operation exceeded the maximum memory limit during execution.
    InvalidScrollback,
    /// The shortcut syntax cannot represent combinations of single keys and modifier keys.
    InvalidKeybinding,
    /// On this platform, two actions that can be activated simultaneously occupy the same combination.
    KeybindingCollision,
    /// The current version does not execute this action, but the original configuration is retained to ensure compatibility with future versions.
    UnknownKeybindingAction,
    /// The combination of terminal scopes has been copied/interrupted, and priority consumption is currently suspended. Other interfaces may still trigger events, so only notifications will be displayed.
    TerminalReservedKeybinding,
    /// Both configurations use the same action ID, resulting in ambiguous mappings during saving.
    DuplicateAction,
    /// The keyword field violates the constraints regarding length, uniqueness, or theme color requirements.
    InvalidKeywordRule,
}

/// Profile verification issues; it’s necessary to keep the form field positioning separate from any errors in application layer configurations.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProfileIssue {
    /// The problem type allows the UI to move the focus to the corresponding field.
    pub kind: ProfileIssueKind,
    /// A brief explanation for the current interface language.
    pub message: String,
}

/// The minimum structural constraints that must be met for the profile to be valid.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProfileIssueKind {
    /// The profile name cannot be empty, and must not be too long.
    InvalidName,
    /// The shell value cannot be empty or too long.
    InvalidShell,
    /// The parameters, working directory, or environment variables contain invalid inputs.
    InvalidProcessValue,
    /// The number of environment variables or the length of fields exceeds the constraints defined in the use cases.
    InvalidEnvironmentSize,
}

/// The "Draft" page allows for immediate saving of the entire application snapshot. Fields that were not displayed during the process will be saved exactly as they were in the original CAS file.
pub type SettingsDraft = SettingsSnapshot;

/// The shortcut keys allow direct editing of the projection data. The action metadata and extended fields remain unchanged during the editing process.
pub type KeybindingDraft = KeybindingPreference;

/// Take the currently effective binding of a certain platform; if it is not set in Linux, maintain the semantic consistency with the old version of Windows fields.
///
/// @author kongweiguang
pub(super) fn binding_for_platform(
    binding: &KeybindingPreference,
    platform: KeyboardPlatform,
) -> String {
    match platform {
        KeyboardPlatform::Windows => effective_binding(&binding.windows_binding, &binding.binding),
        KeyboardPlatform::Mac => effective_binding(&binding.mac_binding, &binding.binding),
        KeyboardPlatform::Linux => binding
            .linux_binding
            .clone()
            .unwrap_or_else(|| effective_binding(&binding.windows_binding, &binding.binding)),
    }
}

/// When the platform field is empty, only the general fields will be returned; an explicit empty string still indicates that the platform is disabled.
///
/// @author kongweiguang
pub(super) fn effective_binding(platform: &str, fallback: &str) -> String {
    if platform.trim().is_empty() {
        fallback.to_owned()
    } else {
        platform.to_owned()
    }
}

/// The restore button only compares the persistent fields of the same platform. In Linux, the default value is “follow”, and this should not be considered a custom setting.
///
/// @author kongweiguang
pub(super) fn binding_is_customized(
    binding: &KeybindingPreference,
    default: &KeybindingPreference,
    platform: KeyboardPlatform,
) -> bool {
    match platform {
        KeyboardPlatform::Windows => {
            effective_binding(&binding.windows_binding, &binding.binding)
                != effective_binding(&default.windows_binding, &default.binding)
        }
        KeyboardPlatform::Mac => {
            effective_binding(&binding.mac_binding, &binding.binding)
                != effective_binding(&default.mac_binding, &default.binding)
        }
        KeyboardPlatform::Linux => binding.linux_binding != default.linux_binding,
    }
}

/// The reasons for rejecting combined keys during recording and saving are indicated separately. This allows us to distinguish between cases where a key is “never executable” and those where it is only consumed prematurely by the terminal.
///
/// @author kongweiguang
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::features::preferences) enum ShortcutProblem {
    /// Only modifiers are available; there is no actual primary key.
    ModifierOnly,
    /// Any terminal replication or interruption will affect the combination before it can be configured in the keymap.
    TerminalReserved,
    /// Pure character inputs, or those involving Shift characters, will be prioritized for processing during text input.
    PlainCharacter,
}

impl ShortcutProblem {
    /// The recording controls and saving validation should use the same text, to avoid having the same rules described in two different ways.
    ///
    /// @author kongweiguang
    pub(in crate::features::preferences) fn message(self) -> String {
        match self {
            Self::ModifierOnly => {
                validation_text("请在修饰键后添加按键。", "Add a key after the modifiers.")
            }
            Self::TerminalReserved => validation_text(
                "此按键已由终端复制或中断使用。",
                "This key is reserved for terminal copy or interrupt.",
            ),
            Self::PlainCharacter => validation_text(
                "字符按键需要搭配 Ctrl、Alt 或系统键。",
                "Use Ctrl, Alt, or the system key with a character.",
            ),
        }
    }

    /// Actions within the terminal scope cannot be triggered within the terminal itself; they need to be corrected. Other scopes can still be executed on non-terminal interfaces, with only notifications provided.
    ///
    /// @author kongweiguang
    pub(in crate::features::preferences) fn blocks_save(self, scope: KeybindingScope) -> bool {
        match self {
            Self::TerminalReserved => scope == KeybindingScope::Terminal,
            Self::ModifierOnly | Self::PlainCharacter => true,
        }
    }
}

/// Purely decorative keys cannot serve as executable keys and therefore cannot be used for binding purposes. They retain their original state during recording, waiting to be activated at a later time.
///
/// @author kongweiguang
fn is_modifier_key(key: &str) -> bool {
    matches!(
        key,
        "ctrl"
            | "control"
            | "shift"
            | "alt"
            | "cmd"
            | "win"
            | "super"
            | "fn"
            | "platform"
            | "function"
    )
}

/// During both the preview and recording stages, using Tab/Shift+Tab can help keep the focus system intact, preventing the recording tool from capturing any keyboard inputs.
///
/// @author kongweiguang
pub(in crate::features::preferences) fn is_focus_navigation_stroke(stroke: &Keystroke) -> bool {
    let modifiers = stroke.modifiers;
    stroke.key.eq_ignore_ascii_case("tab")
        && !modifiers.control
        && !modifiers.alt
        && !modifiers.platform
        && !modifiers.function
}

/// In the running state, only pure characters and Shift characters are available for text input. Therefore, bindings that cannot be executed are not accepted.
///
/// @author kongweiguang
fn is_plain_character_stroke(stroke: &Keystroke) -> bool {
    let modifiers = stroke.modifiers;
    !modifiers.control
        && !modifiers.alt
        && !modifiers.platform
        && !modifiers.function
        && stroke.key.chars().count() == 1
}

/// Copying and interrupting operations are performed before the terminal keymap process. Any
/// bindings that are actually unreachable by the target platform during recording will be rejected.
/// Ctrl+Insert is just the default copying gesture when no configuration has been set. If the
/// configuration includes such actions, then the user’s actions will be executed first, and thus
/// this gesture is no longer used.
///
/// @author kongweiguang
fn is_terminal_reserved_stroke(stroke: &Keystroke, platform: RuntimeKeybindingPlatform) -> bool {
    use RuntimeKeybindingPlatform::Mac;
    let modifiers = stroke.modifiers;
    if modifiers.alt || modifiers.function {
        return false;
    }
    let key = stroke.key.to_ascii_lowercase();
    key == "c"
        && ((modifiers.control && !modifiers.platform)
            || (platform == Mac && modifiers.platform && !modifiers.control && !modifiers.shift))
}

/// The reasons for single-key presses are stored in only one record. These records are reused for recording, restoring defaults, and verifying data integrity.
///
/// @author kongweiguang
pub(in crate::features::preferences) fn shortcut_stroke_problem(
    stroke: &Keystroke,
    platform: RuntimeKeybindingPlatform,
) -> Option<ShortcutProblem> {
    if is_modifier_key(&stroke.key.to_ascii_lowercase()) {
        return Some(ShortcutProblem::ModifierOnly);
    }
    if is_terminal_reserved_stroke(stroke, platform) {
        return Some(ShortcutProblem::TerminalReserved);
    }
    if is_plain_character_stroke(stroke) {
        return Some(ShortcutProblem::PlainCharacter);
    }
    None
}

/// Check each segment of the multi-segment sequence individually. If there are any parsing errors, they will be sent to GPUI for further diagnosis. No fake format errors will be introduced here.
///
/// @author kongweiguang
pub(in crate::features::preferences) fn shortcut_sequence_problem(
    value: &str,
    platform: RuntimeKeybindingPlatform,
) -> Option<ShortcutProblem> {
    let normalized = crate::keybindings::normalize_legacy_binding(value);
    let os = platform.operating_system();
    for part in normalized.split_whitespace() {
        let Ok(stroke) = Keystroke::parse_with_os(part, os) else {
            continue;
        };
        if let Some(problem) = shortcut_stroke_problem(&stroke, platform) {
            return Some(problem);
        }
    }
    None
}

/// Restoring missing actions only involves filling in those actions that do not exist in the default directory. Existing lines, including both custom and unknown actions, remain unchanged.
///
/// This is an operation explicitly triggered by the user; normal reading and saving still do not automatically occur according to the contract.
///
/// @author kongweiguang
pub(super) fn missing_default_keybindings(
    existing: &[KeybindingPreference],
) -> Vec<KeybindingPreference> {
    let existing_actions = existing
        .iter()
        .map(|binding| binding.action.as_str())
        .collect::<std::collections::BTreeSet<_>>();
    SettingsSnapshot::default()
        .keybindings
        .into_iter()
        .filter(|binding| !existing_actions.contains(binding.action.as_str()))
        .collect()
}

/// Verifies the integrity of the typed snapshot. The shortcut key uses the same GPUI parser used during runtime. Warnings for unknown actions are also retained.
///
/// @author kongweiguang
pub fn validate_settings(draft: &SettingsDraft, platform: KeyboardPlatform) -> Vec<SettingsIssue> {
    let mut issues = Vec::new();
    let font_family = draft.terminal.font_family.trim();
    if font_family.is_empty() || font_family.len() > 160 {
        issues.push(SettingsIssue {
            kind: SettingsIssueKind::InvalidFontFamily,
            actions: Vec::new(),
            message: validation_text(
                "终端字体不能为空，且长度不能超过 160 字节。",
                "Terminal font family is required and must be at most 160 bytes.",
            ),
        });
    }
    if !(10..=24).contains(&draft.terminal.font_size) {
        issues.push(SettingsIssue {
            kind: SettingsIssueKind::InvalidFontSize,
            actions: Vec::new(),
            message: validation_text(
                "终端字号需要在 10 到 24 之间。",
                "Terminal font size must be between 10 and 24.",
            ),
        });
    }
    if draft.background_image_path.trim().len() > 1024 {
        issues.push(SettingsIssue {
            kind: SettingsIssueKind::InvalidBackgroundPath,
            actions: Vec::new(),
            message: validation_text(
                "背景图路径不能超过 1024 个字符。",
                "Background image path must be at most 1,024 characters.",
            ),
        });
    }
    if !(35..=100).contains(&draft.window_opacity) {
        issues.push(SettingsIssue {
            kind: SettingsIssueKind::InvalidWindowOpacity,
            actions: Vec::new(),
            message: validation_text(
                "背景材质透明度需要在 35 到 100 之间。",
                "Window material opacity must be between 35 and 100.",
            ),
        });
    }
    if !(1.0..=1.8).contains(&draft.terminal.line_height) {
        issues.push(SettingsIssue {
            kind: SettingsIssueKind::InvalidLineHeight,
            actions: Vec::new(),
            message: validation_text(
                "终端行高需要在 1.0 到 1.8 之间。",
                "Terminal line height must be between 1.0 and 1.8.",
            ),
        });
    }
    if !(1_000..=50_000).contains(&draft.terminal.scrollback) {
        issues.push(SettingsIssue {
            kind: SettingsIssueKind::InvalidScrollback,
            actions: Vec::new(),
            message: validation_text(
                "滚屏缓冲需要在 1000 到 50000 行之间。",
                "Scrollback must be between 1,000 and 50,000 lines.",
            ),
        });
    }
    let rules = &draft.terminal.keyword_highlights.rules;
    if rules.len() > kerminal_application::preferences::MAX_KEYWORD_HIGHLIGHT_RULES {
        let limit = kerminal_application::preferences::MAX_KEYWORD_HIGHLIGHT_RULES;
        issues.push(keyword_issue(
            &format!("关键词高亮规则最多保存 {limit} 条。"),
            &format!("At most {limit} keyword highlight rules can be saved."),
        ));
    }
    let mut keyword_ids = BTreeMap::new();
    for rule in rules {
        if rule.id.trim().is_empty() || keyword_ids.insert(&rule.id, ()).is_some() {
            issues.push(keyword_issue(
                "关键词规则 ID 不能为空且不能重复。",
                "Keyword rule IDs must be non-empty and unique.",
            ));
        }
        if rule.pattern.trim().is_empty() || rule.pattern.chars().count() > 256 {
            issues.push(keyword_issue(
                "关键词不能为空，且最多 256 个字符。",
                "Keyword pattern is required and must be at most 256 characters.",
            ));
        }
        if rule.note.chars().count() > 160 {
            issues.push(keyword_issue(
                "关键词备注最多 160 个字符。",
                "Keyword note must be at most 160 characters.",
            ));
        }
        if let Some(colors) = &rule.custom_colors {
            let valid = [&colors.light, &colors.dark].into_iter().all(|pair| {
                [&pair.foreground, &pair.background]
                    .into_iter()
                    .flatten()
                    .all(|color| is_hex_color(color))
            });
            if !valid {
                issues.push(keyword_issue(
                    "关键词颜色必须使用 #RRGGBB 格式。",
                    "Keyword colors must use #RRGGBB format.",
                ));
            }
        }
        if rule.style == kerminal_application::preferences::TerminalKeywordHighlightStyle::Custom
            && rule.custom_colors.as_ref().is_none_or(|colors| {
                !has_keyword_color(&colors.light) || !has_keyword_color(&colors.dark)
            })
        {
            issues.push(keyword_issue(
                "自定义关键词颜色需要为浅色和深色主题各设置一种颜色。",
                "Custom keyword colors require at least one color for each of the light and dark themes.",
            ));
        }
    }

    let runtime_platform = match platform {
        KeyboardPlatform::Windows => RuntimeKeybindingPlatform::Windows,
        KeyboardPlatform::Linux => RuntimeKeybindingPlatform::Linux,
        KeyboardPlatform::Mac => RuntimeKeybindingPlatform::Mac,
    };
    let mut seen_actions = BTreeMap::<&str, usize>::new();
    for keybinding in &draft.keybindings {
        *seen_actions.entry(&keybinding.action).or_default() += 1;
        if keybinding.binding.len() > 128
            || keybinding.windows_binding.len() > 128
            || keybinding.mac_binding.len() > 128
            || keybinding
                .linux_binding
                .as_ref()
                .is_some_and(|binding| binding.len() > 128)
        {
            issues.push(SettingsIssue {
                kind: SettingsIssueKind::InvalidKeybinding,
                actions: vec![keybinding.action.clone()],
                message: validation_text(
                    &format!("动作 {} 的快捷键长度超出限制。", keybinding.action),
                    &format!(
                        "Shortcut for action '{}' exceeds the length limit.",
                        keybinding.action
                    ),
                )
                .to_string(),
            });
        }
        // The unknown action has already been marked as unreachable. Avoiding duplicate notifications for the same action prevents two misleading messages from appearing in the same row.
        if KeybindingAction::from_id(&keybinding.action).is_none() {
            continue;
        }
        // The save verification must have the same valid values as those used in recording. Otherwise, the Linux fallback field will be missed during detection.
        let effective = binding_for_platform(keybinding, platform);
        if let Some(problem) = shortcut_sequence_problem(&effective, runtime_platform) {
            let blocking = problem.blocks_save(keybinding.scope);
            let (zh_cn, en_us) = if blocking {
                (
                    format!(
                        "动作 {} 的绑定 {} 在当前平台不可用：{}",
                        keybinding.action,
                        effective,
                        problem.message()
                    ),
                    format!(
                        "Binding '{}' for action '{}' is unavailable on this platform: {}",
                        effective,
                        keybinding.action,
                        problem.message()
                    ),
                )
            } else {
                (
                    format!(
                        "动作 {} 的绑定 {} 在终端内会被复制或中断优先消费，其它界面仍可使用。",
                        keybinding.action, effective
                    ),
                    format!(
                        "Binding '{}' for action '{}' is consumed by terminal copy or interrupt inside the terminal; it still works elsewhere.",
                        effective, keybinding.action
                    ),
                )
            };
            issues.push(SettingsIssue {
                kind: if blocking {
                    SettingsIssueKind::InvalidKeybinding
                } else {
                    SettingsIssueKind::TerminalReservedKeybinding
                },
                actions: vec![keybinding.action.clone()],
                message: validation_text(&zh_cn, &en_us).to_string(),
            });
        }
    }
    for (action, count) in seen_actions {
        if count > 1 {
            issues.push(SettingsIssue {
                kind: SettingsIssueKind::DuplicateAction,
                actions: vec![action.to_string()],
                message: validation_text(
                    "快捷键列表中存在重复动作标识。",
                    "The shortcut list contains duplicate action IDs.",
                ),
            });
        }
    }
    let compiled = CompiledKeybindings::compile(&draft.keybindings, runtime_platform);
    for diagnostic in compiled.diagnostics() {
        let (kind, zh_cn, en_us) = match diagnostic.kind {
            KeybindingDiagnosticKind::UnknownAction => (
                SettingsIssueKind::UnknownKeybindingAction,
                format!(
                    "未知快捷键动作 {}（{}）已保留，不会执行。",
                    diagnostic.action, diagnostic.binding
                ),
                format!(
                    "Unknown shortcut action '{}' ({}) is preserved but will not run.",
                    diagnostic.action, diagnostic.binding
                ),
            ),
            KeybindingDiagnosticKind::InvalidBinding => (
                SettingsIssueKind::InvalidKeybinding,
                format!(
                    "动作 {} 的绑定 {} 无效：{}",
                    diagnostic.action, diagnostic.binding, diagnostic.message
                ),
                format!(
                    "Binding '{}' for action '{}' is invalid: {}",
                    diagnostic.binding, diagnostic.action, diagnostic.message
                ),
            ),
            KeybindingDiagnosticKind::Conflict => (
                SettingsIssueKind::KeybindingCollision,
                format!(
                    "动作 {} 的绑定 {} 与 {} 冲突。",
                    diagnostic.action,
                    diagnostic.binding,
                    diagnostic.conflicts_with.as_deref().unwrap_or("未知动作")
                ),
                format!(
                    "Binding '{}' for action '{}' conflicts with '{}'.",
                    diagnostic.binding,
                    diagnostic.action,
                    diagnostic
                        .conflicts_with
                        .as_deref()
                        .unwrap_or("unknown action")
                ),
            ),
        };
        let mut actions = vec![diagnostic.action.clone()];
        if let Some(conflict) = &diagnostic.conflicts_with {
            actions.push(conflict.clone());
        }
        issues.push(SettingsIssue {
            kind,
            actions,
            message: validation_text(&zh_cn, &en_us),
        });
    }
    issues
}

/// Key word rules are used for verifying structural constraints at the form level, with immediate feedback available. More complex regular expressions are verified by the application.
fn keyword_issue(zh_cn: &str, en_us: &str) -> SettingsIssue {
    SettingsIssue {
        kind: SettingsIssueKind::InvalidKeywordRule,
        actions: Vec::new(),
        message: validation_text(zh_cn, en_us),
    }
}

/// First, determine the RGB text format. The specific theme palette conversion is left to the terminal render boundary.
fn is_hex_color(value: &str) -> bool {
    value.len() == 7
        && value.starts_with('#')
        && value[1..].bytes().all(|byte| byte.is_ascii_hexdigit())
}

/// A custom theme requires at least one valid color for coverage purposes.
fn has_keyword_color(
    pair: &kerminal_application::preferences::TerminalKeywordHighlightColorPair,
) -> bool {
    pair.foreground
        .as_ref()
        .is_some_and(|value| is_hex_color(value))
        || pair
            .background
            .as_ref()
            .is_some_and(|value| is_hex_color(value))
}

/// Verify the startup input boundaries of the Profile; the existence of the actual path is still determined by the startup use case.
pub fn validate_profile(draft: &ProfileDraft) -> Vec<ProfileIssue> {
    let mut issues = Vec::new();
    if draft.name.trim().is_empty() || draft.name.len() > 256 {
        issues.push(ProfileIssue {
            kind: ProfileIssueKind::InvalidName,
            message: validation_text(
                "Profile 名称不能为空，且长度不能超过 256 字节。",
                "Profile name is required and must be at most 256 bytes.",
            ),
        });
    }
    if draft.shell.trim().is_empty() || draft.shell.len() > 1024 {
        issues.push(ProfileIssue {
            kind: ProfileIssueKind::InvalidShell,
            message: validation_text(
                "Shell 路径不能为空，且长度不能超过 1024 字节。",
                "Shell path is required and must be at most 1,024 bytes.",
            ),
        });
    }
    let process_value_invalid = draft.shell.contains('\0')
        || draft.cwd.as_deref().is_some_and(|cwd| cwd.contains('\0'))
        || draft.args.iter().any(|argument| argument.contains('\0'))
        || draft.env.iter().any(|(name, value)| {
            name.is_empty() || name.contains('=') || name.contains('\0') || value.contains('\0')
        });
    if process_value_invalid {
        issues.push(ProfileIssue {
            kind: ProfileIssueKind::InvalidProcessValue,
            message: validation_text("命令、参数、工作目录或环境变量包含不可表示的字符。", "Command, arguments, working directory, or environment variables contain unsupported characters."),
        });
    }
    if draft.cwd.as_ref().is_some_and(|cwd| cwd.len() > 4096)
        || draft.args.iter().any(|argument| argument.len() > 16 * 1024)
        || draft.env.len() > 256
        || draft
            .env
            .iter()
            .any(|(key, value)| key.len() > 1024 || value.len() > 16 * 1024)
    {
        issues.push(ProfileIssue {
            kind: ProfileIssueKind::InvalidEnvironmentSize,
            message: validation_text(
                "Profile 参数或环境变量超出应用用例限制。",
                "Profile arguments or environment variables exceed application limits.",
            ),
        });
    }
    issues
}

/// The form's own validation messages will remain unchanged when the global language is switched. The configuration values and action IDs will also stay the same.
fn validation_text(zh_cn: &str, en_us: &str) -> String {
    crate::locale::text(zh_cn, en_us).to_string()
}
