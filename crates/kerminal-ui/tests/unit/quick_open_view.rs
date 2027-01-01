//! Check the availability of the “Quick Open” action, as well as the ability to capture target tests.
//!
//! @author kongweiguang

use std::collections::{BTreeMap, BTreeSet};

use crate::features::quick_open::{QuickOpenMode, QuickOpenOpenContext, QuickOpenSelection};
use crate::keybindings::KeybindingAction;
use kerminal_application::{preferences::ToolRailToolId, sessions::UiSessionBinding};
use kerminal_domain::{
    commands::SnippetRisk,
    connections::RemoteProtocol,
    identity::{PaneId, SessionId, TabId},
    sessions::SessionOwner,
};
use tokio_util::sync::CancellationToken;

use super::{
    action_category, action_label, append_command_catalogs, command_catalogs_enabled,
    command_history_enabled, local_search_entries, remote_protocol_label, snippet_risk_label,
};

/// Construct a visible UI element that can be captured by the Root component. This test does not depend on the ongoing operation of the SessionManager.
///
/// @author kongweiguang
fn ui_binding() -> UiSessionBinding {
    UiSessionBinding {
        session_id: SessionId::new(),
        owner: SessionOwner::Ui {
            tab_id: TabId::new(),
            pane_id: PaneId::new(),
        },
        session_generation: 3,
    }
}

/// Terminal search only requires that the application has a trusted binding when it is opened. It does not depend on a “clean prompt” that ensures secure insertion of historical text into the application.
///
/// @author kongweiguang
#[test]
fn terminal_search_remains_enabled_without_a_clean_prompt_context() {
    let binding = ui_binding();
    let context = QuickOpenOpenContext {
        workspace: None,
        terminal: None,
        terminal_binding: Some(binding.clone()),
        plugin_commands: Vec::new(),
        disabled_tools: BTreeSet::new(),
        action_shortcuts: BTreeMap::new(),
    };

    let entries = local_search_entries(&context, QuickOpenMode::CommandPalette, "terminal.search");
    let search = entries
        .iter()
        .find(|entry| {
            entry.selection == Some(QuickOpenSelection::Action(KeybindingAction::TerminalSearch))
        })
        .expect("terminal search action is listed");

    assert!(!search.disabled);
}

/// The “Clear Terminal” option in the command panel can only be used after the terminal binding is established. It operates in the same way as the “Clear History” option.
///
/// @author kongweiguang
#[test]
fn terminal_clear_scrollback_requires_a_captured_binding() {
    let without_terminal = QuickOpenOpenContext {
        workspace: None,
        terminal: None,
        terminal_binding: None,
        plugin_commands: Vec::new(),
        disabled_tools: BTreeSet::new(),
        action_shortcuts: BTreeMap::new(),
    };
    let unavailable = local_search_entries(
        &without_terminal,
        QuickOpenMode::CommandPalette,
        "terminal.clearScrollback",
    )
    .into_iter()
    .find(|entry| {
        entry.selection
            == Some(QuickOpenSelection::Action(
                KeybindingAction::TerminalClearScrollback,
            ))
    })
    .expect("terminal clear scrollback action remains discoverable");
    assert!(unavailable.disabled);
    assert!(!unavailable.label.is_empty());

    let with_terminal = QuickOpenOpenContext {
        workspace: None,
        terminal: None,
        terminal_binding: Some(ui_binding()),
        plugin_commands: Vec::new(),
        disabled_tools: BTreeSet::new(),
        action_shortcuts: BTreeMap::new(),
    };
    let available = local_search_entries(
        &with_terminal,
        QuickOpenMode::CommandPalette,
        "terminal.clearScrollback",
    )
    .into_iter()
    .find(|entry| {
        entry.selection
            == Some(QuickOpenSelection::Action(
                KeybindingAction::TerminalClearScrollback,
            ))
    })
    .expect("terminal clear scrollback action is listed");
    assert!(!available.disabled);
}

/// Even when the target is not enabled, a message indicating “disabled” is still displayed. This prevents the command panel from silently ignoring actions that users can detect.
///
/// @author kongweiguang
#[test]
fn terminal_search_is_disabled_when_no_binding_was_captured() {
    let context = QuickOpenOpenContext {
        workspace: None,
        terminal: None,
        terminal_binding: None,
        plugin_commands: Vec::new(),
        disabled_tools: BTreeSet::new(),
        action_shortcuts: BTreeMap::new(),
    };

    let entries = local_search_entries(&context, QuickOpenMode::CommandPalette, "terminal.search");
    let search = entries
        .iter()
        .find(|entry| {
            entry.selection == Some(QuickOpenSelection::Action(KeybindingAction::TerminalSearch))
        })
        .expect("terminal search action remains discoverable");

    assert!(search.disabled);
    assert!(!search.detail.is_empty());
}

