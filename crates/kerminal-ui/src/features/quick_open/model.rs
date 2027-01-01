//! Stable target identity and searchable workspace projection for Quick Open.
//!
//! @author kongweiguang

use std::collections::{BTreeMap, BTreeSet};

use kerminal_application::{
    preferences::ToolRailToolId,
    sessions::{TerminalCommandContext, UiSessionBinding},
    workspace::{FileWorkspaceItem, WorkspaceSessionSnapshot, WorkspaceSessionTab},
};
use kerminal_domain::identity::{AgentSessionId, HostId, PaneId, TabId};

use crate::keybindings::KeybindingAction;

pub(super) const MAX_QUICK_OPEN_ENTRIES: usize = 200;

/// Both modes share the retrieval view, but the mode only affects the first batch of candidates and does not change target selection semantics.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum QuickOpenMode {
    QuickOpen,
    CommandPalette,
}

/// Root supplies the workspace snapshot, the clean-prompt context, and the separately captured terminal action binding.
#[derive(Clone, Debug, PartialEq)]
pub struct QuickOpenOpenContext {
    pub workspace: Option<WorkspaceSessionSnapshot>,
    pub terminal: Option<QuickOpenTerminalTarget>,
    /// Actions that do not write to the shell, such as search, do not depend on prompt cleanliness but are still bound to the owner/generation at open time.
    pub terminal_binding: Option<UiSessionBinding>,
    /// Plugin commands in the startup snapshot are frozen together with the targets at panel open time; confirmation never follows other tabs.
    pub plugin_commands: Vec<QuickOpenPluginCommand>,
    /// Disabled tool identities frozen at panel open time; action mapping hides entries accordingly.
    /// Only pure identity sets are kept; the plugin directory and runtime are not carried into the search entity, avoiding the view layer holding a second copy of enable/disable state.
    pub disabled_tools: BTreeSet<ToolRailToolId>,
    /// Action keybindings exported from the live effective shortcut table when the panel opens, ensuring the display is exactly the same source as the real dispatch.
    pub action_shortcuts: BTreeMap<KeybindingAction, String>,
}

/// The UI directory boundary only keeps stable command identities and the security context; no plugin runtime or host configuration is passed through.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct QuickOpenPluginCommand {
    pub plugin: String,
    pub command: String,
    pub title: String,
    pub tab: Option<String>,
    pub host: Option<String>,
}

/// History command candidates carry the actual UI binding and CAS version captured at panel open time; targets are never re-resolved after reconnection.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct QuickOpenTerminalTarget {
    pub binding: UiSessionBinding,
    pub context: TerminalCommandContext,
}

/// Candidates store stable IDs or the full open-time context; confirmation never guesses a resource from the rendered row index.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum QuickOpenSelection {
    Action(KeybindingAction),
    PluginCommand(QuickOpenPluginCommand),
    Extensions,
    Host(HostId),
    Tab(TabId),
    Pane {
        tab_id: TabId,
        pane_id: PaneId,
    },
    WorkspaceFile(TabId),
    CurrentDirectory {
        tab_id: TabId,
        pane_id: PaneId,
        path: String,
    },
    HistoryCommand(String),
    Snippet(String),
    Workflow(String),
    Agent(AgentSessionId),
}

/// Unified read-only menu event; close or select carries back the focus-restoration identity captured when the window opened.
#[derive(Clone, Debug, PartialEq)]
pub enum QuickOpenEvent {
    Dismissed {
        origin_binding: Option<UiSessionBinding>,
    },
    Selected {
        selection: QuickOpenSelection,
        origin: Option<Box<QuickOpenTerminalTarget>>,
        /// Action confirmation carries the target captured when Quick Open opened; Root must re-validate instead of looking up a substitute.
        terminal_binding: Option<UiSessionBinding>,
    },
}

/// Kit Command flat rows carry the original payload, so filtering and async backfill cannot change target identity.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct QuickOpenEntry {
    pub(super) label: String,
    pub(super) detail: String,
    pub(super) shortcut: Option<String>,
    pub(super) keywords: Vec<String>,
    pub(super) selection: Option<QuickOpenSelection>,
    pub(super) disabled: bool,
}

/// The Quick Open footer distinguishes availability notes from real source failures, avoiding errors being weakened into plain hints.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) enum QuickOpenSourceStatus {
    Info(String),
    Error(String),
}

impl QuickOpenEntry {
    /// Only plain single-line text can be inserted as a command pending edit; history content never carries an execution newline.
    pub(super) fn history_command_is_insertable(command: &str) -> bool {
        !command.trim().is_empty()
            && command.chars().count() <= 8_000
            && command.len() <= 32_000
            && !command.chars().any(char::is_control)
    }

    /// Keyword matching only applies to already-loaded bounded candidates; remote and persisted reads are still done by async application use cases.
    pub(super) fn matches_query(&self, query: &str) -> bool {
        let query = query.trim().to_lowercase();
        query.is_empty()
            || self.label.to_lowercase().contains(&query)
            || self.detail.to_lowercase().contains(&query)
            || self
                .keywords
                .iter()
                .any(|keyword| keyword.to_lowercase().contains(&query))
    }
}