/// The “Command Panel” paste action can only be executed after the terminal binding is completed, and it only takes effect when the panel is opened.
///
/// @author kongweiguang
#[test]
fn terminal_paste_requires_a_captured_binding() {
    let without_terminal = QuickOpenOpenContext {
        workspace: None,
        terminal: None,
        terminal_binding: None,
        plugin_commands: Vec::new(),
        disabled_tools: BTreeSet::new(),
        action_shortcuts: BTreeMap::new(),
    };
    let unavailable = local_search_entries(
        &without_terminal,
        QuickOpenMode::CommandPalette,
        "terminal.paste",
    )
    .into_iter()
    .find(|entry| {
        entry.selection == Some(QuickOpenSelection::Action(KeybindingAction::TerminalPaste))
    })
    .expect("terminal paste action remains discoverable");
    assert!(unavailable.disabled);
    assert!(!unavailable.label.is_empty());

    let with_terminal = QuickOpenOpenContext {
        workspace: None,
        terminal: None,
        terminal_binding: Some(ui_binding()),
        plugin_commands: Vec::new(),
        disabled_tools: BTreeSet::new(),
        action_shortcuts: BTreeMap::new(),
    };
    let available = local_search_entries(
        &with_terminal,
        QuickOpenMode::CommandPalette,
        "terminal.paste",
    )
    .into_iter()
    .find(|entry| {
        entry.selection == Some(QuickOpenSelection::Action(KeybindingAction::TerminalPaste))
    })
    .expect("terminal paste action appears for captured target");
    assert!(!available.disabled);
}

/// An empty query retains the original first item, and the exit action is placed at the end. This prevents the application from exiting by default when the Enter key is pressed.
///
/// @author kongweiguang
#[test]
fn command_palette_empty_query_keeps_quit_after_existing_actions() {
    let context = QuickOpenOpenContext {
        workspace: None,
        terminal: None,
        terminal_binding: None,
        plugin_commands: Vec::new(),
        disabled_tools: BTreeSet::new(),
        action_shortcuts: BTreeMap::new(),
    };

    let entries = local_search_entries(&context, QuickOpenMode::CommandPalette, "");
    let first = entries.first().expect("default action list is not empty");
    let last = entries.last().expect("default action list is not empty");

    assert_eq!(
        first.selection,
        Some(QuickOpenSelection::Action(KeybindingAction::SettingsOpen))
    );
    assert_eq!(
        last.selection,
        Some(QuickOpenSelection::Action(
            KeybindingAction::ApplicationQuit
        ))
    );
}

/// The panel rows retain stable action IDs for searching purposes. However, the categories displayed should not contain any internal IDs or details related to the types used in Rust.
///
/// @author kongweiguang
#[test]
fn command_palette_uses_human_details_while_preserving_action_search_ids() {
    let context = QuickOpenOpenContext {
        workspace: None,
        terminal: None,
        terminal_binding: Some(ui_binding()),
        plugin_commands: Vec::new(),
        disabled_tools: BTreeSet::new(),
        action_shortcuts: BTreeMap::new(),
    };

    let entries = local_search_entries(&context, QuickOpenMode::CommandPalette, "");
    let action_entries: Vec<_> = entries
        .iter()
        .filter_map(|entry| match entry.selection.as_ref() {
            Some(QuickOpenSelection::Action(action)) => Some((entry, *action)),
            _ => None,
        })
        .collect();

    assert!(!action_entries.is_empty());
    for (entry, action) in action_entries {
        let action_id = action.id();
        assert!(!entry.label.contains(action_id));
        assert!(!entry.detail.contains(action_id));
        assert!(!entry.detail.starts_with("Action ·"));
        assert!(entry.keywords.iter().any(|keyword| keyword == action_id));
    }
}

/// The Command Panel and Toolbar must be connected to the same command history entry. The internal action IDs can still be used for shortcut key retrieval.
///
/// @author kongweiguang
#[test]
fn command_history_action_matches_tool_rail_name_and_id() {
    let label = action_label(KeybindingAction::ToolLogs);
    assert!(label == "打开命令历史" || label == "Open command history");
    let context = QuickOpenOpenContext {
        workspace: None,
        terminal: None,
        terminal_binding: None,
        plugin_commands: Vec::new(),
        disabled_tools: BTreeSet::new(),
        action_shortcuts: BTreeMap::new(),
    };
    let entries = local_search_entries(&context, QuickOpenMode::CommandPalette, &label);
    assert!(entries.iter().any(|entry| {
        entry.selection == Some(QuickOpenSelection::Action(KeybindingAction::ToolLogs))
            && entry
                .keywords
                .iter()
                .any(|keyword| keyword == KeybindingAction::ToolLogs.id())
    }));
}

/// After a tool is disabled, the corresponding actions will no longer be listed in the command panel. However, other tools’ actions can still be accessed. Empty collections continue to follow their original behavior.
///
/// @author kongweiguang
#[test]
fn command_palette_skips_actions_of_disabled_tool_units() {
    let context = QuickOpenOpenContext {
        workspace: None,
        terminal: None,
        terminal_binding: None,
        plugin_commands: Vec::new(),
        disabled_tools: BTreeSet::from([ToolRailToolId::Sftp]),
        action_shortcuts: BTreeMap::new(),
    };
    let entries = local_search_entries(&context, QuickOpenMode::CommandPalette, "");
    assert!(
        !entries.iter().any(|entry| {
            entry.selection == Some(QuickOpenSelection::Action(KeybindingAction::ToolSftp))
        }),
        "disabled SFTP action must not be listed"
    );
    assert!(
        entries.iter().any(|entry| {
            entry.selection == Some(QuickOpenSelection::Action(KeybindingAction::ToolLogs))
        }),
        "other enabled tool actions remain discoverable"
    );

    let enabled = QuickOpenOpenContext {
        disabled_tools: BTreeSet::new(),
        ..context
    };
    let entries = local_search_entries(&enabled, QuickOpenMode::CommandPalette, "");
    assert!(
        entries.iter().any(|entry| {
            entry.selection == Some(QuickOpenSelection::Action(KeybindingAction::ToolSftp))
        }),
        "the same registry snapshot keeps SFTP listed when nothing is disabled"
    );
}

/// The protocol and risk-related metadata are presented using human-readable terminology. The Debug output of Rust enums is not used as part of the product description.
///
/// @author kongweiguang
#[test]
fn quick_open_metadata_uses_readable_protocol_and_risk_labels() {
    assert_ne!(remote_protocol_label(RemoteProtocol::Ssh), "Host · Ssh");
    assert_ne!(snippet_risk_label(SnippetRisk::Inspect), "Inspect");
    assert_ne!(action_category(KeybindingAction::SettingsOpen), "Action");
}

/// The filtered plugin rows still carry all the necessary information about the identity and security status of the panel when it is opened. There is no need to re-question the current tags during confirmation.
#[test]
fn plugin_palette_entry_keeps_captured_command_and_context() {
    use crate::features::quick_open::QuickOpenPluginCommand;
    let command = QuickOpenPluginCommand {
        plugin: "fixture.commands".into(),
        command: "open".into(),
        title: "Open fixture".into(),
        tab: Some("original-tab".into()),
        host: Some("original-host".into()),
    };
    let context = QuickOpenOpenContext {
        workspace: None,
        terminal: None,
        terminal_binding: None,
        plugin_commands: vec![command.clone()],
        disabled_tools: BTreeSet::new(),
        action_shortcuts: BTreeMap::new(),
    };
    let entries = local_search_entries(&context, QuickOpenMode::CommandPalette, "fixture.commands");
    assert_eq!(entries.len(), 1);
    assert_eq!(
        entries[0].selection,
        Some(QuickOpenSelection::PluginCommand(command))
    );
    assert!(!entries[0].disabled);
}

/// The context is constructed with only frozen and disabled collections; all other fields remain at
/// the default values for offline searching. Therefore, no running sessions or plugin directories
/// are required for testing.
///
/// @author kongweiguang
fn context_with_disabled(
    disabled: impl IntoIterator<Item = ToolRailToolId>,
) -> QuickOpenOpenContext {
    QuickOpenOpenContext {
        workspace: None,
        terminal: None,
        terminal_binding: None,
        plugin_commands: Vec::new(),
        disabled_tools: disabled.into_iter().collect(),
        action_shortcuts: BTreeMap::new(),
    }
}

/// Both “commands” and “logs” are represented by separate sets of frozen, disabled tools. An empty
/// set indicates offline testing. The concept of “being considered enabled” must be maintained in
/// this case.
///
/// @author kongweiguang
#[test]
fn frozen_disabled_tools_gate_commands_and_history_independently() {
    let enabled = context_with_disabled([]);
    assert!(command_catalogs_enabled(&enabled));
    assert!(command_history_enabled(&enabled));

    let commands_off = context_with_disabled([ToolRailToolId::Snippets]);
    assert!(!command_catalogs_enabled(&commands_off));
    assert!(
        command_history_enabled(&commands_off),
        "禁用片段不能连带关闭历史命令"
    );

    let logs_off = context_with_disabled([ToolRailToolId::Logs]);
    assert!(
        command_catalogs_enabled(&logs_off),
        "禁用历史不能连带关闭片段与工作流"
    );
    assert!(!command_history_enabled(&logs_off));
}