/// Read effective tabs, panes, open files, and the current cwd from the live v3 workspace, never masquerading as a persisted-path MRU.
/// The machine ID is only kept as a retrieval keyword; file host retrieval uses internal paths but only returns real top-level identities, never fabricating document navigation.
///
/// @author kongweiguang
pub(super) fn workspace_entries(
    snapshot: &WorkspaceSessionSnapshot,
    query: &str,
) -> Vec<QuickOpenEntry> {
    let mut entries = Vec::new();
    for tab in &snapshot.terminal_tabs {
        match tab {
            WorkspaceSessionTab::Terminal {
                id,
                title,
                machine_id,
                layout,
                ..
            } => {
                push_matching(
                    &mut entries,
                    QuickOpenEntry {
                        label: title.clone(),
                        detail: text("终端标签", "Terminal tab"),
                        shortcut: None,
                        keywords: vec![id.to_string(), machine_id.clone()],
                        selection: Some(QuickOpenSelection::Tab(id.clone())),
                        disabled: false,
                    },
                    query,
                );
                for pane_id in layout.pane_ids() {
                    let Some(pane) = snapshot
                        .terminal_panes
                        .iter()
                        .find(|pane| pane.id == pane_id)
                    else {
                        continue;
                    };
                    let cwd = pane
                        .current_cwd
                        .as_deref()
                        .filter(|cwd| !cwd.trim().is_empty())
                        .or_else(|| pane.cwd.as_deref().filter(|cwd| !cwd.trim().is_empty()));
                    let detail = cwd.map_or_else(
                        || text("终端分屏", "Terminal pane"),
                        |cwd| format!("{} · {cwd}", text("终端分屏", "Terminal pane")),
                    );
                    push_matching(
                        &mut entries,
                        QuickOpenEntry {
                            label: pane.title.clone(),
                            detail,
                            shortcut: None,
                            keywords: vec![pane.id.to_string(), pane.machine_id.clone()],
                            selection: Some(QuickOpenSelection::Pane {
                                tab_id: id.clone(),
                                pane_id: pane.id.clone(),
                            }),
                            disabled: false,
                        },
                        query,
                    );
                    if let Some(path) = cwd {
                        push_matching(
                            &mut entries,
                            QuickOpenEntry {
                                label: path.to_owned(),
                                detail: text("当前终端目录", "Current terminal directory"),
                                shortcut: None,
                                keywords: vec![pane.title.clone(), pane.id.to_string()],
                                selection: Some(QuickOpenSelection::CurrentDirectory {
                                    tab_id: id.clone(),
                                    pane_id: pane.id.clone(),
                                    path: path.to_owned(),
                                }),
                                disabled: false,
                            },
                            query,
                        );
                    }
                }
            }
            WorkspaceSessionTab::SftpTransfer {
                id,
                title,
                machine_id,
                ..
            } => push_matching(
                &mut entries,
                QuickOpenEntry {
                    label: title.clone(),
                    detail: text("SFTP 标签", "SFTP tab"),
                    shortcut: None,
                    keywords: vec![id.to_string(), machine_id.clone()],
                    selection: Some(QuickOpenSelection::Tab(id.clone())),
                    disabled: false,
                },
                query,
            ),
            WorkspaceSessionTab::FileWorkspace {
                id,
                title,
                machine_id,
                state,
                ..
            } => {
                let path = state.active_path().or_else(|| {
                    state.items.iter().find_map(|item| match item {
                        FileWorkspaceItem::Directory { path, .. } => Some(path.as_str()),
                        FileWorkspaceItem::Document { .. } => None,
                    })
                });
                let mut keywords = vec![id.to_string(), machine_id.clone()];
                for item in &state.items {
                    keywords.push(item.path().to_owned());
                    if let FileWorkspaceItem::Document { title, .. } = item {
                        keywords.push(title.clone());
                    }
                }
                push_matching(
                    &mut entries,
                    QuickOpenEntry {
                        label: title.clone(),
                        detail: path
                            .map(str::to_owned)
                            .unwrap_or_else(|| text("文件工作区", "File workspace")),
                        shortcut: None,
                        keywords,
                        selection: Some(QuickOpenSelection::WorkspaceFile(id.clone())),
                        disabled: false,
                    },
                    query,
                );
            }
            WorkspaceSessionTab::WorkspaceFile {
                id, title, path, ..
            } => push_matching(
                &mut entries,
                QuickOpenEntry {
                    label: title.clone(),
                    detail: path.clone(),
                    shortcut: None,
                    keywords: vec![id.to_string(), path.clone()],
                    selection: Some(QuickOpenSelection::WorkspaceFile(id.clone())),
                    disabled: false,
                },
                query,
            ),
            WorkspaceSessionTab::Extension {
                id,
                title,
                content_id,
                ..
            } => push_matching(
                &mut entries,
                QuickOpenEntry {
                    label: title.clone(),
                    detail: text("扩展标签", "Extension tab"),
                    shortcut: None,
                    keywords: vec![id.to_string(), content_id.clone()],
                    selection: Some(QuickOpenSelection::Tab(id.clone())),
                    disabled: false,
                },
                query,
            ),
            WorkspaceSessionTab::Unsupported { .. } => {}
        }
        if entries.len() >= MAX_QUICK_OPEN_ENTRIES {
            break;
        }
    }
    entries
}

/// Local projections and backend results share the same hard cap, avoiding large workspaces blowing up menu layout and search cost.
pub(super) fn push_matching(entries: &mut Vec<QuickOpenEntry>, entry: QuickOpenEntry, query: &str) {
    if entries.len() < MAX_QUICK_OPEN_ENTRIES && entry.matches_query(query) {
        entries.push(entry);
    }
}

/// Avoid regenerating the bilingual action labels in UI source code.
pub(super) fn text(chinese: &'static str, english: &'static str) -> String {
    crate::locale::text(chinese, english).to_string()
}