/// When both types of sources are disabled, it is necessary to return a message before querying the
/// service handle: no history, fragments, or workflows are read, and no "Directory not configured"
/// messages are displayed for missing offline services. This prevents the layout from being
/// compressed in an empty state.
///
/// @author kongweiguang
#[test]
fn disabled_command_units_skip_catalog_reads_and_entries() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("测试运行时");
    let context = context_with_disabled([ToolRailToolId::Snippets, ToolRailToolId::Logs]);
    let mut entries = Vec::new();
    let mut statuses = Vec::new();

    runtime.block_on(append_command_catalogs(
        None,
        &context,
        "",
        &CancellationToken::new(),
        &mut entries,
        &mut statuses,
    ));

    assert!(entries.is_empty(), "禁用目录不得产生历史、片段或工作流行");
    assert!(statuses.is_empty(), "禁用来源不得追加目录状态或占位提示");
}

/// The offline environment without plugin services still follows the old behavior: when the command
/// service is missing, the component remains visible, which is consistent with the convention of
/// treating an empty “disabled” collection as if it were enabled.
///
/// @author kongweiguang
#[test]
fn offline_empty_registry_keeps_legacy_catalog_status() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("测试运行时");
    let context = context_with_disabled([]);
    let mut entries = Vec::new();
    let mut statuses = Vec::new();

    runtime.block_on(append_command_catalogs(
        None,
        &context,
        "",
        &CancellationToken::new(),
        &mut entries,
        &mut statuses,
    ));

    assert!(entries.is_empty());
    assert_eq!(statuses.len(), 1, "离线测试仍需保留命令目录未配置的旧状态");
}

/// The Action Row in the command panel should include valid shortcut keys for operating the tool in active mode. Users should also be able to use these shortcut keys to search for text. Additionally, the behavior of this row should be consistent with `requires_terminal_binding`.
///
/// @author kongweiguang
#[test]
fn command_palette_attaches_runtime_shortcuts_and_gates_terminal_actions_consistently() {
    let shortcuts = BTreeMap::from([
        (
            KeybindingAction::TerminalClearScrollback,
            "Ctrl+Shift+K".to_owned(),
        ),
        (
            KeybindingAction::TerminalToggleSessionLog,
            "Ctrl+Shift+R".to_owned(),
        ),
    ]);
    let without_terminal = QuickOpenOpenContext {
        workspace: None,
        terminal: None,
        terminal_binding: None,
        plugin_commands: Vec::new(),
        disabled_tools: BTreeSet::new(),
        action_shortcuts: shortcuts.clone(),
    };

    let matched_by_shortcut = local_search_entries(
        &without_terminal,
        QuickOpenMode::CommandPalette,
        "ctrl+shift+k",
    );
    let clear = matched_by_shortcut
        .iter()
        .find(|entry| {
            entry.selection
                == Some(QuickOpenSelection::Action(
                    KeybindingAction::TerminalClearScrollback,
                ))
        })
        .expect("shortcut text must be searchable in command palette");
    assert_eq!(clear.shortcut.as_deref(), Some("Ctrl+Shift+K"));
    assert!(clear.disabled);

    let all_without_terminal =
        local_search_entries(&without_terminal, QuickOpenMode::CommandPalette, "");
    for entry in &all_without_terminal {
        if let Some(QuickOpenSelection::Action(action)) = entry.selection {
            assert_eq!(
                entry.disabled,
                action.requires_terminal_binding(),
                "{action:?} disabled state must match requires_terminal_binding()"
            );
        }
    }

    let with_terminal = QuickOpenOpenContext {
        terminal_binding: Some(ui_binding()),
        ..without_terminal
    };
    let all_with_terminal = local_search_entries(&with_terminal, QuickOpenMode::CommandPalette, "");
    let record = all_with_terminal
        .iter()
        .find(|entry| {
            entry.selection
                == Some(QuickOpenSelection::Action(
                    KeybindingAction::TerminalToggleSessionLog,
                ))
        })
        .expect("toggle session log action is listed");
    assert_eq!(record.shortcut.as_deref(), Some("Ctrl+Shift+R"));
    assert!(!record.disabled);
}
